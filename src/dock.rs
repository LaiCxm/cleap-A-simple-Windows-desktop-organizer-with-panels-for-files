use std::{
    cell::RefCell,
    collections::HashMap,
    fs::{self, File},
    io::{self, Write},
    path::PathBuf,
    ptr,
    rc::Rc,
    time::{Duration, Instant},
};

use serde::{Deserialize, Serialize};
use windows_sys::{
    Win32::{
        Foundation::{
            ERROR_CLASS_ALREADY_EXISTS, GetLastError, HWND, LPARAM, LRESULT, POINT, RECT, SIZE,
            WPARAM,
        },
        Graphics::Gdi::*,
        System::LibraryLoader::GetModuleHandleW,
        UI::{
            Controls::WM_MOUSELEAVE,
            Input::KeyboardAndMouse::{
                GetCapture, ReleaseCapture, SetCapture, TME_LEAVE, TRACKMOUSEEVENT,
                TrackMouseEvent, VK_APPS, VK_DOWN, VK_ESCAPE, VK_LEFT, VK_RETURN, VK_RIGHT,
                VK_SPACE, VK_UP,
            },
            WindowsAndMessaging::*,
        },
    },
    w,
};

use crate::{
    desktop,
    file_drag::{self, DragState, FILE_DRAG_HOVER, FILES_DROPPED, Inbox},
    geometry::{px, sized},
    layered::{DESKTOP_SURFACE_TINT, Frame, desktop_surface, on_matte},
    pane::{ShellIcon, color, coords, cursor, dpi, fill, label, redraw, work_area},
    storage::same_path,
    windows,
};

const CLASS: *const u16 = w!("RustDesktopOrganizerDock");
const SLOT: i32 = 58;
const PADDING: i32 = 9;
const EMPTY_LENGTH: i32 = 144;
const HEIGHT: i32 = 106;
const SIDE_DEPTH: i32 = 224;
const STRIP: i32 = 8;
const CORNER_DIAMETER: i32 = 28;
const BAR_TOP: i32 = 47;
const ICON: i32 = 38;
const DRAG_THRESHOLD: i32 = 5;
const DRAG_PREVIEW_SIZE: i32 = 50;
const INSERTION_OPACITY: u32 = 230; // 90% on an 8-bit alpha scale
const ANIMATE: usize = 1;
const COLLAPSE: usize = 2;
const CLICK_DURATION: Duration = Duration::from_millis(150);
const PRESSED_SCALE: f32 = 0.86;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DockEdge {
    Bottom,
    Left,
    Right,
}

impl DockEdge {
    pub const ALL: [Self; 3] = [Self::Bottom, Self::Left, Self::Right];

    pub fn file_name(self) -> &'static str {
        match self {
            Self::Bottom => "dock.json",
            Self::Left => "dock-left.json",
            Self::Right => "dock-right.json",
        }
    }

    fn title(self) -> *const u16 {
        match self {
            Self::Bottom => w!("桌面快捷栏"),
            Self::Left => w!("左侧快捷栏"),
            Self::Right => w!("右侧快捷栏"),
        }
    }

    fn depth(self) -> i32 {
        match self {
            Self::Bottom => HEIGHT,
            Self::Left | Self::Right => SIDE_DEPTH,
        }
    }

    fn vertical(self) -> bool {
        self != Self::Bottom
    }

    fn point(self, point: POINT, depth: i32) -> (i32, i32) {
        match self {
            Self::Bottom => (point.x, point.y),
            Self::Left => (point.y, depth - 1 - point.x),
            Self::Right => (point.y, point.x),
        }
    }

    fn rect(self, along: i32, cross: i32, length: i32, breadth: i32, depth: i32) -> RECT {
        match self {
            Self::Bottom => sized(along, cross, length, breadth),
            Self::Left => sized(depth - cross - breadth, along, breadth, length),
            Self::Right => sized(cross, along, breadth, length),
        }
    }

    fn placement(self, work: RECT, length: i32, depth: i32, margin: i32) -> RECT {
        let middle_x = work.left + (work.right - work.left - length) / 2;
        let middle_y = work.top + (work.bottom - work.top - length) / 2;
        match self {
            Self::Bottom => sized(middle_x, work.bottom - depth - margin, length, depth),
            Self::Left => sized(work.left + margin, middle_y, depth, length),
            Self::Right => sized(work.right - depth - margin, middle_y, depth, length),
        }
    }
}

#[derive(Clone, Deserialize, Serialize)]
struct Shortcut {
    path: PathBuf,
    name: Option<String>,
}

impl Shortcut {
    fn title(&self) -> String {
        self.name
            .clone()
            .unwrap_or_else(|| windows::display_name(&self.path).into_owned())
    }
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(default)]
struct Layout {
    enabled: bool,
    auto_hide: bool,
    shortcuts: Vec<Shortcut>,
}

impl Default for Layout {
    fn default() -> Self {
        let windows = std::env::var_os("SystemRoot")
            .map(PathBuf::from)
            .unwrap_or_default();
        let shortcuts = [
            (windows.join("explorer.exe"), "文件资源管理器"),
            (windows.join("System32").join("notepad.exe"), "记事本"),
            (windows.join("System32").join("calc.exe"), "计算器"),
        ]
        .into_iter()
        .filter(|(path, _)| path.is_file())
        .map(|(path, name)| Shortcut {
            path,
            name: Some(name.into()),
        })
        .collect();
        Self {
            enabled: true,
            auto_hide: false,
            shortcuts,
        }
    }
}

struct State {
    edge: DockEdge,
    config: PathBuf,
    layout: Layout,
    inbox: Inbox,
    icons: RefCell<HashMap<PathBuf, DockIcon>>,
    first: usize,
    collapsed: bool,
    menu_open: bool,
    receiving_drop: bool,
    animate: bool,
    hover: Option<usize>,
    focus: Option<usize>,
    zoom: Vec<f32>,
    click: Option<(usize, Instant)>,
    pressed: Option<Press>,
    notice: Option<&'static str>,
}

struct Press {
    slot: usize,
    start: POINT,
    drag: Option<ReorderDrag>,
}

impl Press {
    fn past_threshold(&self, point: POINT, dpi: i32) -> bool {
        self.start
            .x
            .abs_diff(point.x)
            .max(self.start.y.abs_diff(point.y))
            >= px(DRAG_THRESHOLD, dpi).max(1) as u32
    }
}

struct ReorderDrag {
    insertion: Option<usize>,
    preview: Option<DragPreview>,
}

impl State {
    fn save(&mut self, change: impl FnOnce(&mut Layout)) -> io::Result<()> {
        let mut next = self.layout.clone();
        change(&mut next);
        let temporary = self.config.with_extension("tmp");
        let result = (|| {
            let mut file = File::create(&temporary)?;
            serde_json::to_writer_pretty(&mut file, &next).map_err(io::Error::other)?;
            file.flush()?;
            file.sync_all()?;
            drop(file);
            fs::rename(temporary, &self.config)
        })();
        if result.is_ok() {
            self.layout = next;
        }
        self.notice = result.is_err().then_some("无法保存快捷栏");
        result
    }

    fn count(&self, length: i32) -> usize {
        let count = ((length - 2 * PADDING) / SLOT).max(0) as usize;
        count.min(self.layout.shortcuts.len())
    }

