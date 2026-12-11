use std::{
    cell::{Cell, RefCell},
    collections::{BTreeSet, HashMap, HashSet},
    fs,
    io::{self, Write},
    path::{Path, PathBuf},
    ptr,
    rc::Rc,
};

use serde::{Deserialize, Serialize};
use windows_sys::{
    Win32::{
        Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, WPARAM},
        Graphics::Gdi::*,
        Storage::FileSystem::{FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_NORMAL},
        System::LibraryLoader::GetModuleHandleW,
        UI::{
            Controls::WM_MOUSELEAVE,
            HiDpi::{
                DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, GetDpiForWindow,
                SetProcessDpiAwarenessContext,
            },
            Input::KeyboardAndMouse::{
                GetAsyncKeyState, ReleaseCapture, SetCapture, TME_LEAVE, TRACKMOUSEEVENT,
                TrackMouseEvent, VK_LBUTTON,
            },
            Shell::{
                SHFILEINFOW, SHGFI_PIDL, SHGFI_SYSICONINDEX, SHGFI_USEFILEATTRIBUTES,
                SHGetFileInfoW,
            },
            WindowsAndMessaging::*,
        },
    },
    w,
};

use crate::{
    desktop,
    dock::{Dock, DockEdge},
    file_drag::{self, Delivery, DragState, DropEvent, FILE_DRAG_HOVER, FILES_DROPPED, Inbox},
    geometry::{self, DEFAULT_SIZE, Drag, Edge, dimensions, px, sized},
    layered,
    storage::{self, Storage, same_path},
    windows::{self, SystemFolder},
};

const CLASS: *const u16 = w!("RustDesktopOrganizerPane");
const HEADER: i32 = 27;
const BUTTON: i32 = 24;
const RESIZE_EDGE: i32 = 5;
const GUTTER: i32 = 10;
const GRID_TOP: i32 = HEADER + 6;
const FOOTER: i32 = 18;
const DESKTOP_TIMER: usize = 1;
const DRAG_TIMER: usize = 2;
const HOVER_TIMER: usize = 3;
const DISPLAY_CHANGE_TIMER: usize = 4;
const ADD_BOX: u32 = WM_APP + 1;
const REPOSITION: SET_WINDOW_POS_FLAGS = SWP_NOACTIVATE | SWP_NOZORDER;

#[derive(Clone, Default, Deserialize, Serialize)]
#[serde(default)]
struct BoxLayout {
    id: u32,
    position: Option<[i32; 2]>,
    size: Option<[i32; 2]>,
    locked: bool,
    paths: Vec<PathBuf>,
}

#[derive(Deserialize, Serialize)]
struct Layout {
    boxes: Vec<BoxLayout>,
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    managed_desktop_icons: BTreeSet<SystemFolder>,
}

impl Layout {
    fn read(path: &Path) -> io::Result<Self> {
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum SavedLayout {
            Multi(Layout),
            Single(SingleLayout),
        }
        #[derive(Default, Deserialize)]
        #[serde(default, deny_unknown_fields)]
        struct SingleLayout {
            position: Option<[i32; 2]>,
            paths: Vec<PathBuf>,
        }
        let mut layout = match fs::read(path) {
            Ok(contents) => match serde_json::from_slice(&contents).map_err(io::Error::other)? {
                SavedLayout::Multi(layout) => layout,
                SavedLayout::Single(single) => Self {
                    boxes: vec![BoxLayout {
                        position: single.position,
                        paths: single.paths,
                        ..Default::default()
                    }],
                    managed_desktop_icons: BTreeSet::new(),
                },
            },
            Err(error) if error.kind() == io::ErrorKind::NotFound => Self {
                boxes: vec![],
                managed_desktop_icons: BTreeSet::new(),
            },
            Err(error) => return Err(error),
        };
        if layout.boxes.is_empty() {
            layout.boxes.push(BoxLayout::default());
        }
        let mut used = std::collections::HashSet::new();
        let mut next = 1;
        for box_layout in &mut layout.boxes {
            if box_layout.id == 0 || !used.insert(box_layout.id) {
                while used.contains(&next) {
                    next += 1;
                }
                box_layout.id = next;
                used.insert(next);
            }
        }
        Ok(layout)
    }

    fn system_folders(&self) -> BTreeSet<SystemFolder> {
        self.boxes
            .iter()
            .flat_map(|pane| &pane.paths)
            .filter_map(|path| SystemFolder::from_path(path))
            .collect()
    }

    fn write(&self, path: &Path) -> io::Result<()> {
        let temp = path.with_extension("tmp");
        let mut file = fs::File::create(&temp)?;
        serde_json::to_writer_pretty(&mut file, self).map_err(io::Error::other)?;
        file.flush()?;
        file.sync_all()?;
        drop(file);
        fs::rename(temp, path)
    }
}

struct Pane {
    layout: BoxLayout,
    icon_size: i32,
    drops: Inbox,
    file_dragging: bool,
    accepting_drop: bool,
    first_row: usize,
    expanded: bool,
    hover_pending: bool,
    menu_open: bool,
    icons: RefCell<HashMap<(PathBuf, i32), ShellIcon>>,
    press: Option<Press>,
    selected: HashSet<PathBuf>,
    marquee: Option<Marquee>,
    hovered: Option<Hit>,
    notice: Option<&'static str>,
}

struct Session {
    config: PathBuf,
    panes: RefCell<Vec<(HWND, Rc<RefCell<Pane>>)>>,
    dirty: std::cell::Cell<bool>,
    drag: Rc<DragState>,
    storage: Storage,
    icon_size: Cell<i32>,
    display_change_window: Cell<Option<HWND>>,
    docks: RefCell<Vec<Dock>>,
    manage_desktop_icons: bool,
    managed_desktop_icons: RefCell<BTreeSet<SystemFolder>>,
    refresh_desktop_icons: Cell<bool>,
}

impl Session {
    fn new(config: PathBuf, desktop: PathBuf, manage_desktop_icons: bool) -> Self {
        let root = config.with_file_name("files");
        Self {
            config,
            storage: Storage::new(root, desktop),
            panes: RefCell::new(Vec::new()),
            dirty: Cell::new(false),
            drag: Rc::new(DragState::default()),
            icon_size: Cell::new(desktop::icon_size()),
            display_change_window: Cell::new(None),
            docks: RefCell::new(Vec::new()),
            manage_desktop_icons,
            managed_desktop_icons: RefCell::new(BTreeSet::new()),
            refresh_desktop_icons: Cell::new(false),
        }
    }

    fn schedule_display_change(&self, hwnd: HWND) {
        // Explorer can send several notifications for one display change.
        let target = self.display_change_window.get().unwrap_or(hwnd);
        if unsafe { SetTimer(target, DISPLAY_CHANGE_TIMER, 200, None) } != 0 {
            self.display_change_window.set(Some(target));
        }
    }

    fn apply_display_change(&self, hwnd: HWND) {
        if self.display_change_window.get() == Some(hwnd) {
            unsafe { KillTimer(hwnd, DISPLAY_CHANGE_TIMER) };
            self.display_change_window.set(None);
            self.icon_size.set(desktop::icon_size());
            self.reflow();
        }
    }

    fn pane(&self, hwnd: HWND) -> Option<Rc<RefCell<Pane>>> {
        self.panes
            .borrow()
            .iter()
            .find(|(window, _)| *window == hwnd)
            .map(|(_, pane)| Rc::clone(pane))
    }

    fn windows(&self) -> Vec<HWND> {
        self.panes.borrow().iter().map(|(hwnd, _)| *hwnd).collect()
    }

    fn align_desktop_window(&self, hwnd: HWND) {
        let mut windows = self.windows();
        let first = windows.first() == Some(&hwnd);
        let docks: Vec<_> = self
            .docks
            .borrow()
            .iter()
            .filter_map(Dock::visible_window)
            .collect();
        windows.extend_from_slice(&docks);
        if first {
            for dock in docks {
                desktop::align(dock, &windows);
            }
        }
        desktop::align(hwnd, &windows);
    }

    fn neighbors(&self, hwnd: HWND) -> Vec<RECT> {
        self.panes
            .borrow()
            .iter()
            .filter(|(window, _)| *window != hwnd)
            .filter_map(|(window, pane)| expanded_bounds(*window, &pane.borrow()))
            .collect()
    }

    fn layout(&self, exclude: HWND) -> Layout {
        let boxes = self
            .panes
            .borrow()
            .iter()
            .filter(|(window, _)| *window != exclude)
            .map(|(_, pane)| pane.borrow().layout.clone())
            .collect();
        Layout {
            boxes,
            managed_desktop_icons: self.managed_desktop_icons.borrow().clone(),
        }
    }

    fn persist_layout(&self, mut layout: Layout) -> io::Result<bool> {
        if !self.manage_desktop_icons {
            return layout.write(&self.config).map(|()| false);
        }

        let desired = layout.system_folders();
        let mut managed = desired.clone();
        let mut failed = false;
        // Show removed icons before forgetting them. Keep failed restores in the
        // saved layout so the next save or app launch can retry.
        for &folder in layout.managed_desktop_icons.difference(&desired) {
            if self.set_desktop_icon_hidden(folder, false).is_err() {
                managed.insert(folder);
                failed = true;
            }
        }
        layout.managed_desktop_icons = managed;
        let result = layout.write(&self.config);
        if result.is_ok() {
            self.managed_desktop_icons.replace(layout.managed_desktop_icons);
            // Save the owning layout before hiding any new icons.
            for folder in desired {
                failed |= self.set_desktop_icon_hidden(folder, true).is_err();
            }
        }
        if self.refresh_desktop_icons.get() {
            let refresh_failed = desktop::refresh_icons().is_err();
            self.refresh_desktop_icons.set(refresh_failed);
            failed |= refresh_failed;
        }
        result.map(|()| failed)
    }

    fn set_desktop_icon_hidden(&self, folder: SystemFolder, hidden: bool) -> io::Result<()> {
        if desktop::set_icon_hidden(folder, hidden)? {
            self.refresh_desktop_icons.set(true);
        }
        Ok(())
    }

    fn save(&self, pane: Option<&RefCell<Pane>>) -> io::Result<()> {
        let result = self.persist_layout(self.layout(ptr::null_mut()));
        self.dirty.set(result.is_err());
        if let Some(pane) = pane {
            pane.borrow_mut().notice = match result {
                Err(_) => Some("保存失败"),
                Ok(true) => Some("无法更新桌面系统图标"),
                Ok(false) => None,
            };
        }
        result.map(|_| ())
    }

