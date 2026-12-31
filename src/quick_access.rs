//! Read Explorer's current Quick Access namespace without changing its pin records.
//! Run this in a disposable helper: third-party namespace extensions can block COM.
use anyhow::{Result, bail, ensure};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use windows::{
    Win32::{
        System::{
            Com::*,
            SystemServices::{SFGAO_FILESYSTEM, SFGAO_FOLDER},
        },
        UI::Shell::*,
    },
    core::{Interface, PCSTR, PCWSTR, PSTR, w},
};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Item {
    pub name: String,
    pub path: PathBuf,
    /// None means the namespace did not expose reliable canonical pin verbs.
    #[serde(default)]
    pub pinned: Option<bool>,
    #[serde(default)]
    pub file_favorite: bool,
}

struct MenuInventory {
    menu: IContextMenu,
    commands: Vec<(u32, String)>,
}
fn inventory(item: &IShellItem) -> Result<MenuInventory> {
    use windows::Win32::UI::WindowsAndMessaging::*;
    unsafe {
        let menu: IContextMenu = item.BindToHandler(None, &BHID_SFUIObject)?;
        let popup = CreatePopupMenu()?;
        struct Popup(HMENU);
        impl Drop for Popup {
            fn drop(&mut self) {
                unsafe {
                    let _ = DestroyMenu(self.0);
                }
            }
        }
        let _popup = Popup(popup);
        menu.QueryContextMenu(popup, 0, 1, 0x6fff, CMF_NORMAL)
            .ok()?;
        let mut commands = Vec::new();
        for index in 0..GetMenuItemCount(Some(popup)).max(0) {
            let id = GetMenuItemID(popup, index);
            if !(1..=0x6fff).contains(&id) {
                continue;
            }
            let mut verb = [0u8; 256];
            if menu
                .GetCommandString(
                    (id - 1) as usize,
                    GCS_VERBA,
                    None,
                    PSTR(verb.as_mut_ptr()),
                    verb.len() as u32,
                )
                .is_ok()
            {
                let n = verb.iter().position(|c| *c == 0).unwrap_or(verb.len());
                commands.push((
                    id - 1,
                    String::from_utf8_lossy(&verb[..n]).to_ascii_lowercase(),
                ));
            }
        }
        Ok(MenuInventory { menu, commands })
    }
}
fn pin_state(commands: &[(u32, String)]) -> Option<bool> {
    if commands.iter().any(|(_, verb)| verb == "unpinfromhome") {
        Some(true)
    } else if commands.iter().any(|(_, verb)| verb == "pintohome") {
        Some(false)
    } else {
        None
    }
}

pub fn same_path(left: &std::path::Path, right: &std::path::Path) -> bool {
    use std::os::windows::ffi::OsStrExt;
    use windows::Win32::Globalization::{CSTR_EQUAL, CompareStringOrdinal};
    let left: Vec<u16> = left.as_os_str().encode_wide().collect();
    let right: Vec<u16> = right.as_os_str().encode_wide().collect();
    unsafe { CompareStringOrdinal(&left, &right, true) == CSTR_EQUAL }
}

unsafe fn namespace_item(path: &std::path::Path) -> Result<Option<IShellItem>> {
    unsafe {
        let root: IShellItem = SHCreateItemFromParsingName(
            w!("shell:::{679f85cb-0220-4080-b29b-5540cc05aab6}"),
            None,
        )?;
        let enumeration: IEnumShellItems = root.BindToHandler(None, &BHID_EnumItems)?;
        loop {
            let mut fetched = 0;
            let mut batch = [None];
            enumeration.Next(&mut batch, Some(&mut fetched))?;
            if fetched == 0 {
                break;
            }
            if let Some(item) = batch[0].take() {
                if display_name(&item, SIGDN_FILESYSPATH)
                    .is_ok_and(|value| same_path(std::path::Path::new(&value), path))
                {
                    return Ok(Some(item));
                }
            }
        }
        Ok(None)
    }
}