    fn point_on_bar(&self, hwnd: HWND, point: POINT) -> Option<(i32, usize)> {
        if self.collapsed {
            return None;
        }
        let dpi = dpi(hwnd);
        let logical = POINT {
            x: (point.x * 96).div_euclid(dpi),
            y: (point.y * 96).div_euclid(dpi),
        };
        let depth = self.edge.depth();
        let (along, cross) = self.edge.point(logical, depth);
        let length = client_length(hwnd, self.edge);
        ((0..length).contains(&along) && (depth - (HEIGHT - 22)..depth).contains(&cross))
            .then(|| (along, self.count(length)))
    }

    fn hit(&self, hwnd: HWND, point: POINT) -> Option<usize> {
        let (along, count) = self.point_on_bar(hwnd, point)?;
        let along = along - PADDING;
        (0..count as i32 * SLOT)
            .contains(&along)
            .then_some((along / SLOT) as usize)
    }

    fn insertion(&self, hwnd: HWND, point: POINT) -> Option<usize> {
        let (along, count) = self.point_on_bar(hwnd, point)?;
        // The pointer crosses into the next insertion gap at the centre of each slot.
        let gap = (along - PADDING + SLOT / 2).div_euclid(SLOT);
        Some(gap.clamp(0, count as i32) as usize)
    }

    fn draw_icon(&self, dc: HDC, item: &Shortcut, bounds: RECT) -> bool {
        let mut icons = self.icons.borrow_mut();
        let icon = icons
            .entry(item.path.clone())
            .or_insert_with(|| DockIcon::load(&item.path));
        icon.draw(dc, bounds)
    }

    fn reset_hover(&mut self) {
        self.hover = None;
        self.zoom.clear();
        self.click = None;
    }
}

pub struct Dock {
    hwnd: HWND,
    state: Box<RefCell<State>>,
}

impl Dock {
    pub fn new(config: PathBuf, drag: Rc<DragState>, edge: DockEdge) -> io::Result<Self> {
        let layout = match fs::read(&config) {
            Ok(bytes) => serde_json::from_slice::<Layout>(&bytes).map_err(io::Error::other)?,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                if edge == DockEdge::Bottom {
                    Layout::default()
                } else {
                    Layout {
                        enabled: true,
                        auto_hide: false,
                        shortcuts: Vec::new(),
                    }
                }
            }
            Err(error) => return Err(error),
        };
        let enabled = layout.enabled;
        let state = Box::new(RefCell::new(State {
            edge,
            config,
            collapsed: layout.auto_hide,
            layout,
            inbox: Inbox::default(),
            icons: RefCell::new(HashMap::new()),
            first: 0,
            menu_open: false,
            receiving_drop: false,
            animate: animations_enabled(),
            hover: None,
            focus: None,
            zoom: Vec::new(),
            click: None,
            pressed: None,
            notice: None,
        }));
        unsafe {
            let instance = GetModuleHandleW(ptr::null());
            let class = WNDCLASSW {
                lpfnWndProc: Some(window_proc),
                hInstance: instance,
                hCursor: LoadCursorW(ptr::null_mut(), IDC_ARROW),
                lpszClassName: CLASS,
                ..Default::default()
            };
            if RegisterClassW(&class) == 0 && GetLastError() != ERROR_CLASS_ALREADY_EXISTS {
                return Err(io::Error::last_os_error());
            }
            let hwnd = CreateWindowExW(
                WS_EX_TOOLWINDOW | WS_EX_LAYERED,
                CLASS,
                edge.title(),
                WS_POPUP,
                0,
                0,
                1,
                1,
                desktop::shell(),
                ptr::null_mut(),
                instance,
                (&*state as *const RefCell<State>).cast(),
            );
            if hwnd.is_null() {
                return Err(io::Error::last_os_error());
            }
            let dock = Self { hwnd, state };
            file_drag::register(hwnd, drag, Rc::clone(&dock.state.borrow().inbox), true)
                .map_err(io::Error::other)?;
            place(hwnd, &dock.state);
            if !present(hwnd, &dock.state.borrow()) {
                return Err(io::Error::other("无法绘制桌面快捷栏"));
            }
            if enabled {
                ShowWindow(hwnd, SW_SHOWNOACTIVATE);
            }
            Ok(dock)
        }
    }

    pub fn visible_window(&self) -> Option<HWND> {
        self.state.borrow().layout.enabled.then_some(self.hwnd)
    }

    pub fn edge(&self) -> DockEdge {
        self.state.borrow().edge
    }

    pub fn set_enabled(&self, enabled: bool) -> io::Result<()> {
        change_enabled(self.hwnd, &self.state, enabled)
    }
}

impl Drop for Dock {
    fn drop(&mut self) {
        unsafe { DestroyWindow(self.hwnd) };
    }
}

fn change_enabled(hwnd: HWND, state: &RefCell<State>, enabled: bool) -> io::Result<()> {
    let result = state.borrow_mut().save(|layout| layout.enabled = enabled);
    if result.is_ok() {
        if !enabled {
            cancel_press(hwnd, state);
        }
        unsafe { ShowWindow(hwnd, if enabled { SW_SHOWNOACTIVATE } else { SW_HIDE }) };
    }
    redraw(hwnd);
    result
}

fn animations_enabled() -> bool {
    let mut enabled = 1i32;
    unsafe {
        SystemParametersInfoW(
            SPI_GETCLIENTAREAANIMATION,
            0,
            (&mut enabled as *mut i32).cast(),
            0,
        )
    };
    enabled != 0
}

fn client_length(hwnd: HWND, edge: DockEdge) -> i32 {
    let mut rect = RECT::default();
    unsafe { GetClientRect(hwnd, &mut rect) };
    let length = if edge.vertical() {
        rect.bottom
    } else {
        rect.right
    };
    (length * 96 + dpi(hwnd) - 1) / dpi(hwnd)
}

fn place(hwnd: HWND, state: &RefCell<State>) {
    let (edge, collapsed, len) = {
        let state = state.borrow();
        (state.edge, state.collapsed, state.layout.shortcuts.len())
    };
    let work = work_area(unsafe { MonitorFromPoint(POINT::default(), MONITOR_DEFAULTTOPRIMARY) });
    let dpi = dpi(hwnd);
    let margin = px(14, dpi);
    let work_length = if edge.vertical() {
        work.bottom - work.top
    } else {
        work.right - work.left
    };
    let available = (work_length - margin * 2).max(1);
    let capacity = ((available * 96 / dpi - PADDING * 2) / SLOT).max(1) as usize;
    let slots = len.min(capacity);
    let length = if slots == 0 {
        EMPTY_LENGTH
    } else {
        PADDING * 2 + SLOT * slots as i32
    };
    let length = px(length, dpi).min(available);
    let depth = px(if collapsed { STRIP } else { edge.depth() }, dpi);
    let bounds = edge.placement(work, length, depth, px(4, dpi));
    {
        let mut state = state.borrow_mut();
        state.first = state.first.min(len.saturating_sub(slots));
    }
    unsafe {
        SetWindowPos(
            hwnd,
            ptr::null_mut(),
            bounds.left,
            bounds.top,
            bounds.right - bounds.left,
            bounds.bottom - bounds.top,
            SWP_NOZORDER | SWP_NOACTIVATE,
        );
    }
    redraw(hwnd);
}