    fn add(&self, source: HWND) -> io::Result<()> {
        let pane = self
            .pane(source)
            .ok_or_else(|| io::Error::other("无法找到收纳格"))?;
        let origin =
            expanded_bounds(source, &pane.borrow()).ok_or_else(io::Error::last_os_error)?;
        let work = work_area(unsafe { MonitorFromWindow(source, MONITOR_DEFAULTTONEAREST) });
        let bounds =
            geometry::next_slot(work, origin, dpi(source), &self.neighbors(ptr::null_mut()));
        let panes = self.panes.borrow();
        let id = (1..)
            .find(|id| panes.iter().all(|(_, pane)| pane.borrow().layout.id != *id))
            .unwrap();
        drop(panes);
        create(
            self,
            BoxLayout {
                id,
                position: Some([bounds.left, bounds.top]),
                ..Default::default()
            },
        )?;
        self.save(self.pane(source).as_deref())?;
        Ok(())
    }

    fn reflow(&self) {
        for hwnd in self.windows() {
            let Some(pane) = self.pane(hwnd) else {
                continue;
            };
            sync_icons(hwnd, &pane, self.icon_size.get());
            let Some(bounds) = expanded_bounds(hwnd, &pane.borrow()) else {
                continue;
            };
            let work = work_area(unsafe { MonitorFromRect(&bounds, MONITOR_DEFAULTTONEAREST) });
            let bounds = geometry::fit(bounds, work);
            let expanded = pane.borrow().expanded;
            let visible = visible_bounds(bounds, expanded, dpi(hwnd));
            set_bounds(hwnd, visible);
            redraw(hwnd);
        }
        let _ = self.save(None);
    }

