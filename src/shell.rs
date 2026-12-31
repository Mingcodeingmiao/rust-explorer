use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use std::{
    cell::RefCell,
    mem::size_of,
    path::{Path, PathBuf},
    ptr,
};
use windows::{
    Win32::{
        Foundation::*,
        System::{Com::*, DataExchange::*, Memory::*, Ole::*},
        UI::{Shell::*, WindowsAndMessaging::*},
    },
    core::{BOOL, HRESULT, Interface, PCSTR, PCWSTR, Ref, implement, w},
};
#[path = "mtp_transfer.rs"]
mod mtp_transfer;
#[path = "namespace_rename.rs"]
mod namespace_rename;
#[path = "native_menu.rs"]
mod native_menu;
#[path = "sharing_native.rs"]
mod sharing_native;

// COM registers one filter per process. Limit its decision to the threads
// building or tracking a context menu. Other Explorer processes are unaffected.
thread_local! {
    static FILTER_MENU_ACTIVATIONS: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

#[implement(IActivationFilter)]
struct MenuActivationFilter;

impl IActivationFilter_Impl for MenuActivationFilter_Impl {
    fn HandleActivation(
        &self,
        _: u32,
        class: *const windows::core::GUID,
    ) -> windows::core::Result<windows::core::GUID> {
        // YunShellExtV164.dll, verified blocking the native menu enumeration.
        const YUN_SHELL_EXT: windows::core::GUID =
            windows::core::GUID::from_u128(0x6d85624f_305a_491d_8848_c1927aa0d790);
        if FILTER_MENU_ACTIVATIONS.with(std::cell::Cell::get)
            && !class.is_null()
            && unsafe { *class == YUN_SHELL_EXT }
        {
            return Err(E_ACCESSDENIED.into());
        }
        // Pass the requested class through unchanged; never substitute GUID_NULL.
        Ok(if class.is_null() {
            windows::core::GUID::zeroed()
        } else {
            unsafe { *class }
        })
    }
}

struct MenuActivationScope(bool);

impl MenuActivationScope {
    fn enter() -> Result<Self> {
        static REGISTERED: std::sync::OnceLock<windows::core::Result<()>> =
            std::sync::OnceLock::new();
        REGISTERED
            .get_or_init(|| {
                let filter: IActivationFilter = MenuActivationFilter.into();
                unsafe { CoRegisterActivationFilter(&filter)? };
                // COM holds the pointer for the lifetime of this process.
                std::mem::forget(filter);
                Ok(())
            })
            .clone()
            .context("Could not register the native menu extension filter")?;
        Ok(Self(
            FILTER_MENU_ACTIVATIONS.with(|active| active.replace(true)),
        ))
    }
}

impl Drop for MenuActivationScope {
    fn drop(&mut self) {
        FILTER_MENU_ACTIVATIONS.with(|active| active.set(self.0));
    }
}

/// Resolve portable-device PIDL paths as well as ordinary parsing names.
fn is_folder(path: &Path) -> bool {
    if crate::shell_folder::is_shell_path(path) {
        crate::shell_folder::is_folder(path)
    } else {
        path.is_dir()
    }
}
fn item(path: &Path) -> Result<IShellItem> {
    if crate::shell_folder::is_shell_path(path) {
        crate::shell_folder::item(path)
    } else {
        unsafe {
            SHCreateItemFromParsingName(PCWSTR(wide(path).as_ptr()), None).map_err(Into::into)
        }
    }
}
fn wide(value: impl AsRef<std::ffi::OsStr>) -> Vec<u16> {
    use std::os::windows::ffi::OsStrExt;
    value
        .as_ref()
        .encode_wide()
        .map(|v| if v == b'/' as u16 { b'\\' as u16 } else { v })
        .chain(Some(0))
        .collect()
}
struct Com;
#[derive(Clone, Default)]
pub struct OperationControl {
    stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
    force: std::sync::Arc<std::sync::atomic::AtomicBool>,
}
impl OperationControl {
    pub fn stop(&self, force: bool) {
        self.stop.store(true, std::sync::atomic::Ordering::Relaxed);
        if force {
            self.force.store(true, std::sync::atomic::Ordering::Relaxed);
        }
    }
    pub fn stopping(&self) -> bool {
        self.stop.load(std::sync::atomic::Ordering::Relaxed)
    }
}
thread_local! {
    static OPERATION_CONTROL: RefCell<Option<OperationControl>> = const { RefCell::new(None) };
}
/// Set by the helper's watchdog thread when the parent signals Stop through the
/// named event. The progress sink polls this flag while the Shell is inside
/// `PerformOperations`; posting WM_CLOSE alone misses operations that never
/// display a progress window.
static STOP_REQUESTED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
pub(crate) fn stop_requested() -> bool {
    STOP_REQUESTED.load(std::sync::atomic::Ordering::Relaxed)
}
/// `--shell-stdin <event>`: wake when the parent asks this one-shot helper to
/// stop, even while the Shell operation owns the STA thread.
pub fn watch_stop_event(name: &str) {
    use windows::Win32::System::Threading::{
        INFINITE, OpenEventW, SYNCHRONIZATION_ACCESS_RIGHTS, WaitForSingleObject,
    };
    let name = wide(name);
    let Ok(event) = (unsafe {
        OpenEventW(
            SYNCHRONIZATION_ACCESS_RIGHTS(0x0010_0000),
            false,
            PCWSTR(name.as_ptr()),
        )
    }) else {
        return;
    };
    // HANDLE is a raw pointer and therefore not Send; the watch thread owns it
    // exclusively until it closes the handle.
    let raw = event.0 as isize;
    std::thread::spawn(move || {
        let event = HANDLE(raw as *mut _);
        unsafe {
            let _ = WaitForSingleObject(event, INFINITE);
            let _ = CloseHandle(event);
        }
        STOP_REQUESTED.store(true, std::sync::atomic::Ordering::Relaxed);
    });
}
/// Cooperative cancellation for `IFileOperation`. Returning
/// `COPYENGINE_E_USER_CANCELLED` from any sink callback aborts the queued
/// operation without killing the helper process mid-write.
#[implement(IFileOperationProgressSink)]
struct CancelSink;
impl CancelSink_Impl {
    fn check(&self) -> windows::core::Result<()> {
        if stop_requested() {
            Err(windows::core::Error::from_hresult(
                COPYENGINE_E_USER_CANCELLED,
            ))
        } else {
            Ok(())
        }
    }
}
#[allow(non_snake_case)]
impl IFileOperationProgressSink_Impl for CancelSink_Impl {
    fn StartOperations(&self) -> windows::core::Result<()> {
        self.check()
    }
    fn FinishOperations(&self, _: HRESULT) -> windows::core::Result<()> {
        Ok(())
    }
    fn PreRenameItem(
        &self,
        _: u32,
        _: Ref<'_, IShellItem>,
        _: &PCWSTR,
    ) -> windows::core::Result<()> {
        self.check()
    }
    fn PostRenameItem(
        &self,
        _: u32,
        _: Ref<'_, IShellItem>,
        _: &PCWSTR,
        _: HRESULT,
        _: Ref<'_, IShellItem>,
    ) -> windows::core::Result<()> {
        self.check()
    }
    fn PreMoveItem(
        &self,
        _: u32,
        _: Ref<'_, IShellItem>,
        _: Ref<'_, IShellItem>,
        _: &PCWSTR,
    ) -> windows::core::Result<()> {
        self.check()
    }
    fn PostMoveItem(
        &self,
        _: u32,
        _: Ref<'_, IShellItem>,
        _: Ref<'_, IShellItem>,
        _: &PCWSTR,
        _: HRESULT,
        _: Ref<'_, IShellItem>,
    ) -> windows::core::Result<()> {
        self.check()
    }
    fn PreCopyItem(
        &self,
        _: u32,
        _: Ref<'_, IShellItem>,
        _: Ref<'_, IShellItem>,
        _: &PCWSTR,
    ) -> windows::core::Result<()> {
        self.check()
    }
    fn PostCopyItem(
        &self,
        _: u32,
        _: Ref<'_, IShellItem>,
        _: Ref<'_, IShellItem>,
        _: &PCWSTR,
        _: HRESULT,
        _: Ref<'_, IShellItem>,
    ) -> windows::core::Result<()> {
        self.check()
    }
    fn PreDeleteItem(&self, _: u32, _: Ref<'_, IShellItem>) -> windows::core::Result<()> {
        self.check()
    }
    fn PostDeleteItem(
        &self,
        _: u32,
        _: Ref<'_, IShellItem>,
        _: HRESULT,
        _: Ref<'_, IShellItem>,
    ) -> windows::core::Result<()> {
        self.check()
    }
    fn PreNewItem(&self, _: u32, _: Ref<'_, IShellItem>, _: &PCWSTR) -> windows::core::Result<()> {
        self.check()
    }
    fn PostNewItem(
        &self,
        _: u32,
        _: Ref<'_, IShellItem>,
        _: &PCWSTR,
        _: &PCWSTR,
        _: u32,
        _: HRESULT,
        _: Ref<'_, IShellItem>,
    ) -> windows::core::Result<()> {
        self.check()
    }
    fn UpdateProgress(&self, _: u32, _: u32) -> windows::core::Result<()> {
        // The copy engine calls this while a large folder is being processed;
        // it is the only callback that can interrupt that inner loop.
        self.check()
    }
    fn ResetTimer(&self) -> windows::core::Result<()> {
        self.check()
    }
    fn PauseTimer(&self) -> windows::core::Result<()> {
        self.check()
    }
    fn ResumeTimer(&self) -> windows::core::Result<()> {
        self.check()
    }
}
/// Keeps the cancel sink advised for the whole lifetime of an operation.
pub(crate) struct Cancellation {
    op: IFileOperation,
    cookie: u32,
}
pub(crate) fn attach_cancellation(op: &IFileOperation) -> Result<Cancellation> {
    let sink: IFileOperationProgressSink = CancelSink.into();
    let cookie = unsafe { op.Advise(&sink)? };
    Ok(Cancellation {
        op: op.clone(),
        cookie,
    })
}
impl Drop for Cancellation {
    fn drop(&mut self) {
        unsafe {
            let _ = self.op.Unadvise(self.cookie);
        }
    }
}
/// ⚠️ 警告（WARNING，勿回退）：**右键菜单绝对不要走"一次性 helper + 可取消"的请求路径**。
///
/// 菜单必须保留 `owner`（应用窗口）并留在**应用进程内**构建、显示（见
/// [`execute_menu_in_process`]）。一旦把菜单请求送去 `execute_one_shot`：
///
/// * 每次右键都会新起一个 `rust-explorer.exe` 子进程，并在其中**冷启动**重新加载
///   全部 Shell 扩展——实测首次 **≈250 ms，本机扩展多时可达 1 秒**；而进程内热路径
///   只要 **40–80 ms**。
/// * 菜单是"用户点一下就关"的交互，本来就不需要 `OperationControl` 的取消能力；
///   取消语义只对删除/复制/格式化这类长操作有意义。
/// * 菜单的 `owner` 一定不能在这里被清零（`*owner = 0`）。`owner = Some(hwnd)` 时
///   `execute_output` 才会走 [`execute_menu_in_process`]，否则会退回 helper，菜单
///   还会重新出现"被系统瞬间取消 / 抢激活 / 任务栏变灰"等 0.7.5 已修好的问题。
///
/// 历史教训：0.7.6 之后的一次"系统操作可取消"改动曾把菜单也并入 one-shot，导致右键
/// 菜单从 40–80 ms 退化到接近 1 秒。请勿再次合并这两类请求。
pub fn execute_controlled(
    request: Request,
    control: OperationControl,
    menu_dismissal: Option<MenuDismissal>,
) -> Result<String> {
    // Menus stay on the in-process path added in 0.7.5 (see the warning above).
    if is_menu_request(&request) {
        if cfg!(feature = "desktop") {
            debug_assert!(
                menu_owner(&request).is_some(),
                "菜单请求必须携带 owner 才能在应用进程内显示；\
                 若这里失败，说明有人又把 owner 清零或漏传了（会让右键菜单退化到 ~1s）"
            );
        }
        menu_trace("menu: in-process (cancellable operations keep their helper)");
        return execute_output_with_menu(request, menu_dismissal);
    }
    // Every other user-facing Shell operation is killable without terminating a GUI
    // thread. A helper owns its popup; never create cross-process child windows.
    OPERATION_CONTROL.with(|slot| *slot.borrow_mut() = Some(control));
    struct Reset;
    impl Drop for Reset {
        fn drop(&mut self) {
            OPERATION_CONTROL.with(|slot| *slot.borrow_mut() = None);
        }
    }
    let _reset = Reset;
    execute_one_shot(request)
}
pub fn operation_label(request: &Request) -> String {
    let name = match request {
        Request::NewFolder { .. } => "新建文件夹",
        Request::Menu { .. } | Request::ThemedMenu { .. } | Request::ComputerMenu { .. } => {
            "系统右键菜单"
        }
        Request::Properties { .. } | Request::PropertiesMany { .. } => "属性",
        Request::Delete { .. } => "移到回收站",
        Request::PermanentDelete { .. } => "永久删除",
        Request::Rename { .. } => "重命名",
        Request::RecordCreated { .. } => "记录新建项目",
        Request::Share { .. } | Request::AdvancedShare { .. } | Request::SharingAccess { .. } => {
            "共享设置"
        }
        Request::InvokeVerb { verb, .. } if verb.eq_ignore_ascii_case("format") => "打开格式化窗口",
        Request::InvokeVerb { verb, .. } => return format!("系统命令：{verb}"),
        Request::InvokeRegistered { menu_path, .. } => return menu_path.join(" > "),
        _ => "系统操作",
    };
    name.into()
}

unsafe fn close_process_windows(pid: u32) {
    unsafe extern "system" fn close(hwnd: HWND, param: LPARAM) -> BOOL {
        let mut current = hwnd;
        for _ in 0..16 {
            let mut pid = 0;
            unsafe {
                GetWindowThreadProcessId(current, Some(&mut pid));
            }
            if pid == param.0 as u32 {
                // Some Windows dialogs are hosted by dllhost but owned by the
                // helper's window. Request cancellation there too; do not kill
                // a shared system host process.
                unsafe {
                    let _ = PostMessageW(Some(hwnd), WM_CLOSE, WPARAM(0), LPARAM(0));
                }
                break;
            }
            let Ok(owner) = (unsafe { GetWindow(current, GW_OWNER) }) else {
                break;
            };
            if owner.is_invalid() || owner == current {
                break;
            }
            current = owner;
        }
        BOOL(1)
    }
    unsafe {
        let _ = EnumWindows(Some(close), LPARAM(pid as isize));
    }
}
impl Com {
    fn new() -> Result<Self> {
        unsafe {
            OleInitialize(None)?;
        }
        Ok(Self)
    }
}
impl Drop for Com {
    fn drop(&mut self) {
        unsafe { OleUninitialize() }
    }
}

#[derive(Serialize, Deserialize, Clone, Copy, Default, Debug, PartialEq, Eq)]
pub enum TransferMode {
    #[default]
    Auto,
    Copy,
    Move,
    Link,
}
#[derive(Serialize, Deserialize, Clone)]
pub enum Request {
    NewFolder {
        folder: PathBuf,
    },
    EmptyRecycleBin,
    History {
        transaction: crate::file_history::Transaction,
    },
    RecordCreated {
        path: PathBuf,
        #[serde(default)]
        expected: Option<crate::file_history::Fingerprint>,
    },
    QuickAccessPin {
        path: PathBuf,
        pinned: bool,
    },
    VolumeLabel {
        path: PathBuf,
    },
    RenameVolume {
        path: PathBuf,
        label: String,
    },
    FontPreview {
        path: PathBuf,
    },
    SystemProperties,
    Transfer {
        paths: Vec<PathBuf>,
        destination: PathBuf,
        copy_only: bool,
        #[serde(default)]
        mode: TransferMode,
    },
    Share {
        paths: Vec<PathBuf>,
    },
    /// Opens the classic Sharing property page (Advanced Sharing).
    AdvancedShare {
        path: PathBuf,
    },
    Shortcut {
        target: PathBuf,
        destination: PathBuf,
    },
    Open {
        path: PathBuf,
    },
    Properties {
        path: PathBuf,
    },
    PropertiesMany {
        paths: Vec<PathBuf>,
    },
    Menu {
        paths: Vec<PathBuf>,
        folder: PathBuf,
        x: i32,
        y: i32,
    },
    /// Real Shell item/drive menu; app-owned background view commands remain.
    ThemedMenu {
        paths: Vec<PathBuf>,
        folder: PathBuf,
        x: i32,
        y: i32,
        dark: bool,
        view: u8,
        sort: String,
        descending: bool,
        group: String,
        #[serde(default)]
        group_descending: bool,
        #[serde(default)]
        undo: bool,
        #[serde(default)]
        redo: bool,
        #[serde(default)]
        can_paste: bool,
        /// The single selected folder is currently pinned to Windows Quick Access,
        /// so the Shell's `pintohome` entry must act as an unpin.
        #[serde(default)]
        quick_access_pinned: bool,
        /// HWND of the application window that owns the menu. When non-zero the
        /// menu is shown inside the application process, so the app itself stays
        /// the active process instead of a helper stealing activation.
        #[serde(default)]
        owner: u64,
    },
    SharingAccess {
        path: PathBuf,
        #[serde(default)]
        remove: bool,
    },
    InspectSharing {
        path: PathBuf,
    },
    ComputerMenu {
        x: i32,
        y: i32,
        dark: bool,
        expanded: bool,
        #[serde(default)]
        owner: u64,
    },
    AddNetworkLocation,
    /// Invoke one Shell verb through the Shell's own command (helper process).
    /// Used for verbs that show a modal dialog and block until it closes.
    InvokeVerb {
        paths: Vec<PathBuf>,
        verb: String,
    },
    InvokeRegistered {
        paths: Vec<PathBuf>,
        folder: PathBuf,
        menu_path: Vec<String>,
        /// Position of each selected level among sibling items that share the
        /// same visible title. 7-Zip exposes two "打开压缩包" entries (direct
        /// open and the open-with-type cascade); titles alone cannot tell the
        /// rebuilt menu which one the user clicked.
        #[serde(default)]
        menu_ordinals: Vec<u32>,
        /// Canonical command verb (`GetCommandString`) of the selected leaf.
        /// It is the extension's own stable name and disambiguates equal titles
        /// across processes better than a temporary command id.
        #[serde(default)]
        menu_verb: String,
        /// The selected menu was the Shell's "This PC" item menu, not an
        /// ordinary file/folder menu. Rebuilding it as a folder background menu
        /// loses provider commands such as "管理".
        #[serde(default)]
        computer: bool,
    },
    RenameComputer {
        dark: bool,
        /// Collected by the inline editor; `None` falls back to the native prompt.
        #[serde(default)]
        name: Option<String>,
    },
    ComputerName,
    /// Read-only inventory; never display or invoke a Shell command.
    InspectMenu {
        paths: Vec<PathBuf>,
        folder: PathBuf,
        #[serde(default)]
        computer: bool,
        #[serde(default)]
        host_commands: bool,
    },
    Copy {
        paths: Vec<PathBuf>,
        destination: PathBuf,
        moving: bool,
    },
    Delete {
        paths: Vec<PathBuf>,
    },
    /// Separate from recycle deletion: callers must display an explicit
    /// irreversible-operation confirmation before dispatching this request.
    PermanentDelete {
        paths: Vec<PathBuf>,
    },
    Rename {
        path: PathBuf,
        name: String,
    },
}
pub fn execute(request: Request) -> Result<()> {
    execute_output(request).map(|_| ())
}
pub const MAX_REQUEST_BYTES: usize = 32 * 1024 * 1024;
pub fn read_request(input: impl std::io::Read) -> Result<Request> {
    use std::io::Read;
    let mut bytes = Vec::new();
    input
        .take(MAX_REQUEST_BYTES as u64 + 1)
        .read_to_end(&mut bytes)?;
    anyhow::ensure!(
        bytes.len() <= MAX_REQUEST_BYTES,
        "系统操作请求超过 32 MiB，未执行操作"
    );
    Ok(serde_json::from_slice(&bytes)?)
}
fn read_bounded(mut input: impl std::io::Read, limit: usize) -> Result<Vec<u8>> {
    use std::io::Read;
    let mut bytes = Vec::new();
    (&mut input)
        .take(limit as u64 + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() > limit {
        // Drain instead of abandoning a full pipe while the parent waits: a
        // helper must never block indefinitely trying to finish its response.
        std::io::copy(&mut input, &mut std::io::sink())?;
        bail!("系统操作响应超过内存限制");
    }
    Ok(bytes)
}
/// Context menus are answered by a persistent STA helper. A cold
/// `QueryContextMenu` costs ~250 ms because every registered Shell extension has
/// to be loaded into a fresh process; the same call costs ~44 ms once they are
/// warm. Every other request keeps the isolated one-shot helper so a misbehaving
/// extension can never outlive a single operation.
static MENU_HOST: std::sync::Mutex<Option<MenuHost>> = std::sync::Mutex::new(None);
/// True while a native menu request is in flight. The hover card is a topmost
/// window; it must not be created or shown while a menu is on screen.
static MENU_ACTIVE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
#[derive(Clone, Default)]
pub struct MenuDismissal(std::sync::Arc<std::sync::Mutex<MenuDismissalState>>);

#[derive(Default)]
struct MenuDismissalState {
    dismissed: bool,
    abandoned: bool,
    tracking_started: bool,
    popup_owner: Option<isize>,
}

thread_local! {
    static MENU_DISMISSAL: RefCell<Option<MenuDismissal>> = const { RefCell::new(None) };
}

impl MenuDismissal {
    pub fn is_same(&self, other: &Self) -> bool {
        std::sync::Arc::ptr_eq(&self.0, &other.0)
    }

    /// Stop waiting for extension enumeration. The STA still owns its COM
    /// objects and may finish later; no second native menu starts in parallel.
    pub fn abandon_preparation(&self) -> bool {
        let mut state = self.0.lock().unwrap();
        if state.tracking_started {
            return false;
        }
        state.dismissed = true;
        state.abandoned = true;
        true
    }

    pub fn abandoned(&self) -> bool {
        self.0.lock().unwrap().abandoned
    }

    pub fn dismiss(&self) {
        let mut state = self.0.lock().unwrap();
        state.dismissed = true;
        // EndMenu belongs to the thread tracking the popup.
        if let Some(owner) = state.popup_owner {
            let _ = unsafe {
                PostMessageW(
                    Some(HWND(owner as *mut _)),
                    WM_CANCELMODE,
                    WPARAM(0),
                    LPARAM(0),
                )
            };
        }
    }

    fn begin_tracking(&self, owner: HWND) -> bool {
        let mut state = self.0.lock().unwrap();
        if state.dismissed {
            return false;
        }
        state.tracking_started = true;
        state.popup_owner = Some(owner.0 as isize);
        true
    }
}
pub fn menu_active() -> bool {
    MENU_ACTIVE.load(std::sync::atomic::Ordering::Relaxed)
}
const MENU_HOST_DONE: &str = "@@done";
const MENU_HOST_ERROR: &str = "@@err:";

struct MenuHost {
    child: std::process::Child,
    input: std::process::ChildStdin,
    replies: std::sync::mpsc::Receiver<String>,
}
impl MenuHost {
    fn start() -> Result<Self> {
        use std::{io::BufRead, os::windows::process::CommandExt, process::Stdio};
        let mut child = std::process::Command::new(std::env::current_exe()?)
            .arg("--shell-server")
            .arg(std::process::id().to_string())
            .creation_flags(0x08000000)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()?;
        let input = child.stdin.take().context("菜单宿主输入不可用")?;
        let stdout = child.stdout.take().context("菜单宿主输出不可用")?;
        let (sender, replies) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            for line in std::io::BufReader::new(stdout).lines() {
                let Ok(line) = line else { break };
                if sender.send(line).is_err() {
                    break;
                }
            }
        });
        Ok(Self {
            child,
            input,
            replies,
        })
    }
    fn send(&mut self, payload: &str) -> Result<()> {
        use std::io::Write;
        writeln!(self.input, "{payload}")?;
        self.input.flush()?;
        Ok(())
    }
    /// Collect one response frame: everything up to the `@@done` marker.
    fn response(&mut self) -> Result<HostFrame> {
        self.response_within(None)
    }
    /// `Failed` means the host answered but refused the request: the process is
    /// healthy, so the caller must not treat it as a crash and rebuild the menu.
    fn response_within(&mut self, limit: Option<std::time::Duration>) -> Result<HostFrame> {
        let mut collected = String::new();
        loop {
            let line = match limit {
                Some(limit) => self
                    .replies
                    .recv_timeout(limit)
                    .map_err(|error| anyhow::anyhow!("菜单宿主无响应：{error}"))?,
                None => self
                    .replies
                    .recv()
                    .map_err(|_| anyhow::anyhow!("菜单宿主已退出"))?,
            };
            if line == MENU_HOST_DONE {
                return Ok(HostFrame::Done(collected.trim().to_string()));
            }
            if let Some(message) = line.strip_prefix(MENU_HOST_ERROR) {
                return Ok(HostFrame::Failed(message.to_string()));
            }
            if !line.is_empty() {
                if !collected.is_empty() {
                    collected.push('\n');
                }
                collected.push_str(&line);
            }
        }
    }
}
impl Drop for MenuHost {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}
fn is_menu_request(request: &Request) -> bool {
    matches!(
        request,
        Request::Menu { .. }
            | Request::ThemedMenu { .. }
            | Request::ComputerMenu { .. }
            // Read-only enumeration, also used to warm the host at startup.
            | Request::InspectMenu { .. }
    )
}
/// One response frame from the menu host.
enum HostFrame {
    Done(String),
    Failed(String),
}
/// Append a line to `%TEMP%\rust-explorer-menu.log` when
/// `RUST_EXPLORER_MENU_TRACE` is set. Diagnostics only, off by default.
pub fn menu_trace(message: impl std::fmt::Display) {
    if std::env::var_os("RUST_EXPLORER_MENU_TRACE").is_none() {
        return;
    }
    use std::io::Write;
    static START: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();
    let start = START.get_or_init(std::time::Instant::now);
    let path = std::env::temp_dir().join("rust-explorer-menu.log");
    if let Ok(mut file) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
    {
        let _ = writeln!(
            file,
            "[{} +{:>6}ms] {}",
            std::process::id(),
            start.elapsed().as_millis(),
            message
        );
    }
}
/// Load the Shell's context-menu handlers before the first right-click. A cold
/// `QueryContextMenu` costs ~250 ms, so warming at startup keeps the first menu
/// as fast as the ones after it.
pub fn prewarm_menu_host() {
    let Ok(mut guard) = MENU_HOST.lock() else {
        return;
    };
    if guard.is_none() {
        *guard = MenuHost::start().ok();
    }
    let Some(active) = guard.as_mut() else {
        return;
    };
    menu_trace("prewarm: begin");
    let warmup = r#"{"InspectMenu":{"paths":[],"folder":"C:\\Windows","computer":false,"host_commands":false}}"#;
    let warmed = active.send(warmup).is_ok()
        && matches!(
            active.response_within(Some(std::time::Duration::from_secs(15))),
            Ok(HostFrame::Done(_))
        );
    if warmed {
        menu_trace("prewarm: done");
    } else {
        menu_trace("prewarm: failed, host dropped");
        *guard = None;
    }
}
/// Load the Shell's context-menu handlers into this process before the first
/// right-click. The first `QueryContextMenu` on a cold process loads every
/// registered shell extension (≈250 ms–1 s on machines with many of them); the
/// menu window itself is built in-process, so warming has to happen here rather
/// than in a helper process.
pub fn prewarm_in_process_menu() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        std::thread::Builder::new()
            .name("shell-menu-prewarm".into())
            .spawn(|| {
                let started = std::time::Instant::now();
                let exe = std::env::current_exe().ok();
                let folder = exe
                    .as_ref()
                    .and_then(|exe| exe.parent().map(Path::to_path_buf))
                    .unwrap_or_else(std::env::temp_dir);
                // A selected file warms the file-type handlers, the folder itself
                // warms the background menu; both share the same extension modules.
                let warmups: Vec<(Vec<PathBuf>, PathBuf)> = exe
                    .map(|exe| vec![(vec![exe], folder.clone()), (Vec::new(), folder.clone())])
                    .unwrap_or_else(|| vec![(Vec::new(), folder.clone())]);
                for (paths, folder) in warmups {
                    let result = on_menu_sta(move || {
                        context_menu_options(
                            &paths,
                            &folder,
                            0,
                            0,
                            None,
                            false,
                            false,
                            MenuMode::Prewarm,
                            None,
                            false,
                            None,
                        )
                    });
                    menu_trace(format!(
                        "prewarm: in-process menu ok={} elapsed={:?}",
                        result.is_ok(),
                        started.elapsed()
                    ));
                }
            })
            .ok();
    });
}
/// Exit this helper as soon as its parent process disappears.
///
/// A menu host can sit inside `TrackPopupMenuEx`, where it cannot observe a
/// closed stdin pipe, so without this it would outlive its parent as an orphan
/// holding a live modal menu. Waiting on the parent handle turns that into a
/// clean process exit.
pub fn watch_parent_process(pid: u32) {
    std::thread::spawn(move || unsafe {
        use windows::Win32::System::Threading::{
            INFINITE, OpenProcess, PROCESS_SYNCHRONIZE, WaitForSingleObject,
        };
        if let Ok(parent) = OpenProcess(PROCESS_SYNCHRONIZE, false, pid) {
            WaitForSingleObject(parent, INFINITE);
            let _ = windows::Win32::Foundation::CloseHandle(parent);
            std::process::exit(0);
        }
    });
}