/// Invoke only the requested built-in Shell verb; never choose a localized label.
/// Called in the disposable --shell worker, never on the UI thread.
pub fn set_pinned(path: &std::path::Path, pinned: bool) -> Result<()> {
    use windows::{Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL, core::HSTRING};
    ensure!(path.is_dir(), "系统快速访问仅支持文件夹");
    unsafe {
        CoInitializeEx(None, COINIT_APARTMENTTHREADED).ok()?;
        let _apartment = Apartment;
        // The filesystem folder menu can expose "pintohome" even when the
        // folder is pinned. Unpin must use its Quick Access namespace identity.
        let item: IShellItem = match namespace_item(path)? {
            Some(item) => item,
            None if !pinned => return Ok(()),
            None => SHCreateItemFromParsingName(&HSTRING::from(path.as_os_str()), None)?,
        };
        let inventory = inventory(&item)?;
        if pinned && pin_state(&inventory.commands) == Some(true) {
            return Ok(());
        }
        let expected = if pinned {
            &["pintohome"][..]
        } else {
            &["unpinfromhome", "removefromhome"][..]
        };
        let Some((id, _)) = expected
            .iter()
            .find_map(|expected| inventory.commands.iter().find(|(_, verb)| verb == expected))
        else {
            bail!(
                "Windows 未提供此文件夹的快速访问{}命令",
                if pinned { "固定" } else { "取消固定" }
            );
        };
        let info = CMINVOKECOMMANDINFOEX {
            cbSize: std::mem::size_of::<CMINVOKECOMMANDINFOEX>() as u32,
            fMask: SEE_MASK_UNICODE,
            lpVerb: PCSTR(*id as usize as *const u8),
            lpVerbW: PCWSTR(*id as usize as *const u16),
            nShow: SW_SHOWNORMAL.0,
            ..Default::default()
        };
        inventory
            .menu
            .InvokeCommand(&info as *const _ as *const CMINVOKECOMMANDINFO)?;
    }
    Ok(())
}

struct Apartment;
impl Drop for Apartment {
    fn drop(&mut self) {
        unsafe { CoUninitialize() }
    }
}

unsafe fn display_name(item: &IShellItem, kind: SIGDN) -> Result<String> {
    let value = unsafe { item.GetDisplayName(kind)? };
    let result = unsafe { value.to_string() };
    unsafe { CoTaskMemFree(Some(value.0.cast())) };
    Ok(result?)
}

pub fn set_file_favorite(path: &std::path::Path, pinned: bool) -> Result<()> {
    use windows::{Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL, core::HSTRING};
    if pinned {
        ensure!(path.is_absolute() && path.is_file(), "只能收藏文件");
    }
    unsafe {
        CoInitializeEx(None, COINIT_APARTMENTTHREADED).ok()?;
        let _apartment = Apartment;
        let item: IShellItem = if pinned {
            SHCreateItemFromParsingName(&HSTRING::from(path.as_os_str()), None)?
        } else {
            let Some(item) = namespace_item(path)? else {
                bail!("Windows could not locate the requested file favorite");
            };
            ensure!(
                !item.GetAttributes(SFGAO_FOLDER)?.contains(SFGAO_FOLDER),
                "只能移除文件收藏"
            );
            item
        };
        let inventory = inventory(&item)?;
        let expected = if pinned {
            "pintohomefile"
        } else {
            "unpinfromhomefile"
        };
        let Some((id, _)) = inventory.commands.iter().find(|(_, verb)| verb == expected) else {
            bail!("Windows 未提供文件收藏命令：{expected}");
        };
        let info = CMINVOKECOMMANDINFOEX {
            cbSize: std::mem::size_of::<CMINVOKECOMMANDINFOEX>() as u32,
            fMask: SEE_MASK_UNICODE,
            lpVerb: PCSTR(*id as usize as *const u8),
            lpVerbW: PCWSTR(*id as usize as *const u16),
            nShow: SW_SHOWNORMAL.0,
            ..Default::default()
        };
        inventory
            .menu
            .InvokeCommand(&info as *const _ as *const CMINVOKECOMMANDINFO)?;
    }
    Ok(())
}

