# Rust Explorer

[![Windows CI](https://github.com/Mingcodeingmiao/rust-explorer/actions/workflows/ci.yml/badge.svg)](https://github.com/Mingcodeingmiao/rust-explorer/actions/workflows/ci.yml)
[![Apache-2.0](https://img.shields.io/badge/license-Apache--2.0-blue.svg)](LICENSE)

<img src="resources/app-icon/rust-explorer-128.png" width="80" height="80" alt="Rust Explorer">

**以 Windows 资源管理器为参照，用 Rust 和 GPUI 实现的原生文件管理器。**

我们把 Windows 资源管理器作为一对一的操作参照。从地址栏的面包屑、标签页切换，到选中文件后按 F2 重命名、拖到另一个窗口、通过右键调用 Shell 命令，每一项都可以放在两个窗口里对照体验。

Rust Explorer 也提供自己的工具。用「统计大小」找出占用空间的目录，用 Everything 快速定位文件，也可以从当前目录直接打开终端。桌面界面由 GPUI 渲染，无需 WebView2。

[下载 Windows x64](https://github.com/Mingcodeingmiao/rust-explorer/releases/latest) · [0.9.3 发行说明](docs/v0.9.3.md) · [English](README.en.md)

## 界面预览

**深色主题 · 详细信息与预览窗格**

![深色主题下的示例项目文件夹，左侧为快速访问，右侧显示 Markdown 文件预览](docs/screenshot-dark.png)

**浅色主题 · 大图标视图**

![浅色主题下的示例文件夹和文件大图标](docs/screenshot-light.png)

## 下载与更新

- **EXE** 可直接运行。**ZIP** 请完整解压后运行其中的 `rust-explorer.exe`。通常无需管理员权限。
- 发布文件目前未签名。可使用 `Get-FileHash <下载文件> -Algorithm SHA256` 并与发行页的 `SHA256SUMS.txt` 比对。
- 在「文件夹选项 → 语言与更新」选择「检查更新」。程序会下载并校验 ZIP、备份旧版、替换程序并重启。
- 配置和图像缓存位于 `%LOCALAPPDATA%\RustExplorer`。

## 主要功能

| 功能 | 用途 |
| --- | --- |
| 浏览与整理 | 多标签、快速访问、面包屑地址栏、八种查看方式、排序、分组、筛选和文件夹大小统计 |
| 文件操作 | 复制、移动、重命名、回收站，以及部分操作的撤销和重做。可与 Windows 资源管理器拖放本地文件 |
| 右键菜单 | 可切换应用菜单和 Windows 完整系统菜单。应用菜单支持在终端中打开文件夹 |
| 搜索与预览 | 可使用 Everything 加速搜索。不可用时搜索当前目录及子目录。支持图片、视频、PDF、字体和文件夹缩略图 |
| 设备与界面 | 浏览驱动器和 MTP 设备。支持浅色、深色和系统主题，以及简体中文、英语、日语和韩语 |

[快捷键](docs/explorer-shortcuts.md) · [MTP 使用限制](docs/v0.8.2.md) · [更新记录](CHANGELOG.md)

## 已知限制

- **默认文件夹功能仍未完善。** 部分应用的「在文件夹中显示」仍可能打开系统资源管理器，或无法高亮目标文件。在「文件夹选项 → 高级」可以恢复原关联。移动程序路径前也请先恢复原关联。[设置与恢复说明](docs/default-folder-browser.md)
- 完整系统菜单依赖 Windows 和已注册的 Shell 扩展。第三方扩展可能让菜单变慢，Windows 10 上也可能出现主题差异。可在文件夹选项中切回应用菜单。[已知问题](KNOWN_ISSUES.md)

## 从源码构建

需要 Windows 10/11 x64、Rust stable、Visual Studio C++ Build Tools 和 Windows SDK。Release 构建会使用 SDK 中的 `fxc.exe`。

```powershell
git clone https://github.com/Mingcodeingmiao/rust-explorer.git
Set-Location rust-explorer
.\scripts\build.ps1 -Release
.\scripts\check.ps1
.\scripts\package.ps1 -StandaloneExe
```

如果需要 Everything SDK，可先运行 `.\scripts\bootstrap.ps1`。打包脚本使用已有构建产物。[贡献指南](CONTRIBUTING.md)

## 参与贡献

欢迎在 [Issues](https://github.com/Mingcodeingmiao/rust-explorer/issues) 提交建议或报告问题。报告时请附上程序版本、Windows 版本、DPI、查看方式和复现步骤，截图请隐藏个人路径。

项目使用 [Apache-2.0](LICENSE) 许可证。第三方组件的许可和署名见 [NOTICE](NOTICE) 与 [THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md)。[安全问题报告](SECURITY.md)