fn reveal(hwnd: HWND, state: &RefCell<State>) {
    unsafe { KillTimer(hwnd, COLLAPSE) };
    if state.borrow().collapsed {
        state.borrow_mut().collapsed = false;
        place(hwnd, state);
    }
}

fn defer_collapse(hwnd: HWND, state: &RefCell<State>) {
    let state = state.borrow();
    if state.layout.auto_hide
        && !state.collapsed
        && !state.receiving_drop
        && !state.menu_open
        && state.pressed.is_none()
    {
        unsafe { SetTimer(hwnd, COLLAPSE, 320, None) };
    }
}

fn magnification(index: usize, hover: Option<usize>) -> f32 {
    match hover.map(|hover| index.abs_diff(hover)) {
        Some(0) => 1.0,
        Some(1) => 0.32,
        Some(2) => 0.06,
        _ => 0.0,
    }
}

fn animate(hwnd: HWND, state: &RefCell<State>) {
    let mut state = state.borrow_mut();
    let count = state.count(client_length(hwnd, state.edge));
    let hover = state.hover.filter(|&item| item < count);
    let smooth = state.animate;
    state.zoom.resize(count, 0.0);
    state.click = state.click.filter(|&(_, started)| smooth && started.elapsed() < CLICK_DURATION);
    let mut moving = state.click.is_some();
    for (index, value) in state.zoom.iter_mut().enumerate() {
        let target = if smooth {
            magnification(index, hover)
        } else {
            0.0
        };
        let delta = target - *value;
        if delta.abs() > 0.015 {
            *value += delta * 0.36;
            moving = true;
        } else {
            *value = target;
        }
    }
    unsafe {
        if moving {
            SetTimer(hwnd, ANIMATE, 16, None);
        } else {
            KillTimer(hwnd, ANIMATE);
        }
    }
    redraw(hwnd);
}

struct DragPreview {
    hwnd: HWND,
    size: i32,
    gap: i32,
}

impl DragPreview {
    fn new(owner: HWND, state: &State, item: &Shortcut) -> Option<Self> {
        let dpi = dpi(owner);
        let size = px(DRAG_PREVIEW_SIZE, dpi);
        let icon_size = px(ICON, dpi);
        let inset = (size - icon_size) / 2;
        let frame = Frame::render(ptr::null_mut(), size, size, |dc, matte| {
            fill(
                dc,
                sized(0, 0, size, size),
                color(matte.into(), matte.into(), matte.into()),
            );
            rounded_rect(
                dc,
                sized(0, 0, size, size),
                px(18, dpi),
                on_matte(matte, [31, 45, 62], 192),
                on_matte(matte, [196, 226, 252], 180),
            );
            if !state.draw_icon(dc, item, sized(inset, inset, icon_size, icon_size)) {
                rounded_rect(
                    dc,
                    sized(inset + icon_size / 6, inset, icon_size * 2 / 3, icon_size),
                    px(7, dpi),
                    on_matte(matte, [196, 222, 246], 150),
                    on_matte(matte, [214, 232, 249], 104),
                );
            }
        })?;
        let hwnd = unsafe {
            CreateWindowExW(
                WS_EX_LAYERED
                    | WS_EX_TRANSPARENT
                    | WS_EX_NOACTIVATE
                    | WS_EX_TOOLWINDOW
                    | WS_EX_TOPMOST,
                w!("STATIC"),
                ptr::null(),
                WS_POPUP,
                0,
                0,
                size,
                size,
                owner,
                ptr::null_mut(),
                GetModuleHandleW(ptr::null()),
                ptr::null(),
            )
        };
        if hwnd.is_null() {
            return None;
        }
        let preview = Self {
            hwnd,
            size,
            gap: px(10, dpi),
        };
        frame.present(hwnd).then_some(preview)
    }

    fn follow(&self, owner: HWND, edge: DockEdge, mut point: POINT) {
        unsafe { ClientToScreen(owner, &mut point) };
        let half = self.size / 2;
        let (x, y) = match edge {
            DockEdge::Bottom => (point.x - half, point.y - self.size - self.gap),
            DockEdge::Left => (point.x + self.gap, point.y - half),
            DockEdge::Right => (point.x - self.size - self.gap, point.y - half),
        };
        unsafe {
            SetWindowPos(
                self.hwnd,
                ptr::null_mut(),
                x,
                y,
                0,
                0,
                SWP_NOACTIVATE | SWP_NOSIZE | SWP_NOZORDER | SWP_SHOWWINDOW,
            )
        };
    }
}

impl Drop for DragPreview {
    fn drop(&mut self) {
        unsafe { DestroyWindow(self.hwnd) };
    }
}

fn update_reorder(hwnd: HWND, state: &RefCell<State>, point: POINT) {
    let mut dock = state.borrow_mut();
    let Some(mut press) = dock.pressed.take() else {
        return;
    };
    let starting = press.drag.is_none();
    if starting && !press.past_threshold(point, dpi(hwnd)) {
        dock.pressed = Some(press);
        return;
    }
    let insertion = dock.insertion(hwnd, point);
    let edge = dock.edge;
    let drag = press.drag.get_or_insert_with(|| {
        let preview = dock
            .layout
            .shortcuts
            .get(dock.first + press.slot)
            .and_then(|item| DragPreview::new(hwnd, &dock, item));
        dock.reset_hover();
        unsafe { KillTimer(hwnd, ANIMATE) };
        ReorderDrag { insertion, preview }
    });
    let repaint = starting || drag.insertion != insertion;
    drag.insertion = insertion;
    if let Some(preview) = &drag.preview {
        preview.follow(hwnd, edge, point);
    }
    dock.pressed = Some(press);
    if repaint {
        redraw(hwnd);
    }
}

fn finish_press(hwnd: HWND, state: &RefCell<State>, point: POINT) {
    let pressed = state.borrow_mut().pressed.take();
    unsafe {
        if GetCapture() == hwnd {
            ReleaseCapture();
        }
    }
    if let Some(mut press) = pressed {
        if let Some(drag) = press.drag.take() {
            drop(drag);
            let insertion = state.borrow().insertion(hwnd, point);
            if let Some(insertion) = insertion {
                let target = insertion - usize::from(insertion > press.slot);
                reorder(hwnd, state, press.slot, target);
            }
        } else if !press.past_threshold(point, dpi(hwnd))
            && state.borrow().hit(hwnd, point) == Some(press.slot)
        {
            activate(hwnd, state, press.slot);
        }
    }
    let hover = state.borrow().hit(hwnd, point);
    state.borrow_mut().hover = hover;
    animate(hwnd, state);
    defer_collapse(hwnd, state);
}

fn cancel_press(hwnd: HWND, state: &RefCell<State>) {
    let pressed = state.borrow_mut().pressed.take();
    if pressed.is_some() {
        drop(pressed);
        unsafe {
            if GetCapture() == hwnd {
                ReleaseCapture();
            }
        }
        redraw(hwnd);
        defer_collapse(hwnd, state);
    }
}