type FavoriteRequest = (PathBuf, bool);

pub fn serve_favorites() -> Result<()> {
    use std::io::{BufRead, Write};
    unsafe {
        CoInitializeEx(None, COINIT_APARTMENTTHREADED).ok()?;
    }
    let _apartment = Apartment;
    let mut output = std::io::stdout().lock();
    for line in std::io::stdin().lock().lines() {
        let (path, pinned): FavoriteRequest = serde_json::from_str(&line?)?;
        let error = set_file_favorite(&path, pinned)
            .err()
            .map(|error| format!("{error:#}"));
        serde_json::to_writer(&mut output, &error)?;
        writeln!(output)?;
        output.flush()?;
    }
    Ok(())
}

struct FavoriteWorker {
    child: crate::background_process::Child,
    requests: std::sync::mpsc::SyncSender<String>,
    replies: std::sync::mpsc::Receiver<Option<String>>,
}

impl FavoriteWorker {
    fn start() -> Result<Self> {
        use anyhow::Context;
        use std::io::{BufRead, BufReader, Write};
        let mut child = crate::background_process::spawn(["--file-favorite-server"], true, false)?;
        let mut input = child.stdin.take().context("Favorite worker stdin")?;
        let output = child.stdout.take().context("Favorite worker stdout")?;
        let (requests, pending) = std::sync::mpsc::sync_channel::<String>(1);
        let (complete, replies) = std::sync::mpsc::sync_channel(1);
        std::thread::spawn(move || {
            while let Ok(line) = pending.recv() {
                if writeln!(input, "{line}")
                    .and_then(|()| input.flush())
                    .is_err()
                {
                    break;
                }
            }
        });
        std::thread::spawn(move || {
            for line in BufReader::new(output).lines() {
                let Ok(line) = line else {
                    break;
                };
                let Ok(reply) = serde_json::from_str(&line) else {
                    break;
                };
                if complete.send(reply).is_err() {
                    break;
                }
            }
        });
        Ok(Self {
            child,
            requests,
            replies,
        })
    }
}

