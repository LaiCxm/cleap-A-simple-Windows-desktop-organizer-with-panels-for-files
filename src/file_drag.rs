use std::{
    cell::{Cell, RefCell},
    ffi::OsString,
    os::windows::ffi::OsStringExt,
    path::{Path, PathBuf},
    rc::Rc,
};

use windows::{
    Win32::{
        Foundation::{
            DRAGDROP_S_CANCEL, DRAGDROP_S_DROP, DRAGDROP_S_USEDEFAULTCURSORS, HWND, POINTL, S_OK,
        },
        System::{
            Com::{
                CoTaskMemFree, DVASPECT_CONTENT, FORMATETC, IDataObject, STGMEDIUM, STGMEDIUM_0,
                TYMED_HGLOBAL,
            },
            DataExchange::RegisterClipboardFormatW,
            Memory::{GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalUnlock},
            Ole::{
                CF_HDROP, DROPEFFECT, DROPEFFECT_COPY, DROPEFFECT_LINK, DROPEFFECT_MOVE,
                DROPEFFECT_NONE, IDropSource, IDropSource_Impl, IDropTarget, IDropTarget_Impl,
                RegisterDragDrop, ReleaseStgMedium, RevokeDragDrop,
            },
            SystemServices::{MK_LBUTTON, MODIFIERKEYS_FLAGS},
        },
        UI::Shell::{
            BHID_DataObject, CFSTR_LOGICALPERFORMEDDROPEFFECT, CFSTR_PERFORMEDDROPEFFECT,
            DragQueryFileW, HDROP, IShellItem, IShellItemArray, SHCreateItemFromParsingName,
            SHCreateShellItemArrayFromDataObject, SHCreateShellItemArrayFromIDLists,
            SHCreateShellItemArrayFromShellItem, SHDoDragDrop, SIGDN, SIGDN_DESKTOPABSOLUTEPARSING,
            SIGDN_FILESYSPATH,
        },
    },
    core::{HRESULT, PCWSTR, Ref, implement},
};
use windows_sys::Win32::{
    Foundation::{HWND as RawWindow, POINT},
    UI::WindowsAndMessaging::{GetCursorPos, PostMessageW, SendMessageW, WM_APP, WindowFromPoint},
};

use crate::{
    desktop,
    windows::{self as local_windows, ShellId, SystemFolder},
};

pub const FILES_DROPPED: u32 = WM_APP + 2;
pub const FILE_DRAG_HOVER: u32 = WM_APP + 3;

#[derive(Default)]
pub struct DragState {
    origin: Cell<isize>,
    handled_by_pane: Cell<bool>,
}

pub struct DropEvent {
    pub from: RawWindow,
    pub point: POINT,
    pub paths: Vec<PathBuf>,
}

pub type Inbox = Rc<RefCell<Vec<DropEvent>>>;

fn format(id: u16) -> FORMATETC {
    FORMATETC {
        cfFormat: id,
        dwAspect: DVASPECT_CONTENT.0,
        lindex: -1,
        tymed: TYMED_HGLOBAL.0 as u32,
        ..Default::default()
    }
}

fn choose_effect(allowed: DROPEFFECT, reference_only: bool) -> DROPEFFECT {
    let effects = if reference_only {
        [DROPEFFECT_LINK, DROPEFFECT_COPY, DROPEFFECT_NONE]
    } else {
        [DROPEFFECT_MOVE, DROPEFFECT_COPY, DROPEFFECT_LINK]
    };
    effects
        .into_iter()
        .find(|effect| allowed.0 & effect.0 != 0)
        .unwrap_or(DROPEFFECT_NONE)
}

#[implement(IDropTarget)]
struct FileTarget {
    window: HWND,
    session: Rc<DragState>,
    inbox: Inbox,
    current_effect: Cell<DROPEFFECT>,
    reference_only: bool,
}

#[allow(non_snake_case)]
impl IDropTarget_Impl for FileTarget_Impl {
    fn DragEnter(
        &self,
        data: Ref<'_, IDataObject>,
        _: MODIFIERKEYS_FLAGS,
        _: &POINTL,
        effect: *mut DROPEFFECT,
    ) -> windows::core::Result<()> {
        unsafe {
            let items = data.as_ref().and_then(|data| read_selection(data).ok());
            let accepted = if let Some(items) = items.filter(|items| !items.is_empty()) {
                choose_effect(
                    *effect,
                    self.reference_only
                        || self.session.origin.get() != 0
                        || items
                            .iter()
                            .any(|item| SystemFolder::from_path(item).is_some()),
                )
            } else {
                DROPEFFECT_NONE
            };
            self.current_effect.set(accepted);
            *effect = accepted;
            PostMessageW(
                self.window.0,
                FILE_DRAG_HOVER,
                usize::from(accepted != DROPEFFECT_NONE),
                0,
            );
        }
        Ok(())
    }

    fn DragOver(
        &self,
        _: MODIFIERKEYS_FLAGS,
        _: &POINTL,
        effect: *mut DROPEFFECT,
    ) -> windows::core::Result<()> {
        unsafe {
            *effect = self.current_effect.get();
        }
        Ok(())
    }