unsafe extern "system" fn window_proc(
    hwnd: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    unsafe {
        if message == WM_NCCREATE {
            let create = &*(lparam as *const CREATESTRUCTW);
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, create.lpCreateParams as isize);
        }
        let address = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const RefCell<State>;
        let Some(state) = address.as_ref() else {
            return DefWindowProcW(hwnd, message, wparam, lparam);
        };
        match message {
            WM_ERASEBKGND => return 1,
            WM_PAINT => {
                let mut paint = PAINTSTRUCT::default();
                BeginPaint(hwnd, &mut paint);
                EndPaint(hwnd, &paint);
                if let Ok(state) = state.try_borrow() {
                    present(hwnd, &state);
                }
            }
            WM_DISPLAYCHANGE | WM_DPICHANGED => {
                cancel_press(hwnd, state);
                place(hwnd, state);
            }
            WM_SETTINGCHANGE => {
                cancel_press(hwnd, state);
                state.borrow_mut().animate = animations_enabled();
                animate(hwnd, state);
                place(hwnd, state);
            }
            WM_MOUSEMOVE if state.borrow().pressed.is_some() => {
                update_reorder(hwnd, state, coords(lparam));
            }
            WM_MOUSEMOVE => {
                let collapsed = state.borrow().collapsed;
                reveal(hwnd, state);
                TrackMouseEvent(&mut TRACKMOUSEEVENT {
                    cbSize: size_of::<TRACKMOUSEEVENT>() as u32,
                    dwFlags: TME_LEAVE,
                    hwndTrack: hwnd,
                    dwHoverTime: 0,
                });
                if !collapsed {
                    let hit = state.borrow().hit(hwnd, coords(lparam));
                    let mut dock = state.borrow_mut();
                    if dock.hover != hit {
                        dock.hover = hit;
                        drop(dock);
                        animate(hwnd, state);
                    }
                }
            }
            WM_MOUSELEAVE => {
                state.borrow_mut().hover = None;
                animate(hwnd, state);
                defer_collapse(hwnd, state);
            }
            WM_TIMER if wparam == ANIMATE => animate(hwnd, state),
            WM_TIMER if wparam == COLLAPSE => {
                KillTimer(hwnd, COLLAPSE);
                if WindowFromPoint(cursor()) != hwnd {
                    let mut dock = state.borrow_mut();
                    if dock.layout.auto_hide
                        && !dock.menu_open
                        && !dock.receiving_drop
                        && dock.pressed.is_none()
                        && dock.focus.is_none()
                    {
                        dock.collapsed = true;
                        dock.reset_hover();
                        drop(dock);
                        KillTimer(hwnd, ANIMATE);
                        place(hwnd, state);
                    }
                }
            }
            WM_SETCURSOR if lparam as u16 as u32 == HTCLIENT => {
                let mut point = cursor();
                ScreenToClient(hwnd, &mut point);
                let shape = if state.borrow().hit(hwnd, point).is_some() {
                    IDC_HAND
                } else {
                    IDC_ARROW
                };
                SetCursor(LoadCursorW(ptr::null_mut(), shape));
                return 1;
            }
            WM_LBUTTONDOWN => {
                let start = coords(lparam);
                let hit = state.borrow().hit(hwnd, start);
                if let Some(hit) = hit {
                    let mut dock = state.borrow_mut();
                    dock.focus = None;
                    dock.click = None;
                    dock.pressed = Some(Press {
                        slot: hit,
                        start,
                        drag: None,
                    });
                    drop(dock);
                    KillTimer(hwnd, COLLAPSE);
                    SetCapture(hwnd);
                    redraw(hwnd);
                    UpdateWindow(hwnd);
                }
            }
            WM_LBUTTONUP => finish_press(hwnd, state, coords(lparam)),
            WM_CANCELMODE | WM_CAPTURECHANGED => cancel_press(hwnd, state),
            WM_RBUTTONUP | WM_MOUSEWHEEL if state.borrow().pressed.is_some() => {}
            WM_RBUTTONUP => {
                let hit = state.borrow().hit(hwnd, coords(lparam));
                state.borrow_mut().focus = None;
                reveal(hwnd, state);
                menu(hwnd, state, hit, cursor());
            }
            WM_MOUSEWHEEL => {
                let direction = if (wparam >> 16) as i16 > 0 { -1 } else { 1 };
                let mut dock = state.borrow_mut();
                let length = client_length(hwnd, dock.edge);
                let max = dock
                    .layout
                    .shortcuts
                    .len()
                    .saturating_sub(dock.count(length));
                dock.first = dock.first.saturating_add_signed(direction).min(max);
                dock.focus = None;
                dock.reset_hover();
                redraw(hwnd);
            }
            WM_KEYDOWN => keyboard(hwnd, state, wparam as u16),
            WM_KILLFOCUS => {
                state.borrow_mut().focus = None;
                redraw(hwnd);
                defer_collapse(hwnd, state);
            }
            FILE_DRAG_HOVER => {
                state.borrow_mut().receiving_drop = wparam != 0;
                if wparam != 0 {
                    reveal(hwnd, state);
                } else {
                    defer_collapse(hwnd, state);
                }
                redraw(hwnd);
            }
            FILES_DROPPED => {
                let results = std::mem::take(&mut *state.borrow().inbox.borrow_mut());
                let accepted = add_shortcuts(
                    hwnd,
                    state,
                    results.into_iter().flat_map(|event| event.paths),
                );
                return accepted as LRESULT;
            }
            WM_CLOSE => {
                let _ = change_enabled(hwnd, state, false);
            }
            WM_DESTROY => {
                cancel_press(hwnd, state);
                KillTimer(hwnd, ANIMATE);
                KillTimer(hwnd, COLLAPSE);
                file_drag::revoke(hwnd);
            }
            WM_NCDESTROY => {
                SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
                return DefWindowProcW(hwnd, message, wparam, lparam);
            }
            _ => return DefWindowProcW(hwnd, message, wparam, lparam),
        }
    }
    0
}

fn add_shortcuts(
    hwnd: HWND,
    state: &RefCell<State>,
    paths: impl Iterator<Item = PathBuf>,
) -> usize {
    let mut dock = state.borrow_mut();
    let mut accepted = 0;
    let mut additions = Vec::new();
    for path in
        paths.filter(|path| path.is_absolute() || windows::SystemFolder::from_path(path).is_some())
    {
        accepted += 1;
        if !dock
            .layout
            .shortcuts
            .iter()
            .any(|item| same_path(&item.path, &path))
            && !additions
                .iter()
                .any(|item: &Shortcut| same_path(&item.path, &path))
        {
            additions.push(Shortcut { path, name: None });
        }
    }
    if additions.is_empty() {
        return accepted;
    }
    let saved = dock
        .save(|layout| layout.shortcuts.extend(additions))
        .is_ok();
    drop(dock);
    if saved {
        place(hwnd, state);
        accepted
    } else {
        redraw(hwnd);
        0
    }
}

fn activate(hwnd: HWND, state: &RefCell<State>, slot: usize) {
    let mut dock = state.borrow_mut();
    let count = dock.count(client_length(hwnd, dock.edge));
    if slot >= count {
        return;
    }
    let path = dock.layout.shortcuts[dock.first + slot].path.clone();
    let animate_click = dock.animate;
    if animate_click {
        dock.click = Some((slot, Instant::now()));
    }
    drop(dock);
    if animate_click {
        animate(hwnd, state);
        unsafe { UpdateWindow(hwnd) };
    }
    let error = windows::open(&path).err();
    state.borrow_mut().notice = error.map(|_| "无法打开快捷方式");
    redraw(hwnd);
}

