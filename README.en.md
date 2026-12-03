# Rust Explorer

A native Windows file manager built with **Rust and GPUI**, without a browser or WebView2 runtime.

[中文](README.md) · [Downloads](https://github.com/Mingcodeingmiao/rust-explorer/releases) · [Changelog](CHANGELOG.md) · [Known limitations](KNOWN_ISSUES.md)

Version **0.8.15** preserves selection on folder refresh, fixes the Notepad++ menu command and secondary-monitor window placement, and improves icon, thumbnail, and inactive-tab caching. [Release notes (Chinese)](docs/v0.8.15.md)

> [!WARNING]
> **Windows native context menus still have known issues and are not fully fixed.** Some Windows 10 environments may still show inconsistent light/dark styling for file menus. Behavior varies with Windows versions and installed Shell extensions. This is an incremental update, not a complete context-menu fix.

Run the standalone Windows x64 EXE directly, or extract the entire ZIP. Verify the download against `SHA256SUMS.txt`. If folder associations are enabled, restore the system default before moving the app and re-enabling them. [Download Rust Explorer](https://github.com/Mingcodeingmiao/rust-explorer/releases/latest) · [Recovery guide](docs/default-folder-browser.md)

## Features

- Tabs, breadcrumbs, navigation history and keyboard shortcuts.
- Eight views, adjustable columns, sorting, grouping, filters and marquee selection; an optional fixed-pool high-performance mode falls back to the traditional implementation for unsupported views.
- System Quick Access synchronization, resizable panes, and drive capacity views. Browse MTP devices such as Android phones, paste into internal storage, and create, rename, copy, move, or delete items. Copies and moves within the device use temporary space on the PC. [MTP release notes (Chinese)](docs/v0.8.2.md)
- Native clipboard/Shell operations, Windows OLE file drag and drop, and receipt-based undo/redo. MTP items are permanently deleted; removable drives are checked for a usable Recycle Bin first.
- Actual Windows Shell menus for files, folders, drives and backgrounds, including paste in the background menu and open-in-tab/window for folders.
- Optional full Windows Shell menus display registered third-party commands. Disable the preference to use application menus, or explicitly open the full system menu.
- Select **Check for updates** in Folder Options to download, verify, install, and restart when a new release is available. The previous executable is backed up before installation.
- Asynchronous image, video-frame, PDF, font and folder thumbnails; shortcut arrows and translucent hidden items.
- Light/dark/system themes, zoom, high-DPI icons and optional Everything integration.

Providers run in background queues or helpers with timeouts and fallbacks. Helper isolation is not a security sandbox. Without usable Everything integration, search explicitly falls back to current-folder name filtering.

## Build and run

Requires Windows 10/11 x64, stable Rust with the 2024 edition, Visual Studio C++ Build Tools and Windows SDK (`fxc.exe` for release shaders). MSVC is recommended.

```powershell
git clone https://github.com/Mingcodeingmiao/rust-explorer.git
cd rust-explorer
# Optional: download the official Everything SDK
.\scripts\bootstrap.ps1
.\scripts\build.ps1 -Release
.\dist\RustExplorer-windows-x64-native\rust-explorer.exe 'C:\'
```

For MSYS2 UCRT64, install `stable-x86_64-pc-windows-gnu` and use `scripts/build.ps1 -Gnu -Release`; the default GCC location is `C:\msys64\ucrt64\bin`. Review GNU runtime licenses before redistribution.

Download and extract the entire ZIP from Releases. Builds are currently unsigned; compare the published checksum. Settings and caches live in `%LOCALAPPDATA%\RustExplorer`. Everything requires an installed usable client and is optional.

## Development

Run `scripts/check.ps1` for formatting, core library tests and desktop compilation checks. `scripts/package.ps1` packages the most recent build without building or testing it. Use disposable files for operation tests.

See [CONTRIBUTING.md](CONTRIBUTING.md), [SECURITY.md](SECURITY.md), [CODE_OF_CONDUCT.md](CODE_OF_CONDUCT.md) and the [0.6.2 validation report](docs/audit-0.6.2.md). Some technical notes are currently in Chinese.

## License

[Apache-2.0](LICENSE), with attribution in [NOTICE](NOTICE) and [THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md). Windows icons load from the user's system at runtime; extracted system artwork and DLLs are not committed. The app icon is original AI-assisted artwork with retained creation notes. This independent project is not affiliated with Microsoft or the Rust Foundation.
