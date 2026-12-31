use super::*;
fn computer_name_cache() -> &'static std::sync::RwLock<String> {
    static CACHE: std::sync::OnceLock<std::sync::RwLock<String>> = std::sync::OnceLock::new();
    CACHE.get_or_init(|| std::sync::RwLock::new(rust_explorer::i18n::text("此电脑").into()))
}
pub(super) fn computer_name() -> String {
    computer_name_cache().read().unwrap().clone()
}
#[derive(Clone)]
pub(super) struct NavRow {
    label: String,
    pub(super) path: PathBuf,
    depth: usize,
    expandable: bool,
    pinned: bool,
    icon: String,
}
/// The Control Panel namespace address. The app only hands it to the system
/// Control Panel; it never lists or edits its items.
pub(super) const CONTROL_PANEL: &str = "::{26EE0668-A00A-44D7-9371-BEB064C98683}";

fn special(path: &std::path::Path) -> bool {
    path.to_string_lossy().starts_with("::") || rust_explorer::shell_folder::is_shell_path(path)
}
/// The application's own virtual pages, not Shell namespace folders.
pub(super) fn is_app_virtual(path: &std::path::Path) -> bool {
    matches!(
        path.to_string_lossy().as_ref(),
        "::ThisPC" | "::Network" | "::Libraries" | "::QuickAccess" | "::Home"
    )
}
/// Portable devices and other Shell namespace folders need IShellItem
/// enumeration instead of std::fs.
pub(super) fn is_shell_folder(path: &std::path::Path) -> bool {
    !is_app_virtual(path) && rust_explorer::shell_folder::is_shell_path(path)
}
pub(super) fn is_virtual(path: &std::path::Path) -> bool {
    is_app_virtual(path) || is_shell_folder(path)
}
pub(super) fn is_quick_access_page(path: &std::path::Path) -> bool {
    matches!(path.to_str(), Some("::Home" | "::QuickAccess"))
}
pub(super) fn location_name(path: &std::path::Path) -> String {
    match path.to_string_lossy().as_ref() {
        "::ThisPC" => computer_name(),
        "::Network" => rust_explorer::i18n::text("网络").into(),
        "::Libraries" => rust_explorer::i18n::text("库").into(),
        "::QuickAccess" => rust_explorer::i18n::text("快速访问").into(),
        "::Home" => rust_explorer::i18n::text("主文件夹").into(),
        _ => path
            .file_name()
            .unwrap_or(path.as_os_str())
            .to_string_lossy()
            .into_owned(),
    }
}
fn volume_type(volume: &Volume) -> &'static str {
    match volume.kind {
        2 => rust_explorer::i18n::text("可移动磁盘"),
        4 => rust_explorer::i18n::text("网络驱动器"),
        5 => rust_explorer::i18n::text("光盘驱动器"),
        6 => rust_explorer::i18n::text("RAM 磁盘"),
        7 => rust_explorer::i18n::text("便携设备"),
        8 => rust_explorer::i18n::text("便携设备存储"),
        _ => rust_explorer::i18n::text("本地磁盘"),
    }
}
impl Explorer {
    pub(super) fn apply_computer_name(&mut self, name: &str, cx: &mut Context<Self>) {
        if name.is_empty() || name.contains('\n') || name.len() > 1024 {
            return;
        }
        self.computer_name = name.to_string();
        *computer_name_cache().write().unwrap() = self.computer_name.clone();
        if volumes::is_computer(&self.dir()) && !self.editing_address {
            let name = self.computer_name.clone();
            self.address
                .update(cx, |input, cx| input.set_value(name, cx));
        }
        cx.notify();
    }
    pub(super) fn refresh_computer_name(&mut self, cx: &mut Context<Self>) {
        let cached = computer_name();
        if self.computer_name != cached {
            self.computer_name = cached;
            cx.notify();
        }
        if self.computer_name_busy || self.computer_name_tick.elapsed() < Duration::from_secs(30) {
            return;
        }
        self.computer_name_tick = Instant::now();
        self.computer_name_busy = true;
        let task = cx
            .background_executor()
            .spawn(async { shell::execute_output(shell::Request::ComputerName) });
        cx.spawn(async move |view, cx| {
            let result = task.await;
            let _ = view.update(cx, |v, cx| {
                v.computer_name_busy = false;
                if let Ok(value) = result {
                    if let Some(name) = value.strip_prefix("computer-name:") {
                        v.apply_computer_name(name.trim(), cx);
                    }
                }
            });
        })
        .detach();
    }
    fn navigation_anchor(&self) -> Option<(PathBuf, usize)> {
        self.nav_rows()
            .get(self.nav_keyboard_index)
            .map(|row| (row.path.clone(), row.depth))
    }
    fn restore_navigation_anchor(&mut self, anchor: Option<(PathBuf, usize)>) {
        if let Some((path, depth)) = anchor {
            self.nav_keyboard_index = self
                .nav_rows()
                .iter()
                .position(|row| row.path == path && row.depth == depth)
                .unwrap_or(usize::MAX);
        }
    }
    pub(super) fn navigation_context_menu(
        &mut self,
        path: PathBuf,
        position: Point<Pixels>,
        cx: &mut Context<Self>,
    ) {
        if self.system_menu_dismissal.is_some() {
            return;
        }
        rust_explorer::file_tip::hide_current();
        self.menu_action_hover = None;
        self.context_origin = RenameSite::Tree;
        self.context_target = Some(path.clone());
        self.popup = None;
        self.submenu = None;
        self.nested_submenu = None;
        if self.settings.full_system_menu && !shell::menu_active() && volumes::is_computer(&path) {
            let (x, y) = shell::cursor();
            self.run_shell(
                shell::Request::ComputerMenu {
                    x,
                    y,
                    dark: self.theme.dark,
                    expanded: self.tree_is_open(&path),
                    owner: self.menu_owner,
                },
                cx,
            );
        } else if self.settings.full_system_menu
            && !shell::menu_active()
            && !special(&path)
            && !path.to_string_lossy().starts_with("shell:")
        {
            let (x, y) = shell::cursor();
            // Any folder currently shown in Quick Access (pinned, frequent or
            // local favourite) must offer the remove action, not "pin".
            let quick_access_pinned = self
                .system_quick_access
                .iter()
                .any(|item| item.path == path)
                || self.settings.favorites.contains(&path);
            self.run_shell(
                shell::Request::ThemedMenu {
                    folder: path.parent().unwrap_or(&path).to_path_buf(),
                    paths: vec![path],
                    x,
                    y,
                    dark: self.theme.dark,
                    view: ViewMode::ALL
                        .iter()
                        .position(|(view, _)| *view == self.view)
                        .unwrap_or(5) as u8,
                    sort: match self.sort {
                        Sort::Name => "name",
                        Sort::Modified => "modified",
                        Sort::Created => "created",
                        Sort::Location => "location",
                        Sort::Original => "original",
                        Sort::Deleted => "deleted",
                        Sort::Kind => "kind",
                        Sort::Size => "size",
                    }
                    .into(),
                    descending: self.descending,
                    group: self.group.clone(),
                    group_descending: self.group_descending,
                    undo: !self.undo_stack.is_empty(),
                    redo: !self.redo_stack.is_empty(),
                    can_paste: false,
                    quick_access_pinned,
                    owner: self.menu_owner,
                },
                cx,
            );
        } else {
            let quick_access_entry =
                self.nav_rows()
                    .get(self.nav_keyboard_index)
                    .is_some_and(|row| {
                        row.path == path
                            && (row.pinned
                                || self
                                    .quick_access_items()
                                    .iter()
                                    .any(|(_, quick_path)| quick_path == &path))
                    });
            self.popup = Some((
                if rust_explorer::shell_folder::is_recycle_bin_path(&path) {
                    "recycle-nav-menu"
                } else if quick_access_entry {
                    "quick-menu"
                } else {
                    "tree-menu"
                }
                .into(),
                position,
            ));
        }
        cx.notify();
    }
    pub(super) fn focus_navigation(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let rows = self.nav_rows();
        if rows
            .get(self.nav_keyboard_index)
            .is_none_or(|row| row.path.as_os_str().is_empty())
        {
            self.nav_keyboard_index = rows
                .iter()
                .position(|row| row.path == self.dir())
                .or_else(|| rows.iter().position(|row| !row.path.as_os_str().is_empty()))
                .unwrap_or(0);
        }
        self.editing_address = false;
        self.keyboard_focus_region = 3;
        window.focus(&self.nav_focus);
        self.nav_scroll
            .scroll_to_item(self.nav_keyboard_index, ScrollStrategy::Center);
        cx.notify();
    }
    pub(super) fn navigate_tree(
        &mut self,
        command: rust_explorer::nav_keyboard::Command,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        use rust_explorer::nav_keyboard::{self, Effect};
        if self.options.is_some() || self.dialog.is_some() {
            return;
        }
        let rows = self.nav_rows();
        let nodes: Vec<_> = rows
            .iter()
            .map(|row| nav_keyboard::Node {
                depth: row.depth,
                selectable: !row.path.as_os_str().is_empty(),
                expandable: row.expandable,
                open: self.tree_is_open(&row.path),
            })
            .collect();
        if command == nav_keyboard::Command::ContextMenu {
            if let Some(row) = rows
                .get(self.nav_keyboard_index)
                .filter(|row| !row.path.as_os_str().is_empty())
            {
                self.navigation_context_menu(row.path.clone(), point(px(24.), px(160.)), cx);
            }
            return;
        }
        match nav_keyboard::apply(&nodes, self.nav_keyboard_index, command) {
            Effect::Focus(index) => self.nav_keyboard_index = index,
            Effect::Expand(index) | Effect::Collapse(index) => {
                self.toggle_tree(rows[index].path.clone(), cx)
            }
            Effect::ExpandLevel(index) => {
                let path = rows[index].path.clone();
                if !special(&path) && !self.tree_children.contains_key(&path) {
                    self.nav_expand_pending = Some((path.clone(), rows[index].depth));
                }
                if !self.tree_is_open(&path) {
                    self.toggle_tree(path.clone(), cx);
                }
                self.expand_navigation_children(&path, rows[index].depth, cx);
            }
            Effect::Activate(index) => {
                let path = rows[index].path.clone();
                if self.settings.file_favorites.contains(&path) {
                    self.run_shell(shell::Request::Open { path }, cx);
                } else if rows[index].depth == 1
                    && self.settings.quick_access_new_tab
                    && self.quick_access_items().iter().any(|(_, p)| p == &path)
                    && !window.modifiers().control
                    && !window.modifiers().shift
                {
                    self.open_directory(path, rust_explorer::open_target::OpenDisposition::Tab, cx);
                } else {
                    self.navigate_with_modifiers(path, window.modifiers(), cx);
                }
            }
            Effect::None => {}
        }
        self.nav_scroll
            .scroll_to_item(self.nav_keyboard_index, ScrollStrategy::Center);
        window.focus(&self.nav_focus);
        cx.notify();
    }
    fn expand_navigation_children(
        &mut self,
        path: &std::path::Path,
        depth: usize,
        cx: &mut Context<Self>,
    ) {
        let rows = self.nav_rows();
        let Some(index) = rows
            .iter()
            .enumerate()
            .filter(|(_, row)| row.path == path && row.depth == depth && row.expandable)
            .min_by_key(|(index, _)| index.abs_diff(self.nav_keyboard_index))
            .map(|(index, _)| index)
        else {
            return;
        };
        let nodes: Vec<_> = rows
            .iter()
            .map(|row| rust_explorer::nav_keyboard::Node {
                depth: row.depth,
                selectable: !row.path.as_os_str().is_empty(),
                expandable: row.expandable,
                open: self.tree_is_open(&row.path),
            })
            .collect();
        for index in rust_explorer::nav_keyboard::direct_children(&nodes, index, 16) {
            let child = rows[index].path.clone();
            if !self.tree_is_open(&child) {
                self.toggle_tree(child, cx);
            }
        }
    }
    pub(super) fn refresh_quick_access(&mut self, cx: &mut Context<Self>) {
        if self.quick_access_busy || self.quick_access_tick.elapsed() < Duration::from_secs(15) {
            return;
        }
        self.quick_access_busy = true;
        let favorite_revision = self.favorite_revision;
        self.quick_access_tick = Instant::now();
        let task = cx.background_executor().spawn(async {
            volumes::bounded::<rust_explorer::quick_access::Snapshot>(
                "--quick-access-state",
                "null",
                Duration::from_secs(4),
            )
        });
        cx.spawn(async move |view, cx| {
            let result = task.await;
            let _ = view.update(cx, |v, cx| {
                v.quick_access_busy = false;
                if v.favorite_revision != favorite_revision {
                    v.quick_access_tick = Instant::now() - Duration::from_secs(16);
                    v.refresh_quick_access(cx);
                    return;
                }
                if result.is_err() && navigation::is_quick_access_page(&v.dir()) {
                    v.status =
                        rust_explorer::i18n::text("快速访问读取失败，保留已有列表 · F5 重试")
                            .into();
                    cx.notify();
                }
                if let Ok(snapshot) = result {
                    let items = snapshot.reconcile(&v.system_quick_access);
                    if v.system_quick_access != items {
                        let anchor = v.navigation_anchor();
                        v.system_quick_access = items;
                        if navigation::is_quick_access_page(&v.dir()) && v.is_home() {
                            v.sync_computer_entries();
                        }
                        v.restore_navigation_anchor(anchor);
                        cx.notify();
                    }
                }
            });
        })
        .detach();
    }
    pub(super) fn quick_access_items(&self) -> Vec<(String, PathBuf)> {
        let mut items: Vec<_> = self
            .system_quick_access
            .iter()
            .filter(|item| {
                !item.file_favorite && !self.settings.quick_access_hidden.contains(&item.path)
            })
            .map(|item| (item.name.clone(), item.path.clone()))
            .collect();
        for path in &self.settings.favorites {
            // Virtual roots (This PC, Network, Libraries) cannot be Quick Access
            // targets; older builds could leave such a dead entry here.
            if is_virtual(path) || self.settings.file_favorites.contains(path) {
                continue;
            }
            if self.settings.quick_access_hidden.contains(path) {
                continue;
            }
            if items.iter().any(|(_, p)| p == path) {
                continue;
            }
            let label = self
                .places
                .iter()
                .find(|(_, p)| p == path)
                .map(|(n, _)| n.clone())
                .unwrap_or_else(|| {
                    path.file_name()
                        .unwrap_or(path.as_os_str())
                        .to_string_lossy()
                        .into_owned()
                });
            items.push((label, path.clone()));
        }
        items
    }
    pub(super) fn refresh_volumes(&mut self, cx: &mut Context<Self>) {
        self.query_volumes(false, cx);
    }