fn menu_anchor(hwnd: HWND, edge: DockEdge, slot: Option<usize>) -> POINT {
    let dpi = dpi(hwnd);
    let center = slot.map_or_else(
        || client_length(hwnd, edge) / 2,
        |slot| PADDING + slot as i32 * SLOT + SLOT / 2,
    );
    let anchor = edge.rect(
        center,
        edge.depth() - (HEIGHT - BAR_TOP),
        1,
        1,
        edge.depth(),
    );
    let mut point = POINT {
        x: px(anchor.left, dpi),
        y: px(anchor.top, dpi),
    };
    unsafe { ClientToScreen(hwnd, &mut point) };
    point
}

fn reorder(hwnd: HWND, state: &RefCell<State>, from: usize, to: usize) {
    let mut dock = state.borrow_mut();
    let count = dock.count(client_length(hwnd, dock.edge));
    if from < count && to < count && from != to {
        dock.click = None;
        let (from, to) = (dock.first + from, dock.first + to);
        let _ = dock.save(|layout| {
            let item = layout.shortcuts.remove(from);
            layout.shortcuts.insert(to, item);
        });
    }
    redraw(hwnd);
}

fn keyboard(hwnd: HWND, state: &RefCell<State>, key: u16) {
    if state.borrow().pressed.is_some() {
        if key == VK_ESCAPE {
            cancel_press(hwnd, state);
        }
        return;
    }
    reveal(hwnd, state);
    let mut dock = state.borrow_mut();
    let edge = dock.edge;
    let count = dock.count(client_length(hwnd, edge));
    let (previous, next) = if edge.vertical() {
        (VK_UP, VK_DOWN)
    } else {
        (VK_LEFT, VK_RIGHT)
    };
    let last = count.saturating_sub(1);
    let selected = dock.focus.unwrap_or(0).min(last);
    match key {
        key if count > 0 && (key == previous || key == next) => {
            let direction = if key == previous { -1 } else { 1 };
            let max = dock.layout.shortcuts.len().saturating_sub(count);
            if key == previous && selected == 0 && dock.first > 0 {
                dock.first -= 1;
                dock.focus = Some(0);
            } else if key == next && selected == last && dock.first < max {
                dock.first += 1;
                dock.focus = Some(selected);
            } else {
                dock.focus = Some(selected.saturating_add_signed(direction).min(last));
            }
            dock.reset_hover();
            redraw(hwnd);
        }
        VK_RETURN | VK_SPACE => {
            drop(dock);
            activate(hwnd, state, selected);
        }
        VK_APPS => {
            drop(dock);
            let selected = (count > 0).then_some(selected);
            menu(hwnd, state, selected, menu_anchor(hwnd, edge, selected));
        }
        VK_ESCAPE => {
            dock.focus = None;
            drop(dock);
            redraw(hwnd);
            defer_collapse(hwnd, state);
        }
        _ => {}
    }
}

fn menu(hwnd: HWND, state: &RefCell<State>, slot: Option<usize>, anchor: POINT) {
    let (index, auto_hide, count, edge) = {
        let mut dock = state.borrow_mut();
        dock.menu_open = true;
        let count = dock.count(client_length(hwnd, dock.edge));
        (
            slot.filter(|&index| index < count),
            dock.layout.auto_hide,
            count,
            dock.edge,
        )
    };
    let command = unsafe {
        let menu = CreatePopupMenu();
        if let Some(index) = index {
            AppendMenuW(menu, MF_STRING, 1, w!("打开"));
            AppendMenuW(
                menu,
                MF_STRING | if index == 0 { MF_GRAYED } else { 0 },
                2,
                if edge.vertical() {
                    w!("向上移动")
                } else {
                    w!("向左移动")
                },
            );
            AppendMenuW(
                menu,
                MF_STRING | if index + 1 == count { MF_GRAYED } else { 0 },
                3,
                if edge.vertical() {
                    w!("向下移动")
                } else {
                    w!("向右移动")
                },
            );
            AppendMenuW(menu, MF_STRING, 4, w!("移出快捷栏"));
        } else {
            AppendMenuW(
                menu,
                MF_STRING | MF_GRAYED,
                0,
                w!("将应用、文件或文件夹拖到快捷栏"),
            );
        }
        AppendMenuW(menu, MF_SEPARATOR, 0, ptr::null());
        AppendMenuW(
            menu,
            MF_STRING | if auto_hide { MF_CHECKED } else { 0 },
            5,
            w!("自动隐藏"),
        );
        AppendMenuW(menu, MF_STRING, 6, w!("关闭快捷栏"));
        let command = TrackPopupMenu(
            menu,
            TPM_RETURNCMD
                | TPM_RIGHTBUTTON
                | match edge {
                    DockEdge::Bottom => TPM_BOTTOMALIGN,
                    DockEdge::Left => TPM_LEFTALIGN,
                    DockEdge::Right => TPM_RIGHTALIGN,
                },
            anchor.x,
            anchor.y,
            0,
            hwnd,
            ptr::null(),
        );
        DestroyMenu(menu);
        command
    };
    state.borrow_mut().menu_open = false;
    match (command, index) {
        (1, Some(index)) => activate(hwnd, state, index),
        (2, Some(index)) => reorder(hwnd, state, index, index.saturating_sub(1)),
        (3, Some(index)) => reorder(hwnd, state, index, index + 1),
        (4, Some(index)) => {
            let mut dock = state.borrow_mut();
            let index = dock.first + index;
            if index < dock.layout.shortcuts.len() {
                let path = dock.layout.shortcuts[index].path.clone();
                if dock
                    .save(|layout| {
                        layout.shortcuts.remove(index);
                    })
                    .is_ok()
                {
                    dock.icons.get_mut().remove(&path);
                    dock.reset_hover();
                    dock.focus = None;
                }
            }
            drop(dock);
            place(hwnd, state);
        }
        (5, _) => {
            let mut dock = state.borrow_mut();
            let _ = dock.save(|layout| layout.auto_hide = !auto_hide);
        }
        (6, _) => {
            let _ = change_enabled(hwnd, state, false);
        }
        _ => {}
    }
    defer_collapse(hwnd, state);
}

fn rounded_rect(dc: HDC, bounds: RECT, diameter: i32, face: u32, outline: u32) {
    unsafe {
        let shape = CreateRoundRectRgn(
            bounds.left,
            bounds.top,
            bounds.right,
            bounds.bottom,
            diameter,
            diameter,
        );
        if shape.is_null() {
            return;
        }
        let brush = CreateSolidBrush(face);
        let border = CreateSolidBrush(outline);
        FillRgn(dc, shape, brush);
        FrameRgn(dc, shape, border, 1, 1);
        DeleteObject(border);
        DeleteObject(brush);
        DeleteObject(shape);
    }
}