    fn recover(&self, layout: &mut Layout) -> io::Result<bool> {
        let mut changed = false;
        for pane in &mut layout.boxes {
            let mut index = 0;
            while index < pane.paths.len() {
                let path = &pane.paths[index];
                if self.storage.is_item(path) && !storage::present(path)? {
                    pane.paths.remove(index);
                    changed = true;
                } else {
                    index += 1;
                }
            }
        }
        for (path, owner) in self.storage.recover()? {
            if layout
                .boxes
                .iter()
                .any(|pane| pane.paths.iter().any(|item| same_path(item, &path)))
            {
                continue;
            }
            let index = layout
                .boxes
                .iter()
                .position(|pane| pane.id == owner.pane)
                .unwrap_or(0);
            let mut position = None;
            for (pane_index, pane) in layout.boxes.iter_mut().enumerate() {
                if pane_index == index {
                    position = pane
                        .paths
                        .iter()
                        .position(|item| same_path(item, &owner.original));
                }
                pane.paths.retain(|item| !same_path(item, &owner.original));
            }
            let paths = &mut layout.boxes[index].paths;
            paths.insert(position.unwrap_or(paths.len()).min(paths.len()), path);
            changed = true;
        }
        Ok(changed)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Hit {
    Header,
    Add,
    Lock,
    Close,
    Resize { x: Option<Edge>, y: Option<Edge> },
    Item(usize),
    Blank,
}

struct Press {
    target: Hit,
    start: POINT,
    origin: RECT,
    moved: bool,
    keep_selection: bool,
}

struct Marquee {
    start: POINT,
    area: Option<RECT>,
    baseline: HashSet<PathBuf>,
}

impl Hit {
    fn drag(self) -> Option<Drag> {
        match self {
            Self::Header => Some(Drag::Move),
            Self::Resize { x, y } => Some(Drag::Resize { x, y }),
            _ => None,
        }
    }
}

impl Pane {
    fn hit(&self, hwnd: HWND, point: POINT) -> Option<Hit> {
        let [width, height] = client_size(hwnd);
        let dpi = dpi(hwnd);
        let (x, y) = (point.x * 96 / dpi, point.y * 96 / dpi);
        if !(0..width).contains(&x) || !(0..height).contains(&y) {
            return None;
        }
        if !self.expanded {
            return Some(Hit::Header);
        }
        if !self.layout.locked {
            let edge = |p, extent| {
                if p < RESIZE_EDGE {
                    Some(Edge::Start)
                } else if p >= extent - RESIZE_EDGE {
                    Some(Edge::End)
                } else {
                    None
                }
            };
            let (x, y) = (edge(x, width), edge(y, height));
            if (x.is_some() || y.is_some())
                && !(point.y >= px(5, dpi)
                    && point.y < px(HEADER, dpi)
                    && point.x >= px(width - 3 * BUTTON, dpi))
            {
                return Some(Hit::Resize { x, y });
            }
        }
        if y < HEADER {
            let button = (width - 1 - x) / BUTTON;
            return match button {
                0 => Some(Hit::Close),
                1 => Some(Hit::Lock),
                2 => Some(Hit::Add),
                _ => Some(Hit::Header),
            };
        }
        let grid = Grid::new(width, height, self.icon_size);
        Some(match grid.index(x, y, self.first_row) {
            Some(index)
                if index < self.layout.paths.len()
                    && grid.item_intersects(
                        index - self.first_row * grid.columns,
                        self.icon_size,
                        sized(x, y, 1, 1),
                    ) =>
            {
                Hit::Item(index)
            }
            _ => Hit::Blank,
        })
    }

    fn selected_paths(&self, item: &Path) -> Vec<PathBuf> {
        if self.selected.contains(item) {
            self.layout
                .paths
                .iter()
                .filter(|path| self.selected.contains(*path))
                .cloned()
                .collect()
        } else {
            vec![item.to_owned()]
        }
    }
}

struct Grid {
    cell_size: i32,
    columns: usize,
    rows: usize,
    left: i32,
}

impl Grid {
    fn new(width: i32, height: i32, icon_size: i32) -> Self {
        let cell_size = icon_size + 26;
        let columns = ((width - 2 * GUTTER) / cell_size).max(1) as usize;
        let rows = ((height - GRID_TOP - FOOTER) / cell_size).max(1) as usize;
        let left = (width - columns as i32 * cell_size) / 2;
        Self {
            cell_size,
            columns,
            rows,
            left,
        }
    }

    fn index(&self, x: i32, y: i32, first_row: usize) -> Option<usize> {
        let (x, y) = (x - self.left, y - GRID_TOP);
        if !(0..self.columns as i32 * self.cell_size).contains(&x)
            || !(0..self.rows as i32 * self.cell_size).contains(&y)
        {
            return None;
        }
        Some(
            (first_row + (y / self.cell_size) as usize) * self.columns
                + (x / self.cell_size) as usize,
        )
    }

    fn last_row(&self, count: usize) -> usize {
        count.div_ceil(self.columns).saturating_sub(self.rows)
    }

    fn capacity(&self) -> usize {
        self.columns * self.rows
    }

    fn cell(&self, index: usize) -> (i32, i32) {
        (
            self.left + (index % self.columns) as i32 * self.cell_size,
            GRID_TOP + (index / self.columns) as i32 * self.cell_size,
        )
    }

    fn item_intersects(&self, index: usize, icon: i32, area: RECT) -> bool {
        let (x, y) = self.cell(index);
        let icon_left = x + (self.cell_size - icon) / 2;
        geometry::overlaps(area, sized(icon_left, y + 3, icon, icon))
            || geometry::overlaps(
                area,
                sized(
                    x + 2,
                    y + icon + 5,
                    self.cell_size - 4,
                    self.cell_size - icon - 9,
                ),
            )
    }
}

pub(crate) fn dpi(hwnd: HWND) -> i32 {
    let value = unsafe { GetDpiForWindow(hwnd) };
    if value == 0 { 96 } else { value as i32 }
}

fn client_size(hwnd: HWND) -> [i32; 2] {
    let mut rect = RECT::default();
    unsafe { GetClientRect(hwnd, &mut rect) };
    dimensions(rect).map(|v| (v * 96 + dpi(hwnd) - 1) / dpi(hwnd))
}

fn window_bounds(hwnd: HWND) -> Option<RECT> {
    let mut rect = RECT::default();
    (unsafe { GetWindowRect(hwnd, &mut rect) } != 0).then_some(rect)
}

pub fn run(config: PathBuf, manage_desktop_icons: bool) -> io::Result<()> {
    let mut layout = Layout::read(&config)
        .map_err(|error| io::Error::other(format!("无法读取布局 {}\n{error}", config.display())))?;
    unsafe { SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) };
    let _ole = OleApartment::enter()?;
    let session = Session::new(config, windows::desktop_dir()?, manage_desktop_icons);
    if session.recover(&mut layout)? {
        layout.write(&session.config)?;
    }
    let sync_icons = manage_desktop_icons
        && (!layout.managed_desktop_icons.is_empty() || !layout.system_folders().is_empty());
    session.managed_desktop_icons.replace(layout.managed_desktop_icons);
    session.refresh_desktop_icons.set(sync_icons);

    let result = (|| {
        register_class()?;
        for pane in layout.boxes {
            create(&session, pane)?;
        }
        for edge in DockEdge::ALL {
            let dock = Dock::new(
                session.config.with_file_name(edge.file_name()),
                Rc::clone(&session.drag),
                edge,
            )?;
            session.docks.borrow_mut().push(dock);
        }
        if let Some(&window) = session.windows().first() {
            session.align_desktop_window(window);
            if sync_icons {
                let _ = session.save(session.pane(window).as_deref());
                redraw(window);
            }
        }
        message_loop()
    })();
    let persisted = if session.dirty.get() {
        session.save(None)
    } else {
        Ok(())
    };
    for hwnd in session.windows() {
        unsafe { DestroyWindow(hwnd) };
    }
    result.and(persisted)
}

struct OleApartment;

impl OleApartment {
    fn enter() -> io::Result<Self> {
        unsafe { ::windows::Win32::System::Ole::OleInitialize(None) }.map_err(io::Error::other)?;
        Ok(Self)
    }
}

impl Drop for OleApartment {
    fn drop(&mut self) {
        unsafe { ::windows::Win32::System::Ole::OleUninitialize() }
    }
}

fn message_loop() -> io::Result<()> {
    unsafe {
        let mut message = MSG::default();
        loop {
            match GetMessageW(&mut message, ptr::null_mut(), 0, 0) {
                -1 => return Err(io::Error::last_os_error()),
                0 => return Ok(()),
                _ => {
                    TranslateMessage(&message);
                    DispatchMessageW(&message);
                }
            }
        }
    }
}

fn register_class() -> io::Result<()> {
    unsafe {
        let instance = GetModuleHandleW(ptr::null());
        let class = WNDCLASSW {
            style: CS_DBLCLKS,
            lpfnWndProc: Some(window_proc),
            hInstance: instance,
            hCursor: LoadCursorW(ptr::null_mut(), IDC_ARROW),
            lpszClassName: CLASS,
            ..Default::default()
        };
        if RegisterClassW(&class) == 0 {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(())
}

fn create(session: &Session, layout: BoxLayout) -> io::Result<HWND> {
    let icon_size = session.icon_size.get();
    unsafe {
        let owner = desktop::shell();
        if owner.is_null() {
            return Err(io::Error::other("当前会话找不到 Explorer 桌面。"));
        }
        let hwnd = CreateWindowExW(
            WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE | WS_EX_LAYERED,
            CLASS,
            w!("桌面收纳盒"),
            WS_POPUP,
            0,
            0,
            DEFAULT_SIZE[0],
            DEFAULT_SIZE[1],
            owner,
            ptr::null_mut(),
            GetModuleHandleW(ptr::null()),
            (session as *const Session).cast(),
        );
        if hwnd.is_null() {
            return Err(io::Error::last_os_error());
        }

        if SetTimer(hwnd, DESKTOP_TIMER, 400, None) == 0 {
            let error = io::Error::last_os_error();
            DestroyWindow(hwnd);
            return Err(error);
        }
        let (position, size) = (layout.position, layout.size);
        let drops = Inbox::default();
        if let Err(error) =
            file_drag::register(hwnd, Rc::clone(&session.drag), Rc::clone(&drops), false)
        {
            DestroyWindow(hwnd);
            return Err(io::Error::other(error));
        }
        session.panes.borrow_mut().push((
            hwnd,
            Rc::new(RefCell::new(Pane {
                layout,
                icon_size,
                drops,
                file_dragging: false,
                accepting_drop: false,
                first_row: 0,
                expanded: false,
                hover_pending: false,
                menu_open: false,
                icons: RefCell::new(HashMap::new()),
                press: None,
                selected: HashSet::new(),
                marquee: None,
                hovered: None,
                notice: None,
            })),
        ));
        place(hwnd, position, size, false);
        let frame = session
            .pane(hwnd)
            .and_then(|pane| render_pane(hwnd, ptr::null_mut(), &pane.borrow()));
        if !frame.is_some_and(|frame| frame.present(hwnd)) {
            DestroyWindow(hwnd);
            return Err(io::Error::other("无法绘制收纳格"));
        }
        session.align_desktop_window(hwnd);
        ShowWindow(hwnd, SW_SHOWNOACTIVATE);
        session.align_desktop_window(hwnd);

        Ok(hwnd)
    }
}

pub(crate) fn work_area(monitor: HMONITOR) -> RECT {
    unsafe {
        let mut info = MONITORINFO {
            cbSize: size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        if GetMonitorInfoW(monitor, &mut info) == 0 {
            info.rcWork.right = GetSystemMetrics(SM_CXSCREEN);
            info.rcWork.bottom = GetSystemMetrics(SM_CYSCREEN);
        }
        info.rcWork
    }
}

fn place(hwnd: HWND, position: Option<[i32; 2]>, size: Option<[i32; 2]>, expanded: bool) {
    unsafe {
        let [x, y] = position.unwrap_or([0, 0]);
        let work = work_area(MonitorFromPoint(POINT { x, y }, MONITOR_DEFAULTTOPRIMARY));
        if position.is_some() {
            SetWindowPos(hwnd, ptr::null_mut(), x, y, 0, 0, REPOSITION | SWP_NOSIZE);
        }
        let dpi = dpi(hwnd);
        let [width, height] = physical_size(size, dpi);
        let [x, y] = position.unwrap_or([work.right - width - px(28, dpi), work.top + px(40, dpi)]);
        let bounds = geometry::fit(sized(x, y, width, height), work);
        set_bounds(hwnd, visible_bounds(bounds, expanded, dpi));
    }
}

fn physical_size(size: Option<[i32; 2]>, dpi: i32) -> [i32; 2] {
    let [w, h] = size.unwrap_or(DEFAULT_SIZE);
    [
        px(w.clamp(geometry::MIN_SIZE[0], 16000), dpi),
        px(h.clamp(geometry::MIN_SIZE[1], 16000), dpi),
    ]
}

fn visible_bounds(mut rect: RECT, expanded: bool, dpi: i32) -> RECT {
    if !expanded {
        rect.bottom = (rect.top + px(HEADER, dpi)).min(rect.bottom);
    }
    rect
}

fn expanded_bounds(hwnd: HWND, pane: &Pane) -> Option<RECT> {
    let rect = window_bounds(hwnd)?;
    let work = work_area(unsafe { MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST) });
    Some(fit_pane_bounds(
        rect,
        work,
        (!pane.expanded).then_some(pane.layout.size.unwrap_or(DEFAULT_SIZE)[1]),
        pane.icon_size,
        dpi(hwnd),
    ))
}

fn minimum_pane_size(icon_size: i32) -> [i32; 2] {
    [
        geometry::MIN_SIZE[0].max(icon_size + 26 + 2 * GUTTER),
        geometry::MIN_SIZE[1].max(GRID_TOP + FOOTER + icon_size + 26),
    ]
}

fn fit_pane_bounds(
    rect: RECT,
    work: RECT,
    saved_height: Option<i32>,
    icon_size: i32,
    dpi: i32,
) -> RECT {
    let [width, height] = dimensions(rect);
    let [minimum_width, minimum_height] = minimum_pane_size(icon_size).map(|value| px(value, dpi));
    // The collapsed window exposes only its header, so recover its full height from the layout.
    let height = saved_height.map_or(height, |height| {
        px(height.clamp(geometry::MIN_SIZE[1], 16000), dpi)
    });
    geometry::fit(
        sized(
            rect.left,
            rect.top,
            width.max(minimum_width),
            height.max(minimum_height),
        ),
        work,
    )
}

fn set_bounds(hwnd: HWND, rect: RECT) {
    let [width, height] = dimensions(rect);
    unsafe {
        SetWindowPos(
            hwnd,
            ptr::null_mut(),
            rect.left,
            rect.top,
            width,
            height,
            REPOSITION,
        )
    };
}

pub(crate) fn coords(value: LPARAM) -> POINT {
    POINT {
        x: (value as i16) as i32,
        y: ((value >> 16) as i16) as i32,
    }
}

pub(crate) fn cursor() -> POINT {
    let mut pt = POINT::default();
    unsafe { GetCursorPos(&mut pt) };
    pt
}

pub(crate) fn redraw(hwnd: HWND) {
    unsafe { InvalidateRect(hwnd, ptr::null(), 0) };
}

fn set_expanded(hwnd: HWND, state: &RefCell<Pane>, expanded: bool) {
    let mut pane = state.borrow_mut();
    if pane.expanded == expanded {
        return;
    }
    let Some(bounds) = expanded_bounds(hwnd, &pane) else {
        return;
    };
    pane.expanded = expanded;
    pane.hovered = None;
    drop(pane);
    set_bounds(hwnd, visible_bounds(bounds, expanded, dpi(hwnd)));
    redraw(hwnd);
}

fn pointer_over(hwnd: HWND) -> bool {
    unsafe { WindowFromPoint(cursor()) == hwnd }
}

fn hovering(hwnd: HWND, state: &RefCell<Pane>) -> bool {
    state.borrow().accepting_drop || pointer_over(hwnd)
}

fn schedule_hover(hwnd: HWND, state: &RefCell<Pane>, over: bool) {
    let mut pane = state.borrow_mut();
    let can_change = pane.press.is_none() && pane.marquee.is_none() && !pane.menu_open;
    let collapse = !over && pane.expanded && can_change;
    unsafe {
        if collapse && !pane.hover_pending {
            pane.hover_pending = SetTimer(hwnd, HOVER_TIMER, 240, None) != 0;
        } else if !collapse && pane.hover_pending {
            KillTimer(hwnd, HOVER_TIMER);
            pane.hover_pending = false;
        }
    }
    if over && !pane.expanded && can_change {
        drop(pane);
        set_expanded(hwnd, state, true);
    }
}

fn update_hover(hwnd: HWND, state: &RefCell<Pane>, point: Option<POINT>) {
    let mut pane = state.borrow_mut();
    let hovered = point.and_then(|point| pane.expanded.then(|| pane.hit(hwnd, point)).flatten());
    if pane.hovered != hovered {
        pane.hovered = hovered;
        redraw(hwnd);
    }
}

unsafe extern "system" fn window_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    unsafe {
        if msg == WM_NCCREATE {
            let create = &*(lp as *const CREATESTRUCTW);
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, create.lpCreateParams as isize);
        }
        let data = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const Session;
        let Some(session) = data.as_ref() else {
            return DefWindowProcW(hwnd, msg, wp, lp);
        };
        let Some(state) = session.pane(hwnd) else {
            return DefWindowProcW(hwnd, msg, wp, lp);
        };
        match msg {
            WM_MOUSEACTIVATE => return MA_NOACTIVATE as isize,
            WM_ERASEBKGND => return 1,
            WM_PAINT => {
                let mut paint = PAINTSTRUCT::default();
                let dc = BeginPaint(hwnd, &mut paint);
                let frame = state
                    .try_borrow()
                    .ok()
                    .and_then(|pane| render_pane(hwnd, dc, &pane));
                EndPaint(hwnd, &paint);
                if let Some(frame) = frame {
                    frame.present(hwnd);
                }
            }
            WM_TIMER if wp == DESKTOP_TIMER => {
                session.align_desktop_window(hwnd);
                // During an Explorer drag the source may hold mouse capture.
                let over = hovering(hwnd, &state);
                schedule_hover(hwnd, &state, over);
            }
            WM_TIMER if wp == DISPLAY_CHANGE_TIMER => session.apply_display_change(hwnd),
            WM_TIMER if wp == HOVER_TIMER => {
                KillTimer(hwnd, HOVER_TIMER);
                let mut pane = state.borrow_mut();
                let collapse = std::mem::take(&mut pane.hover_pending)
                    && pane.expanded
                    && pane.press.is_none()
                    && pane.marquee.is_none()
                    && !pane.menu_open;
                drop(pane);
                if collapse && !hovering(hwnd, &state) {
                    set_expanded(hwnd, &state, false);
                }
            }
            WM_TIMER if wp == DRAG_TIMER => {
                let held = GetAsyncKeyState(VK_LBUTTON as i32) < 0;
                if state.borrow().marquee.is_some() {
                    let mut point = cursor();
                    ScreenToClient(hwnd, &mut point);
                    update_marquee(hwnd, &state, point);
                    if !held {
                        finish_marquee(hwnd, &state);
                    }
                } else if !held {
                    finish_press(hwnd, session, &state, None);
                } else {
                    update_drag(hwnd, session, &state, cursor());
                }
            }
            ADD_BOX => {
                if session.add(hwnd).is_err() {
                    state.borrow_mut().notice = Some("添加失败");
                    redraw(hwnd);
                }
            }
            WM_SIZE => {
                let [width, height] = client_size(hwnd);
                let mut pane = state.borrow_mut();
                pane.first_row = pane.first_row.min(
                    Grid::new(width, height, pane.icon_size).last_row(pane.layout.paths.len()),
                );
                drop(pane);
                redraw(hwnd);
            }
            WM_DISPLAYCHANGE => session.schedule_display_change(hwnd),
            WM_SETTINGCHANGE if matches!(wp as u32, SPI_SETWORKAREA | SPI_SETICONMETRICS) => {
                session.schedule_display_change(hwnd);
            }
            WM_DPICHANGED => {
                let suggested = *(lp as *const RECT);
                let work = work_area(MonitorFromRect(&suggested, MONITOR_DEFAULTTONEAREST));
                let expanded = state.borrow().expanded;
                let mut full = suggested;
                if !expanded {
                    full.bottom =
                        full.top + physical_size(state.borrow().layout.size, dpi(hwnd))[1];
                }
                let bounds = geometry::fit(full, work);
                let visible = visible_bounds(bounds, expanded, dpi(hwnd));
                SetWindowPos(
                    hwnd,
                    ptr::null_mut(),
                    visible.left,
                    visible.top,
                    visible.right - visible.left,
                    visible.bottom - visible.top,
                    REPOSITION,
                );
                if let Some(press) = state
                    .borrow_mut()
                    .press
                    .as_mut()
                    .filter(|press| press.moved)
                {
                    press.origin = bounds;
                    press.start = cursor();
                }
                session.schedule_display_change(hwnd);
            }
            WM_LBUTTONDOWN => {
                let point = coords(lp);
                let ctrl =
                    wp & ::windows::Win32::System::SystemServices::MK_CONTROL.0 as usize != 0;
                let target = {
                    let pane = state.borrow();
                    if pane.file_dragging {
                        return 0;
                    }
                    pane.hit(hwnd, point).filter(|hit| match hit {
                        Hit::Header => !pane.layout.locked,
                        _ => true,
                    })
                };
                if target == Some(Hit::Blank) {
                    let mut pane = state.borrow_mut();
                    let baseline = if ctrl {
                        pane.selected.clone()
                    } else {
                        HashSet::new()
                    };
                    pane.selected.clone_from(&baseline);
                    pane.marquee = Some(Marquee {
                        start: point,
                        area: None,
                        baseline,
                    });
                    drop(pane);
                    SetCapture(hwnd);
                    SetTimer(hwnd, DRAG_TIMER, 16, None);
                    redraw(hwnd);
                    return 0;
                }
                let origin = expanded_bounds(hwnd, &state.borrow());
                if let (Some(target), Some(origin)) = (target, origin) {
                    let mut pane = state.borrow_mut();
                    let mut keep_selection = false;
                    if let Hit::Item(index) = target {
                        let path = pane.layout.paths[index].clone();
                        if ctrl {
                            if !pane.selected.remove(&path) {
                                pane.selected.insert(path);
                            }
                            keep_selection = true;
                        } else if pane.selected.contains(&path) {
                            keep_selection = pane.selected.len() == 1;
                        } else {
                            pane.selected.clear();
                            pane.selected.insert(path);
                            keep_selection = true;
                        }
                        redraw(hwnd);
                    }
                    pane.press = Some(Press {
                        target,
                        start: cursor(),
                        origin,
                        moved: false,
                        keep_selection,
                    });
                    drop(pane);
                    SetCapture(hwnd);
                    if target.drag().is_some() || matches!(target, Hit::Item(_)) {
                        SetTimer(hwnd, DRAG_TIMER, 16, None);
                    }
                }
            }
            WM_CAPTURECHANGED => {
                if state.borrow().marquee.is_some() {
                    finish_marquee(hwnd, &state);
                    return 0;
                }
                let drag = state.borrow().press.as_ref().is_some_and(|press| {
                    press.target.drag().is_some() || matches!(press.target, Hit::Item(_))
                });
                if !drag {
                    state.borrow_mut().press = None;
                }
            }
            WM_SETCURSOR if lp as u16 as u32 == HTCLIENT => {
                let mut point = cursor();
                ScreenToClient(hwnd, &mut point);
                let cursor = match state.borrow().hit(hwnd, point) {
                    Some(Hit::Resize {
                        x: Some(x),
                        y: Some(y),
                    }) if x == y => IDC_SIZENWSE,
                    Some(Hit::Resize {
                        x: Some(_),
                        y: Some(_),
                    }) => IDC_SIZENESW,
                    Some(Hit::Resize {
                        x: Some(_),
                        y: None,
                    }) => IDC_SIZEWE,
                    Some(Hit::Resize {
                        x: None,
                        y: Some(_),
                    }) => IDC_SIZENS,
                    Some(Hit::Header) if !state.borrow().layout.locked => IDC_SIZEALL,
                    Some(Hit::Add | Hit::Lock | Hit::Close | Hit::Item(_)) => IDC_HAND,
                    _ => IDC_ARROW,
                };
                SetCursor(LoadCursorW(ptr::null_mut(), cursor));
                return 1;
            }
            WM_MOUSEMOVE => {
                let point = coords(lp);
                let over = state.borrow().hit(hwnd, point).is_some() || pointer_over(hwnd);
                schedule_hover(hwnd, &state, over);
                update_hover(hwnd, &state, Some(point));
                TrackMouseEvent(&mut TRACKMOUSEEVENT {
                    cbSize: size_of::<TRACKMOUSEEVENT>() as u32,
                    dwFlags: TME_LEAVE,
                    hwndTrack: hwnd,
                    dwHoverTime: 0,
                });
                if state.borrow().marquee.is_some() {
                    update_marquee(hwnd, &state, point);
                } else {
                    update_drag(hwnd, session, &state, cursor());
                }
            }
            WM_MOUSELEAVE => {
                update_hover(hwnd, &state, None);
                schedule_hover(hwnd, &state, false);
            }
            WM_LBUTTONUP => {
                if state.borrow().marquee.is_some() {
                    update_marquee(hwnd, &state, coords(lp));
                    finish_marquee(hwnd, &state);
                    return 0;
                }
                if !state
                    .borrow()
                    .press
                    .as_ref()
                    .is_some_and(|press| matches!(press.target, Hit::Item(_)))
                {
                    update_drag(hwnd, session, &state, cursor());
                }
                finish_press(hwnd, session, &state, Some(coords(lp)));
            }
            WM_LBUTTONDBLCLK => {
                let target = state.borrow().hit(hwnd, coords(lp));
                if let Some(Hit::Item(index)) = target {
                    let path = state.borrow().layout.paths[index].clone();
                    let error = windows::open(&path).is_err();
                    state.borrow_mut().notice = error.then_some("无法打开此项目");
                    redraw(hwnd);
                }
            }
            WM_RBUTTONUP => {
                state.borrow_mut().menu_open = true;
                update_hover(hwnd, &state, None);
                let target = state.borrow().hit(hwnd, coords(lp));
                match target {
                    Some(Hit::Item(index)) => item_menu(hwnd, session, &state, index),
                    _ => layout_menu(hwnd, session, &state),
                }
                state.borrow_mut().menu_open = false;
                schedule_hover(hwnd, &state, pointer_over(hwnd));
            }
            WM_MOUSEWHEEL => {
                let mut state = state.borrow_mut();
                if !state.expanded {
                    return 0;
                }
                let notches = ((wp >> 16) as i16 as i32) / WHEEL_DELTA as i32;
                let [width, height] = client_size(hwnd);
                let last =
                    Grid::new(width, height, state.icon_size).last_row(state.layout.paths.len());
                state.first_row = state
                    .first_row
                    .saturating_add_signed(-notches as isize)
                    .min(last);
                state.hovered = None;
                redraw(hwnd);
            }
            FILES_DROPPED => {
                let events = std::mem::take(&mut *state.borrow().drops.borrow_mut());
                return events
                    .into_iter()
                    .map(|event| receive_drop(hwnd, session, &state, event))
                    .sum::<usize>() as LRESULT;
            }
            FILE_DRAG_HOVER => {
                state.borrow_mut().accepting_drop = wp != 0;
                schedule_hover(hwnd, &state, hovering(hwnd, &state));
                redraw(hwnd);
            }
            WM_CLOSE => {
                if session.panes.borrow().len() == 1 {
                    PostQuitMessage(0);
                } else if state
                    .borrow()
                    .layout
                    .paths
                    .iter()
                    .any(|path| session.storage.is_item(path))
                {
                    state.borrow_mut().notice = Some("请先将文件拖出收纳格");
                    redraw(hwnd);
                } else if session.persist_layout(session.layout(hwnd)).is_ok() {
                    session.dirty.set(false);
                    DestroyWindow(hwnd);
                } else {
                    state.borrow_mut().notice = Some("关闭失败 · 无法保存布局");
                    redraw(hwnd);
                }
            }
            WM_DESTROY => {
                KillTimer(hwnd, DESKTOP_TIMER);
                KillTimer(hwnd, DRAG_TIMER);
                KillTimer(hwnd, HOVER_TIMER);
                if session.display_change_window.get() == Some(hwnd) {
                    KillTimer(hwnd, DISPLAY_CHANGE_TIMER);
                    session.display_change_window.set(None);
                    if let Some(other) = session.windows().into_iter().find(|&other| other != hwnd)
                    {
                        session.schedule_display_change(other);
                    }
                }
                file_drag::revoke(hwnd);
            }
            WM_NCDESTROY => {
                SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
                let mut panes = session.panes.borrow_mut();
                panes.retain(|(window, _)| *window != hwnd);
                if panes.is_empty() {
                    PostQuitMessage(0);
                }
                return DefWindowProcW(hwnd, msg, wp, lp);
            }
            _ => return DefWindowProcW(hwnd, msg, wp, lp),
        }
        0
    }
}

fn update_marquee(hwnd: HWND, state: &RefCell<Pane>, point: POINT) {
    let mut pane = state.borrow_mut();
    let Some(marquee) = pane.marquee.as_ref() else {
        return;
    };
    let dpi = dpi(hwnd);
    let [width, height] = client_size(hwnd);
    let (start, current) = (marquee.start, point);
    if marquee.area.is_none()
        && (start.x - current.x).abs().max((start.y - current.y).abs()) < px(4, dpi).max(1)
    {
        return;
    }
    let logical = |point: POINT| POINT {
        x: (point.x * 96 / dpi).clamp(0, width),
        y: (point.y * 96 / dpi).clamp(HEADER, height.max(HEADER)),
    };
    let (start, current) = (logical(start), logical(current));
    let area = RECT {
        left: start.x.min(current.x),
        top: start.y.min(current.y),
        right: start.x.max(current.x),
        bottom: start.y.max(current.y),
    };
    let mut selected = marquee.baseline.clone();
    let grid = Grid::new(width, height, pane.icon_size);
    for (index, path) in pane
        .layout
        .paths
        .iter()
        .skip(pane.first_row * grid.columns)
        .take(grid.capacity())
        .enumerate()
    {
        if grid.item_intersects(index, pane.icon_size, area) && !selected.remove(path) {
            selected.insert(path.clone());
        }
    }
    pane.selected = selected;
    pane.marquee.as_mut().unwrap().area = Some(area);
    redraw(hwnd);
}

fn finish_marquee(hwnd: HWND, state: &RefCell<Pane>) {
    let marquee = state.borrow_mut().marquee.take();
    if marquee.is_some() {
        unsafe {
            KillTimer(hwnd, DRAG_TIMER);
            if windows_sys::Win32::UI::Input::KeyboardAndMouse::GetCapture() == hwnd {
                ReleaseCapture();
            }
        }
        schedule_hover(hwnd, state, pointer_over(hwnd));
        redraw(hwnd);
    }
}

fn update_drag(hwnd: HWND, session: &Session, state: &RefCell<Pane>, point: POINT) {
    let dpi = dpi(hwnd);
    let mut pane = state.borrow_mut();
    let Some(press) = pane.press.as_mut() else {
        return;
    };
    let delta = POINT {
        x: point.x - press.start.x,
        y: point.y - press.start.y,
    };
    if !press.moved && delta.x.abs().max(delta.y.abs()) < px(4, dpi).max(1) {
        return;
    }
    if let Hit::Item(index) = press.target {
        let Some(path) = pane.layout.paths.get(index).cloned() else {
            return;
        };
        let paths = pane.selected_paths(&path);
        pane.press = None;
        pane.file_dragging = true;
        drop(pane);
        unsafe {
            KillTimer(hwnd, DRAG_TIMER);
            ReleaseCapture();
        }
        let managed = paths.iter().all(|path| session.storage.is_item(path));
        let on_desktop = paths.iter().all(|path| {
            session.storage.is_item(path)
                || windows::is_desktop_path(path)
                || windows::SystemFolder::from_path(path).is_some()
        });
        let result = file_drag::start(hwnd, &session.drag, &paths, managed, on_desktop);
        state.borrow_mut().file_dragging = false;
        match result {
            Ok(Delivery::Desktop) => restore_items(hwnd, session, state, &paths),
            Ok(Delivery::External) => {
                let mut changed = false;
                for path in paths {
                    if session.storage.is_item(&path) {
                        if !matches!(storage::present(&path), Ok(false)) {
                            continue;
                        }
                        session.storage.cleanup(&path);
                    }
                    changed |= remove_reference(hwnd, state, &path);
                }
                if changed {
                    let _ = session.save(Some(state));
                }
            }
            Ok(Delivery::None) => {}
            Err(_) => state.borrow_mut().notice = Some("无法拖出此项目"),
        }
        schedule_hover(hwnd, state, pointer_over(hwnd));
        redraw(hwnd);
        return;
    }
    let Some(action) = press.target.drag() else {
        return;
    };
    press.moved = true;
    let origin = press.origin;
    let expanded = pane.expanded;
    let minimum_size = minimum_pane_size(pane.icon_size);
    drop(pane);
    let monitor = unsafe {
        match action {
            Drag::Move => MonitorFromPoint(point, MONITOR_DEFAULTTONEAREST),
            Drag::Resize { .. } => MonitorFromRect(&origin, MONITOR_DEFAULTTONEAREST),
        }
    };
    let full = geometry::drag_bounds(
        origin,
        work_area(monitor),
        delta,
        action,
        minimum_size,
        dpi,
        &session.neighbors(hwnd),
    );
    let bounds = visible_bounds(full, expanded, dpi);
    if window_bounds(hwnd).is_none_or(|current| {
        [current.left, current.top, current.right, current.bottom]
            != [bounds.left, bounds.top, bounds.right, bounds.bottom]
    }) {
        set_bounds(hwnd, bounds);
    }
}

fn persist_bounds(hwnd: HWND, session: &Session, state: &RefCell<Pane>) {
    let mut pane = state.borrow_mut();
    if let Some(bounds) = expanded_bounds(hwnd, &pane) {
        pane.layout.position = Some([bounds.left, bounds.top]);
        let dpi = dpi(hwnd);
        pane.layout.size = Some(dimensions(bounds).map(|v| (v * 96 + dpi - 1) / dpi));
        drop(pane);
        let _ = session.save(Some(state));
        redraw(hwnd);
    }
}

#[cfg(test)]
mod screen_sync_tests {
    use super::*;

