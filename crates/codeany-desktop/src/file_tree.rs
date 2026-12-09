//! A lazily loaded file tree: a directory is read only when it is expanded.

use std::{
    collections::{HashMap, HashSet},
    ops::Range,
    path::{Path, PathBuf},
};

use gpui_kit::component::{ActiveTheme as _, Icon};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use gpui_kit::assets::IconName;

use crate::git::{FileStatus, RepoSnapshot};
use crate::i18n::t;
use crate::style::size::{ICON, TEXT};

const ROW_HEIGHT: f32 = 24.;
const INDENT: f32 = 12.;
const HIDDEN_NAMES: &[&str] = &[".git", ".DS_Store"];

#[derive(Clone, Debug)]
struct DirEntry {
    path: PathBuf,
    name: SharedString,
    is_dir: bool,
}

#[derive(Clone)]
struct Row {
    entry: DirEntry,
    depth: usize,
}

/// Directory listings read off the UI thread; `None` for one that is gone.
pub struct Listing(Vec<(PathBuf, Option<Vec<DirEntry>>)>);

pub enum FileTreeEvent {
    OpenFile(PathBuf),
}

#[derive(Clone)]
pub(crate) struct DraggedFile {
    pub machine: Option<String>,
    pub path: PathBuf,
    name: SharedString,
}

impl Render for DraggedFile {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .rounded_md()
            .border_1()
            .border_color(cx.theme().border)
            .bg(cx.theme().popover)
            .text_color(cx.theme().foreground)
            .px_2()
            .py_1()
            .text_size(TEXT)
            .child(self.name.clone())
    }
}

pub struct FileTree {
    /// The device `root` is on; `None` is this one.
    machine: Option<String>,
    root: Option<PathBuf>,
    title_project: Option<PathBuf>,
    /// Why the root's folder on another device is not listed (yet).
    notice: Option<SharedString>,
    /// Bumped whenever the root changes, so a late listing of the old one
    /// is dropped.
    generation: usize,
    children: HashMap<PathBuf, Vec<DirEntry>>,
    expanded: HashSet<PathBuf>,
    rows: Vec<Row>,
    selected: Option<PathBuf>,
    pending_scroll: Option<PathBuf>,
    git: RepoSnapshot,
    scroll_handle: UniformListScrollHandle,
    focus_handle: FocusHandle,
}

impl EventEmitter<FileTreeEvent> for FileTree {}