/// Pointer travel allowed between the right-button press and release before the
/// gesture counts as a right-drag instead of a context click. Explorer uses the
/// system drag rectangle (~4 px); a menu needs more slack because a hand jitters
/// a few pixels during an ordinary click.
const CONTEXT_MENU_SLOP: f32 = 12.0;

/// Wait for the invoking button to be released, then let the app dispatch that
/// button-up before the menu appears.
///
/// Two races are handled here:
/// * a menu that appears before the release receives the pending button-up and
///   dismisses itself on the spot;
/// * polling `GetAsyncKeyState` reports the release a moment before the app's
///   window processes `WM_RBUTTONUP`, so a short settle is required.
///
/// The pointer travel that decides "click or right-drag" is sampled **between the
/// press and the release only**. Moving the pointer after the button is released
/// (which is exactly what happens while the menu is still being built) must never
/// suppress the menu.
///
/// Returns `false` when that press-to-release travel exceeds
/// [`CONTEXT_MENU_SLOP`]: the gesture was a right-drag and no menu must be shown.
fn wait_for_context_gesture(hwnd: HWND, _x: i32, _y: i32) -> bool {
    use windows::Win32::UI::Input::KeyboardAndMouse::{GetAsyncKeyState, VK_RBUTTON};
    fn cursor() -> Option<windows::Win32::Foundation::POINT> {
        let mut point = windows::Win32::Foundation::POINT::default();
        unsafe { GetCursorPos(&mut point) }.is_ok().then_some(point)
    }
    let before = cursor();
    let mut waited = false;
    let start = std::time::Instant::now();
    let deadline = start + std::time::Duration::from_millis(700);
    loop {
        let down = (unsafe { GetAsyncKeyState(VK_RBUTTON.0 as i32) } as u16 & 0x8000) != 0;
        if !down {
            break;
        }
        waited = true;
        if std::time::Instant::now() >= deadline {
            menu_trace("host: button still down after 700 ms, showing anyway");
            break;
        }
        unsafe {
            let mut message = MSG::default();
            while PeekMessageW(&mut message, Some(hwnd), 0, 0, PM_REMOVE).as_bool() {
                let _ = TranslateMessage(&message);
                DispatchMessageW(&message);
            }
        }
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    if waited {
        menu_trace(format!(
            "host: waited {} ms for the button release",
            start.elapsed().as_millis()
        ));
    }
    // Sampled at the release, before the settle: later movement is irrelevant.
    if let (Some(before), Some(after)) = (before, cursor()) {
        let dx = (after.x - before.x) as f32;
        let dy = (after.y - before.y) as f32;
        let travelled = (dx * dx + dy * dy).sqrt();
        if travelled > CONTEXT_MENU_SLOP {
            menu_trace(format!(
                "host: pointer travelled {travelled:.0} px between press and release, treated as a right-drag"
            ));
            return false;
        }
    }
    // Always let the owning window finish its own mouse-up handling before the menu
    // appears: GPUI releases mouse capture and runs its dispatch tail there, and a
    // menu shown in the middle of that can be dismissed straight away.
    std::thread::sleep(std::time::Duration::from_millis(30));
    true
}

/// Claim the foreground window for the menu. The parent's
/// `AllowSetForegroundWindow` is a one-shot grant that user input can void, so
/// when the plain call does not take, fall back to the documented
/// `AttachThreadInput` technique. A menu whose owner is not foreground is drawn
/// but not interactive: the first click dismisses it.
fn claim_menu_foreground(hwnd: HWND) {
    use windows::Win32::System::Threading::{AttachThreadInput, GetCurrentThreadId};
    use windows::Win32::UI::Input::KeyboardAndMouse::{SetActiveWindow, SetFocus};
    unsafe {
        let _ = SetForegroundWindow(hwnd);
        let _ = SetActiveWindow(hwnd);
        let _ = SetFocus(Some(hwnd));
        if GetForegroundWindow() == hwnd {
            return;
        }
        let foreground_thread = GetWindowThreadProcessId(GetForegroundWindow(), None);
        let current_thread = GetCurrentThreadId();
        if foreground_thread == 0 || foreground_thread == current_thread {
            return;
        }
        if AttachThreadInput(current_thread, foreground_thread, true).as_bool() {
            let _ = SetForegroundWindow(hwnd);
            let _ = SetActiveWindow(hwnd);
            let _ = SetFocus(Some(hwnd));
            let _ = AttachThreadInput(current_thread, foreground_thread, false);
        }
    }
}

/// `--shell-server`: long-lived STA helper. One JSON request per stdin line,
/// answered with a single `@@done`/`@@err:` marker line after any command output.
pub fn serve_menu_requests() -> Result<()> {
    use std::io::{BufRead, Write};
    // Hold one STA reference for the whole session so Shell handlers stay loaded.
    let _com = Com::new()?;
    menu_trace("host: serving");
    let mut out = std::io::stdout();
    for line in std::io::stdin().lock().lines() {
        let line = line?;
        if line.trim().is_empty() {
            continue;
        }
        let request: Request = match serde_json::from_str(&line) {
            Ok(request) => request,
            Err(error) => {
                writeln!(out, "{MENU_HOST_ERROR}无效请求：{error}")?;
                out.flush()?;
                continue;
            }
        };
        if !is_menu_request(&request) {
            writeln!(out, "{MENU_HOST_ERROR}该服务只处理菜单请求")?;
            out.flush()?;
            continue;
        }
        match dispatch(request) {
            Ok(()) => writeln!(out, "{MENU_HOST_DONE}")?,
            Err(error) => {
                menu_trace(format!("host: request failed: {error:#}"));
                writeln!(out, "{MENU_HOST_ERROR}{error:#}")?
            }
        }
        out.flush()?;
    }
    Ok(())
}
fn execute_menu_output(request: Request) -> Result<String> {
    MENU_ACTIVE.store(true, std::sync::atomic::Ordering::Relaxed);
    struct ClearMenuActive;
    impl Drop for ClearMenuActive {
        fn drop(&mut self) {
            MENU_ACTIVE.store(false, std::sync::atomic::Ordering::Relaxed);
        }
    }
    let _clear = ClearMenuActive;
    let payload = serde_json::to_string(&request)?;
    let mut guard = MENU_HOST
        .lock()
        .map_err(|_| anyhow::anyhow!("菜单宿主不可用"))?;
    if guard.is_none() {
        *guard = MenuHost::start().ok();
        menu_trace(format!(
            "host started: {:?}",
            guard.as_ref().map(|host| host.child.id())
        ));
    }
    if let Some(active) = guard.as_mut() {
        unsafe {
            let _ = AllowSetForegroundWindow(active.child.id());
        }
        if active.send(&payload).is_ok() {
            match active.response() {
                Ok(HostFrame::Done(response)) => {
                    return Ok(response.trim_end().to_string());
                }
                // The host answered: keep it warm and surface the failure. Retrying
                // here would build the very same menu a second time.
                Ok(HostFrame::Failed(message)) => {
                    menu_trace(format!("host refused the request: {message}"));
                    bail!("{message}");
                }
                Err(error) => menu_trace(format!("host lost: {error}")),
            }
        }
    }
    menu_trace("falling back to a one-shot helper");
    *guard = None;
    drop(guard);
    execute_one_shot(request)
}
pub fn execute_output(request: Request) -> Result<String> {
    execute_output_with_menu(request, None)
}

fn execute_output_with_menu(request: Request, dismissal: Option<MenuDismissal>) -> Result<String> {
    if is_menu_request(&request) {
        // ⚠️ 不要删除这个分支：菜单必须在应用进程内显示（见 execute_controlled 的警告）。
        // 只有没有 owner 的旧式/CLI 调用才会退回 helper。
        if menu_owner(&request).is_some() {
            return execute_menu_in_process(request, dismissal);
        }
        return execute_menu_output(request);
    }
    execute_one_shot(request)
}

fn menu_owner(request: &Request) -> Option<HWND> {
    match request {
        Request::ThemedMenu { owner, .. } | Request::ComputerMenu { owner, .. } => {
            owner_hwnd(*owner)
        }
        _ => None,
    }
}

/// GPUI's shared workers may already be MTA. Never change their apartment or
/// ignore RPC_E_CHANGED_MODE: create the menu and all its COM objects on a fresh STA.
fn execute_menu_in_process(request: Request, dismissal: Option<MenuDismissal>) -> Result<String> {
    on_menu_sta(move || {
        if dismissal
            .as_ref()
            .is_some_and(|menu| menu.0.lock().unwrap().dismissed)
        {
            return Ok(String::new());
        }
        MENU_DISMISSAL.with(|slot| slot.replace(dismissal));
        execute_menu_on_sta(request)
    })
}

fn on_menu_sta<T: Send + 'static>(
    operation: impl FnOnce() -> Result<T> + Send + 'static,
) -> Result<T> {
    std::thread::Builder::new()
        .name("shell-menu-sta".into())
        .spawn(move || {
            let _com = Com::new()?;
            operation()
        })
        .context("Could not start Shell menu STA")?
        .join()
        .map_err(|_| anyhow::anyhow!("Shell menu STA panicked"))?
}