fn draw_icon(dc: HDC, icon: HICON, bounds: RECT) -> bool {
    !icon.is_null()
        && unsafe {
            DrawIconEx(
                dc,
                bounds.left,
                bounds.top,
                icon,
                bounds.right - bounds.left,
                bounds.bottom - bounds.top,
                0,
                ptr::null_mut(),
                DI_NORMAL,
            ) != 0
        }
}

struct DockIcon {
    original: Option<Frame>,
    sizes: HashMap<(i32, i32), Frame>,
}

impl DockIcon {
    fn load(path: &std::path::Path) -> Self {
        // Some jumbo Shell entries contain only a small icon on a large
        // transparent canvas. Use the extra-large list for those entries.
        let original = Self::rasterize(ShellIcon::load(path, 256))
            .filter(|image| image.has_large_artwork(48))
            .or_else(|| Self::rasterize(ShellIcon::load(path, 48)));
        Self {
            original,
            sizes: HashMap::new(),
        }
    }

    fn rasterize(icon: ShellIcon) -> Option<Frame> {
        if icon.0.is_null() {
            return None;
        }
        let mut info = ICONINFO::default();
        let mut bitmap = BITMAP::default();
        unsafe {
            if GetIconInfo(icon.0, &mut info) == 0 {
                return None;
            }
            let monochrome = info.hbmColor.is_null();
            let dib = if monochrome { info.hbmMask } else { info.hbmColor };
            GetObjectW(dib, size_of::<BITMAP>() as i32, (&mut bitmap as *mut BITMAP).cast());
            DeleteObject(info.hbmMask);
            if !monochrome {
                DeleteObject(info.hbmColor);
            }
            if monochrome {
                bitmap.bmHeight /= 2;
            }
        }
        let bounds = sized(0, 0, bitmap.bmWidth, bitmap.bmHeight);
        Frame::render(ptr::null_mut(), bitmap.bmWidth, bitmap.bmHeight, |dc, matte| {
            fill(dc, bounds, color(matte.into(), matte.into(), matte.into()));
            draw_icon(dc, icon.0, bounds);
        })
    }

    fn draw(&mut self, dc: HDC, bounds: RECT) -> bool {
        let Some(source) = &self.original else {
            return false;
        };
        let size = (bounds.right - bounds.left, bounds.bottom - bounds.top);
        let original = source.size();
        if size == (original.cx, original.cy) {
            return source.blend_at(dc, bounds.left, bounds.top);
        }
        if let Some(image) = self.sizes.get(&size) {
            return image.blend_at(dc, bounds.left, bounds.top);
        }
        let Some(image) = source.resized(size.0, size.1) else {
            return false;
        };
        let drawn = image.blend_at(dc, bounds.left, bounds.top);
        if self.sizes.len() >= 16 {
            self.sizes.clear();
        }
        self.sizes.insert(size, image);
        drawn
    }
}

fn release_scale(progress: f32) -> f32 {
    let remaining = 1.0 - progress.clamp(0.0, 1.0);
    1.0 - (1.0 - PRESSED_SCALE) * remaining.powi(3)
}

fn present(hwnd: HWND, state: &State) -> bool {
    let mut rect = RECT::default();
    unsafe { GetClientRect(hwnd, &mut rect) };
    let click = state.click.map(|(slot, started)| {
        let progress = started.elapsed().as_secs_f32() / CLICK_DURATION.as_secs_f32();
        (slot, release_scale(progress))
    });
    Frame::render(ptr::null_mut(), rect.right, rect.bottom, |dc, matte| {
        paint(hwnd, dc, matte, rect, state, click)
    })
    .is_some_and(|frame| frame.present(hwnd))
}