impl Focusable for FileTree {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

fn read_dir(dir: &Path) -> Vec<DirEntry> {
    let Ok(read) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut entries: Vec<DirEntry> = read
        .filter_map(Result::ok)
        .filter_map(|entry| {
            let name = entry.file_name().to_string_lossy().into_owned();
            if HIDDEN_NAMES.contains(&name.as_str()) {
                return None;
            }
            let path = entry.path();
            // Follow symlinks so a linked directory can be expanded.
            let is_dir = std::fs::metadata(&path).map(|m| m.is_dir()).unwrap_or(false);
            Some(DirEntry {
                path,
                name: name.into(),
                is_dir,
            })
        })
        .collect();
    entries.sort_by(|a, b| {
        b.is_dir
            .cmp(&a.is_dir)
            .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
    });
    entries
}

/// The entries of `dir` on another device, through its `sync` `fs.ls` RPC
/// (falling back to POSIX `ls` for older remotes). Blocks.
fn read_remote_dir(machine: &str, dir: &Path) -> Result<Vec<DirEntry>, String> {
    match crate::exec::call_sync(machine, "fs.ls", serde_json::json!({ "path": dir, "all": true })) {
        Ok(reply) => {
            let mut entries: Vec<DirEntry> = reply["entries"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|e| {
                    let name = e["name"].as_str()?;
                    if name.is_empty() || HIDDEN_NAMES.contains(&name) {
                        return None;
                    }
                    let is_dir = matches!(e["kind"].as_str(), Some("dir" | "symlink_dir"));
                    let path = e["path"]
                        .as_str()
                        .map(PathBuf::from)
                        .unwrap_or_else(|| crate::paths::remote_join(dir, name));
                    Some(DirEntry {
                        path,
                        name: name.to_string().into(),
                        is_dir,
                    })
                })
                .collect();
            entries.sort_by(|a, b| {
                b.is_dir
                    .cmp(&a.is_dir)
                    .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
            });
            return Ok(entries);
        }
        Err(fs_err) => {
            if fs_err.contains("read directory ") {
                return Err(fs_err);
            }
            // `-p` marks folders, `-L` those behind a link too.
            let output = match crate::exec::run(Some(machine), dir, &["ls", "-1ApL"], &[]) {
                Ok(out) => out,
                Err(_) => return Err(fs_err),
            };
            // A dangling link fails the listing without spoiling the rest of it.
            if !output.ok() && output.stdout.is_empty() {
                return Err(output.stderr.trim().to_string());
            }
            let mut entries: Vec<DirEntry> = output
                .stdout
                .lines()
                .filter_map(|line| {
                    let (name, is_dir) = match line.strip_suffix('/') {
                        Some(name) => (name, true),
                        None => (line, false),
                    };
                    if name.is_empty() || HIDDEN_NAMES.contains(&name) {
                        return None;
                    }
                    Some(DirEntry {
                        path: crate::paths::remote_join(dir, name),
                        name: name.to_string().into(),
                        is_dir,
                    })
                })
                .collect();
            entries.sort_by(|a, b| {
                b.is_dir
                    .cmp(&a.is_dir)
                    .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
            });
            Ok(entries)
        }
    }
}

impl FileTree {
    pub fn new(cx: &mut Context<Self>) -> Self {
        Self {
            machine: None,
            root: None,
            title_project: None,
            notice: None,
            generation: 0,
            children: HashMap::new(),
            expanded: HashSet::new(),
            rows: Vec::new(),
            selected: None,
            pending_scroll: None,
            git: RepoSnapshot::default(),
            scroll_handle: UniformListScrollHandle::new(),
            focus_handle: cx.focus_handle(),
        }
    }

    pub fn set_title_project(&mut self, project: Option<PathBuf>, cx: &mut Context<Self>) {
        if self.title_project != project {
            self.title_project = project;
            cx.notify();
        }
    }

    pub fn set_notice(&mut self, notice: Option<SharedString>, cx: &mut Context<Self>) {
        if self.notice != notice {
            self.notice = notice;
            cx.notify();
        }
    }

    pub fn set_root(&mut self, root: Option<PathBuf>, cx: &mut Context<Self>) {
        self.set_location(None, root, cx);
    }

    /// Show `root` on `machine` (`None`: this one).
    pub fn set_location(&mut self, machine: Option<String>, root: Option<PathBuf>, cx: &mut Context<Self>) {
        self.machine = machine;
        self.root = root;
        self.generation += 1;
        self.notice = None;
        self.children.clear();
        self.expanded.clear();
        self.selected = None;
        self.pending_scroll = None;
        if let Some(root) = self.root.clone() {
            self.expanded.insert(root.clone());
            self.load_dir(root, cx);
        }
        self.rebuild_rows();
        cx.notify();
    }

