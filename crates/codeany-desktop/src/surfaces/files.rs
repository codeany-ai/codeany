//! Files: the project's file tree; opening a file shows it in the editor.

use std::path::PathBuf;

use gpui_kit::assets::IconName;
use gpui_kit::*;

use super::{Extension, Host, Manifest, Request, Surface, SurfaceContext, SurfaceView};
use crate::{
    agl_bridge,
    file_tree::{FileTree, FileTreeEvent},
    git,
    i18n::t,
};

pub struct Files {
    manifest: Manifest,
}

impl Default for Files {
    fn default() -> Self {
        Self {
            manifest: Manifest {
                id: "files",
                name: "Files",
                icon: IconName::FolderTree,
                key: 'F',
            },
        }
    }
}

impl Extension for Files {
    fn manifest(&self) -> &Manifest {
        &self.manifest
    }

    fn unavailable(&self, ctx: &SurfaceContext) -> Option<&'static str> {
        (ctx.project.is_none() && ctx.bot.is_none()).then_some("Open a project first")
    }

    fn build(&self, ctx: &SurfaceContext, host: Host, window: &mut Window, cx: &mut App) -> Box<dyn Surface> {
        let ctx = ctx.clone();
        Box::new(cx.new(|cx| {
            let tree = cx.new(FileTree::new);
            let subscription = cx.subscribe_in(&tree, window, move |_, _, event: &FileTreeEvent, window, cx| {
                let FileTreeEvent::OpenFile(path) = event;
                host.request(Request::OpenFile(path.clone()), window, cx);
            });
            let mut surface = FilesSurface {
                tree,
                ctx: SurfaceContext::default(),
                resolved_root: None,
                resolve_generation: 0,
                _subscription: subscription,
            };
            surface.set_context(&ctx, window, cx);
            surface
        }))
    }
}

pub struct FilesSurface {
    tree: Entity<FileTree>,
    ctx: SurfaceContext,
    /// Actual directory shown in `tree` (resolved asynchronously for a remote
    /// bot's default workspace when `ctx.project` is `None`).
    resolved_root: Option<PathBuf>,
    resolve_generation: usize,
    _subscription: Subscription,
}

impl FilesSurface {
    /// Color files by their git status.
    fn load_status(&self, cx: &mut Context<Self>) {
        let (Some(project), tree) = (
            self.resolved_root.clone().or_else(|| self.ctx.project.clone()),
            self.tree.clone(),
        ) else {
            return;
        };
        let machine = self.ctx.machine.clone();
        cx.spawn(async move |_, cx| {
            let snapshot = cx
                .background_executor()
                .spawn(async move { git::snapshot(machine.as_deref(), &project) })
                .await
                .unwrap_or_default();
            tree.update(cx, |tree, cx| tree.set_git(snapshot, cx));
        })
        .detach();
    }

    fn resolve_bot_workspace(&mut self, machine: String, bot: String, cx: &mut Context<Self>) {
        self.resolve_generation += 1;
        let generation = self.resolve_generation;
        self.resolved_root = None;
        self.tree.update(cx, |tree, cx| {
            tree.set_location(Some(machine.clone()), None, cx);
            tree.set_notice(Some(t("Loading…").into()), cx);
        });
        let lookup = agl_bridge::backend(Some(&machine)).bot_workspace(&bot);
        cx.spawn(async move |this, cx| {
            let result = lookup.await;
            this.update(cx, |this, cx| {
                if this.resolve_generation != generation {
                    return;
                }
                match result {
                    Ok(dir) => {
                        this.resolved_root = Some(dir.clone());
                        this.tree.update(cx, |tree, cx| {
                            tree.set_location(Some(machine), Some(dir), cx);
                        });
                        this.load_status(cx);
                    }
                    Err(err) => {
                        let msg = crate::agent_panel::display_error(&format!("{err:#}")).to_string();
                        this.tree.update(cx, |tree, cx| tree.set_notice(Some(msg.into()), cx));
                    }
                }
            })
            .ok();
        })
        .detach();
    }
}

impl SurfaceView for FilesSurface {
    fn set_context(&mut self, ctx: &SurfaceContext, _window: &mut Window, cx: &mut Context<Self>) {
        let location_changed =
            self.ctx.project != ctx.project || self.ctx.machine != ctx.machine || self.ctx.bot != ctx.bot;
        self.ctx = ctx.clone();
        if location_changed {
            match (&ctx.machine, &ctx.project, &ctx.bot) {
                (_, Some(root), _) => {
                    self.resolve_generation += 1;
                    self.resolved_root = Some(root.clone());
                    let (machine, root) = (ctx.machine.clone(), Some(root.clone()));
                    self.tree.update(cx, |tree, cx| tree.set_location(machine, root, cx));
                }
                (None, None, Some(bot)) => {
                    self.resolve_generation += 1;
                    let dir = crate::paths::bot_dir(bot).join("workspace");
                    let _ = std::fs::create_dir_all(&dir);
                    let root = dir.exists().then_some(dir);
                    self.resolved_root = root.clone();
                    self.tree.update(cx, |tree, cx| tree.set_location(None, root, cx));
                }
                (Some(machine), None, Some(bot)) => {
                    self.resolve_bot_workspace(machine.clone(), bot.clone(), cx);
                }
                (_, None, None) => {
                    self.resolve_generation += 1;
                    self.resolved_root = None;
                    let machine = ctx.machine.clone();
                    self.tree.update(cx, |tree, cx| tree.set_location(machine, None, cx));
                }
            }
        }
        let project = ctx.project_folder.clone();
        self.tree.update(cx, |tree, cx| tree.set_title_project(project, cx));
        if self.resolved_root.is_some() {
            self.load_status(cx);
        }
    }

    fn refresh(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        if self.resolved_root.is_none()
            && let (Some(machine), None, Some(bot)) = (&self.ctx.machine, &self.ctx.project, &self.ctx.bot)
        {
            self.resolve_bot_workspace(machine.clone(), bot.clone(), cx);
            return;
        }
        self.tree.update(cx, |tree, cx| tree.refresh(cx));
        self.load_status(cx);
    }

    fn open_directory(
        &mut self,
        machine: Option<String>,
        dir: &std::path::Path,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.ctx.machine == machine
            && let Some(root) = self.resolved_root.as_ref()
            && dir.starts_with(root)
        {
            self.tree.update(cx, |tree, cx| tree.reveal_dir(dir, cx));
            self.load_status(cx);
            return;
        }
        self.resolve_generation += 1;
        let same_machine = self.ctx.machine == machine;
        self.resolved_root = Some(dir.to_path_buf());
        self.tree.update(cx, |tree, cx| {
            tree.set_title_project(None, cx);
            tree.set_location(machine, Some(dir.to_path_buf()), cx);
            if !same_machine {
                tree.set_git(Default::default(), cx);
            }
        });
        if same_machine {
            self.load_status(cx);
        }
    }
}

impl Render for FilesSurface {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        div().size_full().child(self.tree.clone())
    }
}
