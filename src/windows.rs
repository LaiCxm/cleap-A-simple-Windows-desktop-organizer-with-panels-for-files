use std::{
    borrow::Cow,
    ffi::{OsStr, OsString, c_void},
    io,
    os::windows::ffi::{OsStrExt, OsStringExt},
    path::{Path, PathBuf},
    ptr,
};

use serde::{Deserialize, Serialize};
use windows_sys::{
    Win32::{
        System::Com::CoTaskMemFree,
        UI::{
            Shell::{
                FOLDERID_Desktop, FOLDERID_LocalAppData, FOLDERID_PublicDesktop, SEE_MASK_IDLIST,
                SHELLEXECUTEINFOW, SHGetKnownFolderPath, ShellExecuteExW, ShellExecuteW,
            },
            WindowsAndMessaging::{MB_ICONERROR, MessageBoxW, SW_SHOWNORMAL},
        },
    },
    core::GUID,
};

#[derive(Clone, Copy, Debug, Deserialize, Eq, Ord, PartialEq, PartialOrd, Serialize)]
pub enum SystemFolder {
    Computer,
    RecycleBin,
    ControlPanel,
}

impl SystemFolder {
    pub fn from_path(path: &Path) -> Option<Self> {
        let name = path.as_os_str();
        for folder in [Self::Computer, Self::RecycleBin, Self::ControlPanel] {
            if name.eq_ignore_ascii_case(folder.parsing_name()) {
                return Some(folder);
            }
        }
        // Explorer can expose Control Panel under either the desktop or This PC.
        [
            "::{26EE0668-A00A-44D7-9371-BEB064C98683}",
            r"::{26EE0668-A00A-44D7-9371-BEB064C98683}\0",
            "::{21EC2020-3AEA-1069-A2DD-08002B30309D}",
            r"::{20D04FE0-3AEA-1069-A2D8-08002B30309D}\::{21EC2020-3AEA-1069-A2DD-08002B30309D}",
        ]
        .iter()
        .any(|alias| name.eq_ignore_ascii_case(alias))
        .then_some(Self::ControlPanel)
    }

    pub fn parsing_name(self) -> &'static str {
        match self {
            Self::Computer => "::{20D04FE0-3AEA-1069-A2D8-08002B30309D}",
            Self::RecycleBin => "::{645FF040-5081-101B-9F08-00AA002F954E}",
            Self::ControlPanel => "::{5399E694-6CE5-4D6C-8FCE-1D8870FDCBA0}",
        }
    }

    pub fn desktop_icon_value(self) -> &'static str {
        self.parsing_name().trim_start_matches("::")
    }

    fn label(self) -> &'static str {
        match self {
            Self::Computer => "此电脑",
            Self::RecycleBin => "回收站",
            Self::ControlPanel => "控制面板",
        }
    }
}

pub struct ShellId(pub *mut ::windows::Win32::UI::Shell::Common::ITEMIDLIST);

impl ShellId {
    pub fn parse(path: &Path) -> ::windows::core::Result<Self> {
        use ::windows::{Win32::UI::Shell::SHParseDisplayName, core::PCWSTR};
        let name = wide(path);
        let mut id = Self(ptr::null_mut());
        unsafe { SHParseDisplayName(PCWSTR(name.as_ptr()), None, &mut id.0, 0, None)? };
        Ok(id)
    }
}

impl Drop for ShellId {
    fn drop(&mut self) {
        unsafe { CoTaskMemFree(self.0.cast()) };
    }
}

pub fn wide(value: impl AsRef<OsStr>) -> Vec<u16> {
    value.as_ref().encode_wide().chain([0]).collect()
}

pub fn display_name(path: &Path) -> Cow<'_, str> {
    if let Some(folder) = SystemFolder::from_path(path) {
        return Cow::Borrowed(folder.label());
    }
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
    if let Some(folder) = SystemFolder::from_path(path) {
        let id = ShellId::parse(Path::new(folder.parsing_name())).map_err(io::Error::other)?;
        let mut command = SHELLEXECUTEINFOW {
            cbSize: size_of::<SHELLEXECUTEINFOW>() as u32,
            fMask: SEE_MASK_IDLIST,
            lpVerb: verb.as_ptr(),
            nShow: SW_SHOWNORMAL,
            lpIDList: id.0.cast(),
            ..Default::default()
        };
        return if unsafe { ShellExecuteExW(&mut command) } != 0 {
            Ok(())
        } else {
            Err(io::Error::last_os_error())
        };
    }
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
