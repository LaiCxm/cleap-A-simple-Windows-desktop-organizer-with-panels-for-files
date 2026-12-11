use std::{
    fs,
    io::{self, Write},
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};

use serde::{Deserialize, Serialize};
use windows_sys::Win32::{
    Foundation::ERROR_NOT_SAME_DEVICE,
    Storage::FileSystem::{MOVEFILE_COPY_ALLOWED, MOVEFILE_WRITE_THROUGH, MoveFileExW},
    UI::Shell::{
        SHCNE_RENAMEFOLDER, SHCNE_RENAMEITEM, SHCNE_UPDATEDIR, SHCNF_FLUSHNOWAIT, SHCNF_PATHW,
        SHChangeNotify,
    },
};

use crate::windows;

#[derive(Deserialize, Serialize)]
pub struct Owner {
    pub pane: u32,
    pub original: PathBuf,
}

pub struct Storage {
    root: PathBuf,
    desktop: PathBuf,
}

impl Storage {
    pub fn new(root: PathBuf, desktop: PathBuf) -> Self {
        Self { root, desktop }
    }

    pub fn import(&self, path: &Path, pane: u32) -> io::Result<PathBuf> {
        let name = path
            .file_name()
            .ok_or_else(|| io::Error::other("缺少文件名"))?;
        let root = fs::canonicalize(
            self.root
                .parent()
                .ok_or_else(|| io::Error::other("无法定位收纳目录"))?,
        )?;
        if root.starts_with(fs::canonicalize(path)?) {
            return Err(io::Error::other("不能移动收纳程序的配置目录"));
        }
        fs::create_dir_all(&self.root)?;
        let clock = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let slot = (0..)
            .find_map(|suffix| {
                let slot = self.root.join(format!("{clock:x}-{suffix}"));
                match fs::create_dir(&slot) {
                    Err(error) if error.kind() == io::ErrorKind::AlreadyExists => None,
                    result => Some(result.map(|()| slot)),
                }
            })
            .unwrap()?;
        let payload = slot.join("file");
        fs::create_dir(&payload)?;
        let manifest = slot.join("origin.json");
        let mut file = fs::File::create(&manifest)?;
        serde_json::to_writer(
            &mut file,
            &Owner {
                pane,
                original: path.to_owned(),
            },
        )
        .map_err(io::Error::other)?;
        file.flush()?;
        file.sync_all()?;
        drop(file);
        let destination = payload.join(name);
        move_item(path, &destination, false)?;
        Ok(destination)
    }

    pub fn is_item(&self, path: &Path) -> bool {
        self.slot(path).is_some()
    }

    fn slot<'a>(&self, path: &'a Path) -> Option<&'a Path> {
        let payload = path.parent()?;
        let slot = payload.parent()?;
        (payload.file_name().is_some_and(|name| name == "file")
            && slot
                .parent()
                .is_some_and(|root| same_path(root, &self.root)))
        .then_some(slot)
    }

    pub fn recover(&self) -> io::Result<Vec<(PathBuf, Owner)>> {
        let slots = match fs::read_dir(&self.root) {
            Ok(slots) => slots,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(error) => return Err(error),
        };
        let mut recovered = Vec::new();
        for slot in slots {
            let slot = slot?;
            if !slot.file_type()?.is_dir() {
                continue;
            }
            let manifest = fs::read(slot.path().join("origin.json"));
            let Ok(owner) = manifest.and_then(|bytes| {
                serde_json::from_slice::<Owner>(&bytes).map_err(io::Error::other)
            }) else {
                continue;
            };
            let Some(name) = owner.original.file_name() else {
                continue;
            };
            let item = slot.path().join("file").join(name);
            if present(&item)? {
                recovered.push((item, owner));
            }
        }
        Ok(recovered)
    }

    pub fn restore(&self, path: &Path) -> io::Result<()> {
        let name = path
            .file_name()
            .ok_or_else(|| io::Error::other("缺少文件名"))?;
        for number in 1.. {
            let destination = if number == 1 {
                self.desktop.join(name)
            } else {
                let mut name = path.file_stem().unwrap_or(name).to_os_string();
                name.push(format!(" ({number})"));
                if let Some(extension) = path.extension() {
                    name.push(".");
                    name.push(extension);
                }
                self.desktop.join(name)
            };
            if present(&destination)? {
                continue;
            }
            match move_item(path, &destination, true) {
                Ok(()) => {
                    self.cleanup(path);
                    return Ok(());
                }
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
                Err(error) => return Err(error),
            }
        }
        unreachable!()
    }

    pub fn cleanup(&self, path: &Path) {
        let Some(slot) = self.slot(path) else { return };
        // Removing the empty payload directory first prevents removing metadata
        // while a file is still in the slot.
        if fs::remove_dir(slot.join("file")).is_ok() {
            let _ = fs::remove_file(slot.join("origin.json"));
            let _ = fs::remove_dir(slot);
        }
    }
}

