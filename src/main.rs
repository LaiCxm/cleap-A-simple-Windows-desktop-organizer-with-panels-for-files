#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod desktop;
mod dock;
mod file_drag;
mod geometry;
mod layered;
mod pane;
mod storage;
mod windows;

use std::{
    fs, io,
    path::PathBuf,
    thread,
    time::{Duration, Instant},
};

fn main() {
    if let Err(error) = run() {
        windows::show_error(&error.to_string());
        std::process::exit(1);
    }
}

fn run() -> io::Result<()> {
    const USAGE: &str = "用法：cleap [--logon | --state-dir <目录>]";
    let mut arguments = std::env::args_os().skip(1);
    let (directory, manage_desktop_icons) = match arguments.next() {
        None => (windows::state_dir()?, true),
        Some(option) if option == "--logon" && arguments.next().is_none() => {
            // A logon task can run before Explorer creates the desktop window.
            let deadline = Instant::now() + Duration::from_secs(60);
            while desktop::shell().is_null() {
                if Instant::now() >= deadline {
                    return Ok(());
                }
                thread::sleep(Duration::from_millis(500));
            }
            (windows::state_dir()?, true)
        }
        Some(option) if option == "--state-dir" => {
            let path = arguments
                .next()
                .ok_or_else(|| io::Error::other(USAGE))?;
            if arguments.next().is_some() {
                return Err(io::Error::other(USAGE));
            }
            (PathBuf::from(path), false)
        }
        _ => return Err(io::Error::other(USAGE)),
    };
    let directory = std::path::absolute(directory)?;
    fs::create_dir_all(&directory)?;
    let lock = fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .open(directory.join("pane.lock"))?;
    match lock.try_lock() {
        Ok(()) => pane::run(directory.join("pane.json"), manage_desktop_icons),
        Err(fs::TryLockError::WouldBlock) => Ok(()),
        Err(fs::TryLockError::Error(error)) => Err(error),
    }
}