fn execute_menu_on_sta(request: Request) -> Result<String> {
    MENU_ACTIVE
        .compare_exchange(
            false,
            true,
            std::sync::atomic::Ordering::AcqRel,
            std::sync::atomic::Ordering::Acquire,
        )
        .map_err(|_| anyhow::anyhow!("A system menu is already open"))?;
    struct ClearMenuActive;
    impl Drop for ClearMenuActive {
        fn drop(&mut self) {
            MENU_ACTIVE.store(false, std::sync::atomic::Ordering::Relaxed);
        }
    }
    let _clear = ClearMenuActive;
    let output = match request {
        Request::ThemedMenu {
            paths,
            folder,
            x,
            y,
            dark,
            view,
            sort,
            descending,
            group,
            group_descending,
            undo,
            redo,
            can_paste,
            quick_access_pinned,
            owner,
        } => context_menu_options(
            &paths,
            &folder,
            x,
            y,
            Some(dark),
            false,
            false,
            MenuMode::Interactive,
            Some(native_menu::Options {
                view,
                sort,
                descending,
                group,
                group_descending,
                undo,
                redo,
                folder: false,
                folder_insert: 0,
                can_paste,
            }),
            quick_access_pinned,
            owner_hwnd(owner),
        ),
        Request::ComputerMenu {
            x,
            y,
            dark,
            expanded,
            owner,
        } => context_menu_options(
            &[],
            Path::new("::{20D04FE0-3AEA-1069-A2D8-08002B30309D}"),
            x,
            y,
            Some(dark),
            true,
            expanded,
            MenuMode::Interactive,
            None,
            false,
            owner_hwnd(owner),
        ),
        Request::InspectMenu {
            paths,
            folder,
            computer,
            host_commands,
        } => context_menu_options(
            &paths,
            &folder,
            0,
            0,
            None,
            computer,
            false,
            MenuMode::Inspect,
            host_commands.then(|| native_menu::Options {
                view: 5,
                sort: "name".into(),
                descending: false,
                group: String::new(),
                group_descending: false,
                undo: true,
                redo: true,
                folder: false,
                folder_insert: 0,
                can_paste: false,
            }),
            false,
            None,
        ),
        Request::Menu {
            paths,
            folder,
            x,
            y,
        } => context_menu_options(
            &paths,
            &folder,
            x,
            y,
            Some(crate::theme::Theme::system().dark),
            false,
            false,
            MenuMode::Interactive,
            None,
            false,
            None,
        ),
        _ => bail!("不是菜单请求"),
    }?;
    // The caller matches on the raw line (`strip_prefix("command:")`), so the
    // trailing newline must not be part of the result.
    Ok(output.trim_end().to_string())
}
/// Run one request in a short-lived helper process.
///
/// ⚠️ 警告（WARNING）：**不要把右键菜单带进这里**。每次调用都会创建新进程并冷加载
/// Shell 扩展，菜单从进程内的 40–80 ms 退化到 ≈250 ms（扩展多时接近 1 秒）。
/// 菜单只在没有 owner 的旧式路径下才会经 [`execute_menu_output`] 兜底到这里；
/// 有 owner 时必须走 [`execute_menu_in_process`]。
fn execute_one_shot(request: Request) -> Result<String> {
    use std::{io::Write, process::Stdio};
    let pin_deadline = matches!(&request, Request::QuickAccessPin { .. });
    let payload = serde_json::to_vec(&request)?;
    anyhow::ensure!(
        payload.len() <= MAX_REQUEST_BYTES,
        "系统操作请求超过 32 MiB，未执行操作"
    );
    // A named manual-reset event is the cancellation channel. WM_CLOSE is only
    // a best-effort close for the Shell's progress dialog; operations that never
    // create that dialog need the in-helper progress sink to abort.
    struct CancelEvent(windows::Win32::Foundation::HANDLE, String);
    impl Drop for CancelEvent {
        fn drop(&mut self) {
            unsafe {
                let _ = CloseHandle(self.0);
            }
        }
    }
    static EVENT_SEQUENCE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let cancel_event = {
        use windows::Win32::System::Threading::CreateEventW;
        let sequence = EVENT_SEQUENCE.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let name = format!(
            "Local\\RustExplorer.Stop.{}.{}",
            std::process::id(),
            sequence
        );
        let name_wide = wide(&name);
        unsafe { CreateEventW(None, true, false, PCWSTR(name_wide.as_ptr())) }
            .ok()
            .map(|handle| CancelEvent(handle, name))
    };
    let mut cmd = std::process::Command::new(std::env::current_exe()?);
    cmd.arg("--shell-stdin");
    if let Some(event) = &cancel_event {
        cmd.arg(&event.1);
    }
    cmd.stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    use std::os::windows::process::CommandExt;
    cmd.creation_flags(0x08000000);
    struct OwnedChild(std::process::Child);
    impl std::ops::Deref for OwnedChild {
        type Target = std::process::Child;
        fn deref(&self) -> &Self::Target {
            &self.0
        }
    }
    impl std::ops::DerefMut for OwnedChild {
        fn deref_mut(&mut self) -> &mut Self::Target {
            &mut self.0
        }
    }
    impl Drop for OwnedChild {
        fn drop(&mut self) {
            if self.0.try_wait().ok().flatten().is_none() {
                let _ = self.0.kill();
                let _ = self.0.wait();
            }
        }
    }
    let mut child = OwnedChild(cmd.spawn()?);
    // Native menus are displayed by this child, not by the GPUI parent window.
    // Forward the current application's foreground permission to that helper.
    unsafe {
        let _ = AllowSetForegroundWindow(child.id());
    }
    let mut input = child.stdin.take().context("helper stdin")?;
    let stdout = child.stdout.take().context("helper stdout")?;
    let stderr = child.stderr.take().context("helper stderr")?;
    let output_reader = std::thread::spawn(move || read_bounded(stdout, 96 * 1024 * 1024));
    let error_reader = std::thread::spawn(move || read_bounded(stderr, 1024 * 1024));
    let writer = std::thread::spawn(move || input.write_all(&payload));
    let mut timed_out = false;
    let control = OPERATION_CONTROL.with(|slot| slot.borrow().clone());
    let mut stopped = false;
    let status = if pin_deadline || control.is_some() {
        let start = std::time::Instant::now();
        loop {
            if let Some(status) = child.try_wait()? {
                break status;
            }
            if let Some(control) = &control {
                if control.stopping() && !stopped {
                    stopped = true;
                    if let Some(event) = &cancel_event {
                        unsafe {
                            let _ = windows::Win32::System::Threading::SetEvent(event.0);
                        }
                    }
                    unsafe {
                        close_process_windows(child.id());
                    }
                }
                if control.force.load(std::sync::atomic::Ordering::Relaxed) {
                    if let Some(event) = &cancel_event {
                        unsafe {
                            let _ = windows::Win32::System::Threading::SetEvent(event.0);
                        }
                    }
                    child.kill().context("无法强行停止系统操作进程")?;
                    break child.wait()?;
                }
            }
            if pin_deadline && start.elapsed() >= std::time::Duration::from_secs(5) {
                timed_out = true;
                let _ = child.kill();
                break child.wait()?;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
    } else {
        child.wait()?
    };
    let written = writer
        .join()
        .map_err(|_| anyhow::anyhow!("helper stdin writer failed"))?;
    let stdout = output_reader
        .join()
        .map_err(|_| anyhow::anyhow!("helper stdout reader failed"))??;
    let stderr = error_reader
        .join()
        .map_err(|_| anyhow::anyhow!("helper stderr reader failed"))??;
    anyhow::ensure!(!stopped, "系统操作已停止；可能已完成部分操作，请刷新确认");
    anyhow::ensure!(
        !timed_out,
        "系统快速访问操作超过 5 秒，请刷新后确认当前固定状态"
    );
    if !status.success() {
        let error = String::from_utf8_lossy(&stderr);
        if let Some(response) = crate::file_history::with_error(
            &String::from_utf8_lossy(&stdout),
            error.trim().to_string(),
        ) {
            return Ok(response);
        }
        bail!(
            "{}",
            if error.trim().is_empty() {
                format!("系统操作进程已结束（{}）", status)
            } else {
                error.into_owned()
            }
        );
    }
    written.context("写入系统操作请求失败")?;
    Ok(String::from_utf8_lossy(&stdout).trim().to_string())
}
#[cfg(test)]
mod protocol_tests {
    #[test]
    fn menu_timeout_cannot_cancel_an_interactive_popup() {
        let loading = super::MenuDismissal::default();
        let showing = super::MenuDismissal::default();
        assert!(showing.begin_tracking(super::HWND::default()));
        assert!(!showing.abandon_preparation());
        assert!(!showing.abandoned());
        assert!(loading.abandon_preparation());
        assert!(loading.abandoned());
        assert!(!loading.begin_tracking(super::HWND::default()));
    }
    #[test]
    fn early_menu_dismissal_is_scoped_to_one_request() {
        let first = super::MenuDismissal::default();
        let second = super::MenuDismissal::default();
        first.clone().dismiss();
        assert!(!first.begin_tracking(super::HWND::default()));
        assert!(second.begin_tracking(super::HWND::default()));
    }
    use super::*;

    #[test]
    fn selected_command_keeps_its_nested_registered_path() {
        unsafe {
            let root = Popup(CreatePopupMenu().unwrap());
            let child = CreatePopupMenu().unwrap();
            AppendMenuW(child, MF_STRING, 73, PCWSTR(wide("Compress...").as_ptr())).unwrap();
            AppendMenuW(
                root.0,
                MF_POPUP,
                child.0 as usize,
                PCWSTR(wide("Extension").as_ptr()),
            )
            .unwrap();
            assert_eq!(
                selected_menu_path(root.0, 73, 0),
                Some(vec![
                    MenuPathItem {
                        label: "Extension".into(),
                        ordinal: 0,
                    },
                    MenuPathItem {
                        label: "Compress...".into(),
                        ordinal: 0,
                    },
                ])
            );
            assert!(selected_menu_path(root.0, 74, 0).is_none());
        }
    }

    /// 7-Zip 在同一层提供两个“打开压缩包”条目（直接打开与按类型打开的级联）。
    /// 重建菜单时只比较标题会得到两个候选；必须保留用户点击的是第几个。
    #[test]
    fn duplicate_menu_titles_keep_their_ordinal() {
        unsafe {
            let root = Popup(CreatePopupMenu().unwrap());
            for id in 71..74 {
                AppendMenuW(root.0, MF_STRING, id, PCWSTR(wide("打开压缩包").as_ptr())).unwrap();
            }
            assert_eq!(
                selected_menu_path(root.0, 72, 0),
                Some(vec![MenuPathItem {
                    label: "打开压缩包".into(),
                    ordinal: 1,
                }])
            );
        }
    }

    #[test]
    fn equal_titles_resolve_by_verb_then_ordinal() {
        let candidate = |verb: &str| MenuCandidate {
            position: 0,
            id: 1,
            submenu: HMENU::default(),
            disabled: false,
            verb: verb.into(),
        };
        let duplicates = [
            candidate("sevenzipopen"),
            candidate("sevenzip.openwithtype."),
        ];
        // The extension's canonical verb identifies the entry the user clicked.
        assert_eq!(
            choose_candidate(&duplicates, 0, "sevenzip.openwithtype."),
            Some(1)
        );
        // Extensions without GetCommandString fall back to the recorded ordinal.
        assert_eq!(choose_candidate(&duplicates, 1, ""), Some(1));
        assert_eq!(
            normalized_menu_title("Edit with &Notepad++"),
            "EditwithNotepad++"
        );
        assert_ne!(
            normalized_menu_title("Notepad++"),
            normalized_menu_title("Notepad")
        );
        assert_eq!(choose_candidate(&[candidate("")], 0, "notepad++"), Some(0));
        assert_eq!(choose_candidate(&[candidate("")], 1, "notepad++"), None);
        assert_eq!(
            choose_candidate(&[candidate("other")], 0, "notepad++"),
            None
        );
        assert_eq!(
            choose_candidate(&[candidate(""), candidate("")], 0, "notepad++"),
            None
        );
        // A changed or differently named sibling must not be invoked silently.
        assert_eq!(choose_candidate(&duplicates, 0, "different"), None);
        assert_eq!(
            choose_candidate(&[candidate(""), candidate("")], 1, "different"),
            None
        );
        // A changed menu must not silently pick an unrelated command.
        assert_eq!(choose_candidate(&duplicates, 5, ""), None);
        assert_eq!(choose_candidate(&duplicates[..1], 5, ""), None);
        assert_eq!(
            choose_candidate(&duplicates[..1], 1, "sevenzip.openwithtype."),
            None
        );
        assert_eq!(
            choose_candidate(&duplicates[..1], 1, "sevenzipopen"),
            Some(0)
        );
    }

    /// 回归测试：右键菜单必须留在应用进程内（见 `execute_controlled` 的警告）。
    ///
    /// 菜单一旦变成"一次性 helper + 可取消"请求，每次右键都要新起进程并冷加载
    /// Shell 扩展，实测 ≈250 ms 起、扩展多时接近 1 秒；进程内热路径是 40–80 ms。
    #[test]
    fn context_menus_keep_an_owner_and_stay_out_of_the_one_shot_helper() {
        assert!(
            !is_menu_request(&Request::InvokeRegistered {
                paths: vec![],
                folder: PathBuf::from("C:\\"),
                menu_path: vec!["Example".into()],
                menu_ordinals: vec![0],
                menu_verb: String::new(),
                computer: false,
            }),
            "selected commands must use the cancellable operation lifecycle"
        );
        let path = PathBuf::from("C:\\Windows\\notepad.exe");
        let folder = PathBuf::from("C:\\Windows");
        let themed = Request::ThemedMenu {
            paths: vec![path.clone()],
            folder: folder.clone(),
            x: 0,
            y: 0,
            dark: false,
            view: 5,
            sort: "name".into(),
            descending: false,
            group: String::new(),
            group_descending: false,
            undo: false,
            redo: false,
            can_paste: false,
            quick_access_pinned: false,
            owner: 0x1234,
        };
        assert!(is_menu_request(&themed), "ThemedMenu 必须被识别为菜单请求");
        assert!(
            menu_owner(&themed).is_some(),
            "菜单请求必须携带 owner；owner 丢失会让菜单退回一次性 helper（右键菜单 ≈1s）"
        );
        let computer = Request::ComputerMenu {
            x: 0,
            y: 0,
            dark: false,
            expanded: false,
            owner: 0x1234,
        };
        assert!(is_menu_request(&computer));
        assert!(menu_owner(&computer).is_some());
        // 非菜单请求没有 owner，仍走一次性 helper（可取消）。
        assert!(menu_owner(&Request::Open { path }).is_none());
    }

    /// “此电脑”菜单必须按 item 菜单重建，否则 helper 会把它当成文件夹背景菜单，
    /// “管理”等提供程序命令就不存在了。旧请求（无该字段）仍按普通项目菜单处理。
    #[test]
    fn registered_computer_menu_keeps_its_menu_kind() {
        let request = Request::InvokeRegistered {
            paths: vec![],
            folder: PathBuf::from("::{20D04FE0-3AEA-1069-A2D8-08002B30309D}"),
            menu_path: vec!["管理(&G)".into()],
            menu_ordinals: vec![0],
            menu_verb: "manage".into(),
            computer: true,
        };
        let encoded = serde_json::to_string(&request).unwrap();
        let Request::InvokeRegistered { computer, .. } =
            serde_json::from_str::<Request>(&encoded).unwrap()
        else {
            panic!("expected InvokeRegistered");
        };
        assert!(computer, "This PC command lost its menu kind");
        let legacy = r#"{"InvokeRegistered":{"paths":[],"folder":"C:\\","menu_path":["管理"]}}"#;
        let Request::InvokeRegistered { computer, .. } =
            serde_json::from_str::<Request>(legacy).unwrap()
        else {
            panic!("expected InvokeRegistered");
        };
        assert!(!computer, "legacy requests must stay ordinary item menus");
    }
    #[test]
    fn format_targets_are_exact_drive_roots_and_failures_are_not_success() {
        for value in ["c", "C:", "c:\\", "C:/"] {
            assert_eq!(format_drive_letter(value).unwrap(), 'C');
        }
        for value in [
            "",
            "hello",
            "C:\\data",
            "\\\\server\\share",
            "shell:ComputerFolder",
            "1:",
        ] {
            assert!(format_drive_letter(value).is_err(), "{value}");
        }
        assert!(format_result(SHFMT_CANCEL.0).is_ok());
        assert!(format_result(0).is_ok());
        assert!(format_result(SHFMT_ERROR.0).is_err());
        assert!(format_result(SHFMT_NOFORMAT.0).is_err());
    }
    #[test]
    fn native_menu_uses_fresh_sta_when_caller_is_mta() {
        std::thread::spawn(|| {
            unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) }
                .ok()
                .unwrap();
            struct Mta;
            impl Drop for Mta {
                fn drop(&mut self) {
                    unsafe { CoUninitialize() }
                }
            }
            let _mta = Mta;
            let caller = std::thread::current().id();
            on_menu_sta(move || {
                assert_ne!(caller, std::thread::current().id());
                let mut apartment = APTTYPE_CURRENT;
                let mut qualifier = APTTYPEQUALIFIER_NONE;
                unsafe { CoGetApartmentType(&mut apartment, &mut qualifier)? };
                assert!(apartment == APTTYPE_STA || apartment == APTTYPE_MAINSTA);
                // Exercise the real Shell context-menu creation path without
                // displaying a popup or executing any command.
                let output = execute_menu_on_sta(Request::InspectMenu {
                    paths: vec![],
                    folder: std::env::temp_dir(),
                    computer: false,
                    host_commands: true,
                })?;
                assert!(!output.is_empty());
                Ok(())
            })
            .unwrap();
            let mut apartment = APTTYPE_CURRENT;
            let mut qualifier = APTTYPEQUALIFIER_NONE;
            unsafe { CoGetApartmentType(&mut apartment, &mut qualifier) }.unwrap();
            assert_eq!(apartment, APTTYPE_MTA);
        })
        .join()
        .unwrap();
    }
    #[test]
    #[ignore = "Requires an interactive Windows Shell; deletes only its own empty temporary fixture"]
    fn native_delete_survives_unsupported_progress_caption() {
        let parent = std::env::temp_dir().join(format!(
            "re-native-delete-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir(&parent).unwrap();
        let recycled = parent.join("recycle-fixture");
        let permanent = parent.join("permanent-fixture");
        std::fs::create_dir(&recycled).unwrap();
        std::fs::create_dir(&permanent).unwrap();
        dispatch(Request::Delete {
            paths: vec![recycled.clone()],
        })
        .unwrap();
        assert!(!recycled.exists());
        dispatch(Request::PermanentDelete {
            paths: vec![permanent.clone()],
        })
        .unwrap();
        assert!(!permanent.exists());
        std::fs::remove_dir(&parent).unwrap();
    }
    #[test]
    fn start_pin_restrictions_are_reported_without_requesting_elevation() {
        assert!(is_start_pin_verb("pintostartscreen"));
        assert!(is_start_pin_verb("startunpin"));
        assert!(!is_start_pin_verb("pintohome"));
        assert!(!is_start_pin_verb("runas"));
        let message = start_pin_failure(windows::core::Error::from_hresult(
            windows::core::HRESULT(0x80070005u32 as i32),
        ))
        .to_string();
        assert!(message.contains("0x80070005"));
        assert!(message.contains("Windows 资源管理器"));
        assert!(message.contains("未修改权限"));
    }
    #[test]
    fn stdin_accepts_requests_larger_than_windows_command_lines() {
        let request = Request::Copy {
            paths: (0..1000)
                .map(|index| {
                    PathBuf::from(format!("C:\\owned-fixture\\{index}-{}", "x".repeat(100)))
                })
                .collect(),
            destination: PathBuf::from("C:\\owned-fixture-target"),
            moving: false,
        };
        let bytes = serde_json::to_vec(&request).unwrap();
        assert!(bytes.len() > 32768);
        assert!(
            matches!(read_request(bytes.as_slice()).unwrap(),Request::Copy {paths,..} if paths.len()==1000)
        );
    }
    #[test]
    fn oversized_input_is_rejected_and_oversized_output_is_drained() {
        use std::io::Read;
        let error = read_request(std::io::repeat(b' ').take(MAX_REQUEST_BYTES as u64 + 1))
            .err()
            .unwrap();
        assert!(error.to_string().contains("32 MiB"));
        let mut reader = std::io::Cursor::new(vec![b'x'; 100]);
        assert!(read_bounded(&mut reader, 8).is_err());
        assert_eq!(reader.position(), 100);
    }
}
pub fn dispatch(request: Request) -> Result<()> {
    let uses_device = match &request {
        Request::NewFolder { folder } => crate::mtp_session::is_device(folder),
        Request::Copy {
            paths, destination, ..
        }
        | Request::Transfer {
            paths, destination, ..
        } => {
            crate::mtp_session::is_device(destination)
                || paths.iter().any(|path| crate::mtp_session::is_device(path))
        }
        Request::Delete { paths } | Request::PermanentDelete { paths } => {
            paths.iter().any(|path| crate::mtp_session::is_device(path))
        }
        Request::Rename { path, .. } => crate::mtp_session::is_device(path),
        _ => false,
    };
    let _session = if uses_device {
        Some(crate::mtp_session::Session::acquire()?)
    } else {
        None
    };
    let _com = Com::new()?;
    match request {
        Request::NewFolder { folder } => unsafe {
            let listing = crate::shell_folder::list(&folder)?;
            let base = crate::i18n::text("新建文件夹");
            let name = (1u64..)
                .map(|n| format!("{base} {n}"))
                .find(|name| {
                    !listing
                        .entries
                        .iter()
                        .any(|entry| entry.name.eq_ignore_ascii_case(name))
                })
                .context("无法分配文件夹名称")?;
            let op: IFileOperation = CoCreateInstance(&FileOperation, None, CLSCTX_INPROC_SERVER)?;
            let cancel = attach_cancellation(&op)?;
            let destination = item(&folder)?;
            op.NewItem(
                &destination,
                windows::Win32::Storage::FileSystem::FILE_ATTRIBUTE_DIRECTORY.0,
                PCWSTR(wide(&name).as_ptr()),
                PCWSTR::null(),
                None,
            )?;
            op.PerformOperations()?;
            anyhow::ensure!(!op.GetAnyOperationsAborted()?.as_bool(), "操作已取消");
            drop(cancel);
            drop(op);
            drop(destination);
            let created = crate::shell_folder::list(&folder)?
                .entries
                .into_iter()
                .find(|entry| entry.name == name && entry.directory)
                .context("新建文件夹未完成")?;
            println!("created-folder:{}", serde_json::to_string(&created.path)?);
            Ok(())
        },
        Request::EmptyRecycleBin => unsafe {
            // Keep Windows confirmation, progress and errors enabled.
            SHEmptyRecycleBinW(None, PCWSTR::null(), 0).map_err(Into::into)
        },
        Request::History { transaction } => crate::file_history::apply(transaction),
        Request::RecordCreated { path, expected } => {
            crate::file_history::record_created_checked(&path, expected.as_ref())
        }
        Request::QuickAccessPin { path, pinned } => crate::quick_access::set_pinned(&path, pinned),
        Request::VolumeLabel { path } => {
            println!(
                "{}",
                serde_json::to_string(&crate::volume_label::read(&path)?)?
            );
            Ok(())
        }
        Request::RenameVolume { path, label } => {
            crate::volume_label::rename_with_elevation(&path, &label)
        }
        Request::FontPreview { path } => crate::open_target::launch_font_preview(&path),
        Request::SystemProperties => {
            let system = std::env::var_os("WINDIR")
                .map(PathBuf::from)
                .unwrap_or_else(|| PathBuf::from("C:\\Windows"));
            std::process::Command::new(system.join("System32/control.exe"))
                .args(["/name", "Microsoft.System"])
                .spawn()?;
            Ok(())
        }
        Request::Transfer {
            paths,
            destination,
            copy_only,
            mode,
        } => unsafe {
            if mtp_transfer::needed(&paths, &destination) {
                anyhow::ensure!(mode != TransferMode::Link, "无法在便携设备上创建快捷方式");
                return mtp_transfer::transfer(&paths, &destination, mode == TransferMode::Move);
            }
            let destination_shell = crate::shell_folder::is_shell_path(&destination);
            let target = if destination_shell {
                None
            } else {
                anyhow::ensure!(destination.is_dir(), "目标文件夹不存在");
                // Some virtual/RAM volumes reject GetFinalPathNameByHandle
                // with ERROR_INVALID_FUNCTION. The path is still a valid
                // IFileOperation destination, so only the containment check
                // loses its junction-resolved form.
                Some(std::fs::canonicalize(&destination).unwrap_or_else(|_| destination.clone()))
            };
            if let Some(target) = &target {
                // Resolve junctions before rejecting a drop onto itself or a descendant.
                // Compare canonical paths component-wise: a drive root canonicalizes to
                // `\\?\C:\` (trailing separator), so string prefixes silently miss it.
                for path in paths
                    .iter()
                    .filter(|path| !crate::shell_folder::is_shell_path(path))
                {
                    // Some virtual/RAM volumes reject GetFinalPathNameByHandle
                    // with ERROR_INVALID_FUNCTION. The path is still a valid
                    // source; fall back to the lexical absolute path instead of
                    // failing the whole transfer. The containment check is best
                    // effort on such volumes.
                    let source = std::fs::canonicalize(path).unwrap_or_else(|_| path.clone());
                    anyhow::ensure!(
                        !target.starts_with(&source),
                        "不能将项目放入自身或其子文件夹"
                    );
                }
            }
            let shell_namespace = destination_shell
                || paths
                    .iter()
                    .any(|path| crate::shell_folder::is_shell_path(path));
            let op: IFileOperation = CoCreateInstance(&FileOperation, None, CLSCTX_INPROC_SERVER)?;
            let _cancel = attach_cancellation(&op)?;
            let _history = if shell_namespace {
                None
            } else {
                Some(crate::file_history::Recorder::attach(&op, &paths)?)
            };
            op.SetOperationFlags(if shell_namespace {
                FILEOPERATION_FLAGS(FOF_NOCONFIRMATION.0)
            } else {
                FILEOPERATION_FLAGS(FOF_ALLOWUNDO.0 | FOFX_ADDUNDORECORD.0)
            })?;
            let dst: IShellItem = item(&destination)?;
            let target_volume = target.as_ref().and_then(|path| volume_identity(path));
            for path in paths {
                let source_shell = crate::shell_folder::is_shell_path(&path);
                if mode == TransferMode::Link {
                    anyhow::ensure!(
                        !destination_shell && !source_shell,
                        "无法在便携设备上创建快捷方式"
                    );
                    let stem = path
                        .file_name()
                        .unwrap_or(path.as_os_str())
                        .to_string_lossy();
                    let mut link_path = destination.join(format!("{stem} - 快捷方式.lnk"));
                    let mut suffix = 2;
                    while link_path.exists() {
                        link_path = destination.join(format!("{stem} - 快捷方式 ({suffix}).lnk"));
                        suffix += 1;
                    }
                    let link: IShellLinkW =
                        CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER)?;
                    link.SetPath(PCWSTR(wide(&path).as_ptr()))?;
                    if let Some(parent) = path.parent() {
                        link.SetWorkingDirectory(PCWSTR(wide(parent).as_ptr()))?;
                    }
                    let persist: IPersistFile = link.cast()?;
                    persist.Save(PCWSTR(wide(&link_path).as_ptr()), false)?;
                    if let Some(history) = &_history {
                        history.created(&link_path);
                    }
                    continue;
                }
                let src: IShellItem = item(&path)?;
                let moving = mode == TransferMode::Move
                    || (mode == TransferMode::Auto
                        && !copy_only
                        && !source_shell
                        && !destination_shell
                        && target_volume.is_some()
                        && std::fs::canonicalize(&path)
                            .ok()
                            .and_then(|path| volume_identity(&path))
                            == target_volume);
                if moving {
                    op.MoveItem(&src, &dst, None, None)?;
                } else {
                    op.CopyItem(&src, &dst, None, None)?;
                }
            }
            // Shortcut persistence has already completed; IFileOperation rejects
            // PerformOperations with an empty queue on some Windows builds.
            if mode == TransferMode::Link {
                return Ok(());
            }
            op.PerformOperations()?;
            anyhow::ensure!(!op.GetAnyOperationsAborted()?.as_bool(), "操作已取消");
            Ok(())
        },
        Request::Share { paths } => {
            anyhow::ensure!(paths.len() == 1, "请选择一个文件，或先压缩为 ZIP 后共享");
            let path = wide(&paths[0]);
            let mut info = SHELLEXECUTEINFOW {
                cbSize: size_of::<SHELLEXECUTEINFOW>() as u32,
                fMask: SEE_MASK_INVOKEIDLIST | SEE_MASK_NOASYNC,
                lpVerb: w!("Windows.ModernShare"),
                lpFile: PCWSTR(path.as_ptr()),
                nShow: SW_SHOWNORMAL.0,
                ..Default::default()
            };
            unsafe { ShellExecuteExW(&mut info) }.context("当前系统无法打开原生共享界面")?;
            unsafe {
                pump_property_windows();
            }
            Ok(())
        }
        Request::AdvancedShare { path } => advanced_share(&path),
        Request::Shortcut {
            target,
            destination,
        } => unsafe {
            if !target.exists() {
                bail!("快捷方式目标不存在");
            }
            let link: IShellLinkW = CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER)?;
            link.SetPath(PCWSTR(wide(&target).as_ptr()))?;
            if let Some(parent) = target.parent() {
                link.SetWorkingDirectory(PCWSTR(wide(parent).as_ptr()))?;
            }
            let persist: IPersistFile = link.cast()?;
            anyhow::ensure!(!destination.exists(), "Shortcut destination already exists");
            persist.Save(PCWSTR(wide(&destination).as_ptr()), true)?;
            crate::file_history::record_created(&destination)?;
            Ok(())
        },
        Request::Open { path } => open(&path),
        Request::Properties { path } => properties(&path),
        Request::PropertiesMany { paths } => properties_many(&paths),
        Request::Menu {
            paths,
            folder,
            x,
            y,
        } => context_menu(&paths, &folder, x, y),
        Request::ThemedMenu {
            paths,
            folder,
            x,
            y,
            dark,
            view,
            sort,
            descending,
            group,
            group_descending,
            undo,
            redo,
            can_paste,
            quick_access_pinned,
            owner,
        } => {
            let output = context_menu_options(
                &paths,
                &folder,
                x,
                y,
                Some(dark),
                false,
                false,
                MenuMode::Interactive,
                Some(native_menu::Options {
                    view,
                    sort,
                    descending,
                    group,
                    group_descending,
                    undo,
                    redo,
                    folder: false,
                    folder_insert: 0,
                    can_paste,
                }),
                quick_access_pinned,
                owner_hwnd(owner),
            )?;
            print!("{output}");
            Ok(())
        }
        Request::ComputerMenu {
            x,
            y,
            dark,
            expanded,
            owner,
        } => {
            let output = context_menu_options(
                &[],
                Path::new("::{20D04FE0-3AEA-1069-A2D8-08002B30309D}"),
                x,
                y,
                Some(dark),
                true,
                expanded,
                MenuMode::Interactive,
                None,
                false,
                owner_hwnd(owner),
            )?;
            print!("{output}");
            Ok(())
        }
        Request::AddNetworkLocation => add_network_location(),
        Request::InvokeVerb { paths, verb } => invoke_verb(&paths, &verb),
        Request::InvokeRegistered {
            paths,
            folder,
            menu_path,
            menu_ordinals,
            menu_verb,
            computer,
        } => {
            anyhow::ensure!(!menu_path.is_empty(), "Missing registered menu command");
            REGISTERED_SELECTION.with(|pending| {
                *pending.borrow_mut() = Some(RegisteredSelection {
                    path: menu_path,
                    ordinals: menu_ordinals,
                    verb: menu_verb,
                });
            });
            let result = context_menu_options(
                &paths,
                &folder,
                0,
                0,
                None,
                computer,
                false,
                MenuMode::Interactive,
                None,
                false,
                None,
            );
            REGISTERED_SELECTION.with(|pending| pending.borrow_mut().take());
            result.map(|_| ())
        }
        Request::RenameComputer { dark, name } => namespace_rename::computer(dark, name),
        Request::ComputerName => {
            println!("computer-name:{}", namespace_rename::computer_name()?);
            Ok(())
        }
        Request::InspectMenu {
            paths,
            folder,
            computer,
            host_commands,
        } => {
            let output = context_menu_options(
                &paths,
                &folder,
                0,
                0,
                None,
                computer,
                false,
                MenuMode::Inspect,
                host_commands.then(|| native_menu::Options {
                    view: 5,
                    sort: "name".into(),
                    descending: false,
                    group: String::new(),
                    group_descending: false,
                    undo: true,
                    redo: true,
                    folder: false,
                    folder_insert: 0,
                    can_paste: false,
                }),
                false,
                None,
            )?;
            print!("{output}");
            Ok(())
        }
        Request::SharingAccess { path, remove } => sharing_access(&path, remove),
        Request::InspectSharing { path } => {
            println!(
                "{}",
                serde_json::to_string(&sharing_native::inspect(&path)?)?
            );
            Ok(())
        }
        Request::Copy {
            paths,
            destination,
            moving,
        } => unsafe {
            if mtp_transfer::needed(&paths, &destination) {
                return mtp_transfer::transfer(&paths, &destination, moving);
            }
            let shell_namespace = crate::shell_folder::is_shell_path(&destination)
                || paths
                    .iter()
                    .any(|path| crate::shell_folder::is_shell_path(path));
            // Let Windows choose its localized copy name and reserve it as
            // part of the operation, including when another copy races us.
            let in_place_copy = !moving
                && !shell_namespace
                && !paths.is_empty()
                && std::fs::canonicalize(&destination).is_ok_and(|destination| {
                    paths.iter().all(|path| {
                        path.parent()
                            .and_then(|parent| std::fs::canonicalize(parent).ok())
                            .is_some_and(|parent| parent == destination)
                    })
                });
            let op: IFileOperation = CoCreateInstance(&FileOperation, None, CLSCTX_INPROC_SERVER)
                .context("创建文件操作")?;
            let _cancel = attach_cancellation(&op)?;
            // Portable-device operations have no meaningful filesystem undo
            // record; let the Shell perform the copy/delete directly.
            let _history = if shell_namespace {
                None
            } else {
                Some(crate::file_history::Recorder::attach(&op, &paths)?)
            };
            let flags = if shell_namespace {
                FILEOPERATION_FLAGS(FOF_NOCONFIRMATION.0)
            } else {
                let mut flags = FOF_ALLOWUNDO.0 | FOFX_ADDUNDORECORD.0;
                if in_place_copy {
                    flags |= FOF_RENAMEONCOLLISION.0 | FOFX_PRESERVEFILEEXTENSIONS.0;
                }
                FILEOPERATION_FLAGS(flags)
            };
            op.SetOperationFlags(flags).context("设置文件操作标志")?;
            let dst: IShellItem = item(&destination).context("解析目标文件夹")?;
            for path in paths {
                let src: IShellItem = item(&path).context("解析源文件")?;
                if moving {
                    op.MoveItem(&src, &dst, None, None).context("安排移动")?;
                } else {
                    op.CopyItem(&src, &dst, None, None).context("安排复制")?;
                }
            }
            op.PerformOperations().context("执行文件操作")?;
            if op.GetAnyOperationsAborted()?.as_bool() {
                bail!("操作已取消");
            }
            Ok(())
        },
        Request::PermanentDelete { paths } => unsafe {
            crate::file_history::barrier("Permanent deletion cannot be undone");
            if paths.iter().all(|path| crate::mtp_session::is_device(path)) {
                return mtp_transfer::delete(&paths);
            }
            let op: IFileOperation = CoCreateInstance(&FileOperation, None, CLSCTX_INPROC_SERVER)?;
            let _cancel = attach_cancellation(&op)?;
            // Deliberately omit ALLOWUNDO, ADDUNDORECORD and RECYCLEONDELETE.
            // Never retry this operation through Request::Delete on failure.
            op.SetOperationFlags(FILEOPERATION_FLAGS(
                FOF_NOCONFIRMATION.0 | quiet_local_file_delete(&paths),
            ))?;
            // SetProgressMessage is documented as not implemented. Keep the
            // system-provided Unicode progress caption instead.
            for path in paths {
                if !crate::shell_folder::is_shell_path(&path) {
                    anyhow::ensure!(
                        path.is_absolute() && path.parent().is_some(),
                        "Refuse permanent deletion of a volume root"
                    );
                }
                let item = item(&path)?;
                op.DeleteItem(&item, None)?;
            }
            op.PerformOperations()?;
            if op.GetAnyOperationsAborted()?.as_bool() {
                bail!("永久删除已取消");
            }
            Ok(())
        },
        Request::Delete { paths } => unsafe {
            if paths.iter().all(|path| crate::mtp_session::is_device(path)) {
                crate::file_history::barrier("Portable device deletion cannot be undone");
                return mtp_transfer::delete(&paths);
            }
            let shell_namespace = paths
                .iter()
                .any(|path| crate::shell_folder::is_shell_path(path));
            let recycle = !shell_namespace && can_recycle(&paths);
            let op: IFileOperation = CoCreateInstance(&FileOperation, None, CLSCTX_INPROC_SERVER)?;
            let _cancel = attach_cancellation(&op)?;
            let _history = if recycle {
                Some(crate::file_history::Recorder::attach(&op, &paths)?)
            } else {
                None
            };
            let flags = if shell_namespace || !recycle {
                FILEOPERATION_FLAGS(FOF_NOCONFIRMATION.0 | FOF_WANTNUKEWARNING.0)
            } else {
                FILEOPERATION_FLAGS(
                    FOF_ALLOWUNDO.0
                        | FOFX_ADDUNDORECORD.0
                        | FOFX_RECYCLEONDELETE.0
                        | FOF_NOCONFIRMATION.0
                        | FOF_WANTNUKEWARNING.0,
                )
            };
            op.SetOperationFlags(FILEOPERATION_FLAGS(
                flags.0 | quiet_local_file_delete(&paths),
            ))?;
            for path in paths {
                let item = item(&path)?;
                op.DeleteItem(&item, None)?;
            }
            op.PerformOperations()?;
            if op.GetAnyOperationsAborted()?.as_bool() {
                bail!("操作已取消");
            }
            Ok(())
        },
        Request::Rename { path, name } => unsafe {
            crate::fs::valid_name(&name)?;
            let shell_namespace = crate::shell_folder::is_shell_path(&path);
            let op: IFileOperation = CoCreateInstance(&FileOperation, None, CLSCTX_INPROC_SERVER)?;
            let _cancel = attach_cancellation(&op)?;
            let _history = if shell_namespace {
                None
            } else {
                Some(crate::file_history::Recorder::attach(
                    &op,
                    std::slice::from_ref(&path),
                )?)
            };
            op.SetOperationFlags(if shell_namespace {
                FILEOPERATION_FLAGS(FOF_NOCONFIRMATION.0)
            } else {
                FILEOPERATION_FLAGS(FOF_ALLOWUNDO.0 | FOFX_ADDUNDORECORD.0)
            })?;
            let item = item(&path)?;
            op.RenameItem(&item, PCWSTR(wide(&name).as_ptr()), None)?;
            op.PerformOperations()?;
            if op.GetAnyOperationsAborted()?.as_bool() {
                bail!("操作已取消");
            }
            Ok(())
        },
    }
}