    fn DragLeave(&self) -> windows::core::Result<()> {
        self.current_effect.set(DROPEFFECT_NONE);
        unsafe { PostMessageW(self.window.0, FILE_DRAG_HOVER, 0, 0) };
        Ok(())
    }

    fn Drop(
        &self,
        data: Ref<'_, IDataObject>,
        _: MODIFIERKEYS_FLAGS,
        point: &POINTL,
        effect: *mut DROPEFFECT,
    ) -> windows::core::Result<()> {
        unsafe {
            PostMessageW(self.window.0, FILE_DRAG_HOVER, 0, 0);
            let from = self.session.origin.get() as RawWindow;
            let allowed = *effect;
            *effect = DROPEFFECT_NONE;
            let data = data.ok()?;
            let paths = read_selection(data)?;
            let has_system_folder = paths
                .iter()
                .any(|item| SystemFolder::from_path(item).is_some());
            let allowed = choose_effect(
                allowed,
                self.reference_only || !from.is_null() || has_system_folder,
            );
            if allowed == DROPEFFECT_NONE {
                return Ok(());
            }
            if !paths.is_empty() {
                let event = DropEvent {
                    from,
                    point: POINT {
                        x: point.x,
                        y: point.y,
                    },
                    paths,
                };
                let expected = event.paths.len();
                self.inbox.borrow_mut().push(event);
                let accepted = SendMessageW(self.window.0, FILES_DROPPED, 0, 0) as usize;
                if accepted == 0 {
                    return Ok(());
                }
                if !from.is_null() {
                    self.session.handled_by_pane.set(true);
                }
                if self.reference_only || !from.is_null() {
                    *effect = allowed;
                } else {
                    // The target already moved the files. Tell Explorer never to
                    // delete the source paths, even when only part of the drop succeeded.
                    set_drop_effect(data, CFSTR_PERFORMEDDROPEFFECT, DROPEFFECT_NONE);
                    if has_system_folder {
                        *effect = allowed;
                    } else if accepted == expected {
                        set_drop_effect(data, CFSTR_LOGICALPERFORMEDDROPEFFECT, DROPEFFECT_MOVE);
                    }
                }
            }
        }
        Ok(())
    }
}

fn display_path(item: &IShellItem, kind: SIGDN) -> Option<PathBuf> {
    unsafe {
        let name = item.GetDisplayName(kind).ok()?;
        let path = PathBuf::from(OsString::from_wide(name.as_wide()));
        CoTaskMemFree(Some(name.0.cast()));
        Some(path)
    }
}

fn read_selection(data: &IDataObject) -> windows::core::Result<Vec<PathBuf>> {
    unsafe {
        // A Shell item identifies the selected .lnk itself when a shortcut is dragged.
        if let Ok(items) = SHCreateShellItemArrayFromDataObject::<_, IShellItemArray>(data) {
            let mut paths = Vec::new();
            for index in 0..items.GetCount()? {
                let item = items.GetItemAt(index)?;
                if let Some(path) = display_path(&item, SIGDN_FILESYSPATH) {
                    paths.push(path);
                } else if let Some(folder) = display_path(&item, SIGDN_DESKTOPABSOLUTEPARSING)
                    .as_deref()
                    .and_then(SystemFolder::from_path)
                {
                    paths.push(folder.parsing_name().into());
                }
            }
            return Ok(paths);
        }
        let Ok(mut storage) = data.GetData(&format(CF_HDROP.0)) else {
            return Ok(Vec::new());
        };
        let paths = read_paths(HDROP(storage.u.hGlobal.0));
        ReleaseStgMedium(&mut storage);
        Ok(paths)
    }
}

fn set_drop_effect(data: &IDataObject, name: PCWSTR, effect: DROPEFFECT) {
    unsafe {
        let id = RegisterClipboardFormatW(name) as u16;
        if id == 0 {
            return;
        }
        let Ok(handle) = GlobalAlloc(GMEM_MOVEABLE, size_of::<u32>()) else {
            return;
        };
        let mut storage = STGMEDIUM {
            tymed: TYMED_HGLOBAL.0 as u32,
            u: STGMEDIUM_0 { hGlobal: handle },
            ..Default::default()
        };
        let value = GlobalLock(handle).cast::<u32>();
        if !value.is_null() {
            value.write(effect.0);
            let _ = GlobalUnlock(handle);
            if data.SetData(&format(id), &storage, true).is_ok() {
                return;
            }
        }
        ReleaseStgMedium(&mut storage);
    }
}

fn read_paths(handle: HDROP) -> Vec<PathBuf> {
    unsafe {
        (0..DragQueryFileW(handle, u32::MAX, None))
            .filter_map(|index| {
                let mut text = vec![0; DragQueryFileW(handle, index, None) as usize + 1];
                let length = DragQueryFileW(handle, index, Some(&mut text)) as usize;
                (length > 0).then(|| PathBuf::from(OsString::from_wide(&text[..length])))
            })
            .collect()
    }
}