    #[test]
    fn dpi_and_work_area_changes_keep_the_full_box_inside_the_screen() {
        let work = sized(0, 0, 1024, 640);
        let old_bounds = sized(1400, 850, 640, 480);
        let moved = geometry::fit(old_bounds, work);
        assert_eq!(moved.right, work.right);
        assert_eq!(moved.bottom, work.bottom);

        let minimum = sized(moved.left, moved.top, px(224, 144), px(180, 144));
        let fitted = geometry::fit(minimum, work);
        assert!(fitted.left >= work.left && fitted.top >= work.top);
        assert!(fitted.right <= work.right && fitted.bottom <= work.bottom);
    }

    #[test]
    fn logical_box_size_is_rescaled_for_remote_display_dpi() {
        let logical = [440, 270];
        let local = logical.map(|value| px(value, 96));
        let remote = logical.map(|value| px(value, 144));
        assert_eq!(local, logical);
        assert_eq!(remote, [660, 405]);
    }

    #[test]
    fn a_larger_desktop_icon_reflows_expanded_and_collapsed_boxes() {
        let work = sized(0, 0, 1024, 640);
        let rect = sized(780, 500, 244, HEADER);
        let compact = fit_pane_bounds(rect, work, Some(110), 48, 96);
        let expanded = fit_pane_bounds(rect, work, Some(110), 96, 144);
        assert!(dimensions(compact)[0] >= 244);
        assert!(dimensions(compact)[1] >= GRID_TOP + FOOTER + 48 + 26);
        assert!(dimensions(expanded)[0] >= px(96 + 2 * GUTTER + 12, 144));
        assert!(dimensions(expanded)[1] >= px(GRID_TOP + FOOTER + 96 + 26, 144));
        assert!(expanded.left >= work.left && expanded.top >= work.top);
        assert!(expanded.right <= work.right && expanded.bottom <= work.bottom);
    }
}

fn finish_press(hwnd: HWND, session: &Session, state: &RefCell<Pane>, point: Option<POINT>) {
    let Some(press) = state.borrow_mut().press.take() else {
        return;
    };
    unsafe {
        KillTimer(hwnd, DRAG_TIMER);
        ReleaseCapture();
    }
    if press.moved {
        persist_bounds(hwnd, session, state);
    } else if point.is_some_and(|point| state.borrow().hit(hwnd, point) == Some(press.target)) {
        match press.target {
            Hit::Item(index) if !press.keep_selection => {
                let mut pane = state.borrow_mut();
                if let Some(path) = pane.layout.paths.get(index).cloned() {
                    pane.selected.clear();
                    pane.selected.insert(path);
                    redraw(hwnd);
                }
            }
            Hit::Close => unsafe {
                PostMessageW(hwnd, WM_CLOSE, 0, 0);
            },
            Hit::Add => unsafe {
                PostMessageW(hwnd, ADD_BOX, 0, 0);
            },
            Hit::Lock => toggle_lock(hwnd, session, state),
            _ => {}
        }
    }
    schedule_hover(hwnd, state, pointer_over(hwnd));
}

fn sync_icons(hwnd: HWND, state: &RefCell<Pane>, icon_size: i32) {
    let mut pane = state.borrow_mut();
    if pane.icon_size != icon_size {
        pane.icon_size = icon_size;
        pane.icons.get_mut().clear();
        pane.first_row = 0;
        pane.hovered = None;
        redraw(hwnd);
    }
}

fn receive_drop(hwnd: HWND, session: &Session, state: &RefCell<Pane>, event: DropEvent) -> usize {
    if event.from == hwnd {
        let mut point = event.point;
        unsafe { ScreenToClient(hwnd, &mut point) };
        let mut pane = state.borrow_mut();
        let paths: HashSet<_> = event.paths.into_iter().collect();
        let count = pane
            .layout
            .paths
            .iter()
            .filter(|path| paths.contains(*path))
            .count();
        if let Some(Hit::Item(index)) = pane.hit(hwnd, point) {
            if reorder_items(&mut pane.layout.paths, &paths, index) {
                drop(pane);
                let _ = session.save(Some(state));
                redraw(hwnd);
            }
        }
        return count;
    }
    let pane_id = state.borrow().layout.id;
    let mut failed = false;
    let mut incoming = Vec::new();
    for source in event.paths {
        let system_folder = windows::SystemFolder::from_path(&source).is_some();
        if !source.is_absolute() && !system_folder {
            continue;
        }
        if incoming
            .iter()
            .any(|(previous, _): &(PathBuf, PathBuf)| same_path(previous, &source))
        {
            continue;
        }
        let destination =
            if event.from.is_null() && !system_folder && !session.storage.is_item(&source) {
                match session.storage.import(&source, pane_id) {
                    Ok(path) => path,
                    Err(_) => {
                        failed = true;
                        continue;
                    }
                }
            } else {
                source.clone()
            };
        incoming.push((source, destination));
    }
    let mut point = event.point;
    unsafe { ScreenToClient(hwnd, &mut point) };
    let mut pane = state.borrow_mut();
    let hit = match pane.hit(hwnd, point) {
        Some(Hit::Item(index)) => Some(index),
        _ => None,
    };
    let mut index = hit.unwrap_or(pane.layout.paths.len());
    let mut changed = false;
    let mut accepted = Vec::new();
    for (source, path) in &incoming {
        if pane.layout.paths.iter().any(|item| same_path(item, path)) {
            accepted.push(path.clone());
            continue;
        } else if let Some(old) = pane
            .layout
            .paths
            .iter()
            .position(|item| same_path(item, source))
        {
            pane.layout.paths[old] = path.clone();
            changed = true;
        } else {
            pane.layout.paths.insert(index, path.clone());
            index += 1;
            changed = true;
        }
        accepted.push(path.clone());
    }
    if !event.from.is_null() && !accepted.is_empty() {
        pane.selected = accepted.iter().cloned().collect();
    } else if changed {
        let current: HashSet<_> = pane.layout.paths.iter().cloned().collect();
        pane.selected.retain(|path| current.contains(path));
    }
    if changed
        && hit.is_none()
        && let Some(bounds) = expanded_bounds(hwnd, &pane)
    {
        let dpi = dpi(hwnd);
        let [width, height] = dimensions(bounds).map(|v| v * 96 / dpi);
        pane.first_row = Grid::new(width, height, pane.icon_size).last_row(pane.layout.paths.len());
    }
    drop(pane);
    if let Some(source) = session.pane(event.from) {
        for path in accepted {
            changed |= remove_reference(event.from, &source, &path);
        }
    }
    let incoming_count = incoming.len();
    for (original, stored) in incoming {
        if !same_path(&original, &stored) {
            for other in session
                .windows()
                .into_iter()
                .filter(|&window| window != hwnd)
            {
                if let Some(pane) = session.pane(other) {
                    changed |= remove_reference(other, &pane, &original);
                }
            }
        }
    }
    if changed {
        let _ = session.save(Some(state));
    }
    if failed && !session.dirty.get() {
        state.borrow_mut().notice = Some("有项目未能移入");
    }
    redraw(hwnd);
    incoming_count
}

fn reorder_items(items: &mut Vec<PathBuf>, moving: &HashSet<PathBuf>, index: usize) -> bool {
    if moving.contains(&items[index]) {
        return false;
    }
    let before = items[..index]
        .iter()
        .filter(|path| moving.contains(*path))
        .count();
    let group: Vec<_> = items
        .iter()
        .filter(|path| moving.contains(*path))
        .cloned()
        .collect();
    if group.is_empty() {
        return false;
    }
    // The anchor's post-removal index keeps the original group order intact.
    items.retain(|path| !moving.contains(path));
    let insertion = if before == 0 {
        index
    } else {
        index - before + 1
    };
    items.splice(insertion..insertion, group);
    true
}

fn restore_items(hwnd: HWND, session: &Session, state: &RefCell<Pane>, paths: &[PathBuf]) {
    let (mut changed, mut failed) = (false, false);
    for path in paths {
        if session.storage.is_item(path) && session.storage.restore(path).is_err() {
            failed = true;
        } else {
            changed |= remove_reference(hwnd, state, path);
        }
    }
    if changed {
        let _ = session.save(Some(state));
    }
    if failed && !session.dirty.get() {
        state.borrow_mut().notice = Some("有项目未能移回桌面");
    }
    redraw(hwnd);
}

fn remove_reference(hwnd: HWND, state: &RefCell<Pane>, path: &Path) -> bool {
    let mut pane = state.borrow_mut();
    let count = pane.layout.paths.len();
    pane.layout.paths.retain(|item| !same_path(item, path));
    if count == pane.layout.paths.len() {
        return false;
    }
    pane.selected.retain(|item| !same_path(item, path));
    pane.icons
        .get_mut()
        .retain(|(icon_path, _), _| icon_path != path);
    let [width, height] = client_size(hwnd);
    pane.first_row = pane
        .first_row
        .min(Grid::new(width, height, pane.icon_size).last_row(pane.layout.paths.len()));
    pane.hovered = None;
    redraw(hwnd);
    true
}

fn popup_menu(hwnd: HWND, items: &[(usize, *const u16, u32)]) -> i32 {
    let pt = cursor();
    unsafe {
        let menu = CreatePopupMenu();
        if menu.is_null() {
            return 0;
        }
        for &(command, label, flags) in items {
            AppendMenuW(menu, flags, command, label);
        }
        let command = TrackPopupMenu(
            menu,
            TPM_RETURNCMD | TPM_RIGHTBUTTON,
            pt.x,
            pt.y,
            0,
            hwnd,
            ptr::null(),
        );
        DestroyMenu(menu);
        command
    }
}

fn toggle_lock(hwnd: HWND, session: &Session, state: &RefCell<Pane>) {
    {
        let mut pane = state.borrow_mut();
        pane.layout.locked = !pane.layout.locked;
        pane.hovered = None;
    }
    let _ = session.save(Some(state));
    redraw(hwnd);
}

fn layout_menu(hwnd: HWND, session: &Session, state: &RefCell<Pane>) {
    let locked = state.borrow().layout.locked;
    let selectable = if state.borrow().layout.paths.is_empty() {
        MF_GRAYED
    } else {
        MF_STRING
    };
    let dock_visible = |edge| {
        session
            .docks
            .borrow()
            .iter()
            .any(|dock| dock.edge() == edge && dock.visible_window().is_some())
    };
    let command = popup_menu(
        hwnd,
        &[
            (1, w!("添加收纳格"), MF_STRING),
            (10, w!("全选格内项目"), selectable),
            (
                2,
                if locked {
                    w!("解锁位置和大小")
                } else {
                    w!("锁定位置和大小")
                },
                MF_STRING,
            ),
            (0, ptr::null(), MF_SEPARATOR),
            (
                9,
                if dock_visible(DockEdge::Bottom) {
                    w!("关闭桌面快捷栏")
                } else {
                    w!("显示桌面快捷栏")
                },
                MF_STRING,
            ),
            (
                11,
                if dock_visible(DockEdge::Left) {
                    w!("关闭左侧快捷栏")
                } else {
                    w!("显示左侧快捷栏")
                },
                MF_STRING,
            ),
            (
                12,
                if dock_visible(DockEdge::Right) {
                    w!("关闭右侧快捷栏")
                } else {
                    w!("显示右侧快捷栏")
                },
                MF_STRING,
            ),
            (0, ptr::null(), MF_SEPARATOR),
            (8, w!("退出桌面收纳"), MF_STRING),
        ],
    );
    match command {
        1 => unsafe {
            PostMessageW(hwnd, ADD_BOX, 0, 0);
        },
        2 => toggle_lock(hwnd, session, state),
        8 => unsafe { PostQuitMessage(0) },
        10 => {
            let mut pane = state.borrow_mut();
            pane.selected = pane.layout.paths.iter().cloned().collect();
            redraw(hwnd);
        }
        command @ (9 | 11 | 12) => {
            let edge = match command {
                11 => DockEdge::Left,
                12 => DockEdge::Right,
                _ => DockEdge::Bottom,
            };
            let result = session
                .docks
                .borrow()
                .iter()
                .find(|dock| dock.edge() == edge)
                .map(|dock| dock.set_enabled(dock.visible_window().is_none()));
            if result.is_some_and(|result| result.is_err()) {
                state.borrow_mut().notice = Some("无法保存快捷栏设置");
                redraw(hwnd);
            } else if let Some(&first) = session.windows().first() {
                session.align_desktop_window(first);
            }
        }
        _ => {}
    }
}

fn item_menu(hwnd: HWND, session: &Session, state: &RefCell<Pane>, index: usize) {
    let paths = {
        let mut pane = state.borrow_mut();
        let path = pane.layout.paths[index].clone();
        if !pane.selected.contains(&path) {
            pane.selected.clear();
            pane.selected.insert(path.clone());
        }
        pane.selected_paths(&path)
    };
    redraw(hwnd);
    match popup_menu(
        hwnd,
        &[
            (
                1,
                w!("打开"),
                if paths.len() == 1 {
                    MF_STRING
                } else {
                    MF_GRAYED
                },
            ),
            (
                2,
                if paths.len() == 1 {
                    w!("移出收纳盒")
                } else {
                    w!("移出选中项目")
                },
                MF_STRING,
            ),
        ],
    ) {
        1 if paths.len() == 1 => {
            state.borrow_mut().notice = windows::open(&paths[0]).err().map(|_| "无法打开此项目")
        }
        2 => restore_items(hwnd, session, state, &paths),
        _ => return,
    }
    redraw(hwnd);
}

pub(crate) const fn color(r: u32, g: u32, b: u32) -> u32 {
    r | (g << 8) | (b << 16)
}

pub(crate) fn fill(dc: HDC, rect: RECT, color: u32) {
    unsafe {
        let brush = CreateSolidBrush(color);
        FillRect(dc, &rect, brush);
        DeleteObject(brush);
    }
}

pub(crate) fn label(dc: HDC, text: &str, mut rect: RECT, color: u32, align: u32) {
    let text = windows::wide(text);
    unsafe {
        SetTextColor(dc, color);
        DrawTextW(
            dc,
            text.as_ptr(),
            text.len() as i32 - 1,
            &mut rect,
            align | DT_NOPREFIX | DT_END_ELLIPSIS | DT_SINGLELINE | DT_VCENTER,
        );
    }
}

fn render_pane(hwnd: HWND, reference: HDC, state: &Pane) -> Option<layered::Frame> {
    let mut client = RECT::default();
    if unsafe { GetClientRect(hwnd, &mut client) } == 0 {
        return None;
    }
    layered::Frame::render(reference, client.right, client.bottom, |dc, matte| {
        paint_pane(hwnd, dc, state, client, matte);
    })
}

fn paint_pane(hwnd: HWND, dc: HDC, state: &Pane, client: RECT, matte: u8) {
    let dpi = dpi(hwnd);
    let [width, height] = client_size(hwnd);
    let rect = |left, top, right, bottom| RECT {
        left: px(left, dpi),
        top: px(top, dpi),
        right: px(right, dpi),
        bottom: px(bottom, dpi),
    };
    let ink = color(250, 251, 252);
    let muted = color(221, 228, 233);
    let surface = layered::desktop_surface(matte, state.accepting_drop);
    let selected = layered::on_matte(matte, [110; 3], 65);
    let selection_blue = |alpha| layered::on_matte(matte, [32, 111, 217], alpha);
    let border = layered::on_matte(matte, [0; 3], 42);
    let grid = Grid::new(width, height, state.icon_size);
    fill(dc, client, surface);
    unsafe {
        let outline = CreateRectRgn(client.left, client.top, client.right, client.bottom);
        if !outline.is_null() {
            let brush = CreateSolidBrush(border);
            if !brush.is_null() {
                let stroke = px(1, dpi).max(1);
                FrameRgn(dc, outline, brush, stroke, stroke);
                DeleteObject(brush);
            }
            DeleteObject(outline);
        }
        SetBkMode(dc, TRANSPARENT as i32);
        let font = CreateFontW(
            -px(12, dpi),
            0,
            0,
            0,
            400,
            0,
            0,
            0,
            DEFAULT_CHARSET as u32,
            OUT_DEFAULT_PRECIS as u32,
            CLIP_DEFAULT_PRECIS as u32,
            ANTIALIASED_QUALITY as u32,
            DEFAULT_PITCH as u32,
            w!("Microsoft YaHei UI"),
        );
        let old_font = SelectObject(dc, font);
        let title = format!("收纳格 {}", state.layout.id);
        let reserve = if state.expanded { 3 * BUTTON } else { 4 };
        shadow_label(
            dc,
            &title,
            rect(reserve, 0, width - reserve, HEADER),
            ink,
            dpi,
        );

        if state.expanded {
            if let Some(area) = state.marquee.as_ref().and_then(|marquee| marquee.area) {
                let area = rect(area.left, area.top, area.right, area.bottom);
                fill(dc, area, selection_blue(46));
                let outline = CreateSolidBrush(selection_blue(236));
                FrameRect(dc, &area, outline);
                DeleteObject(outline);
            }
            for (index, hit, glyph) in
                [(1, Hit::Close, "×"), (2, Hit::Lock, ""), (3, Hit::Add, "+")]
            {
                let left = width - index * BUTTON;
                let center = left + BUTTON / 2;
                if state.hovered == Some(hit) {
                    fill(
                        dc,
                        rect(left + 2, 4, left + BUTTON - 2, HEADER - 4),
                        selected,
                    );
                }
                if hit == Hit::Lock {
                    let lock_color = if state.layout.locked { ink } else { muted };
                    fill(dc, rect(center - 4, 12, center + 4, 18), lock_color);
                    fill(dc, rect(center - 3, 9, center - 2, 12), lock_color);
                    fill(dc, rect(center - 3, 8, center + 3, 9), lock_color);
                    if state.layout.locked {
                        fill(dc, rect(center + 2, 9, center + 3, 12), lock_color);
                    }
                    let keyhole = if state.hovered == Some(hit) {
                        selected
                    } else {
                        surface
                    };
                    fill(dc, rect(center, 14, center + 1, 16), keyhole);
                } else {
                    shadow_label(dc, glyph, rect(left, 0, left + BUTTON, HEADER), muted, dpi);
                }
            }

            if state.layout.paths.is_empty() {
                let top = HEADER + (height - HEADER - 20).max(0) / 2;
                shadow_label(
                    dc,
                    "拖动文件到格子中",
                    rect(8, top, width - 8, top + 20),
                    muted,
                    dpi,
                );
            }
            let start = state.first_row * grid.columns;
            for (index, path) in state
                .layout
                .paths
                .iter()
                .enumerate()
                .skip(start)
                .take(grid.capacity())
            {
                let (x, y) = grid.cell(index - start);
                let highlight = if state.selected.contains(path) {
                    Some(selection_blue(104))
                } else if state.hovered == Some(Hit::Item(index)) {
                    Some(selected)
                } else {
                    None
                };
                if let Some(highlight) = highlight {
                    fill(
                        dc,
                        rect(x + 2, y + 2, x + grid.cell_size - 2, y + grid.cell_size - 2),
                        highlight,
                    );
                }
                let icon_px = px(state.icon_size, dpi);
                let icon = state
                    .icons
                    .borrow_mut()
                    .entry((path.clone(), icon_px))
                    .or_insert_with(|| ShellIcon::load(path, icon_px))
                    .0;
                if !icon.is_null() {
                    let offset = (grid.cell_size - state.icon_size) / 2;
                    DrawIconEx(
                        dc,
                        px(x + offset, dpi),
                        px(y + 3, dpi),
                        icon,
                        icon_px,
                        icon_px,
                        0,
                        ptr::null_mut(),
                        DI_NORMAL,
                    );
                }
                let name = windows::display_name(path);
                shadow_label(
                    dc,
                    &name,
                    rect(
                        x + 2,
                        y + state.icon_size + 5,
                        x + grid.cell_size - 2,
                        y + grid.cell_size - 4,
                    ),
                    ink,
                    dpi,
                );
            }
            let last = grid.last_row(state.layout.paths.len());
            if last > 0 {
                let track = (height - GRID_TOP - FOOTER).max(6);
                let bar = (track * grid.rows as i32 / (grid.rows + last) as i32).max(4);
                let y = GRID_TOP + state.first_row as i32 * (track - bar) / last as i32;
                fill(dc, rect(width - 4, y, width - 3, y + bar), muted);
            }
            let footer = rect(8, height - FOOTER, width - 8, height - 2);
            if let Some(notice) = state.notice {
                shadow_label(dc, notice, footer, color(255, 191, 177), dpi);
            }
        }
        SelectObject(dc, old_font);
        DeleteObject(font);
    }
}

fn shadow_label(dc: HDC, text: &str, bounds: RECT, ink: u32, dpi: i32) {
    let mut shadow = bounds;
    let offset = px(1, dpi).max(1);
    shadow.top += offset;
    shadow.bottom += offset;
    label(dc, text, shadow, color(0, 0, 0), DT_CENTER);
    label(dc, text, bounds, ink, DT_CENTER);
}

pub(crate) struct ShellIcon(pub(crate) HICON);

impl ShellIcon {
    pub(crate) fn load(path: &Path, size: i32) -> Self {
        use ::windows::Win32::UI::{
            Controls::{IImageList, ILD_TRANSPARENT},
            Shell::{SHGetImageList, SHIL_EXTRALARGE, SHIL_JUMBO, SHIL_LARGE, SHIL_SMALL},
        };
        let name = windows::wide(path);
        let mut info = SHFILEINFOW::default();
        let network = path.to_string_lossy().starts_with(r"\\");
        let list_size = match size {
            ..=16 => SHIL_SMALL,
            17..=32 => SHIL_LARGE,
            33..=48 => SHIL_EXTRALARGE,
            _ => SHIL_JUMBO,
        };
        let icon = unsafe {
            let found = if let Some(folder) = windows::SystemFolder::from_path(path) {
                windows::ShellId::parse(Path::new(folder.parsing_name())).is_ok_and(|id| {
                    SHGetFileInfoW(
                        id.0.cast(),
                        0,
                        &mut info,
                        size_of::<SHFILEINFOW>() as u32,
                        SHGFI_SYSICONINDEX | SHGFI_PIDL,
                    ) != 0
                })
            } else {
                (!network
                    && SHGetFileInfoW(
                        name.as_ptr(),
                        0,
                        &mut info,
                        size_of::<SHFILEINFOW>() as u32,
                        SHGFI_SYSICONINDEX,
                    ) != 0)
                    || SHGetFileInfoW(
                        name.as_ptr(),
                        if !network && path.is_dir() {
                            FILE_ATTRIBUTE_DIRECTORY
                        } else {
                            FILE_ATTRIBUTE_NORMAL
                        },
                        &mut info,
                        size_of::<SHFILEINFOW>() as u32,
                        SHGFI_SYSICONINDEX | SHGFI_USEFILEATTRIBUTES,
                    ) != 0
            };
            if found {
                SHGetImageList::<IImageList>(list_size as i32)
                    .and_then(|list| list.GetIcon(info.iIcon, ILD_TRANSPARENT.0))
                    .map_or(ptr::null_mut(), |icon| icon.0)
            } else {
                ptr::null_mut()
            }
        };
        Self(icon)
    }
}

impl Drop for ShellIcon {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe { DestroyIcon(self.0) };
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[ignore = "requires an interactive Windows session with Explorer"]
    fn places_multiple_panes_between_an_application_and_explorer_icons() {
        let config_dir =
            std::env::temp_dir().join(format!("desktop-organizer-test-{}", std::process::id()));
        fs::create_dir(&config_dir).unwrap();
        struct TestFiles(PathBuf);
        impl Drop for TestFiles {
            fn drop(&mut self) {
                let _ = fs::remove_dir_all(&self.0);
            }
        }
        let _files = TestFiles(config_dir.clone());
        let config = config_dir.join("pane.json");
        let reference = PathBuf::from(r"C:\Example\sample.txt");
        fs::write(
            &config,
            serde_json::to_vec(&serde_json::json!({
                "position": null, "paths": [reference],
            }))
            .unwrap(),
        )
        .unwrap();
        let legacy = Layout::read(&config).unwrap();
        assert_eq!(legacy.boxes[0].paths, [reference.clone()]);
        struct TestWindow(HWND);
        impl Drop for TestWindow {
            fn drop(&mut self) {
                unsafe { DestroyWindow(self.0) };
            }
        }
        let _ole = OleApartment::enter().unwrap();
        let desktop = config_dir.join("桌面");
        fs::create_dir(&desktop).unwrap();
        let session = Session::new(config.clone(), desktop.clone(), false);
        let app = TestWindow(unsafe {
            let window = CreateWindowExW(
                WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
                w!("STATIC"),
                w!("Desktop pane test fixture"),
                WS_POPUP,
                0,
                0,
                24,
                24,
                ptr::null_mut(),
                ptr::null_mut(),
                ptr::null_mut(),
                ptr::null(),
            );
            assert!(!window.is_null());
            ShowWindow(window, SW_SHOWNOACTIVATE);
            window
        });
        register_class().unwrap();
        let first = TestWindow(create(&session, legacy.boxes.into_iter().next().unwrap()).unwrap());
        let first_state = session.pane(first.0).unwrap();
        assert_eq!(client_size(first.0)[1], HEADER);
        let uses_default_window_region = || unsafe {
            let region = CreateRectRgn(0, 0, 0, 0);
            assert!(!region.is_null());
            let is_default = GetWindowRgn(first.0, region) == 0;
            DeleteObject(region);
            is_default
        };
        assert!(uses_default_window_region());
        assert_eq!(
            first_state.borrow().hit(first.0, POINT { x: 24, y: 50 }),
            None
        );
        schedule_hover(first.0, &first_state, true);
        assert!(first_state.borrow().expanded);
        assert!(uses_default_window_region());
        assert!(!first_state.borrow().hover_pending);
        schedule_hover(first.0, &first_state, false);
        assert!(first_state.borrow().expanded && first_state.borrow().hover_pending);
        schedule_hover(first.0, &first_state, true);
        assert!(first_state.borrow().expanded && !first_state.borrow().hover_pending);
        let [width, height] = client_size(first.0);
        assert!(width >= DEFAULT_SIZE[0] && height >= DEFAULT_SIZE[1]);
        let grid = Grid::new(width, height, first_state.borrow().icon_size);
        let (x, y) = grid.cell(0);
        let first_dpi = dpi(first.0);
        assert_eq!(
            first_state.borrow().hit(
                first.0,
                POINT {
                    x: px(x + grid.cell_size / 2, first_dpi),
                    y: px(y + grid.cell_size / 2, first_dpi)
                }
            ),
            Some(Hit::Item(0))
        );
        set_expanded(first.0, &first_state, false);
        assert_eq!(client_size(first.0)[1], HEADER);
        set_expanded(first.0, &first_state, true);
        let click_header = |button: i32| unsafe {
            let x = client_size(first.0)[0] - BUTTON * button + BUTTON / 2;
            let point = (px(HEADER / 2, first_dpi) as isize) << 16 | px(x, first_dpi) as isize;
            SendMessageW(first.0, WM_LBUTTONDOWN, 0, point);
            SendMessageW(first.0, WM_LBUTTONUP, 0, point);
        };
        click_header(2);
        assert!(session.pane(first.0).unwrap().borrow().layout.locked);
        click_header(3);
        let mut add = MSG::default();
        unsafe {
            assert_ne!(
                PeekMessageW(&mut add, first.0, ADD_BOX, ADD_BOX, PM_REMOVE),
                0
            );
            DispatchMessageW(&add);
        }
        let windows = session.windows();
        assert_eq!(windows.len(), 2);
        let added = TestWindow(windows[1]);
        assert!(!geometry::overlaps(
            window_bounds(first.0).unwrap(),
            window_bounds(added.0).unwrap()
        ));
        let saved = Layout::read(&config).unwrap();
        assert_eq!(saved.boxes.len(), 2);
        assert_eq!(saved.boxes[0].paths, [reference]);
        assert!(saved.boxes[0].locked);
        let second = TestWindow(
            create(
                &session,
                BoxLayout {
                    id: 3,
                    position: Some([48, 48]),
                    size: Some([282, 192]),
                    locked: true,
                    ..Default::default()
                },
            )
            .unwrap(),
        );
        let pane = session.pane(second.0).unwrap();
        set_expanded(second.0, &pane, true);
        let initial = window_bounds(second.0).unwrap();
        assert_eq!(
            pane.borrow().hit(second.0, POINT { x: 1, y: 1 }),
            Some(Hit::Header)
        );
        let [width, height] = dimensions(initial);
        assert!(width >= px(282, dpi(second.0)) && height >= px(192, dpi(second.0)));
        for hwnd in [first.0, added.0, second.0, first.0] {
            desktop::align(hwnd, &session.windows());
            assert_eq!(unsafe { GetWindow(hwnd, GW_OWNER) }, desktop::shell());
            assert_ne!(unsafe { IsWindowVisible(hwnd) }, 0);
            let style = unsafe { GetWindowLongW(hwnd, GWL_EXSTYLE) } as u32;
            assert_eq!(style & (WS_EX_APPWINDOW | WS_EX_TOPMOST), 0);
            assert_ne!(style & WS_EX_TOOLWINDOW, 0);
            let (app_rank, pane_rank, host_rank) = desktop::ranks(hwnd, app.0).unwrap();
            assert!(
                app_rank < pane_rank && pane_rank < host_rank,
                "ranks {app_rank}, {pane_rank}, {host_rank}"
            );
        }
        let fixture = desktop.join("拖拽样例.txt");
        fs::write(&fixture, "drag fixture").unwrap();
        let deliver = |source: HWND, destination: HWND, file: &Path| {
            let pane = session.pane(destination).unwrap();
            let inbox = Rc::clone(&pane.borrow().drops);
            let effect = file_drag::deliver_files(
                destination,
                source,
                Rc::clone(&session.drag),
                inbox,
                &[file.to_owned()],
                false,
            )
            .unwrap();
            use ::windows::Win32::System::Ole::{DROPEFFECT_LINK, DROPEFFECT_NONE};
            assert_eq!(
                effect,
                if source.is_null() {
                    DROPEFFECT_NONE
                } else {
                    DROPEFFECT_LINK
                }
            );
        };
        deliver(ptr::null_mut(), first.0, &fixture);
        let stored = first_state.borrow().layout.paths.last().unwrap().clone();
        assert!(session.storage.is_item(&stored));
        assert!(!fixture.exists());
        assert_eq!(fs::read_to_string(&stored).unwrap(), "drag fixture");
        assert!(
            !ShellIcon::load(&stored, session.icon_size.get())
                .0
                .is_null()
        );
        deliver(first.0, added.0, &stored);
        assert!(!first_state.borrow().layout.paths.contains(&stored));
        let mut saved = Layout::read(&config).unwrap();
        assert!(saved.boxes[1].paths.contains(&stored));
        assert!(!session.recover(&mut saved).unwrap());

        // A crash after moving the file but before saving the layout is recoverable.
        saved.boxes[1].paths.clear();
        assert!(session.recover(&mut saved).unwrap());
        assert!(saved.boxes[0].paths.contains(&stored));

        // Restoring an item must preserve an existing desktop file with the same name.
        fs::write(&fixture, "existing desktop file").unwrap();
        let added_state = session.pane(added.0).unwrap();
        restore_items(
            added.0,
            &session,
            &added_state,
            std::slice::from_ref(&stored),
        );
        assert!(!stored.exists());
        assert!(!added_state.borrow().layout.paths.contains(&stored));
        assert_eq!(
            fs::read_to_string(&fixture).unwrap(),
            "existing desktop file"
        );
        assert_eq!(
            fs::read_to_string(desktop.join("拖拽样例 (2).txt")).unwrap(),
            "drag fixture"
        );

        use ::windows::{
            Win32::{
                System::Com::{CLSCTX_INPROC_SERVER, CoCreateInstance, IPersistFile},
                UI::Shell::{IShellLinkW, ShellLink},
            },
            core::{Interface, PCWSTR},
        };
        let shortcut = desktop.join("拖拽快捷方式.lnk");
        let target = windows::wide(&fixture);
        let link_path = windows::wide(&shortcut);
        unsafe {
            let link: IShellLinkW =
                CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER).unwrap();
            link.SetPath(PCWSTR(target.as_ptr())).unwrap();
            link.cast::<IPersistFile>()
                .unwrap()
                .Save(PCWSTR(link_path.as_ptr()), true)
                .unwrap();
        }
        deliver(ptr::null_mut(), first.0, &shortcut);
        assert!(!shortcut.exists());
        assert_eq!(
            fs::read_to_string(&fixture).unwrap(),
            "existing desktop file"
        );
        let stored_shortcut = first_state.borrow().layout.paths.last().unwrap().clone();
        assert!(session.storage.is_item(&stored_shortcut));
        assert_eq!(stored_shortcut.file_name(), shortcut.file_name());
        assert_eq!(windows::display_name(&stored_shortcut), "拖拽快捷方式");
        restore_items(
            first.0,
            &session,
            &first_state,
            std::slice::from_ref(&stored_shortcut),
        );
        assert!(shortcut.is_file());
        assert!(!stored_shortcut.exists());