fn volume_identity(path: &Path) -> Option<String> {
    use windows::Win32::Storage::FileSystem::{
        GetVolumeNameForVolumeMountPointW, GetVolumePathNameW,
    };
    let mut root = [0u16; 32768];
    let mut guid = [0u16; 128];
    unsafe {
        GetVolumePathNameW(PCWSTR(wide(path).as_ptr()), &mut root).ok()?;
        if GetVolumeNameForVolumeMountPointW(PCWSTR(root.as_ptr()), &mut guid).is_ok() {
            return Some(
                String::from_utf16_lossy(&guid[..guid.iter().position(|v| *v == 0)?])
                    .to_lowercase(),
            );
        }
    }
    // A server share has no local volume GUID. Unknown identity safely means copy.
    None
}

pub fn open(path: &Path) -> Result<()> {
    if crate::shell_folder::is_shell_path(path) {
        return crate::shell_folder::open(path);
    }
    if crate::open_target::is_font(path) {
        return crate::open_target::launch_font_preview(path);
    }
    if path.is_dir() {
        let system = std::env::var_os("WINDIR")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("C:\\Windows"));
        std::process::Command::new(system.join("explorer.exe"))
            .arg(path)
            .spawn()
            .context("打开系统资源管理器")?;
        return Ok(());
    }
    let path_wide = wide(path);
    let mut info = SHELLEXECUTEINFOW {
        cbSize: size_of::<SHELLEXECUTEINFOW>() as u32,
        // INVOKEIDLIST lets portable-device items open through their Shell
        // namespace handler instead of being treated as string paths.
        fMask: SEE_MASK_NOASYNC | SEE_MASK_INVOKEIDLIST,
        lpVerb: w!("open"),
        lpFile: PCWSTR(path_wide.as_ptr()),
        nShow: SW_SHOWNORMAL.0,
        ..Default::default()
    };
    unsafe { ShellExecuteExW(&mut info) }
        .with_context(|| format!("系统无法打开 {}", path.display()))?;
    Ok(())
}
pub fn properties(path: &Path) -> Result<()> {
    if crate::shell_folder::is_shell_path(path) {
        crate::shell_folder::properties(path)?;
        unsafe {
            pump_property_windows();
        }
        return Ok(());
    }
    unsafe {
        let path = wide(path);
        let mut info = SHELLEXECUTEINFOW {
            cbSize: size_of::<SHELLEXECUTEINFOW>() as u32,
            fMask: SEE_MASK_INVOKEIDLIST | SEE_MASK_NOASYNC,
            lpVerb: w!("properties"),
            lpFile: PCWSTR(path.as_ptr()),
            nShow: SW_SHOWNORMAL.0,
            ..Default::default()
        };
        ShellExecuteExW(&mut info)?;
        pump_property_windows();
    }
    Ok(())
}