    pub(super) fn force_refresh_volumes(&mut self, cx: &mut Context<Self>) {
        self.query_volumes(true, cx);
    }

    fn query_volumes(&mut self, force: bool, cx: &mut Context<Self>) {
        if self.volume_busy {
            self.volume_refresh_pending |= force;
            return;
        }
        // A window opened later reuses the snapshot this process already took, so its
        // sidebar appears immediately instead of re-enumerating every drive.
        if !force && self.volumes.is_empty() {
            if let Some(cached) = volumes::cached_snapshot() {
                self.volume_capacity_tick = Instant::now();
                self.volumes = cached;
                if self.is_home() {
                    self.sync_computer_entries();
                }
                cx.notify();
                return;
            }
        }
        self.volume_busy = true;
        let started = Instant::now();
        let previous: Vec<_> = self
            .volumes
            .iter()
            .filter(|volume| volume.kind != 7)
            .map(|v| v.path.clone())
            .collect();
        let capacity = force
            || self.volume_capacity_tick.elapsed() > Duration::from_secs(30)
            || (self.volume_capacity_tick.elapsed() > Duration::from_secs(5)
                && volumes::needs_local_capacity_retry(&self.volumes, self.volume_capacity_tick));
        self.volume_tick = started;
        let prior = self.volumes.clone();
        let (send, receive) = std::sync::mpsc::channel();
        self.volume_updates = Some(receive);
        let task = cx.background_executor().spawn(async move {
            if !capacity && volumes::roots() == previous {
                None
            } else {
                Some(volumes::snapshot(&prior, |volume| {
                    let _ = send.send(volume);
                }))
            }
        });
        cx.spawn(async move |view, cx| {
            let result = task.await;
            let _ = view.update(cx, |v, cx| {
                v.volume_busy = false;
                v.volume_updates = None;
                if let Some(volumes) = result {
                    v.volume_capacity_tick = started;
                    v.apply_volume_snapshot(volumes, cx);
                }
                if std::mem::take(&mut v.volume_refresh_pending) {
                    v.force_refresh_volumes(cx);
                }
            });
        })
        .detach();
    }

    pub(super) fn apply_pending_volume_updates(&mut self, cx: &mut Context<Self>) {
        let Some(receiver) = &self.volume_updates else {
            return;
        };
        let mut updates = receiver.try_iter().peekable();
        if updates.peek().is_none() {
            return;
        }
        let mut volumes = self.volumes.clone();
        for update in updates {
            if let Some(slot) = volumes.iter_mut().find(|v| v.path == update.path) {
                *slot = update;
            } else {
                volumes.push(update);
            }
        }
        volumes.sort_by(|a, b| a.path.cmp(&b.path));
        self.apply_volume_snapshot(volumes, cx);
    }