        session.icon_size.set(-1);
        unsafe { SendMessageW(first.0, WM_TIMER, DESKTOP_TIMER, 0) };
        assert_eq!(session.icon_size.get(), -1);
        assert_eq!(session.display_change_window.get(), None);

        unsafe {
            SendMessageW(first.0, WM_DISPLAYCHANGE, 0, 0);
            SendMessageW(added.0, WM_SETTINGCHANGE, SPI_SETWORKAREA as usize, 0);
        }
        assert_eq!(session.display_change_window.get(), Some(first.0));
        unsafe { SendMessageW(first.0, WM_TIMER, DISPLAY_CHANGE_TIMER, 0) };
        assert_eq!(session.display_change_window.get(), None);
        let size = session.icon_size.get();
        assert!(size > 0);
        assert_eq!(first_state.borrow().icon_size, size);
        assert_eq!(added_state.borrow().icon_size, size);

        set_expanded(added.0, &added_state, true);
        let dpi = dpi(added.0);
        let [width, height] = minimum_pane_size(size).map(|value| value + 104);
        let work = work_area(unsafe { MonitorFromWindow(added.0, MONITOR_DEFAULTTONEAREST) });
        let origin = geometry::fit(
            sized(
                work.left + px(32, dpi),
                work.top + px(32, dpi),
                px(width, dpi),
                px(height, dpi),
            ),
            work,
        );
        set_bounds(added.0, origin);
        added_state.borrow_mut().layout.size = Some(client_size(added.0));
        let start = POINT {
            x: origin.right - 1,
            y: origin.bottom - 1,
        };
        added_state.borrow_mut().press = Some(Press {
            target: Hit::Resize {
                x: Some(Edge::End),
                y: Some(Edge::End),
            },
            start,
            origin,
            moved: false,
            keep_selection: false,
        });
        update_drag(
            added.0,
            &session,
            &added_state,
            POINT {
                x: start.x - px(48, dpi),
                y: start.y - px(48, dpi),
            },
        );
        let reduced = client_size(added.0);
        assert!(reduced[0] < width && reduced[1] < height);
        finish_press(added.0, &session, &added_state, None);
        let id = added_state.borrow().layout.id;
        let saved = Layout::read(&config).unwrap();
        assert_eq!(
            saved.boxes.iter().find(|pane| pane.id == id).unwrap().size,
            Some(reduced)
        );
        set_expanded(added.0, &added_state, false);
        set_expanded(added.0, &added_state, true);
        assert_eq!(client_size(added.0), reduced);