pub fn advanced_share(path: &Path) -> Result<()> {
    anyhow::ensure!(
        path.is_absolute() && path.is_dir(),
        "请选择要设置共享的文件夹或驱动器"
    );
    unsafe {
        if SHObjectProperties(
            None,
            SHOP_FILEPATH,
            PCWSTR(wide(path).as_ptr()),
            w!("Sharing"),
        )
        .as_bool()
        {
            pump_property_windows();
            Ok(())
        } else {
            bail!("Windows 无法打开高级共享设置")
        }
    }
}

pub fn properties_many(paths: &[PathBuf]) -> Result<()> {
    if paths.len() == 1 {
        return properties(&paths[0]);
    }
    unsafe {
        let pidls: Vec<_> = paths
            .iter()
            .map(|p| Pidl(ILCreateFromPathW(PCWSTR(wide(p).as_ptr()))))
            .collect();
        if pidls.iter().any(|p| p.0.is_null()) {
            bail!("无法解析属性项目");
        }
        let pointers: Vec<_> = pidls
            .iter()
            .map(|p| p.0 as *const Common::ITEMIDLIST)
            .collect();
        let items = SHCreateShellItemArrayFromIDLists(&pointers)?;
        let data: IDataObject = items.BindToHandler(None, &BHID_DataObject)?;
        SHMultiFileProperties(&data, 0)?;
        pump_property_windows();
        Ok(())
    }
}
// Property sheets are modeless and can be created after ShellExecuteEx returns.
// Keep the isolated STA alive and dispatch messages until its sheets close.
pub(crate) unsafe fn pump_property_windows() {
    unsafe { pump_property_windows_scoped(false) }
}

unsafe fn pump_property_windows_scoped(current_thread_only: bool) {
    unsafe extern "system" fn count(hwnd: HWND, param: LPARAM) -> BOOL {
        let mut pid = 0;
        unsafe {
            GetWindowThreadProcessId(hwnd, Some(&mut pid));
        }
        let mut bounds = RECT::default();
        let _ = unsafe { GetWindowRect(hwnd, &mut bounds) };
        if pid == std::process::id()
            && bounds.right - bounds.left > 8
            && bounds.bottom - bounds.top > 8
            && unsafe { IsWindowVisible(hwnd) }.as_bool()
        {
            unsafe {
                *(param.0 as *mut usize) += 1;
            }
        }
        BOOL(1)
    }
    let start = std::time::Instant::now();
    let mut observed = false;
    loop {
        let mut message = MSG::default();
        while unsafe { PeekMessageW(&mut message, None, 0, 0, PM_REMOVE) }.as_bool() {
            unsafe {
                let _ = TranslateMessage(&message);
                DispatchMessageW(&message);
            }
        }
        let mut windows = 0usize;
        let param = LPARAM(&mut windows as *mut _ as isize);
        if current_thread_only {
            // The application's main window must not keep a menu worker alive.
            let _ = unsafe {
                EnumThreadWindows(
                    windows::Win32::System::Threading::GetCurrentThreadId(),
                    Some(count),
                    param,
                )
            };
        } else {
            let _ = unsafe { EnumWindows(Some(count), param) };
        }
        observed |= windows > 0;
        if windows == 0 && (observed || start.elapsed() > std::time::Duration::from_secs(3)) {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(15));
    }
}
pub fn cursor() -> (i32, i32) {
    let mut p = POINT::default();
    unsafe {
        let _ = GetCursorPos(&mut p);
    }
    (p.x, p.y)
}
pub fn drives() -> Vec<PathBuf> {
    let mask = unsafe { windows::Win32::Storage::FileSystem::GetLogicalDrives() };
    (0..26)
        .filter(|i| mask & (1 << i) != 0)
        .map(|i| PathBuf::from(format!("{}:\\", (b'A' + i) as char)))
        .collect()
}
pub fn known_folder(id: &windows::core::GUID) -> Option<PathBuf> {
    unsafe {
        let p = SHGetKnownFolderPath(id, KF_FLAG_DEFAULT, None).ok()?;
        // Release the COM string before any early return: `to_string` can fail on
        // malformed UTF-16 and would otherwise leak the CoTaskMem allocation.
        let text = p.to_string();
        CoTaskMemFree(Some(p.0.cast()));
        Some(PathBuf::from(text.ok()?))
    }
}
pub fn places() -> Vec<(String, PathBuf)> {
    [
        ("桌面", FOLDERID_Desktop),
        ("下载", FOLDERID_Downloads),
        ("文档", FOLDERID_Documents),
        ("图片", FOLDERID_Pictures),
        ("音乐", FOLDERID_Music),
        ("视频", FOLDERID_Videos),
    ]
    .into_iter()
    .filter_map(|(n, id)| known_folder(&id).map(|p| (n.into(), p)))
    .collect()
}

struct Clipboard;
impl Clipboard {
    fn open() -> Result<Self> {
        unsafe {
            OpenClipboard(None)?;
        }
        Ok(Self)
    }
}
impl Drop for Clipboard {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseClipboard();
        }
    }
}
unsafe fn put_data(format: u32, bytes: &[u8]) -> Result<()> {
    unsafe {
        let memory = GlobalAlloc(GMEM_MOVEABLE, bytes.len())?;
        let ptr = GlobalLock(memory);
        if ptr.is_null() {
            let _ = GlobalFree(Some(memory));
            bail!("剪贴板分配失败");
        }
        ptr::copy_nonoverlapping(bytes.as_ptr(), ptr.cast(), bytes.len());
        GlobalUnlock(memory).ok();
        if let Err(e) = SetClipboardData(format, Some(HANDLE(memory.0))) {
            let _ = GlobalFree(Some(memory));
            return Err(e.into());
        }
        Ok(()) // Windows owns memory after SetClipboardData succeeds.
    }
}
/// A drive without a usable recycle bin (many USB sticks, network shares)
/// must be treated as permanent deletion before the operation starts.
/// Avoid briefly putting a progress window in front of a simple local deletion.
fn quiet_local_file_delete(paths: &[PathBuf]) -> u32 {
    use windows::Win32::Storage::FileSystem::{GetDriveTypeW, GetVolumePathNameW};
    let mut root = [0u16; 32768];
    let local_files = !paths.is_empty()
        && paths.iter().all(|path| {
            !crate::shell_folder::is_shell_path(path)
                && path
                    .symlink_metadata()
                    .is_ok_and(|metadata| metadata.is_file())
                && unsafe {
                    GetVolumePathNameW(PCWSTR(wide(path).as_ptr()), &mut root).is_ok()
                        && GetDriveTypeW(PCWSTR(root.as_ptr())) == 3 // DRIVE_FIXED
                }
        });
    if local_files { FOF_SILENT.0 } else { 0 }
}

pub fn can_recycle(paths: &[PathBuf]) -> bool {
    use windows::Win32::UI::Shell::{SHQUERYRBINFO, SHQueryRecycleBinW};
    unsafe {
        for path in paths {
            if crate::shell_folder::is_shell_path(path) {
                return false;
            }
            let mut root = [0u16; 32768];
            if windows::Win32::Storage::FileSystem::GetVolumePathNameW(
                PCWSTR(wide(path).as_ptr()),
                &mut root,
            )
            .is_err()
            {
                return false;
            }
            let mut info = SHQUERYRBINFO {
                cbSize: std::mem::size_of::<SHQUERYRBINFO>() as u32,
                ..Default::default()
            };
            if SHQueryRecycleBinW(PCWSTR(root.as_ptr()), &mut info).is_err() {
                return false;
            }
        }
    }
    true
}
pub fn has_file_clipboard() -> bool {
    unsafe { IsClipboardFormatAvailable(15).is_ok() }
}
pub fn clipboard_sequence() -> u32 {
    unsafe { GetClipboardSequenceNumber() }
}
pub fn copy_to_clipboard(paths: &[PathBuf], cut: bool) -> Result<()> {
    if paths.is_empty() {
        return Ok(());
    }
    let _clipboard = Clipboard::open()?;
    unsafe {
        EmptyClipboard()?;
        let names: Vec<u16> = paths.iter().flat_map(wide).chain(Some(0)).collect();
        let mut bytes = Vec::with_capacity(20 + names.len() * 2);
        bytes.extend_from_slice(&20u32.to_le_bytes());
        bytes.extend_from_slice(&[0; 12]);
        bytes.extend_from_slice(&1u32.to_le_bytes());
        for v in names {
            bytes.extend_from_slice(&v.to_le_bytes());
        }
        put_data(15, &bytes)?;
        let effect = RegisterClipboardFormatW(w!("Preferred DropEffect"));
        put_data(effect, &(if cut { 2u32 } else { 1u32 }).to_le_bytes())?;
    }
    Ok(())
}
pub fn paste_from_clipboard() -> Result<(Vec<PathBuf>, bool)> {
    let _clipboard = Clipboard::open()?;
    unsafe {
        let data = GetClipboardData(15).context("剪贴板中没有文件")?;
        let drop = HDROP(data.0);
        let count = DragQueryFileW(drop, u32::MAX, None);
        let mut paths = Vec::new();
        for i in 0..count {
            let len = DragQueryFileW(drop, i, None);
            let mut text = vec![0u16; len as usize + 1];
            DragQueryFileW(drop, i, Some(&mut text));
            paths.push(PathBuf::from(String::from_utf16_lossy(
                &text[..len as usize],
            )));
        }
        let format = RegisterClipboardFormatW(w!("Preferred DropEffect"));
        let mut cut = false;
        if let Ok(effect) = GetClipboardData(format) {
            let memory = HGLOBAL(effect.0);
            let ptr = GlobalLock(memory);
            if !ptr.is_null() {
                if GlobalSize(memory) >= 4 {
                    cut = ptr.cast::<u32>().read_unaligned() & 2 != 0;
                }
                GlobalUnlock(memory).ok();
            }
        }
        Ok((paths, cut))
    }
}
pub fn clear_clipboard() {
    if let Ok(_clip) = Clipboard::open() {
        unsafe {
            let _ = EmptyClipboard();
        }
    }
}

/// The third-party command the application asked the rebuilt menu to execute.
/// Titles are the only cross-process identity the Shell menus share; `ordinals`
/// and `verb` keep equal titles apart without reusing temporary command ids.
#[derive(Clone, Debug)]
struct RegisteredSelection {
    path: Vec<String>,
    ordinals: Vec<u32>,
    verb: String,
}
/// One selected menu level: its visible title plus the zero-based position among
/// siblings carrying that same normalized title.
#[derive(Clone, Debug, PartialEq, Eq)]
struct MenuPathItem {
    label: String,
    ordinal: u32,
}
thread_local! {
    static MENU: RefCell<Option<IContextMenu>>=const{RefCell::new(None)};
    static REGISTERED_SELECTION: RefCell<Option<RegisteredSelection>> = const {RefCell::new(None)};
}
unsafe extern "system" fn menu_proc(hwnd: HWND, msg: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    // Trace every window message while a menu is up: a dismissal that is not our
    // own `EndMenu` shows as an activation/focus/capture change here.
    const NOISE: [u32; 9] = [
        WM_MOUSEMOVE,
        WM_PAINT,
        WM_NCHITTEST,
        WM_ERASEBKGND,
        WM_SETCURSOR,
        WM_NCCALCSIZE,
        WM_WINDOWPOSCHANGING,
        WM_WINDOWPOSCHANGED,
        WM_GETMINMAXINFO,
    ];
    if !NOISE.contains(&msg) {
        menu_trace(format!("host: msg 0x{msg:04x} w=0x{:x} l=0x{:x}", w.0, l.0));
    }
    if msg == WM_CAPTURECHANGED {
        // lParam is the window that took the capture away: name its process.
        let thief = HWND(l.0 as *mut _);
        let mut pid = 0u32;
        let mut class = [0u16; 128];
        let length = unsafe {
            let _ = GetWindowThreadProcessId(thief, Some(&mut pid));
            GetClassNameW(thief, &mut class) as usize
        };
        menu_trace(format!(
            "host: capture taken by hwnd=0x{:x} pid={pid} class={}",
            l.0,
            String::from_utf16_lossy(&class[..length])
        ));
    }
    if matches!(
        msg,
        WM_RBUTTONDOWN | WM_RBUTTONUP | WM_LBUTTONDOWN | WM_LBUTTONUP
    ) {
        menu_trace(format!(
            "host: mouse message 0x{msg:04x} while the menu is up"
        ));
    }
    if msg == WM_CANCELMODE || (msg == WM_ACTIVATEAPP && w.0 == 0) {
        menu_trace(format!("host: window message 0x{msg:04x} ends the menu"));
        unsafe {
            let _ = EndMenu();
        }
        return LRESULT(0);
    }
    if msg == WM_MENUCHAR && matches!((w.0 & 0xffff) as u8, b'w' | b'W') {
        let popup = HMENU(l.0 as *mut _);
        unsafe {
            for index in 0..GetMenuItemCount(Some(popup)) {
                if GetSubMenu(popup, index).is_invalid() {
                    continue;
                }
                let mut caption = [0; 128];
                let length = GetMenuStringW(popup, index as u32, Some(&mut caption), MF_BYPOSITION);
                if length <= 0 {
                    continue;
                }
                let label = String::from_utf16_lossy(&caption[..length as usize]).replace('&', "");
                let label = label.split(['(', '（']).next().unwrap_or_default().trim();
                if label.eq_ignore_ascii_case("New")
                    || matches!(label, "新建" | "新規作成" | "새로 만들기" | "新增")
                {
                    return LRESULT(((MNC_SELECT << 16) | index as u32) as isize);
                }
            }
        }
    }
    if [WM_INITMENUPOPUP, WM_DRAWITEM, WM_MEASUREITEM, WM_MENUCHAR].contains(&msg) {
        let handled = MENU.with(|menu| {
            let borrow = menu.borrow();
            let menu = borrow.as_ref()?;
            if let Ok(menu) = menu.cast::<IContextMenu3>() {
                let mut result = LRESULT(0);
                if unsafe { menu.HandleMenuMsg2(msg, w, l, Some(&mut result)) }.is_ok() {
                    return Some(result);
                }
            }
            if msg != WM_MENUCHAR {
                if let Ok(menu) = menu.cast::<IContextMenu2>() {
                    if unsafe { menu.HandleMenuMsg(msg, w, l) }.is_ok() {
                        return Some(LRESULT(0));
                    }
                }
            }
            None
        });
        if let Some(result) = handled {
            return result;
        }
    }
    unsafe { DefWindowProcW(hwnd, msg, w, l) }
}
struct Pidl(*mut Common::ITEMIDLIST);
fn menu_pidl(path: &Path) -> Result<Pidl> {
    let pointer = if crate::shell_folder::is_shell_path(path) {
        let bytes = crate::shell_folder::pidl(path)?;
        unsafe { ILClone(bytes.as_ptr().cast()) }
    } else {
        unsafe { ILCreateFromPathW(PCWSTR(wide(path).as_ptr())) }
    };
    anyhow::ensure!(!pointer.is_null(), "无法读取 Shell 菜单项目");
    Ok(Pidl(pointer))
}
impl Drop for Pidl {
    fn drop(&mut self) {
        unsafe {
            CoTaskMemFree(Some(self.0.cast()));
        }
    }
}
struct MenuWindow(HWND);
impl Drop for MenuWindow {
    fn drop(&mut self) {
        MENU.with(|v| *v.borrow_mut() = None);
        unsafe {
            let _ = DestroyWindow(self.0);
        }
    }
}
struct Popup(HMENU);
impl Drop for Popup {
    fn drop(&mut self) {
        unsafe {
            let _ = DestroyMenu(self.0);
        }
    }
}

