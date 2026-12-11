use std::{collections::HashSet, io, ptr};

use windows::{
    Win32::{
        System::{
            Com::{CLSCTX_LOCAL_SERVER, CoCreateInstance, IServiceProvider},
            Variant::VARIANT,
        },
        UI::Shell::{
            FOLDERVIEWMODE, IFolderView2, IShellBrowser, IShellView, IShellWindows,
            SID_STopLevelBrowser, SWC_DESKTOP, SWFO_NEEDDISPATCH, ShellWindows,
        },
    },
    core::Interface,
};

use windows_sys::{
    Win32::{
        Foundation::{ERROR_FILE_NOT_FOUND, ERROR_SUCCESS, HWND, RECT},
        Graphics::{
            Dwm::{DWMWA_CLOAKED, DwmGetWindowAttribute},
            Gdi::{MONITOR_DEFAULTTONULL, MonitorFromRect},
        },
        System::Registry::{
            HKEY_CURRENT_USER, REG_DWORD, RRF_RT_REG_DWORD, RegGetValueW, RegSetKeyValueW,
        },
        UI::WindowsAndMessaging::*,
    },
    w,
};

use crate::windows::{SystemFolder, wide};

const DESKTOP_ICONS: *const u16 =
    w!(r"Software\Microsoft\Windows\CurrentVersion\Explorer\HideDesktopIcons\NewStartPanel");

pub fn shell() -> HWND {
    unsafe { GetShellWindow() }
}

fn process(hwnd: HWND) -> u32 {
    let mut process = 0;
    unsafe { GetWindowThreadProcessId(hwnd, &mut process) };
    process
}

fn is_icon_host(window: HWND, explorer: u32) -> bool {
    unsafe {
        let mut class = [0; 32];
        let count = GetClassNameW(window, class.as_mut_ptr(), class.len() as i32).max(0) as usize;
        let class = &class[..count];
        ["Progman", "WorkerW"]
            .iter()
            .any(|name| class.iter().copied().eq(name.encode_utf16()))
            && process(window) == explorer
            && !FindWindowExW(window, ptr::null_mut(), w!("SHELLDLL_DefView"), ptr::null())
                .is_null()
    }
}

pub fn is_desktop_window(window: HWND) -> bool {
    let shell = shell();
    let explorer = process(shell);
    let root = unsafe { GetAncestor(window, GA_ROOT) };
    explorer != 0 && (root == shell || is_icon_host(root, explorer))
}

pub fn icon_size() -> i32 {
    live_icon_size()
        .or_else(|| {
            let mut size = 0u32;
            let mut bytes = size_of::<u32>() as u32;
            let status = unsafe {
                RegGetValueW(
                    HKEY_CURRENT_USER,
                    w!(r"Software\Microsoft\Windows\Shell\Bags\1\Desktop"),
                    w!("IconSize"),
                    RRF_RT_REG_DWORD,
                    ptr::null_mut(),
                    (&mut size as *mut u32).cast(),
                    &mut bytes,
                )
            };
            (status == 0).then_some(size as i32)
        })
        .filter(|size| (16..=256).contains(size))
        .unwrap_or(48)
}

pub fn set_icon_hidden(folder: SystemFolder, hidden: bool) -> io::Result<bool> {
    let name = wide(folder.desktop_icon_value());
    let desired = u32::from(hidden);
    let mut value = 0u32;
    let mut bytes = size_of::<u32>() as u32;
    unsafe {
        let status = RegGetValueW(
            HKEY_CURRENT_USER,
            DESKTOP_ICONS,
            name.as_ptr(),
            RRF_RT_REG_DWORD,
            ptr::null_mut(),
            (&mut value as *mut u32).cast(),
            &mut bytes,
        );
        match status {
            ERROR_SUCCESS if value == desired => return Ok(false),
            ERROR_SUCCESS | ERROR_FILE_NOT_FOUND => {}
            status => return Err(io::Error::from_raw_os_error(status as i32)),
        }
        let status = RegSetKeyValueW(
            HKEY_CURRENT_USER,
            DESKTOP_ICONS,
            name.as_ptr(),
            REG_DWORD,
            (&desired as *const u32).cast(),
            size_of::<u32>() as u32,
        );
        if status == ERROR_SUCCESS {
            Ok(true)
        } else {
            Err(io::Error::from_raw_os_error(status as i32))
        }
    }
}

pub fn refresh_icons() -> windows::core::Result<()> {
    unsafe { desktop_view()?.Refresh() }
}