        let samples = [desktop.join("框选一.txt"), desktop.join("框选二.txt")];
        for path in &samples {
            fs::write(path, "marquee").unwrap();
            deliver(ptr::null_mut(), added.0, path);
        }
        let stored = added_state.borrow().layout.paths.clone();
        assert_eq!(stored.len(), 2);
        let width = 2 * (size + 26) + 2 * GUTTER;
        set_bounds(
            added.0,
            geometry::fit(
                sized(origin.left, origin.top, px(width, dpi), px(height, dpi)),
                work,
            ),
        );
        let point_param = |x, y| ((px(y, dpi) as isize) << 16) | px(x, dpi) as isize;
        let start = point_param(GUTTER, HEADER + 3);
        let end = point_param(width - GUTTER, GRID_TOP + size + 8);
        unsafe {
            SendMessageW(added.0, WM_LBUTTONDOWN, 0, start);
            SendMessageW(added.0, WM_MOUSEMOVE, 1, end);
        }
        assert!(
            added_state
                .borrow()
                .marquee
                .as_ref()
                .is_some_and(|marquee| marquee.area.is_some())
        );
        unsafe { SendMessageW(added.0, WM_LBUTTONUP, 0, end) };
        assert!(added_state.borrow().marquee.is_none());
        assert_eq!(added_state.borrow().selected_paths(&stored[0]), stored);
        let ctrl = ::windows::Win32::System::SystemServices::MK_CONTROL.0 as usize;
        let first_icon = point_param(GUTTER + (size + 26) / 2, GRID_TOP + size / 2);
        unsafe {
            SendMessageW(added.0, WM_LBUTTONDOWN, ctrl, first_icon);
            SendMessageW(added.0, WM_LBUTTONUP, ctrl, first_icon);
        }
        assert_eq!(
            added_state.borrow().selected,
            HashSet::from([stored[1].clone()])
        );