/// Invoke one Shell verb through the Shell's registered command. Runs in a helper
/// process: verbs such as format/print/share show a modal dialog and block the
/// calling thread until it closes, which must never happen inside the application.
/// Show the Shell's format dialog for `drive` (a letter or `D:\`). Runs in an
/// elevated helper: `SHFormatDrive` formats from the calling process, so it needs
/// administrator rights, and its dialog is modal until the user closes it.
pub fn format_drive(drive: &str) -> Result<()> {
    let letter = format_drive_letter(drive)?;
    let index = (letter as u8 - b'A') as u32;
    let _com = Com::new()?;
    // SHFormatDrive requires a non-NULL parent, even inside a helper process.
    let module = unsafe { windows::Win32::System::LibraryLoader::GetModuleHandleW(None)? };
    let owner = MenuWindow(unsafe {
        CreateWindowExW(
            WS_EX_TOOLWINDOW,
            w!("STATIC"),
            w!("Rust Explorer"),
            WS_POPUP,
            CW_USEDEFAULT,
            CW_USEDEFAULT,
            1,
            1,
            None,
            None,
            Some(HINSTANCE(module.0)),
            None,
        )?
    });
    // Returns when the dialog closes (or immediately with SHFMT_ERROR on failure).
    let result = unsafe {
        windows::Win32::UI::Shell::SHFormatDrive(
            owner.0,
            index,
            windows::Win32::UI::Shell::SHFMT_ID_DEFAULT,
            windows::Win32::UI::Shell::SHFMT_OPT_FULL,
        )
    };
    format_result(result)
}

fn format_drive_letter(drive: &str) -> Result<char> {
    let bytes = drive.as_bytes();
    anyhow::ensure!(
        matches!(bytes, [letter] if letter.is_ascii_alphabetic())
            || matches!(bytes, [letter, b':'] if letter.is_ascii_alphabetic())
            || matches!(bytes, [letter, b':', b'\\' | b'/'] if letter.is_ascii_alphabetic()),
        "格式化需要准确的本地驱动器根路径：{drive}"
    );
    Ok((bytes[0] as char).to_ascii_uppercase())
}

fn format_result(result: u32) -> Result<()> {
    match SHFMT_RET(result) {
        SHFMT_ERROR => bail!("Windows 格式化对话框返回错误 (SHFMT_ERROR)"),
        SHFMT_NOFORMAT => bail!("Windows 无法格式化此驱动器 (SHFMT_NOFORMAT)"),
        // Closing/cancelling the dialog is not a successful format or an error.
        SHFMT_CANCEL => Ok(()),
        _ => Ok(()),
    }
}

/// Launch the Windows-owned formatting workflow, without interpreting the
/// elevated dialog host's eventual process exit code as a file operation result.
fn elevate_self(arguments: &[&str]) -> Result<()> {
    let file = wide(std::env::current_exe()?.as_os_str());
    let parameters = wide(arguments.join(" ").as_str());
    let verb = wide("runas");
    let mut info = SHELLEXECUTEINFOW {
        cbSize: size_of::<SHELLEXECUTEINFOW>() as u32,
        fMask: SEE_MASK_NOCLOSEPROCESS | SEE_MASK_FLAG_NO_UI,
        lpVerb: PCWSTR(verb.as_ptr()),
        lpFile: PCWSTR(file.as_ptr()),
        lpParameters: PCWSTR(parameters.as_ptr()),
        nShow: SW_SHOWNORMAL.0,
        ..Default::default()
    };
    unsafe { ShellExecuteExW(&mut info) }.context("无法以管理员身份启动该操作")?;
    if !info.hProcess.is_invalid() {
        // This request opens a system dialog; it does not perform a format.
        // Cancellation and closing the external host are handled by Windows.
        // Waiting here could leave the application busy after its dialog closes,
        // and an external host exit code is not a reliable formatting outcome.
        unsafe {
            let _ = CloseHandle(info.hProcess);
        }
    }
    Ok(())
}

fn invoke_verb(paths: &[PathBuf], verb: &str) -> Result<()> {
    // "Format" is not a registry verb: it comes from the Shell's drive menu and
    // needs the elevated format UI, so relaunch ourselves with `runas`.
    if verb.eq_ignore_ascii_case("format") {
        anyhow::ensure!(paths.len() == 1, "请仅选择一个要格式化的驱动器");
        let letter = format_drive_letter(&paths[0].to_string_lossy())?;
        elevate_self(&["--format-drive", &letter.to_string()])?;
        return Ok(());
    }
    if is_start_pin_verb(verb) {
        anyhow::ensure!(paths.len() == 1, "请仅选择一个项目");
        return invoke_start_pin(&paths[0], verb, HWND::default());
    }
    for path in paths {
        let file = wide(path.as_os_str());
        let action = wide(verb);
        let mut info = SHELLEXECUTEINFOW {
            cbSize: size_of::<SHELLEXECUTEINFOW>() as u32,
            // NO_UI suppresses the Shell's own error dialogs (which would block this
            // helper); the verb's own dialog, e.g. the format dialog, still opens.
            fMask: SEE_MASK_INVOKEIDLIST | SEE_MASK_NOASYNC | SEE_MASK_FLAG_NO_UI,
            lpVerb: PCWSTR(action.as_ptr()),
            lpFile: PCWSTR(file.as_ptr()),
            nShow: SW_SHOWNORMAL.0,
            ..Default::default()
        };
        unsafe { ShellExecuteExW(&mut info) }.context("无法执行该操作")?;
    }
    unsafe {
        pump_property_windows();
    }
    Ok(())
}

fn add_network_location() -> Result<()> {
    let mut directory = [0u16; 32768];
    let length = unsafe {
        windows::Win32::System::SystemInformation::GetSystemDirectoryW(Some(&mut directory))
    } as usize;
    anyhow::ensure!(
        length > 0 && length < directory.len(),
        "Windows System32 directory is unavailable"
    );
    let system = PathBuf::from(String::from_utf16_lossy(&directory[..length]));
    use std::os::windows::process::CommandExt;
    // Matches the installed Microsoft CommandStore Windows.AddNetworkLocation.
    // This only opens the wizard; no location is added without its own UI.
    std::process::Command::new(system.join("rundll32.exe"))
        .arg(format!(
            "{},AddNetPlaceRunDll",
            system.join("shwebsvc.dll").display()
        ))
        .creation_flags(0x08000000)
        .spawn()?;
    Ok(())
}

fn sharing_access(path: &Path, remove: bool) -> Result<()> {
    anyhow::ensure!(
        path.is_absolute() && path.is_dir(),
        "请选择要设置共享的文件夹"
    );
    // The two installed CommandStore handlers are distinct native workflows.
    // Never implement removal by changing ACLs, and never silently turn it
    // into the Specific Users workflow when the handler is unavailable.
    match invoke_sharing_menu(path, remove) {
        Ok(()) => return Ok(()),
        Err(error) if remove => return Err(error.context("Windows 无法打开删除访问权限界面")),
        Err(_) => {}
    }
    unsafe {
        use windows::Win32::System::LibraryLoader::*;
        // Official, verified two-argument entry point. It opens Windows UI;
        // no permission, share or ACL is changed by this application.
        if let Ok(module) = LoadLibraryExW(w!("ntshrui.dll"), None, LOAD_LIBRARY_SEARCH_SYSTEM32) {
            let entry = GetProcAddress(module, windows::core::s!("ShowShareFolderUI"));
            if let Some(entry) = entry {
                let show: unsafe extern "system" fn(HWND, PCWSTR) -> windows::core::HRESULT =
                    std::mem::transmute(entry);
                let result = show(HWND::default(), PCWSTR(wide(path).as_ptr()));
                let _ = FreeLibrary(module);
                result.ok()?;
                return Ok(());
            }
            let _ = FreeLibrary(module);
        }
        if SHObjectProperties(
            None,
            SHOP_FILEPATH,
            PCWSTR(wide(path).as_ptr()),
            w!("Sharing"),
        )
        .as_bool()
        {
            Ok(())
        } else {
            bail!("Windows 无法打开此文件夹的共享设置")
        }
    }
}

fn normalized_menu_title(value: &str) -> String {
    value
        .chars()
        .filter(|c| !matches!(c, '&' | '.' | '…') && !c.is_whitespace())
        .collect()
}
/// Inspect already populated submenu handles only. No WM_INITMENUPOPUP here:
/// selecting an unrelated command must not cold-load every Shell extension.
fn selected_menu_label(popup: HMENU, command: u32, depth: u8) -> Option<String> {
    if depth > 5 {
        return None;
    }
    unsafe {
        for index in 0..GetMenuItemCount(Some(popup)).clamp(0, 256) {
            let mut text = [0u16; 1024];
            let mut item = MENUITEMINFOW {
                cbSize: size_of::<MENUITEMINFOW>() as u32,
                fMask: MIIM_ID | MIIM_STRING | MIIM_SUBMENU,
                dwTypeData: windows::core::PWSTR(text.as_mut_ptr()),
                cch: text.len() as u32,
                ..Default::default()
            };
            if GetMenuItemInfoW(popup, index as u32, true, &mut item).is_err() {
                continue;
            }
            if item.wID == command {
                return Some(String::from_utf16_lossy(
                    &text[..text.iter().position(|c| *c == 0).unwrap_or(text.len())],
                ));
            }
            if !item.hSubMenu.is_invalid() {
                if let Some(label) = selected_menu_label(item.hSubMenu, command, depth + 1) {
                    return Some(label);
                }
            }
        }
    }
    None
}
fn selected_menu_path(popup: HMENU, command: u32, depth: u8) -> Option<Vec<MenuPathItem>> {
    if depth > 5 {
        return None;
    }
    unsafe {
        let mut ordinals: std::collections::HashMap<String, u32> = std::collections::HashMap::new();
        for index in 0..GetMenuItemCount(Some(popup)).clamp(0, 256) {
            let mut text = [0u16; 1024];
            let mut item = MENUITEMINFOW {
                cbSize: size_of::<MENUITEMINFOW>() as u32,
                fMask: MIIM_ID | MIIM_STRING | MIIM_SUBMENU,
                dwTypeData: windows::core::PWSTR(text.as_mut_ptr()),
                cch: text.len() as u32,
                ..Default::default()
            };
            if GetMenuItemInfoW(popup, index as u32, true, &mut item).is_err() {
                continue;
            }
            let label = String::from_utf16_lossy(
                &text[..text.iter().position(|c| *c == 0).unwrap_or(text.len())],
            );
            // Remember which of several equally titled siblings this is. The
            // rebuilt menu must not guess between "打开压缩包" (direct open) and
            // "打开压缩包" (open-with-type cascade) by title alone.
            let ordinal = {
                let counter = ordinals.entry(normalized_menu_title(&label)).or_insert(0);
                let ordinal = *counter;
                *counter += 1;
                ordinal
            };
            if item.wID == command {
                return Some(vec![MenuPathItem { label, ordinal }]);
            }
            if !item.hSubMenu.is_invalid() {
                if let Some(mut path) = selected_menu_path(item.hSubMenu, command, depth + 1) {
                    path.insert(0, MenuPathItem { label, ordinal });
                    return Some(path);
                }
            }
        }
    }
    None
}
/// One reconstructed entry of the selected menu level.
struct MenuCandidate {
    position: u32,
    id: u32,
    submenu: HMENU,
    disabled: bool,
    verb: String,
}
/// Pick the same entry the user clicked. Equal titles are common (7-Zip's two
/// "打开压缩包" entries); the extension's canonical verb is the strongest
/// cross-process identity, the ordinal among equal titles is the backup.
fn choose_candidate(
    candidates: &[MenuCandidate],
    ordinal: u32,
    expected_verb: &str,
) -> Option<usize> {
    let ordinal = ordinal as usize;
    if expected_verb.is_empty() {
        return candidates.get(ordinal).map(|_| ordinal);
    }
    let mut matching = candidates
        .iter()
        .enumerate()
        .filter(|(_, candidate)| candidate.verb == expected_verb);
    let Some((index, _)) = matching.next() else {
        // Some extensions only report the canonical verb in the displayed
        // menu. The unique same-title leaf remains safe when the rebuilt
        // handler supplies no verb, but a conflicting verb is not a match.
        return (ordinal == 0
            && candidates.len() == 1
            && candidates[0].verb.is_empty()
            && candidates[0].submenu.is_invalid())
        .then_some(0);
    };
    if matching.next().is_none() {
        return Some(index);
    }
    candidates
        .get(ordinal)
        .filter(|candidate| candidate.verb == expected_verb)
        .map(|_| ordinal)
}
/// Populate an extension-owned submenu before enumerating it. This mirrors
/// `menu_proc` while the menu is displayed: IContextMenu3 first, then
/// IContextMenu2. A handler that populates its submenu in `QueryContextMenu`
/// (7-Zip does) legitimately answers E_NOTIMPL; that must never abort the
/// selected command, only leave the already-populated submenu in place.
unsafe fn initialize_submenu(menu: &IContextMenu, submenu: HMENU, position: u32) {
    if let Ok(extension) = menu.cast::<IContextMenu3>() {
        let mut result = LRESULT(0);
        match unsafe {
            extension.HandleMenuMsg2(
                WM_INITMENUPOPUP,
                WPARAM(submenu.0 as usize),
                LPARAM(position as isize),
                Some(&mut result),
            )
        } {
            Ok(_) => return,
            Err(error) => menu_trace(format!(
                "menu: IContextMenu3 submenu init skipped for position {position}: {error}"
            )),
        }
    }
    if let Ok(extension) = menu.cast::<IContextMenu2>() {
        if let Err(error) = unsafe {
            extension.HandleMenuMsg(
                WM_INITMENUPOPUP,
                WPARAM(submenu.0 as usize),
                LPARAM(position as isize),
            )
        } {
            menu_trace(format!(
                "menu: IContextMenu2 submenu init skipped for position {position}: {error}"
            ));
        }
    }
}
unsafe fn registered_command_id(
    menu: &IContextMenu,
    popup: HMENU,
    path: &[String],
    ordinals: &[u32],
    leaf_verb: &str,
    initialized_submenu: bool,
) -> Result<u32> {
    anyhow::ensure!(
        !path.is_empty() && path.len() <= 6,
        "Invalid menu command path"
    );
    let start = std::time::Instant::now();
    let candidates = loop {
        let mut candidates = Vec::new();
        for position in 0..unsafe { GetMenuItemCount(Some(popup)) }.clamp(0, 256) {
            let mut text = [0u16; 1024];
            let mut item = MENUITEMINFOW {
                cbSize: size_of::<MENUITEMINFOW>() as u32,
                fMask: MIIM_ID | MIIM_STRING | MIIM_SUBMENU | MIIM_STATE,
                dwTypeData: windows::core::PWSTR(text.as_mut_ptr()),
                cch: text.len() as u32,
                ..Default::default()
            };
            unsafe { GetMenuItemInfoW(popup, position as u32, true, &mut item) }?;
            let label = String::from_utf16_lossy(
                &text[..text.iter().position(|c| *c == 0).unwrap_or(text.len())],
            );
            if normalized_menu_title(&label) == normalized_menu_title(&path[0]) {
                candidates.push(MenuCandidate {
                    position: position as u32,
                    id: item.wID,
                    submenu: item.hSubMenu,
                    disabled: item.fState.contains(MFS_DISABLED),
                    verb: canonical_verb(menu, item.wID),
                });
            }
        }
        if !candidates.is_empty()
            || !initialized_submenu
            || start.elapsed() >= std::time::Duration::from_millis(1500)
        {
            break candidates;
        }
        // Some handlers (notably Send To) publish children asynchronously.
        // Wait only in the invocation helper, after initializing the selected
        // submenu. The interactive menu never polls or loads other submenus.
        unsafe {
            MsgWaitForMultipleObjectsEx(None, 25, QS_ALLINPUT, MWMO_INPUTAVAILABLE);
            let mut message = MSG::default();
            while PeekMessageW(&mut message, None, 0, 0, PM_REMOVE).as_bool() {
                if message.message == WM_QUIT {
                    PostQuitMessage(message.wParam.0 as i32);
                    anyhow::bail!("Registered menu operation was cancelled");
                }
                let _ = TranslateMessage(&message);
                DispatchMessageW(&message);
                if start.elapsed() >= std::time::Duration::from_millis(1500) {
                    break;
                }
            }
        }
    };
    anyhow::ensure!(
        !candidates.is_empty(),
        "系统菜单已变化：没有找到所选命令，请重新打开菜单"
    );
    let expected_verb = if path.len() == 1 { leaf_verb } else { "" };
    let ordinal = ordinals.first().copied().unwrap_or(0);
    let chosen = choose_candidate(&candidates, ordinal, expected_verb).with_context(|| {
        format!(
            "系统菜单已变化：无法唯一确定“{}”命令，请重新打开菜单",
            path[0]
        )
    })?;
    let candidate = &candidates[chosen];
    anyhow::ensure!(
        !candidate.disabled,
        "系统菜单命令当前不可用，请重新打开菜单"
    );
    if path.len() == 1 {
        anyhow::ensure!(
            candidate.submenu.is_invalid() && (1..=0x6fff).contains(&candidate.id),
            "Invalid registered menu command"
        );
        return Ok(candidate.id);
    }
    anyhow::ensure!(
        !candidate.submenu.is_invalid(),
        "Registered submenu is missing"
    );
    unsafe { initialize_submenu(menu, candidate.submenu, candidate.position) };
    let rest = ordinals.get(1..).unwrap_or(&[]);
    unsafe { registered_command_id(menu, candidate.submenu, &path[1..], rest, leaf_verb, true) }
}
/// Shell's background Sharing submenu expects Explorer's IShellView site.
/// Keep the system's parent label, but give its context-appropriate commands application
/// routing. No extension submenu is initialized just to construct this menu.
unsafe fn bridge_sharing_submenu(
    popup: HMENU,
    path: &Path,
    commands: &mut Vec<String>,
) -> Result<Option<Popup>> {
    let title = sharing_native::parent_title(path)?;
    unsafe {
        for position in 0..GetMenuItemCount(Some(popup)).clamp(0, 256) {
            let mut text = [0u16; 1024];
            let mut item = MENUITEMINFOW {
                cbSize: size_of::<MENUITEMINFOW>() as u32,
                fMask: MIIM_STRING | MIIM_SUBMENU,
                dwTypeData: windows::core::PWSTR(text.as_mut_ptr()),
                cch: text.len() as u32,
                ..Default::default()
            };
            if GetMenuItemInfoW(popup, position as u32, true, &mut item).is_err()
                || item.hSubMenu.is_invalid()
            {
                continue;
            }
            let label = String::from_utf16_lossy(
                &text[..text.iter().position(|c| *c == 0).unwrap_or(text.len())],
            );
            if normalized_menu_title(&label) != normalized_menu_title(&title) {
                continue;
            }
            let titles = if sharing_native::is_root(path) {
                vec![(crate::i18n::text("高级共享…").to_owned(), "advanced-share")]
            } else {
                vec![
                    (sharing_native::title(path, true)?, "remove-access"),
                    (sharing_native::title(path, false)?, "grant-access"),
                ]
            };
            let replacement = CreatePopupMenu()?;
            for (text, action) in titles {
                let text: Vec<u16> = text.encode_utf16().chain(Some(0)).collect();
                let id = 0x9000 + commands.len();
                if let Err(error) = AppendMenuW(replacement, MF_STRING, id, PCWSTR(text.as_ptr())) {
                    let _ = DestroyMenu(replacement);
                    return Err(error.into());
                }
                commands.push(action.into());
            }
            let old = item.hSubMenu;
            item.fMask = MIIM_SUBMENU;
            item.hSubMenu = replacement;
            if let Err(error) = SetMenuItemInfoW(popup, position as u32, true, &item) {
                let _ = DestroyMenu(replacement);
                return Err(error.into());
            }
            // The root owns the replacement; retain the detached old handle only
            // until this menu closes, then release it on the same STA.
            return Ok(Some(Popup(old)));
        }
    }
    Ok(None)
}
fn invoke_sharing_menu(path: &Path, remove: bool) -> Result<()> {
    unsafe {
        let module = windows::Win32::System::LibraryLoader::GetModuleHandleW(None)?;
        let class = w!("RustExplorer.SharingCommand");
        RegisterClassW(&WNDCLASSW {
            lpfnWndProc: Some(menu_proc),
            hInstance: HINSTANCE(module.0),
            lpszClassName: class,
            ..Default::default()
        });
        let owner = MenuWindow(CreateWindowExW(
            WS_EX_TOOLWINDOW | WS_EX_LAYERED,
            class,
            w!("Rust Explorer"),
            WS_POPUP,
            0,
            0,
            1,
            1,
            None,
            None,
            Some(HINSTANCE(module.0)),
            None,
        )?);
        SetLayeredWindowAttributes(owner.0, COLORREF(0), 0, LWA_ALPHA)?;
        let pidl = Pidl(ILCreateFromPathW(PCWSTR(wide(path).as_ptr())));
        anyhow::ensure!(!pidl.0.is_null(), "Windows 无法解析此文件夹");
        let parent: IShellFolder = SHBindToParent(pidl.0, None)?;
        let children = [ILFindLastID(pidl.0) as *const Common::ITEMIDLIST];
        let menu: IContextMenu = parent.GetUIObjectOf(owner.0, &children, None)?;
        let popup = Popup(CreatePopupMenu()?);
        menu.QueryContextMenu(
            popup.0,
            0,
            1,
            0x6fff,
            CMF_NORMAL | CMF_CANRENAME | CMF_EXPLORE,
        )
        .ok()?;
        MENU.with(|value| *value.borrow_mut() = Some(menu.clone()));
        // GetTitle is a read-only, localized identity query. The private command
        // requires Explorer site state for GetState/Invoke, so invoke the same
        // command through the fully initialized Shell context menu instead.
        let title = normalized_menu_title(&sharing_native::title(path, remove)?);
        // Only initialize the installed Sharing submenu. Enumerating every
        // extension's submenu here can block on unrelated providers.
        let parent_title = sharing_native::parent_title(path).unwrap_or_default();
        let mut entries = Vec::new();
        for index in 0..GetMenuItemCount(Some(popup.0)).clamp(0, 256) {
            let mut text = [0u16; 1024];
            let mut item = MENUITEMINFOW {
                cbSize: size_of::<MENUITEMINFOW>() as u32,
                fMask: MIIM_ID | MIIM_STRING | MIIM_SUBMENU,
                dwTypeData: windows::core::PWSTR(text.as_mut_ptr()),
                cch: text.len() as u32,
                ..Default::default()
            };
            if GetMenuItemInfoW(popup.0, index as u32, true, &mut item).is_err()
                || item.hSubMenu.is_invalid()
            {
                continue;
            }
            let label = String::from_utf16_lossy(
                &text[..text.iter().position(|n| *n == 0).unwrap_or(text.len())],
            );
            let verb = canonical_verb(&menu, item.wID);
            if verb == "windows.share"
                || (!parent_title.is_empty()
                    && normalized_menu_title(&label) == normalized_menu_title(&parent_title))
            {
                if !item.hSubMenu.is_invalid() {
                    initialize_submenu(&menu, item.hSubMenu, index as u32);
                }
                entries = menu_entries(&menu, item.hSubMenu, 1);
                break;
            }
        }
        fn find<'a>(entries: &'a [MenuEntry], title: &str) -> Option<&'a MenuEntry> {
            entries.iter().find_map(|entry| {
                if normalized_menu_title(&entry.label) == title {
                    Some(entry)
                } else {
                    find(&entry.children, title)
                }
            })
        }
        // Canonical parent verbs vary across Windows versions; match the title
        // supplied by the installed command, including cascaded submenu entries.
        let target = find(&entries, &title);
        let target = target.context("系统共享菜单没有提供对应的访问权限操作")?;
        anyhow::ensure!(
            target.enabled && target.id > 0 && target.id <= 0x6fff,
            "当前文件夹不支持此共享操作"
        );
        let _ = ShowWindow(owner.0, SW_SHOW);
        let _ = SetForegroundWindow(owner.0);
        let mut info = CMINVOKECOMMANDINFOEX {
            cbSize: size_of::<CMINVOKECOMMANDINFOEX>() as u32,
            fMask: SEE_MASK_UNICODE,
            hwnd: owner.0,
            lpVerb: PCSTR((target.id as usize - 1) as *const u8),
            lpVerbW: PCWSTR((target.id as usize - 1) as *const u16),
            nShow: SW_SHOWNORMAL.0,
            ..Default::default()
        };
        menu.InvokeCommand(&mut info as *mut _ as *const CMINVOKECOMMANDINFO)?;
        pump_property_windows();
        Ok(())
    }
}