    fn apply_volume_snapshot(&mut self, mut volumes: Vec<Volume>, cx: &mut Context<Self>) {
        volumes::clear_expired_capacity(&mut volumes);
        if self.volumes != volumes {
            let anchor = self.navigation_anchor();
            for volume in volumes.iter().filter(|volume| volume.kind == 7) {
                self.shell_names
                    .insert(volume.path.clone(), volume.label.clone());
            }
            self.volumes = volumes;
            if self.is_home() {
                self.sync_computer_entries();
            }
            self.restore_navigation_anchor(anchor);
        }
        cx.notify();
    }
    /// Hand the Control Panel to Windows. Its items are Shell virtual folders this
    /// app cannot operate on, so they are never listed here.
    pub(super) fn open_control_panel(&mut self, cx: &mut Context<Self>) {
        let windows = std::env::var_os("WINDIR")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("C:\\Windows"));
        self.run_shell(
            shell::Request::Open {
                path: windows.join("System32").join("control.exe"),
            },
            cx,
        );
    }
    /// Children of This PC (every volume) or of the Network page (mapped network
    /// locations only), for the breadcrumb dropdown. Mapped network locations are
    /// the volumes whose kind is `4`, so they appear in both lists.
    pub(super) fn volume_rows(&self, network_only: bool) -> Vec<CrumbRow> {
        let mut rows: Vec<CrumbRow> = self
            .volumes
            .iter()
            .filter(|volume| !network_only || volume.kind == 4)
            .map(|volume| CrumbRow {
                label: volume.label.clone(),
                path: volume.path.clone(),
                glyph: None,
            })
            .collect();
        rows.sort_by(|a, b| {
            match (
                self.volumes.iter().find(|volume| volume.path == a.path),
                self.volumes.iter().find(|volume| volume.path == b.path),
            ) {
                (Some(a), Some(b)) => volumes::compare(
                    a,
                    b,
                    &self.settings.volume_sort,
                    self.settings.volume_descending,
                ),
                _ => a.path.cmp(&b.path),
            }
        });
        rows
    }
    /// The leftmost breadcrumb chevron: the places Explorer's address bar offers
    /// above This PC, plus the folders pinned to Quick Access.
    pub(super) fn root_place_rows(&self) -> Vec<CrumbRow> {
        let mut rows = Vec::new();
        rows.push(CrumbRow {
            label: rust_explorer::i18n::text("主文件夹").to_string(),
            path: PathBuf::from("::Home"),
            glyph: Some("home"),
        });
        for (name, path) in self.quick_access_items() {
            rows.push(CrumbRow {
                label: rust_explorer::i18n::text(&name).to_string(),
                path,
                glyph: Some("folder"),
            });
        }
        rows.extend([
            CrumbRow {
                label: rust_explorer::i18n::text("网络").to_string(),
                path: PathBuf::from("::Network"),
                glyph: Some("network"),
            },
            CrumbRow {
                label: rust_explorer::i18n::text("回收站").to_string(),
                path: PathBuf::from("shell:RecycleBinFolder"),
                glyph: Some("recycle-bin"),
            },
            CrumbRow {
                label: rust_explorer::i18n::text("此电脑").to_string(),
                path: volumes::computer(),
                glyph: Some("computer"),
            },
            CrumbRow {
                label: rust_explorer::i18n::text("控制面板").to_string(),
                path: PathBuf::from(CONTROL_PANEL),
                glyph: Some("settings"),
            },
        ]);
        rows
    }
    pub(super) fn sync_computer_entries(&mut self) {
        let selected = self.paths();
        let network = self.dir() == PathBuf::from("::Network");
        let mut entries: Vec<Entry> = if navigation::is_quick_access_page(&self.dir()) {
            self.quick_access_items()
                .into_iter()
                .map(|(name, path)| Entry {
                    recycle: None,
                    directory: !self.settings.file_favorites.contains(&path),
                    path: path.clone(),
                    name,
                    hidden: false,
                    system: false,
                    link: false,
                    size: 0,
                    total: None,
                    free: None,
                    modified: None,
                    created: None,
                    kind: rust_explorer::i18n::text(
                        if self.settings.file_favorites.contains(&path) {
                            "文件"
                        } else {
                            "文件夹"
                        },
                    )
                    .into(),
                })
                .collect()
        } else if self.dir() == PathBuf::from("::Libraries") {
            self.places
                .iter()
                .filter(|(n, _)| matches!(n.as_str(), "文档" | "图片" | "音乐" | "视频"))
                .map(|(label, path)| Entry {
                    recycle: None,
                    path: path.clone(),
                    name: label.clone(),
                    directory: true,
                    hidden: false,
                    system: false,
                    link: false,
                    size: 0,
                    total: None,
                    free: None,
                    modified: None,
                    created: None,
                    kind: rust_explorer::i18n::text("库文件夹").into(),
                })
                .collect()
        } else {
            self.volumes
                .iter()
                .filter(|volume| !network || volume.kind == 4)
                .filter(|volume| {
                    self.tabs[self.active].query.is_empty()
                        || volume
                            .label
                            .to_lowercase()
                            .contains(&self.tabs[self.active].query.to_lowercase())
                })
                .map(|volume| Entry {
                    recycle: None,
                    path: volume.path.clone(),
                    name: volume.label.clone(),
                    directory: true,
                    hidden: false,
                    system: false,
                    link: false,
                    size: volume.total.unwrap_or(0),
                    total: volume.total,
                    free: volume.free,
                    modified: None,
                    created: None,
                    kind: match volume.kind {
                        4 => rust_explorer::i18n::text("网络位置"),
                        7 => rust_explorer::i18n::text("便携设备"),
                        _ => rust_explorer::i18n::text("驱动器"),
                    }
                    .into(),
                })
                .collect()
        };
        if self.dir() == PathBuf::from("::Home") {
            let mut seen = std::collections::HashSet::new();
            let favorites = self
                .system_quick_access
                .iter()
                .filter(|item| self.settings.sync_file_favorites && item.file_favorite)
                .map(|item| &item.path)
                .chain(
                    self.settings
                        .file_favorites
                        .iter()
                        .filter(|_| !self.settings.sync_file_favorites),
                );
            for path in favorites {
                if !seen.insert(path.to_string_lossy().to_lowercase()) {
                    continue;
                }
                let Some(name) = path.file_name() else {
                    continue;
                };
                entries.push(Entry {
                    recycle: None,
                    path: path.clone(),
                    name: name.to_string_lossy().into_owned(),
                    directory: false,
                    hidden: false,
                    system: false,
                    link: false,
                    size: 0,
                    total: None,
                    free: None,
                    modified: None,
                    created: None,
                    kind: rust_explorer::i18n::text("文件").into(),
                });
            }
            let query = self.tabs[self.active].query.trim().to_lowercase();
            if !query.is_empty() {
                entries.retain(|entry| entry.name.to_lowercase().contains(&query));
            }
        }
        if volumes::is_computer(&self.dir()) || self.dir() == PathBuf::from("::Network") {
            entries.sort_by(|a, b| {
                match (
                    self.volumes.iter().find(|v| v.path == a.path),
                    self.volumes.iter().find(|v| v.path == b.path),
                ) {
                    (Some(a), Some(b)) => volumes::compare(
                        a,
                        b,
                        &self.settings.volume_sort,
                        self.settings.volume_descending,
                    ),
                    _ => a.path.cmp(&b.path),
                }
            });
        } else if !navigation::is_quick_access_page(&self.dir()) {
            fs::sort(&mut entries, self.sort, self.descending);
        }
        self.entries = Arc::new(entries);
        self.selected = self
            .entries
            .iter()
            .enumerate()
            .filter_map(|(i, e)| selected.contains(&e.path).then_some(i))
            .collect();
        self.status = rust_explorer::trf!("{} 个项目", self.entries.len());
        self.rebuild_rows();
    }
    pub(super) fn tree_is_open(&self, path: &std::path::Path) -> bool {
        if volumes::is_computer(path) {
            self.computer_open
        } else if path == std::path::Path::new("::QuickAccess") {
            !self
                .tree_open
                .contains(&PathBuf::from("::QuickAccessCollapsed"))
        } else {
            self.tree_open.contains(path)
        }
    }
    pub(super) fn load_tree(&mut self, path: PathBuf, cx: &mut Context<Self>) {
        if self.tree_loading.contains(&path) || self.tree_loading.len() >= 4 {
            return;
        }
        self.tree_loading.insert(path.clone());
        let shell_path = navigation::is_shell_folder(&path);
        let request = volumes::TreeRequest {
            path: path.clone(),
            hidden: self.hidden,
            protected: self.settings.protected,
        };
        let task = cx.background_executor().spawn(async move {
            if shell_path {
                let request = serde_json::to_string(&request.path).unwrap();
                volumes::bounded::<rust_explorer::shell_folder::Listing>(
                    "--shell-list",
                    &request,
                    Duration::from_millis(8000),
                )
                .map(|listing| {
                    listing
                        .entries
                        .into_iter()
                        .filter(|entry| entry.directory)
                        .map(|entry| volumes::TreeEntry {
                            name: entry.name,
                            path: entry.path,
                            hidden: entry.hidden,
                        })
                        .collect()
                })
                .map_err(|e| e.to_string())
            } else {
                volumes::bounded::<Vec<volumes::TreeEntry>>(
                    "--tree-metadata",
                    &serde_json::to_string(&request).unwrap(),
                    Duration::from_millis(1800),
                )
                .map_err(|e| e.to_string())
            }
        });
        cx.spawn(async move |view, cx| {
            let children = task.await;
            let _ = view.update(cx, |v, cx| {
                v.tree_loading.remove(&path);
                let children = children.map(|entries| {
                    entries
                        .into_iter()
                        .map(|e| {
                            if e.hidden {
                                v.tree_hidden.insert(e.path.clone());
                            } else {
                                v.tree_hidden.remove(&e.path);
                            }
                            (e.name, e.path)
                        })
                        .collect()
                });
                let anchor = v.navigation_anchor();
                v.tree_children.insert(path.clone(), children);
                if v.nav_expand_pending
                    .as_ref()
                    .is_some_and(|(pending, _)| pending == &path)
                {
                    if let Some((path, depth)) = v.nav_expand_pending.take() {
                        v.expand_navigation_children(&path, depth, cx);
                    }
                }
                v.restore_navigation_anchor(anchor);
                cx.notify();
            });
        })
        .detach();
    }
    pub(super) fn expand_to_current(&mut self, cx: &mut Context<Self>) {
        if special(&self.dir()) {
            return;
        }
        self.computer_open = true;
        let ancestors: Vec<_> = self
            .dir()
            .ancestors()
            .skip(1)
            .map(|p| p.to_path_buf())
            .collect();
        for path in ancestors.into_iter().rev() {
            self.tree_open.insert(path.clone());
            if !self.tree_children.contains_key(&path) {
                self.load_tree(path, cx);
            }
        }
    }
    fn toggle_tree(&mut self, path: PathBuf, cx: &mut Context<Self>) {
        if volumes::is_computer(&path) {
            self.computer_open = !self.computer_open;
        } else if path == PathBuf::from("::QuickAccess") {
            let marker = PathBuf::from("::QuickAccessCollapsed");
            if !self.tree_open.remove(&marker) {
                self.tree_open.insert(marker);
            }
        } else if !self.tree_open.remove(&path) {
            self.tree_open.insert(path.clone());
            if !special(&path) || navigation::is_shell_folder(&path) {
                self.load_tree(path, cx);
            }
        }
        cx.notify();
    }
    fn append_tree(
        &self,
        path: &std::path::Path,
        label: String,
        depth: usize,
        icon: &str,
        out: &mut Vec<NavRow>,
    ) {
        out.push(NavRow {
            path: path.to_path_buf(),
            label,
            depth,
            expandable: true,
            pinned: false,
            icon: icon.into(),
        });
        if depth >= 32 || !self.tree_open.contains(path) {
            return;
        }
        if let Some(children) = self.tree_children.get(path) {
            match children {
                Ok(children) => {
                    for (name, path) in children {
                        self.append_tree(path, name.clone(), depth + 1, "folder", out);
                        if out.len() > 20000 {
                            break;
                        }
                    }
                }
                Err(_) => out.push(NavRow {
                    label: rust_explorer::i18n::text("无法读取或超时（折叠后可重试）").into(),
                    path: PathBuf::new(),
                    depth: depth + 1,
                    expandable: false,
                    pinned: false,
                    icon: "".into(),
                }),
            }
        } else if self.tree_loading.contains(path) {
            out.push(NavRow {
                label: rust_explorer::i18n::text("正在加载…").into(),
                path: PathBuf::new(),
                depth: depth + 1,
                expandable: false,
                pinned: false,
                icon: "".into(),
            });
        }
    }
    pub(super) fn nav_rows(&self) -> Vec<NavRow> {
        let mut rows = vec![];
        let mut add = |label: &str, path: PathBuf, icon: &str| {
            rows.push(NavRow {
                label: label.into(),
                path,
                depth: 0,
                expandable: false,
                pinned: false,
                icon: icon.into(),
            })
        };
        add(
            rust_explorer::i18n::text("主文件夹"),
            PathBuf::from("::Home"),
            "home",
        );
        add(
            rust_explorer::i18n::text("图库"),
            shell::known_folder(&windows::Win32::UI::Shell::FOLDERID_Pictures)
                .unwrap_or_else(|| PathBuf::from("C:\\")),
            "pictures",
        );
        add("", PathBuf::new(), "");
        rows.push(NavRow {
            label: rust_explorer::i18n::text("快速访问").into(),
            path: PathBuf::from("::QuickAccess"),
            depth: 0,
            expandable: true,
            pinned: false,
            icon: "quick-access".into(),
        });
        if !self
            .tree_open
            .contains(&PathBuf::from("::QuickAccessCollapsed"))
        {
            let mut items = self.quick_access_items();
            items.retain(|(_, path)| !rust_explorer::shell_folder::is_recycle_bin_path(path));
            let recycle_index = items
                .iter()
                .rposition(|(_, path)| self.places.iter().any(|(_, known)| known == path))
                .map_or(0, |index| index + 1);
            items.insert(
                recycle_index,
                ("回收站".into(), PathBuf::from("shell:RecycleBinFolder")),
            );
            for (name, path) in items {
                let recycle = rust_explorer::shell_folder::is_recycle_bin_path(&path);
                let known_name = self
                    .places
                    .iter()
                    .find(|(_, p)| p == &path)
                    .map(|(label, _)| label.as_str())
                    .unwrap_or(name.as_str());
                let icon = match known_name {
                    "桌面" => "desktop",
                    "下载" => "downloads",
                    "文档" => "documents",
                    "图片" => "pictures",
                    "音乐" => "music",
                    "视频" => "videos",
                    _ if recycle => "recycle-bin",
                    _ => "folder",
                };
                rows.push(NavRow {
                    label: if recycle
                        || self
                            .places
                            .iter()
                            .any(|(label, known_path)| known_path == &path && label == &name)
                    {
                        rust_explorer::i18n::text(&name).to_owned()
                    } else {
                        name
                    },
                    path: path.clone(),
                    depth: 1,
                    expandable: false,
                    pinned: self.settings.favorites.contains(&path)
                        || self
                            .system_quick_access
                            .iter()
                            .any(|item| item.path == path && item.pinned == Some(true)),
                    icon: icon.into(),
                });
            }
        }
        rows.push(NavRow {
            label: String::new(),
            path: PathBuf::new(),
            depth: 0,
            expandable: false,
            pinned: false,
            icon: "".into(),
        });
        if self.settings.show_all_folders {
            if let Some(path) = shell::known_folder(&windows::Win32::UI::Shell::FOLDERID_Desktop) {
                self.append_tree(
                    &path,
                    rust_explorer::i18n::text("桌面").into(),
                    0,
                    "desktop",
                    &mut rows,
                );
            }
        }
        if self.settings.show_computer {
            rows.push(NavRow {
                label: self.computer_name.clone(),
                path: volumes::computer(),
                depth: 0,
                expandable: true,
                pinned: false,
                icon: "computer".into(),
            });
            if self.computer_open {
                for volume in &self.volumes {
                    self.append_tree(&volume.path, volume.label.clone(), 1, "drive", &mut rows);
                }
            }
        }
        if self.settings.show_libraries {
            rows.push(NavRow {
                label: rust_explorer::i18n::text("库").into(),
                path: PathBuf::from("::Libraries"),
                depth: 0,
                expandable: true,
                pinned: false,
                icon: "documents".into(),
            });
            if self.tree_open.contains(&PathBuf::from("::Libraries")) {
                for (name, path) in &self.places {
                    if matches!(name.as_str(), "文档" | "图片" | "音乐" | "视频") {
                        self.append_tree(
                            path,
                            rust_explorer::i18n::text(name).to_owned(),
                            1,
                            "folder",
                            &mut rows,
                        );
                    }
                }
            }
        }
        if self.settings.show_network {
            rows.push(NavRow {
                label: rust_explorer::i18n::text("网络").into(),
                path: PathBuf::from("::Network"),
                depth: 0,
                expandable: true,
                pinned: false,
                icon: "network".into(),
            });
            if self.tree_open.contains(&PathBuf::from("::Network")) {
                for volume in self.volumes.iter().filter(|v| v.kind == 4) {
                    self.append_tree(&volume.path, volume.label.clone(), 1, "drive", &mut rows);
                }
            }
        }
        rows
    }
    pub(super) fn render_sidebar(&self, width: f32, cx: &mut Context<Self>) -> AnyElement {
        let rows = self.nav_rows();
        let t = self.theme;
        let row_height = if self.settings.compact { 26. } else { 32. };
        div()
            .key_context("NavigationTree")
            .track_focus(&self.nav_focus)
            .on_action(cx.listener(|v, action: &NavigateTree, window, cx| {
                cx.stop_propagation();
                v.navigate_tree(action.command, window, cx);
            }))
            .w(ui(width))
            .relative()
            .on_scroll_wheel(cx.listener(|_, _, _, cx| cx.notify()))
            .h_full()
            .flex_shrink_0()
            .border_r_1()
            .border_color(rgb(t.border))
            .flex()
            .flex_col()
            .on_mouse_down(
                MouseButton::Right,
                cx.listener(|v, e: &MouseDownEvent, _, cx| {
                    v.popup = Some(("nav-menu".into(), e.position));
                    v.submenu = None;
                    cx.notify();
                }),
            )
            .child(
                uniform_list(
                    "navigation-tree",
                    rows.len(),
                    cx.processor(move |this, range: std::ops::Range<usize>, window, cx| {
                        range
                            .map(|index| {
                                let row = &rows[index];
                                if row.path.as_os_str().is_empty() {
                                    return div()
                                        .w(ui(width))
                                        .h(ui(row_height))
                                        .px_3()
                                        .flex()
                                        .items_center()
                                        .text_color(rgb(t.muted))
                                        .child(if row.label.is_empty() {
                                            div()
                                                .h(ui(1.))
                                                .w_full()
                                                .bg(rgb(t.muted))
                                                .opacity(0.35)
                                                .into_any_element()
                                        } else {
                                            div().child(row.label.clone()).into_any_element()
                                        })
                                        .into_any_element();
                                }
                                let path = row.path.clone();
                                let arrow_path = path.clone();
                                let right_path = path.clone();
                                let drop_path = path.clone();
                                let external_drop_path = path.clone();
                                let accepts_drop = !special(&path)
                                    && path != PathBuf::from("shell:RecycleBinFolder")
                                    && !this.settings.file_favorites.contains(&path);
                                let expandable = row.expandable;
                                let pinned = row.pinned;
                                let quick_access_item = row.depth == 1 && (pinned || this.system_quick_access.iter().any(|item| item.path == path));
                                let expanded = this.tree_is_open(&path);
                                let keyboard = this.nav_focus.is_focused(window)
                                    && this.nav_keyboard_index == index;
                                let active = if this.nav_focus.is_focused(window) {
                                    keyboard
                                } else {
                                    this.dir() == path
                                };
                                let target =
                                    this.drop_target_path(window).as_deref() == Some(path.as_path());
                                let bounds_path = path.clone();
                                let drop_bounds = this.file_drop_bounds.clone();
                                div()
                                    .id(("nav", index))
                                    .w(ui((width - 12.).max(100.)))
                                    .h(ui(row_height))
                                    .pl(ui(3. + row.depth as f32 * 16.))
                                    .pr_2()
                                    .mx_1()
                                    .rounded(ui(3.))
                                    .relative()
                                    .flex()
                                    .items_center()
                                    .gap_2()
                                    .when(active || target, |d| d.bg(rgb(t.selection)))
                                    .when(this.tree_hidden.contains(&row.path), |d| d.opacity(0.5))
                                    .hover(move |s| {
                                        s.bg(rgb(if target { t.selection } else { t.hover }))
                                    })
                                    .cursor_default()
                                    .when(accepts_drop, |d| {
                                        d.child(
                                            canvas(
                                                move |bounds, _, _| {
                                                    drop_bounds.borrow_mut().push((
                                                        bounds_path.clone(),
                                                        bounds,
                                                        true,
                                                    ));
                                                },
                                                |_, _, _, _| {},
                                            )
                                            .absolute()
                                            .inset_0(),
                                        )
                                        .on_drop(cx.listener(move |v, drag: &DragFiles, w, cx| {
                                            cx.stop_propagation();
                                            v.confirm_drop(
                                                drag.snapshot(),
                                                drop_path.clone(),
                                                w.modifiers(),
                                                cx,
                                            );
                                        }))
                                        .on_drop(
                                            cx.listener(move |v, drag: &ExternalPaths, w, cx| {
                                                cx.stop_propagation();
                                                v.confirm_drop(
                                                    drag.paths().to_vec(),
                                                    external_drop_path.clone(),
                                                    w.modifiers(),
                                                    cx,
                                                );
                                            }),
                                        )
                                    })
                                    .child(
                                        div()
                                            .id(("tree-toggle", index))
                                            .w(ui(16.))
                                            .h_full()
                                            .flex_shrink_0()
                                            .flex()
                                            .items_center()
                                            .justify_center()
                                            .when(row.expandable, |d| {
                                                d.child(visual::icon(
                                                    if expanded {
                                                        "chevron-down"
                                                    } else {
                                                        "chevron-right"
                                                    },
                                                    t.muted,
                                                ))
                                            })
                                            .on_mouse_down(
                                                MouseButton::Left,
                                                cx.listener(move |v, _, window, cx| {
                                                    cx.stop_propagation();
                                                    v.nav_keyboard_index = index;
                                                    v.keyboard_focus_region = 3;
                                                    window.focus(&v.nav_focus);
                                                    if expandable {
                                                        v.toggle_tree(arrow_path.clone(), cx);
                                                    }
                                                }),
                                            ),
                                    )
                                    .child(if row.icon == "drive" {
                                        visual::file_icon(&row.path, true, t.muted)
                                    } else {
                                        visual::icon(
                                            if row.icon == "computer" {
                                                "computer-colored"
                                            } else {
                                                &row.icon
                                            },
                                            t.text,
                                        )
                                    })
                                    .child(if this.inline_rename.as_ref() == Some(&row.path)
                                        && this.rename_site == super::RenameSite::Tree
                                    {
                                        let width = (width - row.depth as f32 * 12. - 48.)
                                            .clamp(80., 360.);
                                        this.inline_rename_overlay(
                                            ("tree-rename", index),
                                            width,
                                            width,
                                            false,
                                            window,
                                            cx,
                                        )
                                    } else {
                                        div()
                                            .flex_1()
                                            .min_w_0()
                                            .overflow_hidden()
                                            .whitespace_nowrap()
                                            .text_ellipsis()
                                            .child(row.label.clone())
                                            .into_any_element()
                                    })
                                    .when(pinned, |d| {
                                        d.child(
                                            div()
                                                // Keep the pin clear of the overlay scrollbar.
                                                .pr(ui(0.))
                                                .child(visual::icon("pin", t.muted)),
                                        )
                                    })
                                    .when(
                                        !pinned
                                            && this
                                                .system_quick_access
                                                .iter()
                                                .any(|item| item.path == row.path),
                                        |d| {
                                            d.child(
                                                div()
                                                    .pr(ui(0.))
                                                    .opacity(0.45)
                                                    .child(visual::icon("pin", t.muted)),
                                            )
                                        },
                                    )
                                    .on_mouse_down(
                                        MouseButton::Left,
                                        cx.listener(move |v, _, window, cx| {
                                            cx.stop_propagation();
                                            v.nav_keyboard_index = index;
                                            v.keyboard_focus_region = 3;
                                            window.focus(&v.nav_focus);
                                            if v.settings.file_favorites.contains(&path) {
                                                v.run_shell(
                                                    shell::Request::Open { path: path.clone() },
                                                    cx,
                                                );
                                            } else {
                                                if quick_access_item && v.settings.quick_access_new_tab && !window.modifiers().control && !window.modifiers().shift {
                                                    v.open_directory(path.clone(), rust_explorer::open_target::OpenDisposition::Tab, cx);
                                                } else {
                                                    v.navigate_with_modifiers(path.clone(), window.modifiers(), cx);
                                                }
                                            }
                                        }),
                                    )
                                    // A navigation row owns its right-click menu. Without
                                    // this, the sidebar background handler below also ran on
                                    // button-down, so every row first opened "显示此电脑/
                                    // 显示网络/显示库" before its own menu replaced it.
                                    .on_mouse_down(
                                        MouseButton::Right,
                                        cx.listener(|_, _, _, cx| cx.stop_propagation()),
                                    )
                                    .on_mouse_up(
                                        MouseButton::Right,
                                        cx.listener(move |v, e: &MouseUpEvent, window, cx| {
                                            cx.stop_propagation();
                                            v.nav_keyboard_index = index;
                                            v.keyboard_focus_region = 3;
                                            window.focus(&v.nav_focus);
                                            v.navigation_context_menu(
                                                right_path.clone(),
                                                e.position,
                                                cx,
                                            );
                                        }),
                                    )
                                    .into_any_element()
                            })
                            .collect::<Vec<_>>()
                    }),
                )
                .track_scroll(self.nav_scroll.clone())
                .flex_1()
                .min_h_0(),
            )
            .child(self.auxiliary_scrollbar(
                self.nav_scroll.0.borrow().base_handle.clone(),
                "navigation-scrollbar",
                cx,
            ))
            .into_any_element()
    }
    fn volume_item(
        &self,
        index: usize,
        volume: &Volume,
        width: f32,
        window: &Window,
        volume_columns: &[(String, f32)],
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let t = self.theme;
        let editing = self.inline_rename.as_ref() == Some(&volume.path)
            && self.rename_site == super::RenameSite::List;
        let mode = self.view;
        let grid = matches!(
            mode,
            ViewMode::ExtraLarge | ViewMode::Large | ViewMode::Medium
        );
        let small = matches!(mode, ViewMode::Small | ViewMode::List);
        let details = mode == ViewMode::Details;
        let content = mode == ViewMode::Content;
        let tiles = mode == ViewMode::Tiles;
        let size = if grid {
            mode.icon_size()
        } else if small {
            16.
        } else if details {
            20.
        } else if content {
            64.
        } else if tiles {
            rust_explorer::layout_metrics::DRIVE_TILE_ICON
        } else {
            48.
        };
        let path = volume.path.clone();
        let menu_path = path.clone();
        let drop_path = path.clone();
        let external_drop_path = path.clone();
        let bounds_path = path.clone();
        let drop_bounds = self.file_drop_bounds.clone();
        let selected = self.selected.contains(&index);
        let target = self.file_drag.as_ref().and_then(|d| d.target.as_ref()) == Some(&path);
        let label_font = if grid {
            match mode {
                ViewMode::ExtraLarge => 15.,
                ViewMode::Large => 14.,
                _ => 13.,
            }
        } else {
            13.
        };
        let label_width = if grid {
            (width - 16.).max(24.)
        } else {
            (width - size - 24.).max(24.)
        };
        // Long drive names get exactly two lines. The tile layout has no vertical
        // room for two lines plus a capacity bar, so Tiles omits the readout for
        // every drive; other layouts suppress it only when the name is long.
        // Measure the unbroken text as well: a long label may have no space to wrap at.
        let name_width = {
            let run = TextRun {
                len: volume.label.len(),
                font: font("Microsoft YaHei UI"),
                color: rgb(t.text).into(),
                background_color: None,
                underline: None,
                strikethrough: None,
            };
            f32::from(
                window
                    .text_system()
                    .shape_line(
                        volume.label.clone().into(),
                        px(label_font * self.zoom),
                        &[run],
                        None,
                    )
                    .width,
            ) / self.zoom
        };
        let long_name =
            !details && (volume.label.chars().count() > 24 || name_width > label_width - 24.);
        let used = match (volume.total, volume.free) {
            (Some(total), Some(free)) if total > 0 => {
                ((total - free.min(total)) as f32 / total as f32).clamp(0., 1.)
            }
            _ => 0.,
        };
        // Optical media and volumes with no free bytes (full, read-only or empty
        // drive) get no usage bar: it would always render as a misleading red bar.
        let capacity = volume.kind != 5
            && volume.total.is_some_and(|n| n > 0)
            && volume.free.is_some_and(|free| free > 0);
        let space = if long_name {
            String::new()
        } else {
            match (volume.total, volume.free, volume.kind) {
                (Some(total), Some(free), 5) if free == 0 => {
                    rust_explorer::trf!("光盘 · 共 {}", fs::size_label(total))
                }
                (Some(total), Some(free), _) if free > 0 => rust_explorer::trf!(
                    "{} 可用，共 {}",
                    fs::size_label(free),
                    fs::size_label(total)
                ),
                (Some(total), Some(_), _) => {
                    rust_explorer::trf!("0 字节可用，共 {}", fs::size_label(total))
                }
                _ if volume.kind == 7 => rust_explorer::i18n::text("便携设备 / MTP").into(),
                _ => rust_explorer::i18n::text("空间信息不可用").into(),
            }
        };
        let label = |value: String| {
            div()
                .whitespace_nowrap()
                .overflow_hidden()
                .text_ellipsis()
                .child(value)
        };
        let right_bounds = std::rc::Rc::new(std::cell::Cell::new(Bounds::<Pixels>::default()));
        let paint_bounds = right_bounds.clone();
        let measure = |text: String| {
            let run = TextRun {
                len: text.len(),
                font: font("Microsoft YaHei UI"),
                color: rgb(t.text).into(),
                background_color: None,
                underline: None,
                strikethrough: None,
            };
            f32::from(
                window
                    .text_system()
                    .shape_line(text.into(), px(13. * self.zoom), &[run], None)
                    .width,
            ) / self.zoom
        };
        let mut right_regions = Vec::new();
        if details {
            let mut x = 0.;
            for (key, cell) in volume_columns {
                let value = match key.as_str() {
                    "name" => volume.label.clone(),
                    "kind" => volume_type(volume).into(),
                    "total" => volume.total.map(fs::size_label).unwrap_or_default(),
                    "free" => volume.free.map(fs::size_label).unwrap_or_default(),
                    _ => String::new(),
                };
                let text = measure(value);
                let occupied = (text + if key == "name" { 32. } else { 8. }).min(cell - 12.);
                let left = if matches!(key.as_str(), "total" | "free") {
                    x + cell - occupied - 8.
                } else {
                    x + 4.
                };
                right_regions.push((left, 0., occupied, 34.));
                x += cell;
            }
        } else if grid {
            right_regions.push(((width - size) / 2. - 4., 4., size + 8., size + 8.));
            let text = (measure(volume.label.clone()) + 16.).min(width - 8.);
            right_regions.push(((width - text) / 2., size + 8., text, 64.));
        } else {
            let occupied = (size
                + 24.
                + measure(volume.label.clone()).max(if small {
                    0.
                } else {
                    measure(space.clone())
                }))
            .min(width - 4.);
            right_regions.push((4., 0., occupied, if small { 34. } else { 96. }));
        }
        let zoom = self.zoom;
        let mut row = div()
            .id(SharedString::from(format!(
                "volume-{index}-{}",
                volume.label
            )))
            .w(ui(width))
            .flex_shrink_0()
            .relative()
            .rounded(ui(3.))
            .flex()
            .items_center()
            .when(!details && !tiles, |d| d.p_2().gap_2())
            .when(tiles, |d| {
                d.h(ui(rust_explorer::layout_metrics::DRIVE_TILE_HEIGHT))
                    .px_1()
                    .py_1()
                    .gap(ui(rust_explorer::layout_metrics::DRIVE_TILE_GAP))
                    .overflow_hidden()
            })
            .when(tiles && long_name, |d| d.pt(ui(0.)))
            .when(details, |d| {
                d.h(ui(if self.settings.compact { 26. } else { 34. }))
            })
            .when(grid, |d| d.flex_col().justify_start().min_h(ui(size + 52.)))
            .when(small, |d| {
                d.h(ui(if self.settings.compact { 28. } else { 34. }))
            })
            .when(!grid && !small && !details && !tiles, |d| {
                d.min_h(ui(if content {
                    if self.settings.compact { 80. } else { 92. }
                } else if self.settings.compact {
                    64.
                } else {
                    76.
                }))
            })
            .bg(rgb(if selected || target {
                t.selection
            } else {
                t.background
            }))
            .hover(move |s| {
                s.bg(rgb(if selected || target {
                    if t.dark { 0x465569 } else { 0xb8d7f3 }
                } else {
                    t.hover
                }))
            })
            .cursor_default()
            .child(
                canvas(
                    move |bounds, _, _| {
                        paint_bounds.set(bounds);
                        drop_bounds
                            .borrow_mut()
                            .push((bounds_path.clone(), bounds, true));
                    },
                    |_, _, _, _| {},
                )
                .absolute()
                .inset_0(),
            )
            .on_drop(cx.listener(move |v, drag: &DragFiles, w, cx| {
                cx.stop_propagation();
                v.confirm_drop(drag.snapshot(), drop_path.clone(), w.modifiers(), cx);
            }))
            .on_drop(cx.listener(move |v, drag: &ExternalPaths, w, cx| {
                cx.stop_propagation();
                v.confirm_drop(
                    drag.paths().to_vec(),
                    external_drop_path.clone(),
                    w.modifiers(),
                    cx,
                );
            }))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |v, e: &MouseDownEvent, w, cx| {
                    cx.stop_propagation();
                    let was_selected = v.selected.contains(&index);
                    let rename = was_selected
                        && v.selected.len() == 1
                        && e.click_count == 1
                        && !e.modifiers.control
                        && !e.modifiers.shift
                        && !v.settings.single_click
                        && v.selected_at.elapsed() > Duration::from_millis(500);
                    if !was_selected || e.modifiers.control || e.modifiers.shift {
                        v.select(index, e.modifiers.control, e.modifiers.shift, w, cx);
                    } else {
                        w.focus(&v.focus);
                    }
                    if rust_explorer::navigation_gesture::opens_on_click(e.click_count)
                        || v.settings.single_click
                    {
                        v.rename_token += 1;
                        v.navigate_with_modifiers(path.clone(), e.modifiers, cx);
                    } else if rename {
                        // A second click opens the drive; only rename after the
                        // double-click window has elapsed.
                        let token = v.rename_token;
                        cx.spawn(async move |view, cx| {
                            cx.background_executor()
                                .timer(Duration::from_millis(550))
                                .await;
                            let _ = view.update(cx, |v, cx| {
                                if v.rename_token == token
                                    && v.selected.len() == 1
                                    && v.selected.contains(&index)
                                {
                                    v.pending_rename = true;
                                    v.rename_site = RenameSite::List;
                                    cx.notify();
                                }
                            });
                        })
                        .detach();
                    }
                }),
            )
            .on_mouse_down(
                MouseButton::Right,
                cx.listener(move |v, e: &MouseDownEvent, w, cx| {
                    let point = e.position - right_bounds.get().origin;
                    let (x, y) = (f32::from(point.x) / zoom, f32::from(point.y) / zoom);
                    if !right_regions.iter().any(|(left, top, width, height)| {
                        x >= *left && x <= left + width && y >= *top && y <= top + height
                    }) {
                        return;
                    }
                    cx.stop_propagation();
                    if !v.selected.contains(&index) {
                        v.select(index, false, false, w, cx);
                    }
                    v.context_target = Some(menu_path.clone());
                    v.menu(cx);
                    if let Some((_, position)) = &mut v.popup {
                        *position = e.position;
                    }
                }),
            );
        if details {
            let kind = volume_type(volume);
            for (key, cell) in volume_columns {
                let value = match key.as_str() {
                    "name" => volume.label.clone(),
                    "kind" => kind.into(),
                    "total" => volume.total.map(fs::size_label).unwrap_or_default(),
                    "free" => volume.free.map(fs::size_label).unwrap_or_default(),
                    _ => String::new(),
                };
                let mut field = div()
                    .w(ui(*cell))
                    .h_full()
                    .flex_shrink_0()
                    .px_2()
                    .flex()
                    .items_center()
                    .min_w_0();
                if key == "name" {
                    field = field.gap_2().child(if volume.kind == 8 {
                        visual::icon_sized("drive", t.text, size)
                    } else {
                        visual::file_icon_sized(&volume.path, true, t.text, size)
                    });
                }
                if key == "total" || key == "free" {
                    field = field.justify_end();
                }
                row = row.child(if key == "name" && editing {
                    field.child(self.inline_rename_overlay(
                        ("volume-rename", index),
                        (*cell - 12.).max(80.),
                        (*cell - 12.).max(80.),
                        false,
                        window,
                        cx,
                    ))
                } else {
                    field.child(label(value).min_w_0())
                });
            }
        } else {
            row = row.child(if volume.kind == 8 {
                visual::icon_sized("drive", t.text, size)
            } else {
                visual::file_icon_sized(&volume.path, true, t.text, size)
            });
            let mut text = div()
                .id(SharedString::from(format!(
                    "volume-text-{index}-{long_name}"
                )))
                .min_w_0()
                .flex()
                .flex_col()
                .gap_1()
                .when(tiles, |d| d.gap(ui(1.)).line_height(ui(16.)))
                .when(tiles && long_name, |d| d.gap(ui(2.)).mt(ui(-2.)))
                .when(!grid, |d| d.flex_1())
                .when(grid, |d| d.w_full().text_center())
                .child(if editing {
                    self.inline_rename_overlay(
                        ("volume-rename", index),
                        label_width,
                        label_width,
                        grid,
                        window,
                        cx,
                    )
                } else if grid {
                    icon_label_max(&volume.label, label_width, label_font, self.zoom, 2, window)
                } else if long_name {
                    icon_label_max_h(
                        &volume.label,
                        label_width,
                        label_font,
                        self.zoom,
                        2,
                        15.,
                        window,
                    )
                } else {
                    label(volume.label.clone())
                        .text_size(ui(13.))
                        .into_any_element()
                });
            if !small && !grid {
                if capacity {
                    text = text.child(
                        div()
                            .h(ui(if content {
                                24.
                            } else if tiles {
                                rust_explorer::layout_metrics::DRIVE_TILE_BAR_HEIGHT
                            } else {
                                19.2
                            }))
                            .w_full()
                            .when(tiles, |d| {
                                d.w(ui(rust_explorer::layout_metrics::DRIVE_TILE_BAR_WIDTH))
                            })
                            .border_1()
                            .border_color(rgb(0xbcbcbc))
                            .bg(rgb(0xe6e6e6))
                            .child(div().h_full().w(relative(used)).bg(rgb(if used > 0.9 {
                                0xc42b1c
                            } else {
                                0x0078d4
                            }))),
                    );
                }
                if !long_name {
                    text = text.child(
                        label(space)
                            .text_size(ui(12.))
                            .text_color(rgb(if tiles && t.dark { t.text } else { t.muted }))
                            .when(tiles, |d| d.line_height(ui(14.))),
                    );
                    if content || volume.kind == 5 {
                        text = text.child(
                            label(format!(
                                "{}{}",
                                volume_type(volume),
                                if volume.filesystem.is_empty() {
                                    String::new()
                                } else {
                                    format!(" · {}", volume.filesystem)
                                }
                            ))
                            .text_size(ui(12.))
                            .when(tiles, |d| d.line_height(ui(14.)))
                            .text_color(rgb(t.muted)),
                        );
                    }
                }
            }
            row = row.child(text);
        }
        row.into_any_element()
    }
    fn render_volume_views(
        &self,
        mut body: Stateful<Div>,
        window: &Window,
        volumes: &[Volume],
        volume_columns: &[(String, f32)],
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let t = self.theme;
        let list = self.view == ViewMode::List;
        let details = self.view == ViewMode::Details;
        let grid = matches!(
            self.view,
            ViewMode::ExtraLarge | ViewMode::Large | ViewMode::Medium
        );
        let available = (self.layout_width - 20.).max(120.);
        let table_width: f32 = volume_columns.iter().map(|(_, width)| *width).sum();
        let grouped = !self.group.is_empty();
        let mut groups: Vec<(String, Vec<(usize, &Volume)>)> = vec![];
        let drive_entries: Vec<_> = self.entries.iter().enumerate().collect();
        for (index, entry) in drive_entries {
            let Some(volume) = volumes.iter().find(|v| v.path == entry.path) else {
                continue;
            };
            let title = match self.group.as_str() {
                "kind" => match volume.kind {
                    4 => rust_explorer::i18n::text("网络位置").into(),
                    7 => rust_explorer::i18n::text("便携设备").into(),
                    _ => rust_explorer::i18n::text("设备和驱动器").into(),
                },
                "name" => volume
                    .label
                    .chars()
                    .next()
                    .map(|c| c.to_uppercase().to_string())
                    .unwrap_or_default(),
                "size" => {
                    if volume.total.unwrap_or(0) >= 1024 * 1024 * 1024 * 1024 {
                        rust_explorer::i18n::text("1 TB 及以上").into()
                    } else {
                        rust_explorer::i18n::text("小于 1 TB").into()
                    }
                }
                _ => String::new(),
            };
            if let Some((_, items)) = groups.iter_mut().find(|(name, _)| name == &title) {
                items.push((index, volume));
            } else {
                groups.push((title, vec![(index, volume)]));
            }
        }
        if list {
            body = body.flex_row().items_start().gap_4();
        }
        if grouped {
            // The This PC page groups drives by type/name/size just like a
            // folder; apply the group direction selected in the menu. "Kind"
            // keeps Explorer's canonical order: devices first, network last.
            let kind_rank = |title: &str| {
                if title == rust_explorer::i18n::text("设备和驱动器") {
                    0
                } else if title == rust_explorer::i18n::text("便携设备") {
                    1
                } else if title == rust_explorer::i18n::text("网络位置") {
                    2
                } else {
                    3
                }
            };
            groups.sort_by(|a, b| {
                let order = if self.group == "kind" {
                    kind_rank(&a.0).cmp(&kind_rank(&b.0))
                } else {
                    rust_explorer::fs::natural_cmp(&a.0, &b.0)
                };
                if self.group_descending {
                    order.reverse()
                } else {
                    order
                }
            });
        }
        if details {
            let mut header = div()
                .w(ui(table_width))
                .h(ui(30.))
                .flex()
                .flex_shrink_0()
                .border_b_1()
                .border_color(rgb(t.border));
            for (index, (key, width)) in volume_columns.iter().enumerate() {
                let label = match key.as_str() {
                    "kind" => "\u{7c7b}\u{578b}",
                    "total" => "\u{603b}\u{7a7a}\u{95f4}",
                    "free" => "\u{53ef}\u{7528}\u{7a7a}\u{95f4}",
                    _ => "\u{540d}\u{79f0}",
                };
                let sort_key = key.clone();
                let width = *width;
                let sorted = self.settings.volume_sort == *key;
                header = header.child(
                    div()
                        .id(("volume-column", index))
                        .relative()
                        .w(ui(width))
                        .h_full()
                        .flex_shrink_0()
                        .px_2()
                        .flex()
                        .items_center()
                        .gap_1()
                        .hover(move |s| s.bg(rgb(t.hover)))
                        .child(label)
                        .when(sorted, |d| {
                            d.child(visual::icon(
                                if self.settings.volume_descending {
                                    "chevron-down"
                                } else {
                                    "chevron-up"
                                },
                                t.muted,
                            ))
                        })
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(move |v, _, _, cx| {
                                cx.stop_propagation();
                                v.settings.volume_descending = v.settings.volume_sort == sort_key
                                    && !v.settings.volume_descending;
                                v.settings.volume_sort = sort_key.clone();
                                v.sort = match sort_key.as_str() {
                                    "kind" => Sort::Kind,
                                    "total" | "free" => Sort::Size,
                                    _ => Sort::Name,
                                };
                                v.descending = v.settings.volume_descending;
                                v.sync_computer_entries();
                                v.save_settings(cx);
                                cx.notify();
                            }),
                        )
                        .child(
                            div()
                                .id(("resize-volume-column", index))
                                .absolute()
                                .right_0()
                                .top_0()
                                .h_full()
                                .w(ui(8.))
                                .cursor(CursorStyle::ResizeLeftRight)
                                .on_mouse_down(
                                    MouseButton::Left,
                                    cx.listener(move |v, e: &MouseDownEvent, _, cx| {
                                        cx.stop_propagation();
                                        v.volume_columns_resize =
                                            Some(ColumnResize::new(index, e.position, width));
                                    }),
                                )
                                .on_click(|_, _, cx| cx.stop_propagation()),
                        ),
                );
            }
            body = body.child(header);
        }
        for (group_index, (title, items)) in groups.into_iter().enumerate() {
            let collapsed = !list && self.device_groups.contains(&title);
            let group_width = if list {
                280.
            } else if details {
                table_width
            } else {
                available
            };
            let mut section = div()
                .w(ui(group_width))
                .flex_shrink_0()
                .flex()
                .flex_col()
                .gap_1();
            if grouped && !title.is_empty() {
                let key = title.clone();
                let indices: Vec<_> = items.iter().map(|(index, _)| *index).collect();
                section = section.child(
                    div()
                        .id(("device-group", group_index))
                        .h(ui(30.))
                        .w_full()
                        .flex()
                        .items_center()
                        .gap_2()
                        .cursor_pointer()
                        .text_color(rgb(t.text))
                        .hover(move |s| s.bg(rgb(t.hover)))
                        .child(visual::icon(
                            if collapsed {
                                "chevron-right"
                            } else {
                                "chevron-down"
                            },
                            t.text,
                        ))
                        .child(format!("{title} ({})", items.len()))
                        .child(div().flex_1().h(ui(1.)).bg(rgb(t.border)))
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(move |v, e: &MouseDownEvent, w, cx| {
                                cx.stop_propagation();
                                if e.click_count == 2 && !list {
                                    if !v.device_groups.remove(&key) {
                                        v.device_groups.insert(key.clone());
                                    }
                                } else if e.click_count == 1 {
                                    if !e.modifiers.control {
                                        v.selected.clear();
                                    }
                                    v.selected.extend(indices.iter().copied());
                                    v.focus_item = indices
                                        .first()
                                        .and_then(|i| v.entries.get(*i))
                                        .map(|e| e.path.clone());
                                    v.clear_preview();
                                    w.focus(&v.focus);
                                }
                                cx.notify();
                            }),
                        ),
                );
            }
            if !collapsed {
                let cell = if grid {
                    self.view.icon_size() + 64.
                } else if self.view == ViewMode::Small {
                    260.
                } else if self.view == ViewMode::Tiles {
                    rust_explorer::layout_metrics::DRIVE_TILE_WIDTH
                } else {
                    group_width
                };
                let columns = if grid || matches!(self.view, ViewMode::Small | ViewMode::Tiles) {
                    (available / cell).floor().max(1.)
                } else {
                    1.
                };
                let width = if self.view == ViewMode::Content || details || list {
                    group_width
                } else if self.view == ViewMode::Tiles {
                    rust_explorer::layout_metrics::DRIVE_TILE_WIDTH
                } else {
                    (available / columns).floor()
                };
                let content_key = items
                    .iter()
                    .map(|(_, volume)| volume.label.as_str())
                    .collect::<Vec<_>>()
                    .join("|");
                let mut content = div()
                    .id(SharedString::from(format!(
                        "volume-content-{group_index}-{content_key}"
                    )))
                    .flex()
                    .items_start()
                    .when(!list && !details && self.view != ViewMode::Content, |d| {
                        d.flex_wrap()
                    })
                    .when(list || details || self.view == ViewMode::Content, |d| {
                        d.flex_col()
                    });
                for (index, volume) in items {
                    content = content.child(self.volume_item(
                        index,
                        volume,
                        width,
                        window,
                        volume_columns,
                        cx,
                    ));
                }
                section = section.child(content);
            }
            body = body.child(section);
        }
        if self.entries.is_empty() {
            body = body.child(
                div()
                    .p_4()
                    .text_color(rgb(t.muted))
                    .child(if self.volume_busy {
                        rust_explorer::i18n::text("正在更新设备…")
                    } else {
                        rust_explorer::i18n::text("没有可显示的存储设备或映射网络位置")
                    }),
            );
        }
        body.into_any_element()
    }

    pub(super) fn render_computer(&self, window: &Window, cx: &mut Context<Self>) -> AnyElement {
        let t = self.theme;
        let mut body = div()
            .id("computer-home")
            .overflow_y_scroll()
            .overflow_x_scroll()
            .track_scroll(&self.home_scroll)
            .on_scroll_wheel(cx.listener(|_, _, _, cx| cx.notify()))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|v, e: &MouseDownEvent, w, cx| v.begin_marquee(e, w, cx)),
            )
            .on_mouse_down(
                MouseButton::Right,
                cx.listener(|v, e: &MouseDownEvent, _, cx| {
                    cx.stop_propagation();
                    v.selected.clear();
                    v.clear_preview();
                    v.menu(cx);
                    if let Some((_, p)) = &mut v.popup {
                        *p = e.position;
                    }
                }),
            )
            .flex_1()
            .min_h_0()
            .p_2()
            .flex()
            .flex_col()
            .gap_1();
        if self.view == ViewMode::List {
            let weak = cx.entity().downgrade();
            let scroll = self.home_scroll.clone();
            body = body.child(
                canvas(
                    |_, _, _| (),
                    move |_, _, window, _| {
                        let weak = weak.clone();
                        let scroll = scroll.clone();
                        window.on_mouse_event(move |e: &ScrollWheelEvent, phase, _, cx| {
                            if phase != DispatchPhase::Capture
                                || !scroll.bounds().contains(&e.position)
                                || e.modifiers.control
                            {
                                return;
                            }
                            let _ = weak.update(cx, |v, cx| {
                                if v.popup.is_some() || v.options.is_some() || v.dialog.is_some() {
                                    return;
                                }
                                let max = f32::from(scroll.max_offset().width);
                                if max <= 1. {
                                    return;
                                }
                                let delta = e.delta.pixel_delta(px(40.));
                                let amount = if f32::from(delta.x).abs() > 0.1 {
                                    f32::from(delta.x)
                                } else {
                                    f32::from(delta.y)
                                };
                                scroll.set_offset(point(
                                    px((f32::from(scroll.offset().x) + amount).clamp(-max, 0.)),
                                    scroll.offset().y,
                                ));
                                cx.stop_propagation();
                                cx.notify();
                            });
                        });
                    },
                )
                .absolute()
                .inset_0(),
            );
        }
        if navigation::is_quick_access_page(&self.dir()) {
            let home = self.dir() == PathBuf::from("::Home");
            let mut cards = div().flex().flex_wrap().gap_2();
            let mut favorites = div().flex().flex_wrap().gap_2();
            let mut favorite_count = 0;

            for (index, entry) in self.entries.iter().enumerate() {
                let path = entry.path.clone();
                let menu_path = path.clone();
                let bounds_path = path.clone();
                let drop_bounds = self.file_drop_bounds.clone();
                let selected = self.selected.contains(&index);
                let favorite = !entry.directory;
                let pinned = favorite
                    || self
                        .system_quick_access
                        .iter()
                        .any(|item| item.path == path && item.pinned == Some(true))
                    || (entry.directory && self.settings.favorites.contains(&path));
                let subtitle = if self.places.iter().any(|(_, place)| place == &path) {
                    rust_explorer::i18n::text("本地存储").to_owned()
                } else {
                    path.parent().unwrap_or(&path).display().to_string()
                };
                let card = div()
                    .id(("quick-card", index))
                    .w(ui(280.))
                    .h(ui(if self.settings.compact { 64. } else { 80. }))
                    .relative()
                    .px_3()
                    .flex()
                    .items_center()
                    .gap_3()
                    .rounded(ui(4.))
                    .bg(rgb(if selected { t.selection } else { t.background }))
                    .hover(move |s| {
                        s.bg(rgb(if selected {
                            if t.dark { 0x465569 } else { 0xb8d7f3 }
                        } else {
                            t.hover
                        }))
                    })
                    .child(
                        canvas(
                            move |bounds, _, _| {
                                drop_bounds.borrow_mut().push((
                                    bounds_path.clone(),
                                    bounds,
                                    !favorite,
                                ))
                            },
                            |_, _, _, _| {},
                        )
                        .absolute()
                        .inset_0(),
                    )
                    .child(visual::file_icon_sized(&path, entry.directory, t.text, 40.))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .flex()
                            .flex_col()
                            .child(
                                div()
                                    .whitespace_nowrap()
                                    .text_ellipsis()
                                    .overflow_hidden()
                                    .child(entry.name.clone()),
                            )
                            .child(
                                div()
                                    .text_size(ui(12.))
                                    .text_color(rgb(t.muted))
                                    .whitespace_nowrap()
                                    .text_ellipsis()
                                    .overflow_hidden()
                                    .child(subtitle),
                            ),
                    )
                    .when(pinned, |d| d.child(visual::icon("pin", t.muted)))
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |v, e: &MouseDownEvent, w, cx| {
                            cx.stop_propagation();
                            v.select(index, e.modifiers.control, e.modifiers.shift, w, cx);
                            if rust_explorer::navigation_gesture::opens_on_click(e.click_count)
                                || v.settings.single_click
                            {
                                v.open_selected(cx);
                            }
                        }),
                    )
                    .on_mouse_down(
                        MouseButton::Right,
                        cx.listener(move |v, e: &MouseDownEvent, _, cx| {
                            cx.stop_propagation();
                            if favorite && !v.selected.contains(&index) {
                                v.selected.clear();
                                v.selected.insert(index);
                            }
                            v.context_target = Some(menu_path.clone());
                            v.popup = Some((
                                if favorite {
                                    "home-favorite-menu"
                                } else {
                                    "quick-menu"
                                }
                                .into(),
                                e.position,
                            ));
                            v.submenu = None;
                            cx.notify();
                        }),
                    );
                if home && favorite {
                    favorite_count += 1;
                    favorites = favorites.child(card);
                } else {
                    cards = cards.child(card);
                }
            }
            if home {
                let quick_key = "home-quick";
                let favorite_key = "home-favorites";
                let quick_open = !self.device_groups.contains(quick_key);
                let favorites_open = !self.device_groups.contains(favorite_key);
                let section = |key: &'static str, title: &'static str, open: bool| {
                    button(key, title, t)
                        .justify_start()
                        .child(visual::icon(
                            if open {
                                "chevron-down"
                            } else {
                                "chevron-right"
                            },
                            t.muted,
                        ))
                        .on_click(cx.listener(move |v, _, _, cx| {
                            if !v.device_groups.remove(key) {
                                v.device_groups.insert(key.into());
                                v.selected.clear();
                                v.clear_preview();
                            }
                            cx.notify();
                        }))
                };
                return body
                    .p_4()
                    .gap_3()
                    .child(section(
                        quick_key,
                        rust_explorer::i18n::text("快速访问"),
                        quick_open,
                    ))
                    .when(quick_open, |d| d.child(cards))
                    .child(section(
                        favorite_key,
                        rust_explorer::i18n::text("收藏夹"),
                        favorites_open,
                    ))
                    .when(favorites_open, |d| {
                        if favorite_count == 0 {
                            d.child(div().p_4().text_color(rgb(t.muted)).child(
                                rust_explorer::i18n::text("从文件菜单添加收藏后，可在这里打开。"),
                            ))
                        } else {
                            d.child(favorites)
                        }
                    })
                    .into_any_element();
            }
            return body
                .child(
                    div()
                        .py_2()
                        .child(rust_explorer::trf!("常用文件夹 ({})", self.entries.len())),
                )
                .child(cards)
                .into_any_element();
        }
        if self.dir() == PathBuf::from("::Libraries") {
            for (index, e) in self.entries.iter().enumerate() {
                let path = e.path.clone();
                body = body.child(
                    button(("library", index), e.name.clone(), t)
                        .justify_start()
                        .on_click(cx.listener(move |v, _, window, cx| {
                            v.navigate_with_modifiers(path.clone(), window.modifiers(), cx)
                        })),
                );
            }
            return body.into_any_element();
        }
        if self.is_device_root() && !self.storage_volumes.is_empty() {
            let columns = vec![
                ("name".to_string(), 300.),
                ("kind".to_string(), 160.),
                ("free".to_string(), 160.),
                ("total".to_string(), 160.),
            ];
            return self.render_volume_views(body, window, &self.storage_volumes, &columns, cx);
        }
        self.render_volume_views(
            body,
            window,
            &self.volumes,
            &self.settings.volume_columns,
            cx,
        )
    }
}
