# Rust Explorer

[![Windows CI](https://github.com/Mingcodeingmiao/rust-explorer/actions/workflows/ci.yml/badge.svg)](https://github.com/Mingcodeingmiao/rust-explorer/actions/workflows/ci.yml)
[![Apache-2.0](https://img.shields.io/badge/license-Apache--2.0-blue.svg)](LICENSE)

<img src="resources/app-icon/rust-explorer-128.png" width="80" height="80" alt="Rust Explorer">


**A native Windows file manager built with Rust and GPUI, with Windows File Explorer as its reference.**

Open both apps side by side and compare the everyday workflows. Navigate with breadcrumbs and tabs, press F2 to rename an item, drag files between windows, and access Windows Shell commands from the context menu.

Rust Explorer also adds tools of its own. Measure folder sizes to see what takes up space, find files with Everything, or open a terminal in the current directory. GPUI renders the desktop interface without requiring WebView2.

[Download for Windows x64](https://github.com/Mingcodeingmiao/rust-explorer/releases/latest) · [0.9.5 release notes (Chinese)](docs/v0.9.5.md) · [简体中文](README.md)

## Screenshots

**Dark theme · Details and preview pane**

![Example project folder in dark theme with Quick Access and a Markdown preview](docs/screenshot-dark.png)

**Light theme · Large icons**

![Example folders and files in the light theme Large icons view](docs/screenshot-light.png)

## Install and update

- Run the standalone EXE, or extract the entire ZIP and run `rust-explorer.exe`. Administrator access is usually unnecessary.
- Release binaries are currently unsigned. Use `Get-FileHash <downloaded-file> -Algorithm SHA256` and compare its output with `SHA256SUMS.txt` on the release page.
- Open **Folder Options → Language and Updates → Check for updates**. The app verifies the downloaded ZIP, backs up the existing executable, and restarts after applying the update.
- Settings and the image cache are stored in `%LOCALAPPDATA%\RustExplorer`.

## Features

| Feature | What you can do |
| --- | --- |
| Browse and organize | Use tabs, Quick Access, address breadcrumbs, eight views, sorting, grouping, filters, and folder size calculations |
| Work with files | Copy, move, rename, and recycle files. Undo or redo supported operations and drag local files between Rust Explorer and Windows Explorer |
| Open context menus | Use the app menu or the full Windows Shell menu. Open folders in Terminal from the app menu |
| Find and preview | Search with Everything when available, or search the current folder and its subfolders. View thumbnails for images, videos, PDFs, fonts, and folders |
| Browse devices and customize | Browse drives and MTP devices. Choose light, dark, or system themes and use the app in English, Simplified Chinese, Japanese, or Korean |

[Keyboard shortcuts](docs/explorer-shortcuts.md) · [MTP limitations](docs/v0.8.2.md) · [Changelog](CHANGELOG.md)

## Known limitations

- **Default folder handling is still incomplete.** Some apps may open Windows Explorer or fail to highlight the target when you choose **Show in folder**. Restore your original associations under **Folder Options → Advanced**, including before moving the executable. [Setup and recovery guide](docs/default-folder-browser.md)
- The full Windows menu depends on Windows and registered Shell extensions. Third-party extensions can delay menu loading, and Windows 10 styling may vary. You can switch back to the app menu in Folder Options. [Known issues](KNOWN_ISSUES.md)

## Build from source

Use Windows 10/11 x64, stable Rust, Visual Studio C++ Build Tools, and the Windows SDK. Release builds use the SDK's `fxc.exe`.

```powershell
git clone https://github.com/Mingcodeingmiao/rust-explorer.git
Set-Location rust-explorer
.\scripts\build.ps1 -Release
.\scripts\check.ps1
.\scripts\package.ps1 -StandaloneExe
```

Run `.\scripts\bootstrap.ps1` first if you need the Everything SDK. The packaging script uses existing build outputs. [Contributing guide](CONTRIBUTING.md)

## Contribute

Use [GitHub Issues](https://github.com/Mingcodeingmiao/rust-explorer/issues) to share ideas or report problems. Include the app version, Windows version, DPI, view mode, and reproduction steps. Remove personal paths from screenshots.

Licensed under [Apache-2.0](LICENSE). See [NOTICE](NOTICE) and [THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md) for third-party licenses and credits. [Report a security issue](SECURITY.md)