fn desktop_view() -> windows::core::Result<IShellView> {
    unsafe {
        let shell: IShellWindows = CoCreateInstance(&ShellWindows, None, CLSCTX_LOCAL_SERVER)?;
        let empty = VARIANT::default();
        let mut hwnd = 0;
        let item = shell.FindWindowSW(&empty, &empty, SWC_DESKTOP, &mut hwnd, SWFO_NEEDDISPATCH)?;
        let provider = item.cast::<IServiceProvider>()?;
        let browser: IShellBrowser = provider.QueryService(&SID_STopLevelBrowser)?;
        browser.QueryActiveShellView()
    }
}

fn live_icon_size() -> Option<i32> {
    let view = desktop_view().ok()?.cast::<IFolderView2>().ok()?;
    unsafe {
        let mut mode = FOLDERVIEWMODE::default();
        let mut size = 0;
        view.GetViewModeAndIconSize(&mut mode, &mut size).ok()?;
        Some(size)
    }
}

fn icon_host(order: &[HWND], shell: HWND) -> Option<usize> {
    let explorer = process(shell);
    (explorer != 0)
        .then(|| {
            order
                .iter()
                .position(|&window| is_icon_host(window, explorer))
        })
        .flatten()
}

fn window_order() -> Option<Vec<HWND>> {
    let mut order = Vec::new();
    let mut seen = HashSet::new();
    let mut hwnd = unsafe { GetTopWindow(ptr::null_mut()) };
    while !hwnd.is_null() {
        if !seen.insert(hwnd) {
            return None;
        }
        order.push(hwnd);
        hwnd = unsafe { GetWindow(hwnd, GW_HWNDNEXT) };
    }
    Some(order)
}

fn visible_application(hwnd: HWND, shell: HWND) -> bool {
    unsafe {
        if hwnd == shell || IsWindowVisible(hwnd) == 0 || IsIconic(hwnd) != 0 {
            return false;
        }
        let mut bounds = RECT::default();
        if GetWindowRect(hwnd, &mut bounds) != 0
            && (bounds.right <= bounds.left
                || bounds.bottom <= bounds.top
                || MonitorFromRect(&bounds, MONITOR_DEFAULTTONULL).is_null())
        {
            return false;
        }
        let mut cloaked = 0u32;
        DwmGetWindowAttribute(
            hwnd,
            DWMWA_CLOAKED as u32,
            (&mut cloaked as *mut u32).cast(),
            size_of::<u32>() as u32,
        ) < 0
            || cloaked == 0
    }
}

/// Place a non-activating, Shell-owned pane immediately above the desktop icon
/// host. Explorer can move that host when showing or restoring the desktop.
pub fn align(hwnd: HWND, panes: &[HWND]) {
    let shell = shell();
    if shell.is_null() {
        return;
    }
    let Some(order) = window_order() else { return };
    let Some(host_at) = icon_host(&order, shell) else {
        return;
    };
    let Some(pane_at) = order.iter().position(|&window| window == hwnd) else {
        return;
    };
    let host = order[host_at];
    unsafe {
        if GetWindow(hwnd, GW_OWNER) != shell {
            SetWindowLongPtrW(hwnd, GWLP_HWNDPARENT, shell as isize);
        }
        if pane_at < host_at
            && order[pane_at + 1..host_at]
                .iter()
                .all(|window| panes.contains(window) || !visible_application(*window, shell))
        {
            return;
        }
        let foreground = GetAncestor(GetForegroundWindow(), GA_ROOT);
        let desktop_exposed = foreground == host || foreground == shell;
        if host_at < pane_at
            && !desktop_exposed
            && order[host_at + 1..pane_at]
                .iter()
                .any(|&window| !panes.contains(&window) && visible_application(window, shell))
        {
            return;
        }
        let previous = order[..host_at]
            .iter()
            .rev()
            .copied()
            .find(|&window| window != hwnd);
        let after = previous
            .filter(|&window| GetWindowLongW(window, GWL_EXSTYLE) as u32 & WS_EX_TOPMOST == 0)
            .unwrap_or(HWND_TOP);
        SetWindowPos(
            hwnd,
            after,
            0,
            0,
            0,
            0,
            SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_NOOWNERZORDER,
        );
    }
}

#[cfg(test)]
pub fn ranks(pane: HWND, app: HWND) -> Option<(usize, usize, usize)> {
    let order = window_order()?;
    let host = icon_host(&order, shell())?;
    let pane = order.iter().position(|&hwnd| hwnd == pane)?;
    let app = order.iter().position(|&hwnd| hwnd == app)?;
    Some((app, pane, host))
}