fn paint(
    hwnd: HWND,
    dc: HDC,
    matte: u8,
    surface: RECT,
    state: &State,
    click: Option<(usize, f32)>,
) {
    let dpi = dpi(hwnd);
    let orientation = state.edge;
    let length = client_length(hwnd, state.edge);
    let depth = if state.collapsed {
        STRIP
    } else {
        orientation.depth()
    };
    let bar_start = depth - (HEIGHT - BAR_TOP);
    let dip = |along, cross, length, breadth| {
        let bounds = orientation.rect(along, cross, length, breadth, depth);
        RECT {
            left: px(bounds.left, dpi),
            top: px(bounds.top, dpi),
            right: px(bounds.right, dpi),
            bottom: px(bounds.bottom, dpi),
        }
    };
    let count = state.count(length);
    let clear = color(matte.into(), matte.into(), matte.into());
    fill(dc, surface, clear);
    let glass = desktop_surface(matte, state.receiving_drop);
    let edge = on_matte(matte, [214, 232, 249], 104);
    if state.collapsed {
        rounded_rect(dc, dip(0, 0, length, STRIP), px(STRIP, dpi), glass, edge);
        return;
    }
    rounded_rect(
        dc,
        dip(0, bar_start, length, HEIGHT - BAR_TOP),
        px(CORNER_DIAMETER, dpi),
        glass,
        edge,
    );

    let pressed = state.pressed.as_ref();
    let drag = pressed.and_then(|press| press.drag.as_ref());
    for (slot, item) in state
        .layout
        .shortcuts
        .iter()
        .skip(state.first)
        .take(count)
        .enumerate()
    {
        let center = PADDING + SLOT * slot as i32 + SLOT / 2;
        let is_pressed = pressed.is_some_and(|press| press.slot == slot);
        if is_pressed && drag.is_some() {
            rounded_rect(
                dc,
                dip(center - 21, depth - 51, 42, 42),
                px(12, dpi),
                on_matte(matte, [9, 17, 28], 90),
                on_matte(matte, [183, 215, 247], 140),
            );
            continue;
        }
        let zoom = state.zoom.get(slot).copied().unwrap_or_default();
        let scale = if state.animate && is_pressed {
            PRESSED_SCALE
        } else {
            click.filter(|&(item, _)| item == slot)
                .map_or(1.0, |(_, scale)| scale)
        };
        let normal_size = ICON + (zoom * 20.0).round() as i32;
        let size = (normal_size as f32 * scale).round() as i32;
        let bottom = depth - 11 - (zoom * 10.0).round() as i32;
        let top = bottom - normal_size + (normal_size - size) / 2;
        if state.focus == Some(slot) {
            rounded_rect(
                dc,
                dip(center - 24, depth - 51, 48, 45),
                px(16, dpi),
                on_matte(matte, [115, 161, 204], 105),
                color(207, 235, 255),
            );
        }
        if !state.draw_icon(
            dc,
            item,
            dip(center - size / 2, top, size, size),
        ) {
            let placeholder = on_matte(matte, [196, 222, 246], 150);
            rounded_rect(
                dc,
                dip(center - size / 3, top, size * 2 / 3, size),
                px(7, dpi),
                placeholder,
                edge,
            );
        }
    }
    if let Some(drag) = drag {
        if let Some(insertion) = drag.insertion {
            let along = PADDING + SLOT * insertion as i32;
            let separator = on_matte(matte, DESKTOP_SURFACE_TINT, INSERTION_OPACITY);
            rounded_rect(
                dc,
                dip(along - 3, bar_start + 5, 7, HEIGHT - BAR_TOP - 10),
                px(7, dpi),
                separator,
                separator,
            );
        }
        return;
    }
    let selected = state.hover.or(state.focus).filter(|&slot| slot < count);
    let title = state
        .notice
        .map(str::to_owned)
        .or_else(|| {
            selected
                .and_then(|slot| state.layout.shortcuts.get(state.first + slot))
                .map(Shortcut::title)
        })
        .or_else(|| {
            state
                .layout
                .shortcuts
                .is_empty()
                .then(|| "拖入快捷方式".into())
        });
    if let Some(title) = title {
        let font = unsafe {
            CreateFontW(
                -px(13, dpi),
                0,
                0,
                0,
                400,
                0,
                0,
                0,
                DEFAULT_CHARSET as u32,
                0,
                0,
                ANTIALIASED_QUALITY as u32,
                0,
                w!("Microsoft YaHei UI"),
            )
        };
        let previous = unsafe { SelectObject(dc, font) };
        let text = windows::wide(&title);
        let mut text_size = SIZE::default();
        unsafe { GetTextExtentPoint32W(dc, text.as_ptr(), text.len() as i32 - 1, &mut text_size) };
        let max = if orientation.vertical() {
            SIDE_DEPTH - 92
        } else {
            (length - 4).max(1)
        };
        let tooltip_width = (text_size.cx * 96 / dpi + 22).clamp(1, max);
        let center = selected.map_or(length / 2, |slot| PADDING + SLOT * slot as i32 + SLOT / 2);
        let empty = state.layout.shortcuts.is_empty() && state.notice.is_none();
        let tooltip = if orientation.vertical() && empty {
            let bounds = dip(length / 2 - 25, bar_start + 4, 50, HEIGHT - BAR_TOP - 8);
            let middle = (bounds.top + bounds.bottom) / 2;
            unsafe { SetBkMode(dc, TRANSPARENT as i32) };
            label(
                dc,
                "拖入",
                RECT {
                    bottom: middle,
                    ..bounds
                },
                color(245, 249, 255),
                DT_CENTER,
            );
            label(
                dc,
                "快捷方式",
                RECT {
                    top: middle,
                    ..bounds
                },
                color(245, 249, 255),
                DT_CENTER,
            );
            None
        } else if orientation.vertical() {
            let along = (center - 12).clamp(0, (length - 25).max(0));
            Some(dip(along, depth - 88 - tooltip_width, 25, tooltip_width))
        } else {
            let left = (center - tooltip_width / 2).clamp(0, (length - tooltip_width).max(0));
            let cross = if empty {
                bar_start + (HEIGHT - BAR_TOP - 25) / 2
            } else {
                0
            };
            Some(dip(left, cross, tooltip_width, 25))
        };
        if let Some(bounds) = tooltip {
            if !empty {
                rounded_rect(
                    dc,
                    bounds,
                    px(9, dpi),
                    on_matte(matte, [16, 23, 33], 230),
                    edge,
                );
            }
            let padding = px(8, dpi);
            unsafe { SetBkMode(dc, TRANSPARENT as i32) };
            label(
                dc,
                &title,
                RECT {
                    left: bounds.left + padding,
                    right: (bounds.right - padding).max(bounds.left + padding + 1),
                    ..bounds
                },
                color(245, 249, 255),
                DT_CENTER,
            );
        }
        unsafe {
            SelectObject(dc, previous);
            DeleteObject(font);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ::windows::Win32::System::Ole::{DROPEFFECT_LINK, OleInitialize, OleUninitialize};

    #[test]
    fn releasing_a_click_restores_the_icon_scale_without_overshoot() {
        let mut previous = release_scale(0.0);
        assert_eq!(previous, PRESSED_SCALE);
        for step in 1..=20 {
            let scale = release_scale(step as f32 / 20.0);
            assert!((previous..=1.0).contains(&scale));
            previous = scale;
        }
        assert_eq!(previous, 1.0);
    }

    fn drag_first_past_second(dock: &Dock) {
        let hwnd = dock.visible_window().unwrap();
        let edge = dock.edge();
        let depth = edge.depth();
        let dpi = dpi(hwnd);
        let point = |along, cross| {
            let bounds = edge.rect(along, cross, 1, 1, depth);
            POINT {
                x: px(bounds.left, dpi),
                y: px(bounds.top, dpi),
            }
        };
        let send = |message, point: POINT| {
            let packed = u32::from(point.x as u16) | (u32::from(point.y as u16) << 16);
            unsafe { SendMessageW(hwnd, message, 0, packed as LPARAM) };
        };
        let first_center = PADDING + SLOT / 2;
        let second_center = first_center + SLOT;
        let cross = depth - 27;
        let start = point(first_center, cross);
        let before = point(second_center - 8, cross);
        let after = point(second_center + 8, cross + 3);
        let outside = point(-6, cross);
        let original = dock.state.borrow().layout.shortcuts[0].path.clone();

        send(WM_LBUTTONDOWN, start);
        send(WM_MOUSEMOVE, point(first_center + 1, cross));
        assert!(dock.state.borrow().pressed.as_ref().unwrap().drag.is_none());
        send(WM_MOUSEMOVE, before);
        let (preview, before_rect) = {
            let state = dock.state.borrow();
            let drag = state.pressed.as_ref().unwrap().drag.as_ref().unwrap();
            assert_eq!(drag.insertion, Some(1));
            let preview = drag.preview.as_ref().unwrap().hwnd;
            let mut bounds = RECT::default();
            assert_ne!(unsafe { GetWindowRect(preview, &mut bounds) }, 0);
            assert_ne!(unsafe { IsWindowVisible(preview) }, 0);
            (preview, bounds)
        };
        send(WM_MOUSEMOVE, after);
        {
            let state = dock.state.borrow();
            let drag = state.pressed.as_ref().unwrap().drag.as_ref().unwrap();
            assert_eq!(drag.insertion, Some(2));
            assert_eq!(drag.preview.as_ref().unwrap().hwnd, preview);
            let mut bounds = RECT::default();
            assert_ne!(unsafe { GetWindowRect(preview, &mut bounds) }, 0);
            assert_eq!(bounds.left - before_rect.left, after.x - before.x);
            assert_eq!(bounds.top - before_rect.top, after.y - before.y);

            let mut client = RECT::default();
            unsafe { GetClientRect(hwnd, &mut client) };
            let marker = point(PADDING + 2 * SLOT, depth - 29);
            Frame::render(ptr::null_mut(), client.right, client.bottom, |dc, matte| {
                paint(hwnd, dc, matte, client, &state, None);
                assert_eq!(
                    unsafe { GetPixel(dc, marker.x, marker.y) },
                    on_matte(matte, DESKTOP_SURFACE_TINT, INSERTION_OPACITY)
                );
            })
            .unwrap();
        }
        send(WM_MOUSEMOVE, outside);
        assert!(
            dock.state
                .borrow()
                .pressed
                .as_ref()
                .unwrap()
                .drag
                .as_ref()
                .unwrap()
                .insertion
                .is_none()
        );
        send(WM_LBUTTONUP, outside);
        assert_eq!(unsafe { IsWindow(preview) }, 0);
        assert_eq!(dock.state.borrow().layout.shortcuts[0].path, original);

        send(WM_LBUTTONDOWN, start);
        send(WM_MOUSEMOVE, after);
        unsafe { SendMessageW(hwnd, WM_KEYDOWN, VK_ESCAPE as WPARAM, 0) };
        assert!(dock.state.borrow().pressed.is_none());
        assert_eq!(dock.state.borrow().layout.shortcuts[0].path, original);

        send(WM_LBUTTONDOWN, start);
        send(WM_MOUSEMOVE, after);
        send(WM_LBUTTONUP, after);
        assert!(dock.state.borrow().pressed.is_none());
        assert_eq!(dock.state.borrow().layout.shortcuts[1].path, original);
    }

    #[test]
    #[ignore = "requires an interactive Windows session with Explorer"]
    fn shell_drop_pins_without_moving_and_dock_saves_reordering() {
        unsafe { OleInitialize(None) }.unwrap();
        struct Ole;
        impl Drop for Ole {
            fn drop(&mut self) {
                unsafe { OleUninitialize() };
            }
        }
        let _ole = Ole;
        let directory =
            std::env::temp_dir().join(format!("desktop-dock-test-{}", std::process::id()));
        fs::create_dir(&directory).unwrap();
        struct TempDirectory(PathBuf);
        impl Drop for TempDirectory {
            fn drop(&mut self) {
                let _ = fs::remove_dir_all(&self.0);
            }
        }
        let _temp = TempDirectory(directory.clone());
        let config = directory.join("dock.json");
        let first = directory.join("first.txt");
        let second = directory.join("second.txt");
        fs::write(&first, b"first").unwrap();
        fs::write(&second, b"second").unwrap();
        fs::write(
            &config,
            br#"{"enabled":true,"auto_hide":false,"shortcuts":[]}"#,
        )
        .unwrap();
        let drag = Rc::new(DragState::default());
        let dock = Dock::new(config.clone(), Rc::clone(&drag), DockEdge::Bottom).unwrap();
        let hwnd = dock.visible_window().unwrap();
        assert_eq!(unsafe { GetWindow(hwnd, GW_OWNER) }, desktop::shell());
        assert_ne!(unsafe { IsWindowVisible(hwnd) }, 0);
        let dpi = dpi(hwnd);
        let empty_target = POINT {
            x: px(EMPTY_LENGTH / 2, dpi),
            y: px(BAR_TOP + 12, dpi),
        };
        assert_eq!(dock.state.borrow().hit(hwnd, empty_target), None);

        let inbox = Rc::clone(&dock.state.borrow().inbox);
        for path in [&first, &second, &second] {
            let effect = file_drag::deliver_files(
                hwnd,
                ptr::null_mut(),
                Rc::clone(&drag),
                Rc::clone(&inbox),
                std::slice::from_ref(path),
                true,
            )
            .unwrap();
            assert_eq!(effect, DROPEFFECT_LINK);
            assert!(path.is_file());
        }
        assert_eq!(dock.state.borrow().layout.shortcuts.len(), 2);
        assert_eq!(
            dock.state
                .borrow()
                .count(client_length(hwnd, DockEdge::Bottom)),
            2
        );
        assert_eq!(
            client_length(hwnd, DockEdge::Bottom),
            2 * PADDING + 2 * SLOT
        );
        let trailing_padding = POINT {
            x: px(PADDING + 2 * SLOT + 3, dpi),
            y: px(BAR_TOP + 12, dpi),
        };
        assert_eq!(dock.state.borrow().hit(hwnd, trailing_padding), None);
        drag_first_past_second(&dock);
        let saved: Layout = serde_json::from_slice(&fs::read(&config).unwrap()).unwrap();
        assert_eq!(
            saved
                .shortcuts
                .iter()
                .map(|entry| &entry.path)
                .collect::<Vec<_>>(),
            [&second, &first]
        );

        dock.state.borrow_mut().animate = true;
        dock.state.borrow_mut().hover = Some(0);
        animate(hwnd, &dock.state);
        assert!(dock.state.borrow().zoom[0] > dock.state.borrow().zoom[1]);
        assert!(present(hwnd, &dock.state.borrow()));
        dock.set_enabled(false).unwrap();
        assert!(dock.visible_window().is_none());
        assert_eq!(unsafe { IsWindowVisible(hwnd) }, 0);
        let saved: Layout = serde_json::from_slice(&fs::read(&config).unwrap()).unwrap();
        assert!(!saved.enabled);
        dock.set_enabled(true).unwrap();
        assert_ne!(unsafe { IsWindowVisible(hwnd) }, 0);

        for edge in [DockEdge::Left, DockEdge::Right] {
            let config = directory.join(edge.file_name());
            let side = Dock::new(config.clone(), Rc::clone(&drag), edge).unwrap();
            let side_hwnd = side.visible_window().unwrap();
            assert!(side.state.borrow().layout.shortcuts.is_empty());
            let inbox = Rc::clone(&side.state.borrow().inbox);
            file_drag::deliver_files(
                side_hwnd,
                ptr::null_mut(),
                Rc::clone(&drag),
                inbox,
                &[first.clone(), second.clone()],
                true,
            )
            .unwrap();
            assert!(first.is_file() && second.is_file());
            let scale = super::dpi(side_hwnd);
            let hit = |slot| {
                let bounds = edge.rect(
                    PADDING + SLOT * slot + SLOT / 2,
                    SIDE_DEPTH - 26,
                    1,
                    1,
                    SIDE_DEPTH,
                );
                side.state.borrow().hit(
                    side_hwnd,
                    POINT {
                        x: px(bounds.left + 1, scale),
                        y: px(bounds.top, scale),
                    },
                )
            };
            assert_eq!(hit(0), Some(0));
            assert_eq!(hit(1), Some(1));
            assert_eq!(hit(2), None);
            drag_first_past_second(&side);
            assert_eq!(side.state.borrow().layout.shortcuts[0].path, second);
            side.state
                .borrow_mut()
                .save(|layout| layout.auto_hide = true)
                .unwrap();
            side.state.borrow_mut().collapsed = true;
            place(side_hwnd, &side.state);
            let mut client = RECT::default();
            unsafe { GetClientRect(side_hwnd, &mut client) };
            assert_eq!(client.right, px(STRIP, scale));
            assert!(client.bottom > client.right);
            reveal(side_hwnd, &side.state);
            assert_eq!(hit(0), Some(0));
            assert!(present(side_hwnd, &side.state.borrow()));
            side.set_enabled(false).unwrap();
            assert!(side.visible_window().is_none());
            assert_ne!(unsafe { IsWindowVisible(hwnd) }, 0);
            let saved: Layout = serde_json::from_slice(&fs::read(config).unwrap()).unwrap();
            assert!(!saved.enabled && saved.auto_hide);
            assert_eq!(saved.shortcuts[0].path, second);
        }

        let recycle_bin = PathBuf::from(windows::SystemFolder::RecycleBin.parsing_name());
        let effect = file_drag::deliver_files(
            hwnd,
            ptr::null_mut(),
            Rc::clone(&drag),
            inbox,
            std::slice::from_ref(&recycle_bin),
            true,
        )
        .unwrap();
        assert_eq!(effect, DROPEFFECT_LINK);
        let saved: Layout =
            serde_json::from_slice(&fs::read(&dock.state.borrow().config).unwrap()).unwrap();
        assert!(saved.shortcuts.iter().any(|item| item.path == recycle_bin));
    }
}