fn context_menu(paths: &[PathBuf], folder: &Path, x: i32, y: i32) -> Result<()> {
    let output = context_menu_options(
        paths,
        folder,
        x,
        y,
        Some(crate::theme::Theme::system().dark),
        false,
        false,
        MenuMode::Interactive,
        None,
        false,
        None,
    )?;
    print!("{output}");
    Ok(())
}

/// Convert a serialized window handle carried by a request into an `HWND`.
fn owner_hwnd(owner: u64) -> Option<HWND> {
    (owner != 0).then_some(HWND(owner as usize as *mut _))
}

/// HWND of the calling thread's active window. Passing it in a menu request makes
/// the menu run inside the application process, owned by that window, so the app
/// stays the active process (no helper steals activation).
pub fn active_window_owner() -> u64 {
    unsafe { windows::Win32::UI::Input::KeyboardAndMouse::GetActiveWindow().0 as usize as u64 }
}

pub enum Console {
    PowerShell,
    CommandPrompt,
    Terminal,
}

pub fn open_console(folder: &Path, console: Console) -> Result<()> {
    use std::os::windows::{ffi::OsStringExt, process::CommandExt};
    use windows::Win32::System::Threading::CREATE_NEW_CONSOLE;
    let console = match console {
        Console::Terminal => {
            if let Some(local_data) = std::env::var_os("LOCALAPPDATA") {
                let terminal = PathBuf::from(local_data).join(r"Microsoft\WindowsApps\wt.exe");
                // Pass the directory through the process working directory.
                // Windows Terminal interprets semicolons in its command line.
                if std::process::Command::new(terminal)
                    .args(["-d", "."])
                    .current_dir(folder)
                    .spawn()
                    .is_ok()
                {
                    return Ok(());
                }
            }
            Console::PowerShell
        }
        console => console,
    };
    let mut directory = [0; 260];
    let length = unsafe {
        windows::Win32::System::SystemInformation::GetSystemDirectoryW(Some(&mut directory))
    } as usize;
    anyhow::ensure!(
        length > 0 && length < directory.len(),
        "Cannot locate System32"
    );
    let (program, startup_arg) = match console {
        Console::PowerShell | Console::Terminal => {
            (r"WindowsPowerShell\v1.0\powershell.exe", "-NoLogo")
        }
        Console::CommandPrompt => ("cmd.exe", "/d"),
    };
    let executable =
        PathBuf::from(std::ffi::OsString::from_wide(&directory[..length])).join(program);
    let mut command = std::process::Command::new(executable);
    command
        .creation_flags(CREATE_NEW_CONSOLE.0)
        .arg(startup_arg);
    use std::path::{Component, Prefix};
    match (console, folder.components().next()) {
        (Console::CommandPrompt, Some(Component::Prefix(prefix)))
            if matches!(prefix.kind(), Prefix::UNC(..) | Prefix::VerbatimUNC(..)) =>
        {
            use std::os::windows::ffi::OsStrExt;
            // cmd.exe cannot start with a UNC working directory. Give pushd a
            // fixed command line and pass the path in the child environment.
            let path: Vec<_> = folder.as_os_str().encode_wide().collect();
            anyhow::ensure!(
                !path
                    .iter()
                    .any(|&unit| unit < 32 || unit == u16::from(b'"')),
                "Invalid network directory"
            );
            let path = if matches!(prefix.kind(), Prefix::VerbatimUNC(..)) {
                std::ffi::OsString::from_wide(
                    &[u16::from(b'\\'), u16::from(b'\\')]
                        .into_iter()
                        .chain(path[8..].iter().copied())
                        .collect::<Vec<_>>(),
                )
            } else {
                folder.as_os_str().to_owned()
            };
            command
                .env("RUST_EXPLORER_CMD_DIRECTORY", path)
                .args(["/e:on", "/v:off", "/k"])
                .raw_arg(r#"pushd "%RUST_EXPLORER_CMD_DIRECTORY%""#);
        }
        _ => {
            command.current_dir(folder);
        }
    }
    command.spawn()?;
    Ok(())
}

#[derive(Serialize)]
struct MenuEntry {
    label: String,
    verb: String,
    id: u32,
    enabled: bool,
    children: Vec<MenuEntry>,
}
unsafe fn menu_entries(menu: &IContextMenu, popup: HMENU, depth: u8) -> Vec<MenuEntry> {
    if depth > 5 {
        return Vec::new();
    }
    let mut result = Vec::new();
    for index in 0..unsafe { GetMenuItemCount(Some(popup)) }.clamp(0, 256) {
        let mut text = [0u16; 1024];
        let mut item = MENUITEMINFOW {
            cbSize: size_of::<MENUITEMINFOW>() as u32,
            fMask: MIIM_STRING | MIIM_ID | MIIM_SUBMENU | MIIM_STATE | MIIM_FTYPE,
            dwTypeData: windows::core::PWSTR(text.as_mut_ptr()),
            cch: text.len() as u32,
            ..Default::default()
        };
        if unsafe { GetMenuItemInfoW(popup, index as u32, true, &mut item) }.is_err()
            || item.fType.contains(MFT_SEPARATOR)
        {
            continue;
        }
        let children = if !item.hSubMenu.is_invalid() {
            unsafe { initialize_submenu(menu, item.hSubMenu, index as u32) };
            unsafe { menu_entries(menu, item.hSubMenu, depth + 1) }
        } else {
            Vec::new()
        };
        result.push(MenuEntry {
            label: String::from_utf16_lossy(
                &text[..text
                    .iter()
                    .position(|value| *value == 0)
                    .unwrap_or(text.len())],
            ),
            verb: canonical_verb(menu, item.wID),
            id: item.wID,
            enabled: !item.fState.contains(MFS_DISABLED),
            children,
        });
    }
    result
}
fn canonical_verb(menu: &IContextMenu, command: u32) -> String {
    if command == 0 || command > 0x6fff {
        return String::new();
    }
    let mut verb = [0u8; 256];
    unsafe {
        let _ = menu.GetCommandString(
            command as usize - 1,
            GCS_VERBA,
            None,
            windows::core::PSTR(verb.as_mut_ptr()),
            verb.len() as u32,
        );
    }
    String::from_utf8_lossy(
        &verb[..verb
            .iter()
            .position(|value| *value == 0)
            .unwrap_or(verb.len())],
    )
    .to_ascii_lowercase()
}
fn is_start_pin_verb(verb: &str) -> bool {
    matches!(
        verb,
        "pintostartscreen" | "unpinfromstartscreen" | "startpin" | "startunpin"
    )
}

/// Per-menu cache for `GetCommandString`. A rich context menu queries the same
/// command ids three times (insert position, host-verb filtering, selected verb);
/// every miss is a cross-module call into a third-party handler.
struct VerbCache<'a> {
    menu: &'a IContextMenu,
    cache: std::collections::HashMap<u32, String>,
}
impl<'a> VerbCache<'a> {
    fn new(menu: &'a IContextMenu) -> Self {
        Self {
            menu,
            cache: std::collections::HashMap::new(),
        }
    }
    fn verb(&mut self, command: u32) -> String {
        if let Some(value) = self.cache.get(&command) {
            return value.clone();
        }
        let value = canonical_verb(self.menu, command);
        self.cache.insert(command, value.clone());
        value
    }
}

fn start_pin_failure(error: windows::core::Error) -> anyhow::Error {
    if error.code() == windows::core::HRESULT(0x80070005u32 as i32) {
        anyhow::anyhow!(
            "Windows 拒绝执行“固定到开始/从开始取消固定”（0x80070005）。这不一定是文件访问权限不足，也可能受到开始菜单策略或系统 Shell 限制。请在 Windows 资源管理器中对该项目执行此操作。未修改权限或尝试管理员重试。系统信息：{error}"
        )
    } else {
        anyhow::Error::new(error).context("Windows 无法执行开始菜单固定操作")
    }
}

/// Let ShellExecute bind the item's own IContextMenu handler. NOASYNC is
/// intentional: this isolated menu host can exit once the invocation finishes.
/// ASYNCOK would require a longer-lived thread reference/message loop.
fn invoke_start_pin(path: &Path, verb: &str, owner: HWND) -> Result<()> {
    anyhow::ensure!(is_start_pin_verb(verb), "Invalid Start pin verb");
    let file = wide(path);
    let verb = wide(verb);
    let mut info = SHELLEXECUTEINFOW {
        cbSize: size_of::<SHELLEXECUTEINFOW>() as u32,
        fMask: SEE_MASK_INVOKEIDLIST | SEE_MASK_NOASYNC | SEE_MASK_FLAG_NO_UI,
        hwnd: owner,
        lpFile: PCWSTR(file.as_ptr()),
        lpVerb: PCWSTR(verb.as_ptr()),
        nShow: SW_SHOWNORMAL.0,
        ..Default::default()
    };
    unsafe { ShellExecuteExW(&mut info) }.map_err(start_pin_failure)?;
    unsafe {
        pump_property_windows();
    }
    Ok(())
}
#[allow(clippy::too_many_arguments)]
#[derive(Clone, Copy, PartialEq, Eq)]
enum MenuMode {
    Interactive,
    Inspect,
    Prewarm,
}