        let inbox = Rc::clone(&first_state.borrow().drops);
        let moved = file_drag::deliver_files(
            first.0,
            added.0,
            Rc::clone(&session.drag),
            inbox,
            &stored,
            false,
        )
        .unwrap();
        assert_eq!(moved, ::windows::Win32::System::Ole::DROPEFFECT_LINK);
        assert!(added_state.borrow().layout.paths.is_empty());
        assert_eq!(first_state.borrow().selected_paths(&stored[0]), stored);
        restore_items(first.0, &session, &first_state, &stored);
        assert!(samples.iter().all(|path| path.is_file()));

        use crate::windows::SystemFolder;
        use ::windows::Win32::System::Ole::DROPEFFECT_LINK;
        let folders = [
            SystemFolder::Computer,
            SystemFolder::RecycleBin,
            SystemFolder::ControlPanel,
        ]
        .map(|folder| PathBuf::from(folder.parsing_name()));
        let inbox = Rc::clone(&added_state.borrow().drops);
        for folder in &folders {
            let accepted = file_drag::deliver_files(
                added.0,
                ptr::null_mut(),
                Rc::clone(&session.drag),
                Rc::clone(&inbox),
                std::slice::from_ref(folder),
                false,
            )
            .unwrap();
            assert_eq!(accepted, DROPEFFECT_LINK, "{}", folder.display());
            assert!(!ShellIcon::load(folder, session.icon_size.get()).0.is_null());
            assert!(!session.storage.is_item(folder));
        }
        let control_panel_alias = PathBuf::from("::{26EE0668-A00A-44D7-9371-BEB064C98683}");
        assert_eq!(
            file_drag::deliver_files(
                added.0,
                ptr::null_mut(),
                Rc::clone(&session.drag),
                inbox,
                &[control_panel_alias],
                false,
            )
            .unwrap(),
            DROPEFFECT_LINK
        );
        assert_eq!(Layout::read(&config).unwrap().boxes[1].paths, folders);
        let inbox = Rc::clone(&first_state.borrow().drops);
        assert_eq!(
            file_drag::deliver_files(
                first.0,
                added.0,
                Rc::clone(&session.drag),
                inbox,
                &folders,
                false,
            )
            .unwrap(),
            DROPEFFECT_LINK
        );
        assert!(added_state.borrow().layout.paths.is_empty());
        assert!(
            folders
                .iter()
                .all(|path| first_state.borrow().layout.paths.contains(path))
        );
        restore_items(first.0, &session, &first_state, &folders);
        assert!(
            folders
                .iter()
                .all(|path| !first_state.borrow().layout.paths.contains(path))
        );
    }
}