    /// Read `dir`: at once here, in the background on another device.
    fn load_dir(&mut self, dir: PathBuf, cx: &mut Context<Self>) {
        let Some(machine) = self.machine.clone() else {
            self.children.insert(dir.clone(), read_dir(&dir));
            return;
        };
        let is_root = self.root.as_ref() == Some(&dir);
        if is_root {
            self.notice = Some(t("Loading…").into());
        }
        let generation = self.generation;
        cx.spawn(async move |this, cx| {
            let entries = cx
                .background_executor()
                .spawn({
                    let dir = dir.clone();
                    async move { read_remote_dir(&machine, &dir) }
                })
                .await;
            this.update(cx, |this, cx| {
                if this.generation != generation {
                    return;
                }
                match entries {
                    Ok(entries) => {
                        if is_root {
                            this.notice = None;
                        }
                        this.children.insert(dir, entries);
                    }
                    Err(err) => {
                        if is_root {
                            this.notice = Some(err.into());
                        }
                        this.expanded.remove(&dir);
                    }
                }
                this.rebuild_rows();
                if let Some(target) = this.pending_scroll.as_ref()
                    && let Some(ix) = this.rows.iter().position(|row| row.entry.path == *target)
                {
                    this.scroll_handle.scroll_to_item(ix, ScrollStrategy::Center);
                    this.pending_scroll = None;
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    pub fn set_git(&mut self, git: RepoSnapshot, cx: &mut Context<Self>) {
        if self.git != git {
            self.git = git;
            cx.notify();
        }
    }

    /// Re-read every loaded directory, picking up files created or removed
    /// outside the editor.
    pub fn refresh(&mut self, cx: &mut Context<Self>) {
        let Some(machine) = self.machine.clone() else {
            let listing = Self::read_dirs(self.loaded_dirs());
            self.apply_listing(listing, cx);
            return;
        };
        let (dirs, generation) = (self.loaded_dirs(), self.generation);
        cx.spawn(async move |this, cx| {
            let listing = cx
                .background_executor()
                .spawn(async move {
                    // A folder that cannot be read right now keeps what it showed.
                    Listing(
                        dirs.into_iter()
                            .filter_map(|dir| read_remote_dir(&machine, &dir).ok().map(|entries| (dir, Some(entries))))
                            .collect(),
                    )
                })
                .await;
            this.update(cx, |this, cx| {
                if this.generation == generation {
                    this.apply_listing(listing, cx);
                }
            })
            .ok();
        })
        .detach();
    }

    /// The directories loaded, to read again with [`Self::read_dirs`].
    pub fn loaded_dirs(&self) -> Vec<PathBuf> {
        self.children.keys().cloned().collect()
    }

    /// Read `dirs` from the disk; slow on big folders, so polling does it
    /// off the UI thread and hands the result to [`Self::apply_listing`].
    pub fn read_dirs(dirs: Vec<PathBuf>) -> Listing {
        Listing(
            dirs.into_iter()
                .map(|dir| {
                    let entries = dir.is_dir().then(|| read_dir(&dir));
                    (dir, entries)
                })
                .collect(),
        )
    }

    /// Take fresh listings; redraws only when something changed.
    pub fn apply_listing(&mut self, listing: Listing, cx: &mut Context<Self>) {
        let mut changed = false;
        for (dir, fresh) in listing.0 {
            // Collapsed or replaced while it was read.
            let Some(old) = self.children.get(&dir) else { continue };
            match fresh {
                None => {
                    self.children.remove(&dir);
                    self.expanded.remove(&dir);
                    changed = true;
                }
                Some(fresh) => {
                    let same = old.len() == fresh.len()
                        && old.iter().zip(&fresh).all(|(a, b)| a.path == b.path && a.is_dir == b.is_dir);
                    if !same {
                        self.children.insert(dir, fresh);
                        changed = true;
                    }
                }
            }
        }
        if changed {
            self.rebuild_rows();
            cx.notify();
        }
    }

    pub fn select_path(&mut self, path: &Path, cx: &mut Context<Self>) {
        let Some(root) = self.root.clone() else {
            return;
        };
        // Expand every ancestor so the file is visible.
        let mut dir = path.parent();
        while let Some(d) = dir {
            if !d.starts_with(&root) {
                break;
            }
            if !self.children.contains_key(d) {
                self.load_dir(d.to_path_buf(), cx);
            }
            self.expanded.insert(d.to_path_buf());
            dir = d.parent();
        }
        self.selected = Some(path.to_path_buf());
        self.rebuild_rows();
        if let Some(ix) = self.rows.iter().position(|row| row.entry.path == path) {
            self.scroll_handle.scroll_to_item(ix, ScrollStrategy::Center);
        }
        cx.notify();
    }

    /// Expand every ancestor down to `dir` (and `dir` itself), refresh its
    /// listing so newly created files appear immediately, and scroll to it.
    pub fn reveal_dir(&mut self, dir: &Path, cx: &mut Context<Self>) {
        let Some(root) = self.root.clone() else {
            return;
        };
        if !dir.starts_with(&root) {
            return;
        }
        let mut chain = Vec::new();
        let mut cur = Some(dir);
        while let Some(d) = cur {
            chain.push(d.to_path_buf());
            if d == root {
                break;
            }
            cur = d.parent();
        }
        chain.reverse();
        let is_local = self.machine.is_none();
        for d in chain {
            self.expanded.insert(d.clone());
            if is_local || d == dir || !self.children.contains_key(&d) {
                self.load_dir(d, cx);
            }
        }
        if dir == root {
            self.selected = None;
            self.pending_scroll = None;
        } else {
            self.selected = Some(dir.to_path_buf());
        }
        self.rebuild_rows();
        if dir != root {
            if let Some(ix) = self.rows.iter().position(|row| row.entry.path == dir) {
                self.scroll_handle.scroll_to_item(ix, ScrollStrategy::Center);
                self.pending_scroll = None;
            } else {
                self.pending_scroll = Some(dir.to_path_buf());
            }
        }
        cx.notify();
    }

    fn rebuild_rows(&mut self) {
        self.rows.clear();
        if let Some(root) = self.root.clone() {
            self.push_rows(&root, 0);
        }
    }

    fn push_rows(&mut self, dir: &Path, depth: usize) {
        let Some(entries) = self.children.get(dir).cloned() else {
            return;
        };
        for entry in entries {
            let expanded = entry.is_dir && self.expanded.contains(&entry.path);
            let path = entry.path.clone();
            self.rows.push(Row { entry, depth });
            if expanded {
                self.push_rows(&path, depth + 1);
            }
        }
    }

    fn toggle_dir(&mut self, path: &Path, cx: &mut Context<Self>) {
        if self.expanded.remove(path) {
            return;
        }
        if !self.children.contains_key(path) {
            self.load_dir(path.to_path_buf(), cx);
        }
        self.expanded.insert(path.to_path_buf());
    }

    fn on_click_row(&mut self, ix: usize, cx: &mut Context<Self>) {
        let Some(row) = self.rows.get(ix).cloned() else {
            return;
        };
        self.selected = Some(row.entry.path.clone());
        if row.entry.is_dir {
            self.toggle_dir(&row.entry.path, cx);
            self.rebuild_rows();
        } else {
            cx.emit(FileTreeEvent::OpenFile(row.entry.path));
        }
        cx.notify();
    }

    fn status_color(status: FileStatus, cx: &App) -> Hsla {
        let theme = cx.theme();
        match status {
            FileStatus::Modified | FileStatus::Renamed => theme.warning,
            FileStatus::Added | FileStatus::Untracked => theme.success,
            FileStatus::Deleted | FileStatus::Conflicted => theme.danger,
        }
    }

    fn render_rows(&mut self, range: Range<usize>, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let theme = cx.theme().clone();
        range
            .filter_map(|ix| self.rows.get(ix).cloned().map(|row| (ix, row)))
            .map(|(ix, row)| {
                let entry = &row.entry;
                let selected = self.selected.as_deref() == Some(entry.path.as_path());
                let status = if entry.is_dir {
                    self.git.dir_has_changes(&entry.path)
                } else {
                    self.git.statuses.get(&entry.path).copied()
                };
                let label_color = status
                    .map(|s| Self::status_color(s, cx))
                    .unwrap_or(theme.foreground);

                let icon = if entry.is_dir {
                    if self.expanded.contains(&entry.path) {
                        IconName::FolderOpen
                    } else {
                        IconName::Folder
                    }
                } else {
                    IconName::File
                };
                let chevron = entry.is_dir.then(|| {
                    if self.expanded.contains(&entry.path) {
                        IconName::ChevronDown
                    } else {
                        IconName::ChevronRight
                    }
                });

                div()
                    .id(ix)
                    .h(px(ROW_HEIGHT))
                    .w_full()
                    .flex()
                    .items_center()
                    .gap_1()
                    .pl(px(8. + row.depth as f32 * INDENT))
                    .pr_2()
                    .text_size(TEXT)
                    .cursor_pointer()
                    .when(selected, |this| this.bg(theme.list_active))
                    .when(!selected, |this| this.hover(|this| this.bg(theme.list_hover)))
                    .child(
                        div()
                            .w(ICON)
                            .flex_none()
                            .when_some(chevron, |this, chevron| {
                                this.child(
                                    Icon::new(chevron)
                                        .size(ICON)
                                        .text_color(theme.muted_foreground),
                                )
                            }),
                    )
                    .child(
                        Icon::new(icon)
                            .size(ICON)
                            .flex_none()
                            .text_color(if entry.is_dir {
                                theme.muted_foreground
                            } else {
                                theme.muted_foreground.opacity(0.8)
                            }),
                    )
                    .child(
                        div()
                            .flex_1()
                            .overflow_hidden()
                            .text_ellipsis()
                            .whitespace_nowrap()
                            .text_color(label_color)
                            .child(entry.name.clone()),
                    )
                    .when_some(status.filter(|_| !entry.is_dir), |this, status| {
                        this.child(
                            div()
                                .flex_none()
                                .text_size(TEXT)
                                .text_color(Self::status_color(status, cx))
                                .child(status.letter()),
                        )
                    })
                    .when(!entry.is_dir, |this| {
                        this.on_drag(
                            DraggedFile {
                                machine: self.machine.clone(),
                                path: entry.path.clone(),
                                name: entry.name.clone(),
                            },
                            |file, _, _, cx| cx.new(|_| file.clone()),
                        )
                    })
                    .on_click(cx.listener(move |this, _, _, cx| this.on_click_row(ix, cx)))
                    .into_any_element()
            })
            .collect()
    }
}

impl Render for FileTree {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let title: SharedString = self
            .title_project
            .as_deref()
            .or(self.root.as_deref())
            .map(crate::threads::project_label)
            .unwrap_or_else(|| t("NO FOLDER").into())
            .into();

        div()
            .track_focus(&self.focus_handle)
            .size_full()
            .flex()
            .flex_col()
            .child(
                div()
                    .h(px(32.))
                    .flex_none()
                    .flex()
                    .items_center()
                    .px_3()
                    .text_size(TEXT)
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(theme.muted_foreground)
                    .child(div().min_w_0().truncate().child(title)),
            )
            .map(|this| {
                if self.rows.is_empty() {
                    let message = self
                        .notice
                        .clone()
                        .or_else(|| self.root.is_some().then(|| t("No content yet").into()));
                    this.child(
                        div()
                            .flex_1()
                            .flex()
                            .items_center()
                            .justify_center()
                            .px_6()
                            .text_size(TEXT)
                            .text_color(theme.muted_foreground)
                            .text_center()
                            .when_some(message, |this, message| this.child(message)),
                    )
                } else {
                    this.child(
                        uniform_list(
                            "file-tree",
                            self.rows.len(),
                            cx.processor(|this, range, _, cx| this.render_rows(range, cx)),
                        )
                        .track_scroll(&self.scroll_handle)
                        .flex_1()
                        .pb_4(),
                    )
                }
            })
    }
}