impl Drop for FavoriteWorker {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// An outer error ends the batch. A Shell rejection in a valid reply only
/// affects the requested item, so subsequent items can still be attempted.
pub fn change_file_favorite(
    path: PathBuf,
    pinned: bool,
    deadline: std::time::Instant,
) -> Result<Option<String>> {
    use std::sync::Mutex;
    static WORKER: Mutex<Option<FavoriteWorker>> = Mutex::new(None);
    let request = serde_json::to_string(&(path, pinned))?;
    let mut slot = WORKER
        .try_lock()
        .map_err(|_| anyhow::anyhow!("Another Favorites operation is in progress"))?;
    ensure!(
        deadline > std::time::Instant::now(),
        "Favorites batch timed out"
    );
    if slot.is_none() {
        *slot = Some(FavoriteWorker::start()?);
    }
    request_favorite(&mut slot, request, deadline)
}

fn request_favorite(
    slot: &mut Option<FavoriteWorker>,
    request: String,
    deadline: std::time::Instant,
) -> Result<Option<String>> {
    use anyhow::Context;
    use std::time::{Duration, Instant};
    let worker = slot.as_mut().unwrap();
    let reply = worker
        .requests
        .try_send(request)
        .context("Favorite worker input closed")
        .and_then(|()| {
            worker
                .replies
                .recv_timeout(
                    deadline
                        .saturating_duration_since(Instant::now())
                        .min(Duration::from_secs(5)),
                )
                .context("Windows 收藏操作超时或后台进程已退出")
        });
    if reply.is_err() {
        *slot = None;
    }
    reply
}

#[derive(Debug, Default, Serialize, Deserialize)]
pub struct Snapshot {
    pub items: Vec<Item>,
    unresolved_files: Vec<PathBuf>,
    unpinned_files: Vec<PathBuf>,
    unidentified_items: bool,
}

impl Snapshot {
    pub fn reconcile(mut self, previous: &[Item]) -> Vec<Item> {
        for item in previous.iter().filter(|item| item.file_favorite) {
            let unresolved = self.unidentified_items
                || self
                    .unresolved_files
                    .iter()
                    .any(|path| same_path(path, &item.path));
            if unresolved
                && !self
                    .unpinned_files
                    .iter()
                    .any(|path| same_path(path, &item.path))
                && !self
                    .items
                    .iter()
                    .any(|fresh| same_path(&fresh.path, &item.path))
            {
                self.items.push(item.clone());
            }
        }
        self.items
    }
}

pub fn snapshot() -> Result<Snapshot> {
    let trace = std::env::var_os("RUST_EXPLORER_QUICK_ACCESS_TRACE").is_some();
    unsafe {
        if trace {
            eprintln!("quick-access: initialize");
        }
        CoInitializeEx(None, COINIT_APARTMENTTHREADED).ok()?;
        let _apartment = Apartment;
        // The same shell namespace used by Explorer's Quick Access location.
        let root: IShellItem = SHCreateItemFromParsingName(
            w!("shell:::{679f85cb-0220-4080-b29b-5540cc05aab6}"),
            None,
        )?;
        if trace {
            eprintln!("quick-access: bind enumeration");
        }
        let enumeration: IEnumShellItems = root.BindToHandler(None, &BHID_EnumItems)?;
        let mut pinned_key = windows::Win32::Foundation::PROPERTYKEY::default();
        let has_pinned_key =
            PropertiesSystem::PSGetPropertyKeyFromName(w!("System.Home.IsPinned"), &mut pinned_key)
                .is_ok();
        let mut snapshot = Snapshot::default();
        let mut seen = std::collections::HashSet::new();
        // Never instantiate context menus while loading the list. A single Shell
        // extension can block QueryContextMenu beyond the entire helper deadline;
        // checking elapsed time before that call cannot bound its duration. Pin
        // commands resolve their canonical verbs separately in set_pinned().
        loop {
            if trace {
                eprintln!("quick-access: next {}", snapshot.items.len());
            }
            let mut fetched = 0;
            let mut batch = [None];
            enumeration.Next(&mut batch, Some(&mut fetched))?;
            if fetched == 0 {
                break;
            }
            let Some(item) = batch[0].take() else {
                snapshot.unidentified_items = true;
                continue;
            };
            // Do not stat the target: offline/cloud/remote folders stay cheap to enumerate.
            let Ok(attrs) = item.GetAttributes(SFGAO_FOLDER | SFGAO_FILESYSTEM) else {
                snapshot.unidentified_items = true;
                continue;
            };
            let folder = attrs.contains(SFGAO_FOLDER);
            if !attrs.contains(SFGAO_FILESYSTEM) {
                continue;
            }
            let pinned = has_pinned_key.then(|| {
                item.cast::<IShellItem2>()
                    .and_then(|item| item.GetBool(&pinned_key))
                    .map(|value| value.as_bool())
            });
            let Ok(path) = display_name(&item, SIGDN_FILESYSPATH) else {
                snapshot.unidentified_items |= !folder;
                continue;
            };
            let path = PathBuf::from(path);
            if path.as_os_str().is_empty() {
                snapshot.unidentified_items |= !folder;
                continue;
            }
            let pinned = pinned.and_then(Result::ok);
            if !folder {
                match pinned {
                    None => {
                        snapshot.unresolved_files.push(path);
                        continue;
                    }
                    Some(false) => {
                        snapshot.unpinned_files.push(path);
                        continue;
                    }
                    Some(true) => {}
                }
            }
            if !seen.insert(path.clone()) {
                continue;
            }
            let name = display_name(&item, SIGDN_NORMALDISPLAY).unwrap_or_else(|_| {
                path.file_name()
                    .unwrap_or(path.as_os_str())
                    .to_string_lossy()
                    .into_owned()
            });
            snapshot.items.push(Item {
                name,
                path,
                pinned: pinned.filter(|value| *value),
                file_favorite: !folder,
            });
        }
        Ok(snapshot)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn unresolved_snapshot_preserves_favorites_and_confirmed_unpins_win() {
        let favorite = |name: &str| Item {
            name: name.into(),
            path: PathBuf::from(r"C:\test").join(name),
            pinned: Some(true),
            file_favorite: true,
        };
        let unreadable = favorite("unreadable.txt");
        let removed = favorite("removed.txt");
        let unrelated = favorite("unrelated.txt");
        let snapshot = Snapshot {
            unresolved_files: vec![unreadable.path.clone()],
            ..Snapshot::default()
        };
        assert_eq!(
            snapshot.reconcile(&[unreadable.clone(), unrelated]),
            vec![unreadable.clone()]
        );
        let snapshot = Snapshot {
            unidentified_items: true,
            unpinned_files: vec![removed.path.clone()],
            ..Snapshot::default()
        };
        assert_eq!(
            snapshot.reconcile(&[unreadable.clone(), removed]),
            vec![unreadable]
        );
    }

    #[test]
    fn timed_out_worker_is_discarded_and_a_new_worker_can_reply() {
        use std::{
            sync::mpsc::sync_channel,
            time::{Duration, Instant},
        };
        let worker = |reply| {
            let child = crate::background_process::spawn(
                [
                    "--ignored",
                    "--exact",
                    "background_process::tests::probe_child",
                    "--nocapture",
                    "wait",
                ],
                true,
                false,
            )
            .unwrap();
            let (requests, pending) = sync_channel(1);
            let (sender, replies) = sync_channel(1);
            if reply {
                sender.send(None).unwrap();
            }
            (
                Some(FavoriteWorker {
                    child,
                    requests,
                    replies,
                }),
                pending,
                sender,
            )
        };
        let (mut slot, _pending, _sender) = worker(false);
        let failure = request_favorite(
            &mut slot,
            "request".into(),
            Instant::now() + Duration::from_millis(30),
        );
        assert!(failure.is_err());
        assert!(slot.is_none());
        let (mut slot, pending, _sender) = worker(true);
        assert_eq!(
            request_favorite(
                &mut slot,
                "next".into(),
                Instant::now() + Duration::from_secs(1)
            )
            .unwrap(),
            None
        );
        assert_eq!(pending.try_recv().unwrap(), "next");
        assert!(slot.is_some());
    }

    #[test]
    fn favorite_paths_match_windows_unicode_casing() {
        use std::path::Path;
        assert!(same_path(
            Path::new(r"C:\École\A.txt"),
            Path::new(r"c:\école\a.txt")
        ));
        assert!(!same_path(
            Path::new(r"C:\École\A.txt"),
            Path::new(r"c:\école\b.txt")
        ));
    }

    #[test]
    fn canonical_pin_verbs_distinguish_pinned_from_frequent_items() {
        assert_eq!(pin_state(&[(8, "unpinfromhome".into())]), Some(true));
        assert_eq!(pin_state(&[(9, "pintohome".into())]), Some(false));
        assert_eq!(pin_state(&[(1, "removefromhome".into())]), None);
        assert_eq!(pin_state(&[(2, "open".into())]), None);
    }
    #[test]
    fn older_snapshots_do_not_invent_pin_state() {
        let item: Item = serde_json::from_str(r#"{"name":"folder","path":"C:\\folder"}"#).unwrap();
        assert_eq!(item.pinned, None);
    }
}