fn context_menu_options(
    paths: &[PathBuf],
    folder: &Path,
    x: i32,
    y: i32,
    dark: Option<bool>,
    computer: bool,
    expanded: bool,
    mode: MenuMode,
    mut options: Option<native_menu::Options>,
    quick_access_pinned: bool,
    app_owner: Option<HWND>,
) -> Result<String> {
    let inspect = mode == MenuMode::Inspect;
    let _activation_scope = MenuActivationScope::enter()?;
    let mut output = String::new();
    macro_rules! emit {
        ($($arg:tt)*) => {{
            output.push_str(&format!($($arg)*));
            output.push('\n');
        }};
    }
    menu_trace(format!(
        "menu: begin paths={} folder={}",
        paths.len(),
        folder.display()
    ));
    unsafe {
        let module = windows::Win32::System::LibraryLoader::GetModuleHandleW(None)?;
        let class = w!("RustExplorer.ShellMenu");
        let wc = WNDCLASSW {
            lpfnWndProc: Some(menu_proc),
            hInstance: HINSTANCE(module.0),
            lpszClassName: class,
            ..Default::default()
        };
        RegisterClassW(&wc);
        // A 1x1 popup with nothing painted is already invisible. Do NOT make it
        // layered: a freshly created layered window that the compositor has not
        // shown yet makes the Shell cancel the first menu it owns (the retry used
        // to succeed only because the window had been composed by then).
        // Keep the STA host independent during Shell extension enumeration.
        // Cross-thread parenting connects Win32 input queues and can make an
        // extension blocked in QueryContextMenu stall the application window.
        // The caller's owner remains in the request and is attached to this same
        // HWND before tracking, preserving native menu activation.
        let hwnd = CreateWindowExW(
            WS_EX_TOOLWINDOW,
            class,
            w!("Rust Explorer"),
            if mode != MenuMode::Interactive || app_owner.is_some() {
                WS_POPUP
            } else {
                WS_POPUP | WS_VISIBLE
            },
            x,
            y,
            1,
            1,
            None,
            None,
            Some(HINSTANCE(module.0)),
            None,
        )?;
        let _owner = MenuWindow(hwnd);
        menu_trace("menu: owner window ready");
        let _ = windows::Win32::Graphics::Gdi::UpdateWindow(hwnd);
        if let Some(dark) = dark {
            native_menu::configure_theme(hwnd, dark);
        }
        let menu: IContextMenu = if computer {
            let mut raw = ptr::null_mut();
            SHParseDisplayName(
                w!("::{20D04FE0-3AEA-1069-A2D8-08002B30309D}"),
                None,
                &mut raw,
                0,
                None,
            )?;
            let pidl = Pidl(raw);
            let parent: IShellFolder = SHBindToParent(pidl.0, None)?;
            let children = [ILFindLastID(pidl.0) as *const Common::ITEMIDLIST];
            parent.GetUIObjectOf(hwnd, &children, None)?
        } else if paths.is_empty() {
            let pidl = menu_pidl(folder)?;
            if pidl.0.is_null() {
                bail!("无法读取文件夹菜单");
            }
            let desktop: IShellFolder = SHGetDesktopFolder()?;
            let folder: IShellFolder = desktop.BindToObject(pidl.0, None)?;
            folder.CreateViewObject(hwnd)?
        } else {
            let mut items = Vec::new();
            for path in paths {
                let pidl = menu_pidl(path)?;
                if pidl.0.is_null() {
                    bail!("无法读取文件菜单");
                }
                items.push(pidl);
            }
            let parent: IShellFolder = SHBindToParent(items[0].0, None)?;
            // Cross-folder selections are exposed through IShellItemArray's data object.
            let first_parent = paths[0]
                .parent()
                .map(|parent| parent.to_string_lossy().to_lowercase());
            let same_parent = paths.iter().all(|p| {
                p.parent()
                    .map(|parent| parent.to_string_lossy().to_lowercase())
                    == first_parent
            });
            if !same_parent {
                bail!("跨目录多选菜单请先打开所在位置；复制/移动/删除仍支持跨目录多选");
            }
            let children: Vec<*const Common::ITEMIDLIST> = items
                .iter()
                .map(|v| ILFindLastID(v.0) as *const _)
                .collect();
            parent.GetUIObjectOf(hwnd, &children, None)?
        };
        menu_trace("menu: QueryContextMenu starting");
        let popup = Popup(CreatePopupMenu()?);
        menu.QueryContextMenu(
            popup.0,
            0,
            1,
            0x6fff,
            CMF_NORMAL | CMF_CANRENAME | CMF_EXPLORE,
        )
        .ok()?;
        menu_trace(format!(
            "menu: QueryContextMenu done, {} items",
            GetMenuItemCount(Some(popup.0))
        ));
        // QueryContextMenu loads the handlers. Recursively opening submenus here
        // starts unrelated Shell work (e.g. cloud and network discovery) at startup.
        if mode == MenuMode::Prewarm {
            return Ok(output);
        }
        MENU.with(|v| *v.borrow_mut() = Some(menu.clone()));
        let mut verbs = VerbCache::new(&menu);
        if let Some(options) = &mut options {
            options.folder = !paths.is_empty() && paths.iter().any(|path| is_folder(path));
            options.folder_insert = if options.folder {
                (0..GetMenuItemCount(Some(popup.0)))
                    .find(|position| verbs.verb(GetMenuItemID(popup.0, *position)) == "open")
                    .map(|position| position as u32 + 1)
                    .unwrap_or(0)
            } else {
                0
            };
        }
        let mut commands = if let Some(options) = &options {
            // Shell view commands need our own IShellView state; keep all other
            // provider commands, including the real New and sharing submenus.
            for position in (0..GetMenuItemCount(Some(popup.0))).rev() {
                let verb = verbs.verb(GetMenuItemID(popup.0, position));
                if matches!(verb.as_str(), "undo" | "redo")
                    || (paths.is_empty()
                        && matches!(
                            verb.as_str(),
                            "view" | "arrange" | "sort" | "groupby" | "refresh"
                        ))
                {
                    DeleteMenu(popup.0, position as u32, MF_BYPOSITION)?;
                }
            }
            native_menu::augment(popup.0, options, paths.is_empty())?
        } else {
            Vec::new()
        };
        let sharing_path = if paths.len() == 1 { &paths[0] } else { folder };
        let _detached_sharing =
            if app_owner.is_some() && !computer && paths.len() <= 1 && sharing_path.is_dir() {
                // Failure to find/install this optional bridge leaves the original
                // menu intact; owner/STA/message-pump lifecycle remains unchanged.
                bridge_sharing_submenu(popup.0, sharing_path, &mut commands)
                    .ok()
                    .flatten()
            } else {
                None
            };
        if quick_access_pinned {
            // The file-system folder menu always exposes `pintohome`, even for a
            // folder that is already in Quick Access. Present the truthful action
            // instead; the selection is intercepted below and routed to the
            // canonical remove/unpin verb.
            for position in 0..GetMenuItemCount(Some(popup.0)) {
                let id = GetMenuItemID(popup.0, position);
                if verbs.verb(id) == "pintohome" {
                    let text = wide("从快速访问中移除");
                    let _ = ModifyMenuW(
                        popup.0,
                        position as u32,
                        MF_BYPOSITION | MF_STRING,
                        id as usize,
                        PCWSTR(text.as_ptr()),
                    );
                    break;
                }
            }
        }
        if inspect {
            emit!(
                "{}",
                serde_json::to_string(&menu_entries(&menu, popup.0, 0))?
            );
            return Ok(output);
        }
        if computer {
            // "This PC" is a virtual root. A Quick Access pin for it is a dead
            // link, so drop the provider entry and never add an application one.
            for position in (0..GetMenuItemCount(Some(popup.0))).rev() {
                if verbs.verb(GetMenuItemID(popup.0, position)) == "pintohome" {
                    menu_trace(format!(
                        "menu: removed pintohome from This PC menu at position {position}"
                    ));
                    DeleteMenu(popup.0, position as u32, MF_BYPOSITION)?;
                }
            }
            for (position, id, label) in [
                (0, 0x8000, if expanded { "折叠" } else { "展开" }),
                (1, 0x8001, "在新标签页中打开"),
                (2, 0x8002, "在新窗口中打开"),
            ] {
                InsertMenuW(
                    popup.0,
                    position,
                    MF_BYPOSITION | MF_STRING,
                    id,
                    PCWSTR(wide(label).as_ptr()),
                )?;
            }
            // Guarantee a rename entry: the window owns the name and shows its
            // inline editor on the "This PC" label, whatever the Shell offers.
            let native_rename = (0..GetMenuItemCount(Some(popup.0)))
                .any(|index| verbs.verb(GetMenuItemID(popup.0, index)) == "rename");
            if !native_rename {
                InsertMenuW(
                    popup.0,
                    3,
                    MF_BYPOSITION | MF_STRING,
                    0x8005,
                    crate::i18n::wide("重命名(&M)"),
                )?;
            }
            InsertMenuW(
                popup.0,
                if native_rename { 3 } else { 4 },
                MF_BYPOSITION | MF_SEPARATOR,
                0,
                PCWSTR::null(),
            )?;
            AppendMenuW(
                popup.0,
                MF_STRING,
                0x8004,
                crate::i18n::wide("添加网络位置(&L)…"),
            )?;
        }
        if REGISTERED_SELECTION.with(|pending| pending.borrow().is_none())
            && !wait_for_context_gesture(hwnd, x, y)
        {
            return Ok(output);
        }
        // Only a helper process has to fight for the foreground. In-process the
        // application is already active, and claiming it would drop the main
        // window's active frame for as long as the menu is open.
        if app_owner.is_none() {
            let _ = ShowWindow(hwnd, SW_SHOW);
            claim_menu_foreground(hwnd);
        }
        menu_trace(format!(
            "host: showing menu at {x},{y} (foreground={} active={} rb_down={})",
            GetForegroundWindow() == hwnd,
            windows::Win32::UI::Input::KeyboardAndMouse::GetActiveWindow() == hwnd,
            (windows::Win32::UI::Input::KeyboardAndMouse::GetAsyncKeyState(
                windows::Win32::UI::Input::KeyboardAndMouse::VK_RBUTTON.0 as i32
            ) as u16
                & 0x8000)
                != 0
        ));
        // One shot: the gesture is already debounced (wait for the release, 12 px of
        // press-to-release travel) and the menu is shown in-process, so it no longer
        // needs the old "re-show when it vanishes too fast" retry loop.
        // Shell extensions can alter the process menu theme while constructing
        // a file menu. Reapply after QueryContextMenu, immediately before showing
        // it, just as for folder/background menus. Preserve the same owner/STA.
        if let Some(dark) = dark {
            native_menu::configure_theme(hwnd, dark);
        }
        let started = std::time::Instant::now();
        let requested = REGISTERED_SELECTION.with(|pending| pending.borrow().clone());
        let command = if let Some(selection) = requested {
            registered_command_id(
                &menu,
                popup.0,
                &selection.path,
                &selection.ordinals,
                &selection.verb,
                false,
            )?
        } else {
            let dismissal = MENU_DISMISSAL.with(|slot| slot.borrow().clone());
            if app_owner.is_some_and(|owner| !IsWindow(Some(owner)).as_bool())
                || dismissal
                    .as_ref()
                    .is_some_and(|state| !state.begin_tracking(hwnd))
            {
                menu_trace("host: skipped dismissed menu before tracking");
                return Ok(output);
            }
            if let Some(owner) = app_owner {
                SetWindowLongW(hwnd, GWL_STYLE, WS_CHILD.0 as i32);
                let result = SetParent(hwnd, Some(owner));
                if GetParent(hwnd).ok() != Some(owner) {
                    result.context("Could not attach the native menu to its owner")?;
                    bail!("Native menu owner changed during attachment");
                }
                let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
                menu_trace("host: attached to application owner");
            }
            let command = TrackPopupMenuEx(
                popup.0,
                (TPM_RETURNCMD | TPM_RIGHTBUTTON).0,
                x,
                y,
                hwnd,
                None,
            )
            .0 as u32;
            if let Some(state) = dismissal {
                state.0.lock().unwrap().popup_owner = None;
            }
            if app_owner.is_some() && IsWindow(Some(hwnd)).as_bool() {
                // Extension callbacks and COM releases after tracking should
                // also run without sharing the main window's input queue.
                let _ = ShowWindow(hwnd, SW_HIDE);
                // The user already chose a command; a detach failure must not
                // discard it. The host window is destroyed right after anyway.
                if let Err(error) = SetParent(hwnd, None) {
                    menu_trace(format!("host: detach failed: {error:?}"));
                } else {
                    SetWindowLongW(hwnd, GWL_STYLE, WS_POPUP.0 as i32);
                }
            }
            command
        };
        menu_trace(format!(
            "host: menu returned command {command} after {} ms (GetLastError={:?})",
            started.elapsed().as_millis(),
            GetLastError()
        ));
        let _ = PostMessageW(Some(hwnd), WM_NULL, WPARAM(0), LPARAM(0));
        if let Some(action) = (command as usize)
            .checked_sub(0x9000)
            .and_then(|index| commands.get(index))
        {
            emit!("command:{action}");
            return Ok(output);
        }
        if computer {
            if command == 0x8004 {
                add_network_location()?;
                return Ok(output);
            }
            let action = match command {
                0x8000 => Some("computer-expand"),
                0x8001 => Some("computer-tab"),
                0x8002 => Some("computer-window"),
                0x8005 => Some("computer-rename"),
                _ => None,
            };
            if let Some(action) = action {
                emit!("command:{action}");
                return Ok(output);
            }
        }
        if command > 0 {
            let verb = verbs.verb(command as u32);
            // Sharing submenu children do not consistently provide canonical
            // verbs. Resolve only the selected item's existing label, after the
            // popup closes; never eagerly load submenus before displaying it.
            let sharing_path = if paths.len() == 1 { &paths[0] } else { folder };
            if app_owner.is_some()
                && paths.len() <= 1
                && (verb.is_empty() || verb.contains("share"))
                && sharing_path.is_dir()
            {
                if let Some(label) = selected_menu_label(popup.0, command as u32, 0) {
                    for (remove, action) in [(false, "grant-access"), (true, "remove-access")] {
                        if sharing_native::title(sharing_path, remove).is_ok_and(|title| {
                            normalized_menu_title(&title) == normalized_menu_title(&label)
                        }) {
                            emit!("command:{action}");
                            return Ok(output);
                        }
                    }
                }
            }
            menu_trace(format!(
                "menu: chosen verb {verb:?} command={command} paths={}",
                paths.len()
            ));
            if verb == "pintohome" && !computer && paths.len() == 1 {
                // Route the Quick Access toggle through the canonical verbs so the
                // pinned state always matches the label the menu showed.
                if app_owner.is_some() {
                    let request = Request::QuickAccessPin {
                        path: paths[0].clone(),
                        pinned: !quick_access_pinned,
                    };
                    emit!("command:shell-verb:{}", serde_json::to_string(&request)?);
                    return Ok(output);
                }
                if crate::quick_access::set_pinned(&paths[0], !quick_access_pinned).is_ok() {
                    emit!(
                        "command:{}",
                        if quick_access_pinned {
                            "quick-unpinned"
                        } else {
                            "quick-pinned"
                        }
                    );
                    return Ok(output);
                }
            }
            if computer && verb == "pintohome" {
                // "This PC" is a namespace root, not a folder: pinning it yields
                // a Quick Access entry that cannot be opened. The item is also
                // removed when the menu is built; never route this verb.
                menu_trace("menu: ignored pintohome on This PC");
                return Ok(output);
            }
            if computer && verb == "rename" {
                // The window owns the name: it shows an inline editor at the
                // "This PC" label and sends the resulting name back.
                emit!("command:computer-rename");
                return Ok(output);
            }
            if computer && matches!(verb.as_str(), "properties" | "open" | "explore") {
                emit!(
                    "command:{}",
                    match verb.as_str() {
                        "properties" => "computer-properties",
                        _ => "computer-open",
                    }
                );
                return Ok(output);
            }
            if verb == "rename" {
                emit!("rename");
                return Ok(output);
            }
            if verb == "properties" {
                emit!("properties");
                return Ok(output);
            }
            if paths.is_empty() && verb == "newfolder" {
                // Shell's New handler expects an Explorer IShellView for rename
                // activation. Let our existing asynchronous create/select/rename
                // workflow own this operation instead.
                emit!("command:new-folder");
                return Ok(output);
            }
            if matches!(verb.as_str(), "open" | "explore") && !paths.is_empty() {
                emit!("command:file-open");
                return Ok(output);
            }
            // The Shell's own "open in new window / tab" verbs launch a brand-new
            // process, which cannot inherit this window's view settings. Route them
            // through the application so the new window matches the current one.
            if let Some(kind) = verb.strip_prefix("opennew") {
                menu_trace(format!("menu: verb {verb} routed as a new window request"));
                let _ = kind;
                emit!(
                    "command:{}",
                    if verb.contains("tab") {
                        "open-new-tab"
                    } else {
                        "open-new-window"
                    }
                );
                return Ok(output);
            }
            // The Shell copy/cut verbs can fail or leave an empty clipboard when
            // invoked from this short-lived menu host. Write CF_HDROP ourselves
            // so a traditional-menu Copy always lands on the Windows clipboard.
            if matches!(verb.as_str(), "copy" | "cut") && !paths.is_empty() {
                crate::shell::copy_to_clipboard(paths, verb == "cut")?;
                return Ok(output);
            }
            if matches!(verb.as_str(), "format" | "print" | "share" | "burn") {
                // Return the request to the UI so failures are displayed, instead
                // of discarding them in an unobserved detached thread.
                let request = Request::InvokeVerb {
                    paths: if paths.is_empty() {
                        vec![folder.to_path_buf()]
                    } else {
                        paths.to_vec()
                    },
                    verb: verb.clone(),
                };
                emit!("command:shell-verb:{}", serde_json::to_string(&request)?);
                return Ok(output);
            }
            // `delete` and `paste` show a confirmation/progress dialog and, with
            // SEE_MASK_NOASYNC, block the calling thread until they finish. Now that
            // the menu runs inside the application, blocking here would freeze the
            // menu task forever, so route them to the application's own paths, which
            // run in an isolated helper and keep the UI responsive.
            if matches!(verb.as_str(), "delete" | "paste") {
                emit!("command:file-{verb}");
                return Ok(output);
            }
            // The menu itself stays in-process with its owner. Only the selected
            // extension command crosses into the cancellable operation lifecycle:
            // extensions may block in InvokeCommand or keep modal windows alive.
            if app_owner.is_some() {
                let selection = selected_menu_path(popup.0, command, 0)
                    .context("Could not identify the selected registered command")?;
                let request = Request::InvokeRegistered {
                    paths: paths.to_vec(),
                    folder: folder.to_path_buf(),
                    menu_path: selection.iter().map(|entry| entry.label.clone()).collect(),
                    menu_ordinals: selection.iter().map(|entry| entry.ordinal).collect(),
                    menu_verb: canonical_verb(&menu, command),
                    computer,
                };
                emit!("command:shell-verb:{}", serde_json::to_string(&request)?);
                return Ok(output);
            }
            let mut info = CMINVOKECOMMANDINFOEX {
                cbSize: size_of::<CMINVOKECOMMANDINFOEX>() as u32,
                // Owner-backed UI menus returned above. This is an operation
                // helper/legacy caller, which must keep COM alive until completion.
                fMask: SEE_MASK_UNICODE | SEE_MASK_NOASYNC,
                hwnd,
                lpVerb: PCSTR((command as usize - 1) as *const u8),
                lpVerbW: PCWSTR((command as usize - 1) as *const u16),
                nShow: SW_SHOWNORMAL.0,
                ..Default::default()
            };
            let invoked = menu.InvokeCommand(&mut info as *mut _ as *const CMINVOKECOMMANDINFO);
            if is_start_pin_verb(&verb) {
                invoked.map_err(start_pin_failure)?;
            } else {
                invoked?;
            }
            if verb == "delete" {
                // The helper waits for the native operation before the UI
                // requests its next directory snapshot.
                emit!("refresh");
            }
            if verb == "pintohome" {
                // Multi-selection pins (and any fallback) happen inside the Shell;
                // ask the UI to pull the new Quick Access state immediately.
                emit!("command:quick-pinned");
            }
            if let Ok(owner) = GetClipboardOwner() {
                let mut pid = 0;
                GetWindowThreadProcessId(owner, Some(&mut pid));
                if pid == std::process::id() {
                    let _ = OleFlushClipboard();
                }
            }
            // Format, device and Shell extension dialogs may be modeless in
            // this STA. Do not destroy their process immediately after Invoke.
            if !matches!(
                verb.as_str(),
                "copy" | "cut" | "copyaspath" | "pintohome" | "unpinfromhome"
            ) {
                pump_property_windows_scoped(app_owner.is_some());
            }
        }
        Ok(output)
    }
}