fn data_object(path: &Path) -> windows::core::Result<IDataObject> {
    let wide = local_windows::wide(path);
    unsafe {
        let item: IShellItem = SHCreateItemFromParsingName(PCWSTR(wide.as_ptr()), None)?;
        let items: IShellItemArray = SHCreateShellItemArrayFromShellItem(&item)?;
        items.BindToHandler(None, &BHID_DataObject)
    }
}

fn selection_data_object(paths: &[PathBuf]) -> windows::core::Result<IDataObject> {
    if let [path] = paths {
        return data_object(path);
    }
    let ids = paths
        .iter()
        .map(|path| ShellId::parse(path))
        .collect::<windows::core::Result<Vec<_>>>()?;
    let pointers: Vec<_> = ids.iter().map(|id| id.0.cast_const()).collect();
    unsafe {
        let items = SHCreateShellItemArrayFromIDLists(&pointers)?;
        items.BindToHandler(None, &BHID_DataObject)
    }
}

pub fn register(
    hwnd: RawWindow,
    session: Rc<DragState>,
    inbox: Inbox,
    reference_only: bool,
) -> windows::core::Result<()> {
    let window = HWND(hwnd);
    let target: IDropTarget = FileTarget {
        window,
        session,
        inbox,
        current_effect: Cell::new(DROPEFFECT_NONE),
        reference_only,
    }
    .into();
    unsafe { RegisterDragDrop(window, &target) }
}

pub fn revoke(hwnd: RawWindow) {
    unsafe {
        let _ = RevokeDragDrop(HWND(hwnd));
    }
}

#[implement(IDropSource)]
struct FileSource {
    handle_desktop: bool,
    released_on_desktop: Rc<Cell<bool>>,
}

#[allow(non_snake_case)]
impl IDropSource_Impl for FileSource_Impl {
    fn QueryContinueDrag(&self, escape: windows::core::BOOL, keys: MODIFIERKEYS_FLAGS) -> HRESULT {
        if escape.as_bool() {
            return DRAGDROP_S_CANCEL;
        }
        if keys.0 & MK_LBUTTON.0 != 0 {
            return S_OK;
        }
        if self.handle_desktop {
            let mut position = POINT::default();
            let desktop = unsafe {
                GetCursorPos(&mut position) != 0
                    && desktop::is_desktop_window(WindowFromPoint(position))
            };
            if desktop {
                self.released_on_desktop.set(true);
                return DRAGDROP_S_CANCEL;
            }
        }
        DRAGDROP_S_DROP
    }

    fn GiveFeedback(&self, _: DROPEFFECT) -> HRESULT {
        DRAGDROP_S_USEDEFAULTCURSORS
    }
}

pub enum Delivery {
    Desktop,
    External,
    None,
}

pub fn start(
    hwnd: RawWindow,
    session: &DragState,
    paths: &[PathBuf],
    managed: bool,
    on_desktop: bool,
) -> windows::core::Result<Delivery> {
    let data = selection_data_object(paths)?;
    let released_on_desktop = Rc::new(Cell::new(false));
    let source: IDropSource = FileSource {
        handle_desktop: on_desktop,
        released_on_desktop: Rc::clone(&released_on_desktop),
    }
    .into();
    session.handled_by_pane.set(false);
    session.origin.set(hwnd as isize);
    let allowed = if managed {
        DROPEFFECT_MOVE | DROPEFFECT_COPY
    } else {
        DROPEFFECT_LINK
    };
    let result = unsafe { SHDoDragDrop(Some(HWND(hwnd)), &data, &source, allowed) };
    session.origin.set(0);
    result.map(|effect| {
        if released_on_desktop.get() {
            Delivery::Desktop
        } else if !session.handled_by_pane.get() && (managed || effect.0 & DROPEFFECT_LINK.0 != 0) {
            Delivery::External
        } else {
            Delivery::None
        }
    })
}

#[cfg(test)]
pub fn deliver_files(
    hwnd: RawWindow,
    from: RawWindow,
    session: Rc<DragState>,
    inbox: Inbox,
    paths: &[PathBuf],
    reference_only: bool,
) -> windows::core::Result<DROPEFFECT> {
    let target: IDropTarget = FileTarget {
        window: HWND(hwnd),
        session: Rc::clone(&session),
        inbox,
        current_effect: Cell::new(DROPEFFECT_NONE),
        reference_only,
    }
    .into();
    let data = selection_data_object(paths)?;
    let mut rect = windows_sys::Win32::Foundation::RECT::default();
    unsafe { windows_sys::Win32::UI::WindowsAndMessaging::GetWindowRect(hwnd, &mut rect) };
    let mut effect = if reference_only || from.is_null() {
        DROPEFFECT_MOVE | DROPEFFECT_COPY | DROPEFFECT_LINK
    } else {
        DROPEFFECT_LINK
    };
    let point = POINTL {
        x: rect.left + 8,
        y: rect.top + 8,
    };
    session.origin.set(from as isize);
    let dropped = unsafe {
        target
            .DragEnter(&data, MK_LBUTTON, point, &mut effect)
            .and_then(|()| target.Drop(&data, MODIFIERKEYS_FLAGS(0), point, &mut effect))
    };
    session.origin.set(0);
    dropped.map(|()| effect)
}
