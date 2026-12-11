use std::{
    borrow::Cow,
    ffi::{OsStr, OsString, c_void},
    io,
    os::windows::ffi::{OsStrExt, OsStringExt},
    path::{Path, PathBuf},
    ptr,
};

use windows_sys::{
    Win32::{
        System::Com::CoTaskMemFree,
        UI::{
            Shell::{
                FOLDERID_Desktop, FOLDERID_LocalAppData, FOLDERID_PublicDesktop,
                SHGetKnownFolderPath, ShellExecuteW,
            },
            WindowsAndMessaging::{MB_ICONERROR, MessageBoxW, SW_SHOWNORMAL},
        },
    },
    core::GUID,
};

pub fn wide(value: impl AsRef<OsStr>) -> Vec<u16> {
    value.as_ref().encode_wide().chain([0]).collect()
}

pub fn display_name(path: &Path) -> Cow<'_, str> {
    let name = if path
        .extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("lnk") || ext.eq_ignore_ascii_case("url"))
    {
        path.file_stem()
    } else {
        path.file_name()
    };
    name.unwrap_or(path.as_os_str()).to_string_lossy()
}

fn known_folder(id: &GUID) -> io::Result<PathBuf> {
    let mut path = ptr::null_mut();
    // The shell allocates the returned NUL-terminated buffer with the COM allocator.
    unsafe {
        let result = SHGetKnownFolderPath(id, 0, ptr::null_mut(), &mut path);
        if result < 0 || path.is_null() {
            CoTaskMemFree(path.cast::<c_void>());
            return Err(io::Error::other(format!(
                "无法定位 Windows 文件夹（0x{result:08X}）"
            )));
        }
        let len = (0..).take_while(|&index| *path.add(index) != 0).count();
        let folder = OsString::from_wide(std::slice::from_raw_parts(path, len));
        CoTaskMemFree(path.cast::<c_void>());
        Ok(folder.into())
    }
}

pub fn state_dir() -> io::Result<PathBuf> {
    Ok(known_folder(&FOLDERID_LocalAppData)?.join("DesktopOrganizer"))
}

pub fn desktop_dir() -> io::Result<PathBuf> {
    known_folder(&FOLDERID_Desktop)
}

pub fn is_desktop_path(path: &Path) -> bool {
    let Some(parent) = path.parent() else {
        return false;
    };
    [FOLDERID_Desktop, FOLDERID_PublicDesktop].iter().any(|id| {
        known_folder(id).is_ok_and(|root| {
            parent == root
                || parent
                    .to_string_lossy()
                    .eq_ignore_ascii_case(&root.to_string_lossy())
        })
    })
}

pub fn open(path: &Path) -> io::Result<()> {
    let verb = wide("open");
    let path = wide(path);
    // ShellExecute resolves shortcuts and opens registered file types in their default apps.
    let result = unsafe {
        ShellExecuteW(
            ptr::null_mut(),
            verb.as_ptr(),
            path.as_ptr(),
            ptr::null(),
            ptr::null(),
            SW_SHOWNORMAL,
        )
    } as isize;
    match result {
        33.. => Ok(()),
        2 | 3 => Err(io::Error::other("项目已移动或删除。")),
        5 => Err(io::Error::other("Windows 拒绝访问此项目。")),
        31 => Err(io::Error::other("Windows 尚未为此类型设置默认应用。")),
        _ => Err(io::Error::other(format!("Windows 打开失败（{result}）"))),
    }
}

pub fn show_error(message: &str) {
    let message = wide(message);
    let title = wide("桌面收纳");
    unsafe {
        MessageBoxW(
            ptr::null_mut(),
            message.as_ptr(),
            title.as_ptr(),
            MB_ICONERROR,
        )
    };
}