pub fn same_path(left: &Path, right: &Path) -> bool {
    left == right
        || left
            .to_string_lossy()
            .eq_ignore_ascii_case(&right.to_string_lossy())
}

pub fn present(path: &Path) -> io::Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(_) => Ok(true),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error),
    }
}

fn move_item(from: &Path, to: &Path, restoring: bool) -> io::Result<()> {
    let is_directory = from.is_dir();
    let source = windows::wide(from);
    let destination = windows::wide(to);
    let flags = MOVEFILE_WRITE_THROUGH
        | if is_directory {
            0
        } else {
            MOVEFILE_COPY_ALLOWED
        };
    if unsafe { MoveFileExW(source.as_ptr(), destination.as_ptr(), flags) } == 0 {
        let error = io::Error::last_os_error();
        if error.raw_os_error() != Some(ERROR_NOT_SAME_DEVICE as i32) || restoring {
            return Err(error);
        }
        // An empty, private slot allows Shell to move a directory across volumes.
        shell_move(from, to)?;
    }
    if present(from)? || !present(to)? {
        return Err(io::Error::other("Windows 未完成文件移动"));
    }
    let event = if is_directory {
        SHCNE_RENAMEFOLDER
    } else {
        SHCNE_RENAMEITEM
    };
    unsafe {
        SHChangeNotify(
            event as i32,
            SHCNF_PATHW,
            source.as_ptr().cast(),
            destination.as_ptr().cast(),
        )
    };
    for parent in [from.parent(), to.parent()].into_iter().flatten() {
        let path = windows::wide(parent);
        unsafe {
            SHChangeNotify(
                SHCNE_UPDATEDIR as i32,
                SHCNF_PATHW | SHCNF_FLUSHNOWAIT,
                path.as_ptr().cast(),
                std::ptr::null(),
            );
        }
    }
    Ok(())
}

fn shell_move(from: &Path, to: &Path) -> io::Result<()> {
    use ::windows::{
        Win32::{
            System::Com::{CLSCTX_INPROC_SERVER, CoCreateInstance},
            UI::Shell::{
                FOF_NOCONFIRMATION, FOF_NOERRORUI, FOF_SILENT, FOFX_EARLYFAILURE, FileOperation,
                IFileOperation, IShellItem, SHCreateItemFromParsingName,
            },
        },
        core::PCWSTR,
    };
    let source = windows::wide(from);
    let folder = windows::wide(
        to.parent()
            .ok_or_else(|| io::Error::other("无效目标目录"))?,
    );
    unsafe {
        let file: IShellItem =
            SHCreateItemFromParsingName(PCWSTR(source.as_ptr()), None).map_err(io::Error::other)?;
        let target: IShellItem =
            SHCreateItemFromParsingName(PCWSTR(folder.as_ptr()), None).map_err(io::Error::other)?;
        let operation: IFileOperation =
            CoCreateInstance(&FileOperation, None, CLSCTX_INPROC_SERVER)
                .map_err(io::Error::other)?;
        operation
            .SetOperationFlags(FOFX_EARLYFAILURE | FOF_NOCONFIRMATION | FOF_NOERRORUI | FOF_SILENT)
            .map_err(io::Error::other)?;
        operation
            .MoveItem(&file, &target, PCWSTR::null(), None)
            .map_err(io::Error::other)?;
        operation.PerformOperations().map_err(io::Error::other)?;
        if operation
            .GetAnyOperationsAborted()
            .map_err(io::Error::other)?
            .as_bool()
        {
            return Err(io::Error::other("Windows 中止了文件移动"));
        }
    }
    Ok(())
}
