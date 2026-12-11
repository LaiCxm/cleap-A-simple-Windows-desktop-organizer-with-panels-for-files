# cleap

简洁的 Windows 桌面管理。用收纳格整理桌面文件，用快捷栏打开常用应用、文件和文件夹。收纳格和快捷栏都位于桌面层，可被普通窗口覆盖。

## 快速开始

在 Windows 11 x64 上双击 `cleap-setup-<版本>-x64.exe`。在中文安装页确认安装位置，按需勾选登录自启和桌面快捷方式，再点击「安装」。安装完成后，可以从开始菜单打开 cleap。

首次运行时，桌面右上角会出现一个收纳格，鼠标移到标题栏即可展开。若启用了登录自启，可在 Windows「任务计划程序 → 任务计划程序库」中找到以 `cleap (` 开头的任务并禁用。

如果旧版正在运行，安装前请从收纳格右键菜单退出旧版。可在 Windows「设置 → 应用 → 已安装的应用」中卸载 cleap。卸载会保留布局和已收纳的文件。

## 使用方法

- 将文件或文件夹从桌面或文件资源管理器拖入**收纳格**，就会移到收纳目录。可拖回桌面，或右击选择「移出收纳盒」。点击标题栏的 `+` 新建收纳格，拖动标题栏可移动，拖动边缘可调整大小。
- 右击收纳格标题栏，可显示主屏幕底部、左侧或右侧的**快捷栏**。拖入应用、文件或文件夹即可添加入口。单击打开，拖动排序，右击快捷栏可开启自动隐藏。
- 桌面上的「此电脑」「回收站」和「控制面板」可直接拖入收纳格，桌面图标会隐藏。拖回桌面或选择「移出收纳盒」即可恢复。拖入快捷栏会添加一个打开入口。

布局、快捷栏设置和收纳内容保存在 `%LOCALAPPDATA%\DesktopOrganizer`。备份时请包含其中的 `files/`，这里存放实际移入收纳格的文件和文件夹。

## 从源码构建

在 Windows 上准备 Rust 1.89 或更新版本、MSVC C++ 生成工具和 Windows SDK。构建安装包还需要 Inno Setup 6.7，并将 `ISCC.exe` 加入 PATH。在项目目录运行以下命令。

```powershell
$env:RUSTFLAGS = '-C target-feature=+crt-static'
cargo build --release --locked --target-dir target
ISCC.exe .\installer\cleap.iss
```

安装包生成在 `target\installer`，也可以直接双击 `target\release\cleap.exe` 运行。

## 参考

- 桌面窗口层级参考 [LucidDesk](https://github.com/Yuch3nE/luciddesk/blob/4115cd66da65134208cde5f8fd3c4fdef355685f/docs/development/pane-drag-order.md)。
- 快捷栏的悬停放大和布局参考 [Winstep Nexus](https://www.winstep.net/nexus.asp)。
