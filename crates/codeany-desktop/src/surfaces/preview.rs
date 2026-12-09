//! Preview: side-by-side file preview beside a conversation.
//!
//! Renders Markdown, HTML, SVG, PDF, images, CSV/TSV, and syntax-highlighted
//! source files (both local and on remote devices), with a Preview/Source
//! toggle and quick actions to download/save, reveal in Finder, open in the
//! browser, or open in the editor window.

#[cfg(any(target_os = "macos", target_os = "windows"))]
use std::sync::OnceLock;
use std::{
    collections::hash_map::DefaultHasher,
    hash::{Hash, Hasher},
    path::{Path, PathBuf},
    time::{Duration, SystemTime},
};

use gpui_kit::assets::IconName;
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, Icon, Sizable as _, WindowExt as _,
    button::{Button, ButtonVariants as _},
    input::{Editor, EditorState, InputEvent},
    menu::{ContextMenuExt as _, DropdownMenu as _},
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use gpui_webview::WebView;

use super::{Extension, Host, Manifest, Request, Surface, SurfaceContext, SurfaceView, empty_state};
use crate::{
    i18n::{t, tf},
    image_clipboard::copy_image_menu,
    style::{
        AppButtonStyle as _, layout,
        size::TEXT,
    },
};

const MAX_TEXT_BYTES: u64 = 4 * 1024 * 1024;
const MAX_BINARY_PREVIEW_BYTES: u64 = 24 * 1024 * 1024;
const MAX_CSV_PREVIEW_ROWS: usize = 500;
const MAX_CSV_PREVIEW_COLS: usize = 64;

#[derive(Default)]
pub struct PreviewExt;

impl Extension for PreviewExt {
    fn manifest(&self) -> &Manifest {
        static MANIFEST: Manifest = Manifest {
            id: "preview",
            name: "Preview",
            icon: IconName::FileText,
            key: 'V',
        };
        &MANIFEST
    }

    fn multiple(&self) -> bool {
        true
    }

    fn listed(&self) -> bool {
        false
    }

    fn build(&self, ctx: &SurfaceContext, host: Host, window: &mut Window, cx: &mut App) -> Box<dyn Surface> {
        let fallback = ctx.project.clone().unwrap_or_default();
        Box::new(cx.new(|cx| PreviewSurface::new(ctx.machine.clone(), fallback, host, window, cx)))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum FileKind {
    Markdown,
    Html,
    Svg,
    Pdf,
    Image,
    Csv,
    Text,
    Binary,
}

impl FileKind {
    pub(crate) fn from_path(path: &Path) -> Self {
        let ext = path
            .extension()
            .and_then(|e| e.to_str())
            .map(|s| s.to_ascii_lowercase())
            .unwrap_or_default();
        match ext.as_str() {
            "md" | "markdown" | "mdx" => Self::Markdown,
            "html" | "htm" => Self::Html,
            "svg" => Self::Svg,
            "pdf" => Self::Pdf,
            "png" | "jpg" | "jpeg" | "gif" | "webp" | "bmp" | "ico" | "tif" | "tiff" => Self::Image,
            "csv" | "tsv" => Self::Csv,
            "zip" | "tar" | "gz" | "tgz" | "bz2" | "xz" | "7z" | "rar" | "dmg" | "pkg" | "exe" | "dll"
            | "so" | "dylib" | "a" | "o" | "wasm" | "class" | "jar" | "docx" | "xlsx" | "pptx" | "doc"
            | "xls" | "ppt" | "mp3" | "wav" | "m4a" | "flac" | "ogg" | "mp4" | "mov" | "mkv" | "avi"
            | "webm" | "ttf" | "otf" | "woff" | "woff2" | "sqlite" | "db" => Self::Binary,
            _ => Self::Text,
        }
    }

    fn supports_toggle(self) -> bool {
        matches!(self, Self::Markdown | Self::Html | Self::Svg | Self::Csv)
    }

    fn default_mode(self) -> ViewMode {
        match self {
            Self::Markdown | Self::Html | Self::Svg | Self::Pdf | Self::Image | Self::Csv => ViewMode::Preview,
            Self::Text | Self::Binary => ViewMode::Source,
        }
    }

    fn uses_webview(self) -> bool {
        matches!(self, Self::Html | Self::Svg | Self::Pdf)
    }

    fn can_open_in_editor(self) -> bool {
        matches!(self, Self::Markdown | Self::Html | Self::Svg | Self::Csv | Self::Text)
    }

    pub(crate) fn icon(self) -> IconName {
        match self {
            Self::Markdown => IconName::FileText,
            Self::Html | Self::Svg => IconName::Globe,
            Self::Image => IconName::Image,
            Self::Pdf => IconName::FileText,
            Self::Csv => IconName::LayoutGrid,
            Self::Text => IconName::Code,
            Self::Binary => IconName::File,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ViewMode {
    Preview,
    Source,
}

enum LoadedData {
    Text {
        text: String,
        size: u64,
        modified_at: Option<SystemTime>,
        webview_file: Option<PathBuf>,
    },
    Image {
        display_path: PathBuf,
        size: u64,
        modified_at: Option<SystemTime>,
        dims: Option<(u32, u32)>,
    },
    Pdf {
        display_path: PathBuf,
        size: u64,
        modified_at: Option<SystemTime>,
    },
    Binary {
        size: u64,
        modified_at: Option<SystemTime>,
    },
}

enum ContentState {
    Loading,
    Error(SharedString),
    Text {
        text: String,
        size: u64,
        editor: Entity<EditorState>,
        webview_file: Option<PathBuf>,
        csv_rows: Option<Vec<Vec<String>>>,
    },
    Image {
        display_path: PathBuf,
        size: u64,
        dims: Option<(u32, u32)>,
    },
    Pdf {
        display_path: PathBuf,
        size: u64,
    },
    Binary {
        size: u64,
    },
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ActionFeedback {
    Copied,
    Saved,
}

pub struct PreviewSurface {
    machine: Option<String>,
    path: PathBuf,
    kind: FileKind,
    mode: ViewMode,
    host: Host,
    content: ContentState,
    modified_at: Option<SystemTime>,
    load_generation: usize,
    render_generation: usize,
    webview: Option<Entity<WebView>>,
    webview_url: Option<String>,
    webview_error: Option<String>,
    active: bool,
    occluded: bool,
    menu_open: bool,
    dirty: bool,
    saving: bool,
    feedback: Option<ActionFeedback>,
    status_notice: Option<SharedString>,
    _editor_sub: Option<Subscription>,
    _feedback_task: Option<Task<()>>,
}

impl PreviewSurface {
    pub(crate) fn new(
        machine: Option<String>,
        path: PathBuf,
        host: Host,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let kind = FileKind::from_path(&path);
        let mode = kind.default_mode();
        let mut this = Self {
            machine,
            path,
            kind,
            mode,
            host,
            content: ContentState::Loading,
            modified_at: None,
            load_generation: 0,
            render_generation: 0,
            webview: None,
            webview_url: None,
            webview_error: None,
            active: true,
            occluded: false,
            menu_open: false,
            dirty: false,
            saving: false,
            feedback: None,
            status_notice: None,
            _editor_sub: None,
            _feedback_task: None,
        };
        this.load(false, window, cx);
        this
    }

    pub(crate) fn matches(&self, machine: &Option<String>, path: &Path) -> bool {
        &self.machine == machine && self.path == path
    }

    fn load(&mut self, silent: bool, window: &mut Window, cx: &mut Context<Self>) {
        self.load_generation += 1;
        let generation = self.load_generation;
        if !silent {
            self.content = ContentState::Loading;
            self.webview_error = None;
            cx.notify();
        }
        let machine = self.machine.clone();
        let path = self.path.clone();
        let kind = self.kind;
        let dark = cx.theme().is_dark();

        cx.spawn_in(window, async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move { load_file_data(machine.as_deref(), &path, kind, dark) })
                .await;
            this.update_in(cx, |this, window, cx| {
                if this.load_generation != generation {
                    return;
                }
                this.render_generation += 1;
                match result {
                    Ok(LoadedData::Text {
                        text,
                        size,
                        modified_at,
                        webview_file,
                    }) => {
                        this.modified_at = modified_at;
                        this.dirty = false;
                        let language = crate::workspace::language_for(&this.path);
                        let editor = cx.new(|cx| {
                            EditorState::new(window, cx)
                                .language(language)
                                .line_number(true)
                                .soft_wrap(false)
                                .folding(false)
                        });
                        editor.update(cx, |editor, cx| editor.set_value(text.clone(), window, cx));
                        this._editor_sub = Some(cx.subscribe(&editor, |this, _, event: &InputEvent, cx| {
                            if matches!(event, InputEvent::Change) && !this.dirty {
                                this.dirty = true;
                                this.status_notice = None;
                                cx.notify();
                            }
                        }));
                        let csv_rows = (this.kind == FileKind::Csv).then(|| {
                            let sep = if this
                                .path
                                .extension()
                                .and_then(|e| e.to_str())
                                .is_some_and(|e| e.eq_ignore_ascii_case("tsv"))
                            {
                                b'\t'
                            } else {
                                b','
                            };
                            parse_delimited(&text, sep, MAX_CSV_PREVIEW_ROWS, MAX_CSV_PREVIEW_COLS)
                        });
                        this.content = ContentState::Text {
                            text,
                            size,
                            editor,
                            webview_file,
                            csv_rows,
                        };
                        this.sync_webview(true, window, cx);
                    }
                    Ok(LoadedData::Image {
                        display_path,
                        size,
                        modified_at,
                        dims,
                    }) => {
                        this.modified_at = modified_at;
                        this.content = ContentState::Image {
                            display_path,
                            size,
                            dims,
                        };
                    }
                    Ok(LoadedData::Pdf {
                        display_path,
                        size,
                        modified_at,
                    }) => {
                        this.modified_at = modified_at;
                        this.content = ContentState::Pdf { display_path, size };
                        this.sync_webview(true, window, cx);
                    }
                    Ok(LoadedData::Binary { size, modified_at }) => {
                        this.modified_at = modified_at;
                        if this.kind != FileKind::Binary {
                            this.kind = FileKind::Binary;
                        }
                        this.content = ContentState::Binary { size };
                    }
                    Err(err) => {
                        this.content = ContentState::Error(err);
                    }
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    fn webview_target_url(&self) -> Option<String> {
        if !self.kind.uses_webview() {
            return None;
        }
        let target_path = match &self.content {
            ContentState::Text { webview_file: Some(path), .. } => path,
            ContentState::Pdf { display_path, .. } => display_path,
            _ => return None,
        };
        url::Url::from_file_path(target_path).ok().map(String::from)
    }

    fn sync_webview(&mut self, force_reload: bool, window: &mut Window, cx: &mut Context<Self>) {
        if !self.kind.uses_webview() || self.mode != ViewMode::Preview {
            if let Some(webview) = &self.webview {
                webview.update(cx, |w, _| w.hide());
            }
            return;
        }
        let Some(url) = self.webview_target_url() else {
            return;
        };
        if let Some(webview) = &self.webview {
            if force_reload || self.webview_url.as_deref() != Some(url.as_str()) {
                self.webview_url = Some(url.clone());
                webview.update(cx, |w, _| w.load_url(&url));
            }
            return;
        }
        let builder = wry::WebViewBuilder::new().with_url(&url);
        match WebView::build(builder, window, cx) {
            Ok(webview) => {
                self.webview_url = Some(url);
                self.webview_error = None;
                let entity = cx.new(|_| webview);
                if !self.active || self.occluded || self.menu_open || window.has_active_dialog(cx) {
                    entity.update(cx, |w, _| w.hide());
                }
                self.webview = Some(entity);
            }
            Err(err) => {
                self.webview_error = Some(tf("Could not create a web view: {err}", &[("err", err.to_string())]));
            }
        }
    }

    fn set_mode(&mut self, mode: ViewMode, window: &mut Window, cx: &mut Context<Self>) {
        if self.mode == mode {
            return;
        }
        if mode == ViewMode::Preview {
            self.sync_preview_from_editor(cx);
        }
        self.mode = mode;
        self.sync_webview(mode == ViewMode::Preview && self.dirty, window, cx);
        cx.notify();
    }

    fn sync_preview_from_editor(&mut self, cx: &App) {
        let dark = cx.theme().is_dark();
        let kind = self.kind;
        let path = self.path.clone();
        let machine = self.machine.clone();
        let ContentState::Text {
            text,
            size,
            editor,
            webview_file,
            csv_rows,
        } = &mut self.content
        else {
            return;
        };
        let current = editor.read(cx).value().to_string();
        if current == *text {
            return;
        }
        *size = current.len() as u64;
        *text = current;
        self.render_generation += 1;
        match kind {
            FileKind::Csv => {
                let sep = if path
                    .extension()
                    .and_then(|e| e.to_str())
                    .is_some_and(|e| e.eq_ignore_ascii_case("tsv"))
                {
                    b'\t'
                } else {
                    b','
                };
                *csv_rows = Some(parse_delimited(text, sep, MAX_CSV_PREVIEW_ROWS, MAX_CSV_PREVIEW_COLS));
            }
            FileKind::Html => {
                let cached = cache_key(machine.as_deref(), &path, "live-preview.html");
                if std::fs::write(&cached, text.as_bytes()).is_ok() {
                    *webview_file = Some(cached);
                }
            }
            FileKind::Svg => {
                if let Ok(cached) = write_svg_preview_html(machine.as_deref(), &path, text, dark) {
                    *webview_file = Some(cached);
                }
            }
            _ => {}
        }
    }

    fn save_edits(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        let ContentState::Text { editor, .. } = &self.content else {
            return false;
        };
        if self.saving || !self.dirty {
            return true;
        }
        let editor = editor.clone();
        self.sync_preview_from_editor(cx);
        let text = editor.read(cx).value().to_string();
        let machine = self.machine.clone();
        let path = self.path.clone();
        self.saving = true;
        self.status_notice = None;
        cx.notify();

        cx.spawn_in(window, async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move {
                    if let Some(device) = machine {
                        save_remote_text(&device, &path, &text)
                    } else {
                        std::fs::write(&path, text.as_bytes()).map_err(|e| e.to_string())
                    }
                })
                .await;
            let _ = this.update_in(cx, |this, window, cx| {
                this.saving = false;
                match result {
                    Ok(()) => {
                        this.dirty = false;
                        if this.machine.is_none() {
                            this.modified_at = std::fs::metadata(&this.path).and_then(|m| m.modified()).ok();
                        }
                        this.sync_webview(true, window, cx);
                        this.flash_feedback(ActionFeedback::Saved, cx);
                    }
                    Err(err) => {
                        this.status_notice = Some(tf("Could not save file: {err}", &[("err", err)]).into());
                        cx.notify();
                    }
                }
            });
        })
        .detach();
        true
    }

    fn flash_feedback(&mut self, kind: ActionFeedback, cx: &mut Context<Self>) {
        self.feedback = Some(kind);
        self.status_notice = None;
        self._feedback_task = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(Duration::from_millis(1600)).await;
            this.update(cx, |this, cx| {
                if this.feedback == Some(kind) {
                    this.feedback = None;
                    cx.notify();
                }
            })
            .ok();
        }));
        cx.notify();
    }

    fn copy_content(&mut self, cx: &mut Context<Self>) {
        if let ContentState::Text { editor, .. } = &self.content {
            let text = editor.read(cx).value().to_string();
            cx.write_to_clipboard(ClipboardItem::new_string(text));
            self.flash_feedback(ActionFeedback::Copied, cx);
        }
    }

    fn copy_path(&mut self, cx: &mut Context<Self>) {
        cx.write_to_clipboard(ClipboardItem::new_string(self.path.display().to_string()));
        self.flash_feedback(ActionFeedback::Copied, cx);
    }

    fn reveal_in_finder(&self, cx: &mut Context<Self>) {
        if self.machine.is_none() {
            cx.reveal_path(&self.path);
        }
    }

    fn open_in_editor(&self, window: &mut Window, cx: &mut Context<Self>) {
        let machine = self.machine.clone();
        let path = self.path.clone();
        let host = self.host.clone();
        window.defer(cx, move |window, cx| {
            host.request(Request::OpenInEditor { machine, path }, window, cx);
        });
    }

    fn open_in_browser(&mut self, cx: &mut Context<Self>) {
        let target = match (&self.content, self.kind) {
            (ContentState::Text { text, .. }, FileKind::Markdown) => {
                write_markdown_browser_html(&self.path, text, cx.theme().is_dark()).ok()
            }
            (ContentState::Text { csv_rows: Some(rows), .. }, FileKind::Csv) => {
                write_csv_browser_html(&self.path, rows, cx.theme().is_dark()).ok()
            }
            (ContentState::Text { webview_file: Some(path), .. }, FileKind::Html) => Some(path.clone()),
            (ContentState::Text { .. }, FileKind::Svg) => {
                if self.machine.is_none() {
                    Some(self.path.clone())
                } else {
                    cached_remote_raw_path(self.machine.as_deref(), &self.path).filter(|p| p.exists())
                }
            }
            (ContentState::Text { text, .. }, FileKind::Text) => {
                write_text_browser_html(&self.path, text, cx.theme().is_dark()).ok()
            }
            (ContentState::Image { display_path, .. }, _) | (ContentState::Pdf { display_path, .. }, _) => {
                Some(display_path.clone())
            }
            _ => self.machine.is_none().then(|| self.path.clone()),
        };
        let Some(target) = target else {
            return;
        };
        open_path_in_browser(&target, cx);
    }

    fn save_as(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.saving {
            return;
        }
        let suggested = self
            .path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| "file".to_string());
        let default_dir = default_downloads_dir();
        let prompt = cx.prompt_for_new_path(&default_dir, Some(&suggested));
        let machine = self.machine.clone();
        let source_path = self.path.clone();
        let cached_source = match &self.content {
            ContentState::Image { display_path, .. } | ContentState::Pdf { display_path, .. } => {
                Some(display_path.clone())
            }
            _ => None,
        };
        let loaded_text = match &self.content {
            ContentState::Text { text, .. } => Some(text.clone()),
            _ => None,
        };

        cx.spawn_in(window, async move |this, cx| {
            let Ok(Ok(Some(dest))) = prompt.await else {
                return;
            };
            let _ = this.update(cx, |this, cx| {
                this.saving = true;
                this.status_notice = None;
                cx.notify();
            });
            let result = cx
                .background_executor()
                .spawn(async move {
                    if let Some(machine) = machine {
                        if let Some(cached) = cached_source.filter(|p| p.exists()) {
                            std::fs::copy(&cached, &dest).map(|_| ()).map_err(|e| e.to_string())
                        } else if let Some(text) = loaded_text {
                            std::fs::write(&dest, text.as_bytes()).map_err(|e| e.to_string())
                        } else {
                            let bytes = read_remote_bytes(&machine, &source_path, 100 * 1024 * 1024)
                                .map_err(|e| e.to_string())?;
                            std::fs::write(&dest, &bytes).map_err(|e| e.to_string())
                        }
                    } else {
                        std::fs::copy(&source_path, &dest).map(|_| ()).map_err(|e| e.to_string())
                    }
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                this.saving = false;
                match result {
                    Ok(()) => this.flash_feedback(ActionFeedback::Saved, cx),
                    Err(err) => {
                        this.status_notice = Some(tf("Could not save file: {err}", &[("err", err)]).into());
                        cx.notify();
                    }
                }
            });
        })
        .detach();
    }

    fn size_label(&self) -> Option<String> {
        let size = match &self.content {
            ContentState::Text { size, .. }
            | ContentState::Image { size, .. }
            | ContentState::Pdf { size, .. }
            | ContentState::Binary { size } => *size,
            ContentState::Loading | ContentState::Error(_) => return None,
        };
        let mut parts = vec![format_bytes(size)];
        if let ContentState::Image { dims: Some((w, h)), .. } = &self.content {
            parts.insert(0, format!("{w}×{h}"));
        }
        Some(parts.join(" · "))
    }

    fn render_toolbar(&mut self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().clone();
        let is_local = self.machine.is_none();
        let supports_toggle = self.kind.supports_toggle() && matches!(self.content, ContentState::Text { .. });
        let is_text = matches!(self.content, ContentState::Text { .. });
        let can_browser = !matches!(self.content, ContentState::Loading | ContentState::Error(_))
            && (is_local || !matches!(self.content, ContentState::Binary { .. }));
        let can_editor = self.kind.can_open_in_editor();
        let copied = self.feedback == Some(ActionFeedback::Copied);
        let saved = self.feedback == Some(ActionFeedback::Saved);
        let preview_entity = cx.entity().downgrade();
        let more_entity = preview_entity.clone();
        let file_name = self
            .path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| self.path.display().to_string());
        let ext_badge = self
            .path
            .extension()
            .and_then(|e| e.to_str())
            .filter(|s| !s.is_empty())
            .map(|s| s.to_ascii_uppercase());
        let size_label = self.size_label();

        div()
            .h(px(40.))
            .flex_none()
            .px_2()
            .flex()
            .items_center()
            .justify_between()
            .gap_2()
            .border_b_1()
            .border_color(theme.border)
            .child(
                div()
                    .min_w_0()
                    .flex_1()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(
                        div()
                            .min_w_0()
                            .pl_1()
                            .truncate()
                            .text_size(TEXT)
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(theme.foreground)
                            .child(file_name),
                    )
                    .when_some(ext_badge, |el, badge| {
                        el.child(
                            div()
                                .flex_none()
                                .px(px(6.))
                                .py(px(2.))
                                .rounded(px(4.))
                                .bg(theme.secondary)
                                .text_size(px(11.))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(theme.muted_foreground)
                                .child(badge),
                        )
                    })
                    .when_some(size_label, |this, label| {
                        this.child(
                            div()
                                .flex_none()
                                .text_size(px(12.))
                                .text_color(theme.muted_foreground)
                                .child(label),
                        )
                    }),
            )
            .child(
                div()
                    .flex_none()
                    .flex()
                    .items_center()
                    .gap(px(2.))
                    .when(copied || saved, |this| {
                        this.child(
                            div()
                                .mr_1()
                                .flex()
                                .items_center()
                                .gap(px(3.))
                                .text_size(px(12.))
                                .text_color(theme.success)
                                .child(Icon::new(IconName::Check).size(px(12.)))
                                .child(if saved { t("Saved") } else { t("Copied") }),
                        )
                    })
                    .when(self.dirty && is_text, |this| {
                        this.child(
                            Button::new("preview-save")
                                .primary()
                                .xsmall()
                                .disabled(self.saving)
                                .app_icon(IconName::Save)
                                .app_label(t("Save"))
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.save_edits(window, cx);
                                })),
                        )
                    })
                    .when(supports_toggle, |this| {
                        let preview_active = self.mode == ViewMode::Preview;
                        let source_active = self.mode == ViewMode::Source;
                        this.child(
                            div()
                                .mr_1()
                                .flex_none()
                                .p(px(2.))
                                .rounded_md()
                                .bg(theme.secondary)
                                .flex()
                                .items_center()
                                .gap(px(2.))
                                .child(
                                    div()
                                        .id("preview-mode-preview")
                                        .h(px(20.))
                                        .w(px(24.))
                                        .rounded(px(4.))
                                        .flex()
                                        .items_center()
                                        .justify_center()
                                        .cursor_pointer()
                                        .when(preview_active, |el| {
                                            el.bg(theme.background)
                                                .text_color(theme.foreground)
                                                .shadow_xs()
                                        })
                                        .when(!preview_active, |el| {
                                            el.text_color(theme.muted_foreground)
                                                .hover(|h| h.text_color(theme.foreground))
                                        })
                                        .child(Icon::new(IconName::Eye).size(px(13.)))
                                        .tooltip(|window, cx| {
                                            gpui_kit::component::tooltip::Tooltip::new(t("Preview")).build(window, cx)
                                        })
                                        .on_click(cx.listener(|this, _, window, cx| {
                                            this.set_mode(ViewMode::Preview, window, cx);
                                        })),
                                )
                                .child(
                                    div()
                                        .id("preview-mode-source")
                                        .h(px(20.))
                                        .w(px(24.))
                                        .rounded(px(4.))
                                        .flex()
                                        .items_center()
                                        .justify_center()
                                        .cursor_pointer()
                                        .when(source_active, |el| {
                                            el.bg(theme.background)
                                                .text_color(theme.foreground)
                                                .shadow_xs()
                                        })
                                        .when(!source_active, |el| {
                                            el.text_color(theme.muted_foreground)
                                                .hover(|h| h.text_color(theme.foreground))
                                        })
                                        .child(Icon::new(IconName::Code).size(px(13.)))
                                        .tooltip(|window, cx| {
                                            gpui_kit::component::tooltip::Tooltip::new(t("Source")).build(window, cx)
                                        })
                                        .on_click(cx.listener(|this, _, window, cx| {
                                            this.set_mode(ViewMode::Source, window, cx);
                                        })),
                                ),
                        )
                    })
                    .child(
                        Button::new("preview-download")
                            .ghost()
                            .xsmall()
                            .disabled(self.saving)
                            .text_color(if saved { theme.success } else { theme.muted_foreground })
                            .app_icon(if saved { IconName::Check } else { IconName::Download })
                            .on_click(cx.listener(|this, _, window, cx| this.save_as(window, cx)))
                            .app_tooltip(t("Download File")),
                    )
                    .child(
                        Button::new("preview-more")
                            .ghost()
                            .xsmall()
                            .text_color(theme.muted_foreground)
                            .app_icon(IconName::Ellipsis)
                            .dropdown_menu(move |menu, _, _| {
                                let mut menu = menu;
                                if is_text {
                                    let p = more_entity.clone();
                                    menu = menu.item(
                                        crate::style::menu_item_with_icon(t("Copy Content"), IconName::Copy).on_click(
                                            move |_, _, cx| {
                                                let _ = p.update(cx, |this, cx| this.copy_content(cx));
                                            },
                                        ),
                                    );
                                }
                                {
                                    let p = more_entity.clone();
                                    menu = menu.item(
                                        crate::style::menu_item_with_icon(t("Copy Path"), IconName::Copy).on_click(
                                            move |_, _, cx| {
                                                let _ = p.update(cx, |this, cx| this.copy_path(cx));
                                            },
                                        ),
                                    );
                                }
                                {
                                    let p = more_entity.clone();
                                    menu = menu.item(
                                        crate::style::menu_item_with_icon(t("Download File"), IconName::Download)
                                            .on_click(move |_, window, cx| {
                                                let _ = p.update(cx, |this, cx| this.save_as(window, cx));
                                            }),
                                    );
                                }
                                if is_local || can_browser || can_editor {
                                    menu = menu.separator();
                                }
                                if is_local {
                                    let p = more_entity.clone();
                                    menu = menu.item(
                                        crate::style::menu_item_with_icon(reveal_label(), IconName::FolderOpen)
                                            .on_click(move |_, _, cx| {
                                                let _ = p.update(cx, |this, cx| this.reveal_in_finder(cx));
                                            }),
                                    );
                                }
                                if can_browser {
                                    let p = more_entity.clone();
                                    menu = menu.item(
                                        crate::style::menu_item_with_icon(t("Open in Browser"), IconName::Globe)
                                            .on_click(move |_, _, cx| {
                                                let _ = p.update(cx, |this, cx| this.open_in_browser(cx));
                                            }),
                                    );
                                }
                                if can_editor {
                                    let p = more_entity.clone();
                                    menu = menu.item(
                                        crate::style::menu_item_with_icon(t("Open in Editor"), IconName::SquareCode)
                                            .on_click(move |_, window, cx| {
                                                let _ = p.update(cx, |this, cx| this.open_in_editor(window, cx));
                                            }),
                                    );
                                }
                                if is_local {
                                    let p = more_entity.clone();
                                    menu = menu.item(
                                        crate::style::menu_item_with_icon(
                                            t("Open with Default App"),
                                            IconName::ExternalLink,
                                        )
                                        .on_click(move |_, _, cx| {
                                            let _ = p.update(cx, |this, cx| cx.open_with_system(&this.path));
                                        }),
                                    );
                                }
                                let p_reload = more_entity.clone();
                                menu.separator().item(
                                    crate::style::menu_item_with_icon(t("Reload"), IconName::RefreshCw).on_click(
                                        move |_, window, cx| {
                                            let _ = p_reload.update(cx, |this, cx| this.load(false, window, cx));
                                        },
                                    ),
                                )
                            })
                            .on_open_change(move |open, window, cx| {
                                let _ = preview_entity.update(cx, |this, cx| {
                                    this.menu_open = *open;
                                    this.update_webview_visibility(window, cx);
                                });
                            }),
                    ),
            )
    }

    fn update_webview_visibility(&self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(webview) = &self.webview {
            let show = self.active
                && !self.occluded
                && !self.menu_open
                && !window.has_active_dialog(cx)
                && self.kind.uses_webview()
                && self.mode == ViewMode::Preview;
            webview.update(cx, |w, _| {
                if show != w.visible() {
                    if show { w.show() } else { w.hide() }
                }
            });
        }
    }

    fn open_linked_file(&self, path: PathBuf, window: &mut Window, cx: &mut Context<Self>) {
        let host = self.host.clone();
        window.defer(cx, move |window, cx| {
            host.request(Request::OpenFile(path), window, cx);
        });
    }

    fn open_linked_url(&self, url: String, window: &mut Window, cx: &mut Context<Self>) {
        let host = self.host.clone();
        window.defer(cx, move |window, cx| {
            host.request(Request::OpenUrl(url), window, cx);
        });
    }

    fn render_markdown_preview(&self, text: &str, cx: &mut Context<Self>) -> AnyElement {
        let preview = cx.entity().downgrade();
        let base_dir = self.path.parent().map(Path::to_path_buf);
        let remote = self.machine.is_some();
        let md = crate::style::markdown(
            ("preview-md", self.render_generation),
            text.to_string(),
            cx,
        )
        .selectable(true)
        .on_link_click(move |url, _, window, cx| {
            if let Some(resolved) = crate::style::resolve_file_link(url, base_dir.as_deref(), remote) {
                let path = resolved.path;
                let _ = preview.update(cx, |this, cx| this.open_linked_file(path, window, cx));
            } else if !remote && let Some(path) = crate::style::local_path(url, base_dir.as_deref()) {
                cx.reveal_path(&path);
            } else if remote && (url.starts_with("http://") || url.starts_with("https://")) {
                let target = url.to_string();
                let _ = preview.update(cx, |this, cx| this.open_linked_url(target, window, cx));
            } else {
                cx.open_url(url);
            }
        });
        div()
            .id("preview-markdown-scroll")
            .size_full()
            .overflow_y_scroll()
            .px_6()
            .py_5()
            .child(
                div()
                    .w_full()
                    .max_w(px(760.))
                    .mx_auto()
                    .text_size(TEXT)
                    .line_height(relative(1.65))
                    .child(md),
            )
            .into_any_element()
    }

    fn render_csv_preview(&self, rows: &[Vec<String>], cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme().clone();
        if rows.is_empty() {
            return empty_state(t("File is empty"), cx).into_any_element();
        }
        let col_count = rows.iter().map(Vec::len).max().unwrap_or(0);
        let (header, body) = rows.split_first().map(|(h, rest)| (h, rest)).unwrap();

        div()
            .id("preview-csv-scroll")
            .size_full()
            .overflow_scroll()
            .p_4()
            .child(
                div()
                    .flex()
                    .flex_col()
                    .min_w_full()
                    .rounded(layout::RADIUS)
                    .border_1()
                    .border_color(theme.border)
                    .overflow_hidden()
                    .child(
                        div()
                            .flex()
                            .bg(theme.secondary)
                            .border_b_1()
                            .border_color(theme.border)
                            .children((0..col_count).map(|c| {
                                let cell = header.get(c).map(String::as_str).unwrap_or("");
                                div()
                                    .min_w(px(120.))
                                    .max_w(px(320.))
                                    .px_3()
                                    .py_2()
                                    .border_r_1()
                                    .border_color(theme.border.opacity(0.6))
                                    .text_size(TEXT)
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .truncate()
                                    .child(cell.to_string())
                            })),
                    )
                    .children(body.iter().enumerate().map(|(row_ix, row)| {
                        div()
                            .flex()
                            .when(row_ix % 2 == 1, |this| this.bg(theme.secondary.opacity(0.35)))
                            .border_b_1()
                            .border_color(theme.border.opacity(0.4))
                            .children((0..col_count).map(|c| {
                                let cell = row.get(c).map(String::as_str).unwrap_or("");
                                div()
                                    .min_w(px(120.))
                                    .max_w(px(320.))
                                    .px_3()
                                    .py(px(6.))
                                    .border_r_1()
                                    .border_color(theme.border.opacity(0.4))
                                    .text_size(TEXT)
                                    .truncate()
                                    .child(cell.to_string())
                            }))
                    })),
            )
            .into_any_element()
    }

    fn render_image_preview(&self, display_path: &Path, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme().clone();
        div()
            .id("preview-image-scroll")
            .size_full()
            .overflow_scroll()
            .p_6()
            .flex()
            .items_center()
            .justify_center()
            .bg(theme.secondary.opacity(0.25))
            .child(
                div()
                    .id("preview-image")
                    .max_w_full()
                    .max_h_full()
                    .rounded(layout::RADIUS)
                    .overflow_hidden()
                    .border_1()
                    .border_color(theme.border)
                    .bg(theme.background)
                    .child(img(display_path.to_path_buf()).max_w_full().max_h_full().object_fit(ObjectFit::Contain))
                    .context_menu(copy_image_menu(display_path.to_path_buf())),
            )
            .into_any_element()
    }

    fn render_binary_summary(&self, size: u64, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme().clone();
        let name = self
            .path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| self.path.display().to_string());
        let is_local = self.machine.is_none();
        div()
            .size_full()
            .flex()
            .flex_col()
            .items_center()
            .justify_center()
            .px_6()
            .gap(layout::SPACE_3)
            .child(
                div()
                    .size(px(48.))
                    .rounded(px(12.))
                    .bg(theme.secondary)
                    .border_1()
                    .border_color(theme.border)
                    .flex()
                    .items_center()
                    .justify_center()
                    .child(Icon::new(self.kind.icon()).size(px(22.)).text_color(theme.muted_foreground)),
            )
            .child(
                div()
                    .max_w(px(360.))
                    .text_center()
                    .text_size(TEXT)
                    .font_weight(FontWeight::MEDIUM)
                    .truncate()
                    .child(name),
            )
            .child(
                div()
                    .max_w(px(360.))
                    .text_center()
                    .text_size(px(12.))
                    .text_color(theme.muted_foreground)
                    .child(format!(
                        "{} · {}",
                        format_bytes(size),
                        t("Binary file preview is not supported")
                    )),
            )
            .child(
                div()
                    .mt_1()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .justify_center()
                    .gap_2()
                    .child(
                        Button::new("binary-download")
                            .primary()
                            .small()
                            .disabled(self.saving)
                            .app_icon(IconName::Download)
                            .app_label(if is_local { t("Save As…") } else { t("Download") })
                            .on_click(cx.listener(|this, _, window, cx| this.save_as(window, cx))),
                    )
                    .when(is_local, |this| {
                        this.child(
                            Button::new("binary-finder")
                                .outline()
                                .small()
                                .app_icon(IconName::FolderOpen)
                                .app_label(reveal_label())
                                .on_click(cx.listener(|this, _, _, cx| this.reveal_in_finder(cx))),
                        )
                        .child(
                            Button::new("binary-open-system")
                                .outline()
                                .small()
                                .app_icon(IconName::ExternalLink)
                                .app_label(t("Open with Default App"))
                                .on_click(cx.listener(|this, _, _, cx| cx.open_with_system(&this.path))),
                        )
                    }),
            )
            .into_any_element()
    }
}

impl SurfaceView for PreviewSurface {
    fn set_active(&mut self, active: bool, window: &mut Window, cx: &mut Context<Self>) {
        self.active = active;
        self.update_webview_visibility(window, cx);
    }

    fn set_occluded(&mut self, occluded: bool, window: &mut Window, cx: &mut Context<Self>) {
        self.occluded = occluded;
        self.update_webview_visibility(window, cx);
    }

    fn refresh(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.dirty {
            return;
        }
        if self.machine.is_none() {
            let current = std::fs::metadata(&self.path).and_then(|m| m.modified()).ok();
            if current.is_some() && current == self.modified_at {
                return;
            }
        }
        self.load(true, window, cx);
    }

    fn matches_file(&self, machine: &Option<String>, path: &std::path::Path) -> bool {
        self.matches(machine, path)
    }

    fn save(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        self.save_edits(window, cx)
    }
}

impl Render for PreviewSurface {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().clone();
        self.update_webview_visibility(window, cx);

        let body: AnyElement = match &self.content {
            ContentState::Loading => empty_state(t("Loading…"), cx).into_any_element(),
            ContentState::Error(err) => empty_state(err.clone(), cx).into_any_element(),
            ContentState::Text {
                text,
                editor,
                csv_rows,
                ..
            } => match (self.kind, self.mode) {
                (FileKind::Markdown, ViewMode::Preview) => self.render_markdown_preview(text, cx),
                (FileKind::Csv, ViewMode::Preview) => {
                    self.render_csv_preview(csv_rows.as_deref().unwrap_or(&[]), cx)
                }
                (FileKind::Html | FileKind::Svg, ViewMode::Preview) => match (&self.webview, &self.webview_error) {
                    (_, Some(err)) => empty_state(err.clone(), cx).into_any_element(),
                    (Some(webview), None) => webview.clone().into_any_element(),
                    (None, None) => empty_state(t("Loading…"), cx).into_any_element(),
                },
                _ => {
                    let code_size = (theme.mono_font_size * 0.86).max(px(11.5));
                    div()
                        .size_full()
                        .child(
                            Editor::new(editor)
                                .small()
                                .text_size(code_size)
                                .line_height(relative(1.55))
                                .appearance(false)
                                .bordered(false)
                                .size_full(),
                        )
                        .into_any_element()
                }
            },
            ContentState::Image { display_path, .. } => self.render_image_preview(display_path, cx),
            ContentState::Pdf { .. } => match (&self.webview, &self.webview_error) {
                (_, Some(err)) => empty_state(err.clone(), cx).into_any_element(),
                (Some(webview), None) => webview.clone().into_any_element(),
                (None, None) => empty_state(t("Loading…"), cx).into_any_element(),
            },
            ContentState::Binary { size } => self.render_binary_summary(*size, cx),
        };

        div()
            .size_full()
            .flex()
            .flex_col()
            .bg(theme.background)
            .on_action(cx.listener(|this, _: &crate::Save, window, cx| {
                this.save_edits(window, cx);
            }))
            .child(self.render_toolbar(cx))
            .when_some(self.status_notice.clone(), |this, notice| {
                this.child(
                    div()
                        .flex_none()
                        .px_3()
                        .py_1()
                        .bg(theme.danger.opacity(0.1))
                        .border_b_1()
                        .border_color(theme.danger.opacity(0.25))
                        .text_size(px(12.))
                        .text_color(theme.danger)
                        .child(notice),
                )
            })
            .child(div().flex_1().min_h_0().child(body))
    }
}

pub(crate) fn device_display_name(device: &str) -> String {
    crate::ssh::name_of(device).unwrap_or_else(|| crate::remote::name_of(device))
}

pub(crate) fn reveal_label() -> &'static str {
    if cfg!(target_os = "macos") {
        t("Reveal in Finder")
    } else if cfg!(target_os = "windows") {
        t("Reveal in File Explorer")
    } else {
        t("Show in File Manager")
    }
}

fn default_downloads_dir() -> PathBuf {
    if let Some(home) = std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE")) {
        let downloads = PathBuf::from(home).join("Downloads");
        if downloads.is_dir() {
            return downloads;
        }
    }
    std::env::temp_dir()
}

fn preview_cache_dir() -> PathBuf {
    let dir = std::env::temp_dir().join("codeany-preview");
    let _ = std::fs::create_dir_all(&dir);
    dir
}

fn cache_key(machine: Option<&str>, path: &Path, suffix: &str) -> PathBuf {
    let mut hasher = DefaultHasher::new();
    machine.hash(&mut hasher);
    path.hash(&mut hasher);
    suffix.hash(&mut hasher);
    let hash = hasher.finish();
    let stem = path
        .file_stem()
        .map(|s| {
            s.to_string_lossy()
                .chars()
                .map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' { c } else { '_' })
                .take(32)
                .collect::<String>()
        })
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "file".to_string());
    preview_cache_dir().join(format!("{stem}-{hash:016x}.{suffix}"))
}

fn cached_remote_raw_path(machine: Option<&str>, path: &Path) -> Option<PathBuf> {
    let ext = path.extension().and_then(|e| e.to_str()).unwrap_or("bin");
    Some(cache_key(machine, path, ext))
}

fn load_file_data(
    machine: Option<&str>,
    path: &Path,
    kind: FileKind,
    dark: bool,
) -> Result<LoadedData, SharedString> {
    match machine {
        None => load_local_file_data(path, kind, dark),
        Some(device) => load_remote_file_data(device, path, kind, dark),
    }
}

fn load_local_file_data(path: &Path, kind: FileKind, dark: bool) -> Result<LoadedData, SharedString> {
    let meta = std::fs::metadata(path).map_err(|e| SharedString::from(e.to_string()))?;
    if !meta.is_file() {
        return Err(t("Not a file").into());
    }
    let size = meta.len();
    let modified_at = meta.modified().ok();
    match kind {
        FileKind::Binary => Ok(LoadedData::Binary { size, modified_at }),
        FileKind::Image => {
            if size > MAX_BINARY_PREVIEW_BYTES {
                return Err(too_large(size));
            }
            let dims = image::image_dimensions(path).ok().filter(|&(w, h)| w > 0 && h > 0);
            Ok(LoadedData::Image {
                display_path: path.to_path_buf(),
                size,
                modified_at,
                dims,
            })
        }
        FileKind::Pdf => {
            if size > MAX_BINARY_PREVIEW_BYTES {
                return Err(too_large(size));
            }
            Ok(LoadedData::Pdf {
                display_path: path.to_path_buf(),
                size,
                modified_at,
            })
        }
        FileKind::Markdown | FileKind::Html | FileKind::Svg | FileKind::Csv | FileKind::Text => {
            if size > MAX_TEXT_BYTES {
                return Err(too_large(size));
            }
            let bytes = std::fs::read(path).map_err(|e| SharedString::from(e.to_string()))?;
            if bytes.iter().take(8192).any(|&b| b == 0) {
                return Ok(LoadedData::Binary { size, modified_at });
            }
            let Ok(text) = String::from_utf8(bytes) else {
                return Ok(LoadedData::Binary { size, modified_at });
            };
            let webview_file = match kind {
                FileKind::Html => Some(path.to_path_buf()),
                FileKind::Svg => write_svg_preview_html(None, path, &text, dark).ok(),
                _ => None,
            };
            Ok(LoadedData::Text {
                text,
                size,
                modified_at,
                webview_file,
            })
        }
    }
}

fn load_remote_file_data(
    machine: &str,
    path: &Path,
    kind: FileKind,
    dark: bool,
) -> Result<LoadedData, SharedString> {
    let probed_size = try_remote_file_size(machine, path);
    match kind {
        FileKind::Binary => {
            let size = match probed_size {
                Some(size) => size,
                None => read_remote_bytes(machine, path, MAX_BINARY_PREVIEW_BYTES)?.len() as u64,
            };
            Ok(LoadedData::Binary {
                size,
                modified_at: None,
            })
        }
        FileKind::Image => {
            if let Some(size) = probed_size
                && size > MAX_BINARY_PREVIEW_BYTES
            {
                return Err(too_large(size));
            }
            let bytes = read_remote_bytes(machine, path, MAX_BINARY_PREVIEW_BYTES)?;
            let size = probed_size.unwrap_or(bytes.len() as u64);
            let ext = path.extension().and_then(|e| e.to_str()).unwrap_or("png");
            let cached = cache_key(Some(machine), path, ext);
            std::fs::write(&cached, &bytes).map_err(|e| SharedString::from(e.to_string()))?;
            let dims = image::image_dimensions(&cached).ok().filter(|&(w, h)| w > 0 && h > 0);
            Ok(LoadedData::Image {
                display_path: cached,
                size,
                modified_at: None,
                dims,
            })
        }
        FileKind::Pdf => {
            if let Some(size) = probed_size
                && size > MAX_BINARY_PREVIEW_BYTES
            {
                return Err(too_large(size));
            }
            let bytes = read_remote_bytes(machine, path, MAX_BINARY_PREVIEW_BYTES)?;
            let size = probed_size.unwrap_or(bytes.len() as u64);
            let cached = cache_key(Some(machine), path, "pdf");
            std::fs::write(&cached, &bytes).map_err(|e| SharedString::from(e.to_string()))?;
            Ok(LoadedData::Pdf {
                display_path: cached,
                size,
                modified_at: None,
            })
        }
        FileKind::Markdown | FileKind::Html | FileKind::Svg | FileKind::Csv | FileKind::Text => {
            if let Some(size) = probed_size
                && size > MAX_TEXT_BYTES
            {
                return Err(too_large(size));
            }
            let bytes = read_remote_bytes(machine, path, MAX_TEXT_BYTES)?;
            let size = probed_size.unwrap_or(bytes.len() as u64);
            if bytes.iter().take(8192).any(|&b| b == 0) {
                return Ok(LoadedData::Binary {
                    size,
                    modified_at: None,
                });
            }
            let Ok(text) = String::from_utf8(bytes) else {
                return Ok(LoadedData::Binary {
                    size,
                    modified_at: None,
                });
            };
            let webview_file = match kind {
                FileKind::Html => {
                    let cached = cache_key(Some(machine), path, "html");
                    std::fs::write(&cached, text.as_bytes()).ok().map(|()| cached)
                }
                FileKind::Svg => {
                    let raw_cached = cache_key(Some(machine), path, "svg");
                    let _ = std::fs::write(&raw_cached, text.as_bytes());
                    write_svg_preview_html(Some(machine), path, &text, dark).ok()
                }
                _ => None,
            };
            Ok(LoadedData::Text {
                text,
                size,
                modified_at: None,
                webview_file,
            })
        }
    }
}

/// Probe remote file size via cross-platform `fs.stat` (falling back to `wc -c`
/// on older POSIX remotes). Returns `None` if unavailable, falling back to `fs.read`.
fn try_remote_file_size(machine: &str, path: &Path) -> Option<u64> {
    if let Ok(stat) = crate::exec::call_sync(machine, "fs.stat", serde_json::json!({ "path": path })) {
        if let Some(size) = stat["size"].as_u64() {
            return Some(size);
        }
    }
    let dir = crate::paths::remote_parent(path).unwrap_or_else(|| PathBuf::from("/"));
    let name = path.to_string_lossy();
    let out = crate::exec::run(Some(machine), &dir, &["wc", "-c", &name], &[]).ok()?;
    if !out.ok() {
        return None;
    }
    out.stdout.split_whitespace().next()?.parse().ok()
}

/// Fetch a remote image (up to 8 MB) into the local preview cache so chat
/// bubbles can display remote generated images (such as QR codes) inline.
pub(crate) fn fetch_remote_image_to_cache(machine: &str, path: &Path) -> Option<PathBuf> {
    const MAX_INLINE_IMAGE_BYTES: u64 = 8 * 1024 * 1024;
    let bytes = read_remote_bytes(machine, path, MAX_INLINE_IMAGE_BYTES).ok()?;
    let ext = path.extension().and_then(|e| e.to_str()).unwrap_or("png");
    let cached = cache_key(Some(machine), path, ext);
    std::fs::write(&cached, &bytes).ok()?;
    image::image_dimensions(&cached).ok().filter(|&(w, h)| w > 0 && h > 0)?;
    Some(cached)
}

fn save_remote_text(machine: &str, path: &Path, text: &str) -> Result<(), String> {
    use base64::Engine as _;
    let content = base64::engine::general_purpose::STANDARD.encode(text.as_bytes());
    crate::exec::call(
        machine,
        "fs.write",
        serde_json::json!({ "path": path, "content_base64": content }),
    )
    .map(|_| ())
}

fn read_remote_bytes(machine: &str, path: &Path, max_bytes: u64) -> Result<Vec<u8>, SharedString> {
    use base64::Engine as _;
    if let Some(size) = try_remote_file_size(machine, path)
        && size > max_bytes
    {
        return Err(too_large(size));
    }
    let file = crate::exec::call(machine, "fs.read", serde_json::json!({ "path": path }))
        .map_err(SharedString::from)?;
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(file["content_base64"].as_str().unwrap_or_default())
        .map_err(|err| SharedString::from(err.to_string()))?;
    if bytes.len() as u64 > max_bytes {
        return Err(too_large(bytes.len() as u64));
    }
    Ok(bytes)
}

fn too_large(bytes: u64) -> SharedString {
    let mb = (bytes / 1024 / 1024).max(1);
    tf("File is too large to open ({size} MB)", &[("size", mb.to_string())]).into()
}

pub(crate) fn format_bytes(bytes: u64) -> String {
    const KB: f64 = 1024.0;
    const MB: f64 = 1024.0 * 1024.0;
    const GB: f64 = 1024.0 * 1024.0 * 1024.0;
    let b = bytes as f64;
    if bytes < 1024 {
        format!("{bytes} B")
    } else if b < MB {
        format!("{:.1} KB", b / KB)
    } else if b < GB {
        format!("{:.1} MB", b / MB)
    } else {
        format!("{:.2} GB", b / GB)
    }
}

fn write_svg_preview_html(
    machine: Option<&str>,
    path: &Path,
    svg: &str,
    dark: bool,
) -> std::io::Result<PathBuf> {
    let bg = if dark { "#18181b" } else { "#f4f4f5" };
    let html = format!(
        "<!doctype html><html><head><meta charset=\"utf-8\"><style>\
         html,body{{margin:0;padding:24px;min-height:100vh;box-sizing:border-box;\
         display:flex;align-items:center;justify-content:center;background:{bg};}}\
         svg{{max-width:100%;max-height:calc(100vh - 48px);height:auto;}}\
         </style></head><body>{svg}</body></html>"
    );
    let out = cache_key(machine, path, "svg-preview.html");
    std::fs::write(&out, html.as_bytes())?;
    Ok(out)
}

fn write_markdown_browser_html(path: &Path, text: &str, dark: bool) -> std::io::Result<PathBuf> {
    let body = markdown::to_html_with_options(text, &markdown::Options::gfm())
        .unwrap_or_else(|_| format!("<pre>{}</pre>", escape_html(text)));
    let title = escape_html(
        &path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| "Preview".to_string()),
    );
    let (bg, fg, muted, border, code_bg) = if dark {
        ("#141416", "#e4e4e7", "#a1a1aa", "#27272a", "#1f1f23")
    } else {
        ("#ffffff", "#18181b", "#71717a", "#e4e4e7", "#f4f4f5")
    };
    let html = format!(
        "<!doctype html><html><head><meta charset=\"utf-8\"><title>{title}</title><style>\
         body{{margin:0;padding:40px 24px;background:{bg};color:{fg};font:15px/1.7 -apple-system,BlinkMacSystemFont,'Segoe UI',Roboto,sans-serif;}}\
         main{{max-width:780px;margin:0 auto;}}\
         h1,h2,h3,h4{{line-height:1.3;margin-top:1.5em;}}\
         a{{color:#6366f1;}}\
         pre{{background:{code_bg};border:1px solid {border};border-radius:8px;padding:14px;overflow-x:auto;}}\
         code{{background:{code_bg};padding:2px 5px;border-radius:4px;font-family:ui-monospace,SFMono-Regular,Menlo,monospace;font-size:0.9em;}}\
         pre code{{background:none;padding:0;}}\
         blockquote{{margin:1em 0;padding:0 1em;border-left:3px solid {border};color:{muted};}}\
         table{{border-collapse:collapse;width:100%;margin:1em 0;}}\
         th,td{{border:1px solid {border};padding:8px 12px;text-align:left;}}\
         th{{background:{code_bg};}}\
         img{{max-width:100%;border-radius:8px;}}\
         </style></head><body><main>{body}</main></body></html>"
    );
    let out = cache_key(None, path, "md-browser.html");
    std::fs::write(&out, html.as_bytes())?;
    Ok(out)
}

fn write_csv_browser_html(path: &Path, rows: &[Vec<String>], dark: bool) -> std::io::Result<PathBuf> {
    let title = escape_html(
        &path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| "Table".to_string()),
    );
    let (bg, fg, border, head_bg, stripe) = if dark {
        ("#141416", "#e4e4e7", "#27272a", "#1f1f23", "#18181b")
    } else {
        ("#ffffff", "#18181b", "#e4e4e7", "#f4f4f5", "#fafafa")
    };
    let mut table = String::from("<table>");
    if let Some((header, body)) = rows.split_first() {
        table.push_str("<thead><tr>");
        for cell in header {
            table.push_str("<th>");
            table.push_str(&escape_html(cell));
            table.push_str("</th>");
        }
        table.push_str("</tr></thead><tbody>");
        for row in body {
            table.push_str("<tr>");
            for cell in row {
                table.push_str("<td>");
                table.push_str(&escape_html(cell));
                table.push_str("</td>");
            }
            table.push_str("</tr>");
        }
        table.push_str("</tbody>");
    }
    table.push_str("</table>");
    let html = format!(
        "<!doctype html><html><head><meta charset=\"utf-8\"><title>{title}</title><style>\
         body{{margin:0;padding:24px;background:{bg};color:{fg};font:13px/1.5 -apple-system,BlinkMacSystemFont,sans-serif;}}\
         table{{border-collapse:collapse;width:100%;}}\
         th,td{{border:1px solid {border};padding:6px 10px;text-align:left;}}\
         th{{background:{head_bg};position:sticky;top:0;}}\
         tr:nth-child(even) td{{background:{stripe};}}\
         </style></head><body>{table}</body></html>"
    );
    let out = cache_key(None, path, "csv-browser.html");
    std::fs::write(&out, html.as_bytes())?;
    Ok(out)
}

fn write_text_browser_html(path: &Path, text: &str, dark: bool) -> std::io::Result<PathBuf> {
    let title = escape_html(
        &path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| "Source".to_string()),
    );
    let (bg, fg) = if dark { ("#141416", "#e4e4e7") } else { ("#ffffff", "#18181b") };
    let escaped = escape_html(text);
    let html = format!(
        "<!doctype html><html><head><meta charset=\"utf-8\"><title>{title}</title><style>\
         body{{margin:0;padding:24px;background:{bg};color:{fg};}}\
         pre{{margin:0;font:13px/1.6 ui-monospace,SFMono-Regular,Menlo,monospace;white-space:pre-wrap;word-break:break-word;}}\
         </style></head><body><pre>{escaped}</pre></body></html>"
    );
    let out = cache_key(None, path, "text-browser.html");
    std::fs::write(&out, html.as_bytes())?;
    Ok(out)
}

fn escape_html(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            _ => out.push(ch),
        }
    }
    out
}

/// Open a local file in the user's default web browser.
fn open_path_in_browser(path: &Path, cx: &mut App) {
    let is_html = path
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("html") || e.eq_ignore_ascii_case("htm"));
    if is_html {
        cx.open_with_system(path);
        return;
    }
    #[cfg(target_os = "macos")]
    {
        if let Some(bundle_id) = default_macos_browser_bundle_id() {
            if crate::command("open").args(["-b", bundle_id]).arg(path).spawn().is_ok() {
                return;
            }
        }
        if let Ok(url) = url::Url::from_file_path(path) {
            cx.open_url(url.as_str());
            return;
        }
    }
    #[cfg(target_os = "windows")]
    {
        if let Ok(url) = url::Url::from_file_path(path) {
            if let Some(exe) = default_windows_browser_exe() {
                if crate::command(exe).arg(url.as_str()).spawn().is_ok() {
                    return;
                }
            }
            cx.open_url(url.as_str());
            return;
        }
    }
    cx.open_with_system(path);
}

#[cfg(target_os = "windows")]
fn default_windows_browser_exe() -> Option<&'static PathBuf> {
    static EXE: OnceLock<Option<PathBuf>> = OnceLock::new();
    EXE.get_or_init(|| {
        let user_choice = crate::command("reg")
            .args([
                "query",
                r"HKCU\Software\Microsoft\Windows\Shell\Associations\UrlAssociations\https\UserChoice",
                "/v",
                "ProgId",
            ])
            .output()
            .ok()?;
        if !user_choice.status.success() {
            return None;
        }
        let stdout = String::from_utf8_lossy(&user_choice.stdout);
        let prog_id = stdout
            .lines()
            .find_map(|line| {
                let parts: Vec<&str> = line.split_whitespace().collect();
                (parts.first() == Some(&"ProgId") && parts.len() >= 3).then(|| parts[2..].join(" "))
            })?;
        let key = format!(r"HKCR\{prog_id}\shell\open\command");
        let cmd = crate::command("reg").args(["query", &key, "/ve"]).output().ok()?;
        if !cmd.status.success() {
            return None;
        }
        let cmd_out = String::from_utf8_lossy(&cmd.stdout);
        let raw = cmd_out.lines().find_map(|line| {
            let (_, rest) = line.split_once("REG_SZ").or_else(|| line.split_once("REG_EXPAND_SZ"))?;
            Some(rest.trim())
        })?;
        let exe = if let Some(quoted) = raw.strip_prefix('"') {
            quoted.split('"').next()?
        } else {
            raw.split_whitespace().next()?
        };
        let path = PathBuf::from(exe);
        path.is_file().then_some(path)
    })
    .as_ref()
}

#[cfg(target_os = "macos")]
fn default_macos_browser_bundle_id() -> Option<&'static str> {
    static BUNDLE: OnceLock<Option<String>> = OnceLock::new();
    BUNDLE
        .get_or_init(|| {
            let plist = PathBuf::from(std::env::var_os("HOME")?)
                .join("Library/Preferences/com.apple.LaunchServices/com.apple.launchservices.secure.plist");
            let out = crate::command("plutil")
                .args(["-convert", "json", "-o", "-"])
                .arg(&plist)
                .output()
                .ok()?;
            if !out.status.success() {
                return None;
            }
            let json: serde_json::Value = serde_json::from_slice(&out.stdout).ok()?;
            let handlers = json.get("LSHandlers")?.as_array()?;
            for scheme in ["https", "http"] {
                if let Some(bundle) = handlers.iter().find_map(|entry| {
                    let s = entry.get("LSHandlerURLScheme")?.as_str()?;
                    if !s.eq_ignore_ascii_case(scheme) {
                        return None;
                    }
                    entry
                        .get("LSHandlerRoleAll")
                        .or_else(|| entry.get("LSHandlerRoleViewer"))
                        .and_then(|v| v.as_str())
                        .filter(|s| !s.is_empty())
                        .map(str::to_string)
                }) {
                    return Some(bundle);
                }
            }
            Some("com.apple.Safari".to_string())
        })
        .as_deref()
}

/// Lightweight RFC-4180-style CSV/TSV parser bounded by `max_rows` and `max_cols`.
pub(crate) fn parse_delimited(text: &str, sep: u8, max_rows: usize, max_cols: usize) -> Vec<Vec<String>> {
    let mut rows = Vec::new();
    let mut row = Vec::new();
    let mut field = String::new();
    let mut in_quotes = false;
    let bytes = text.as_bytes();
    let mut i = 0;

    while i < bytes.len() && rows.len() < max_rows {
        let b = bytes[i];
        if in_quotes {
            if b == b'"' {
                if bytes.get(i + 1) == Some(&b'"') {
                    field.push('"');
                    i += 2;
                } else {
                    in_quotes = false;
                    i += 1;
                }
            } else {
                let ch = text[i..].chars().next().unwrap();
                field.push(ch);
                i += ch.len_utf8();
            }
        } else if b == b'"' && field.is_empty() {
            in_quotes = true;
            i += 1;
        } else if b == sep {
            if row.len() < max_cols {
                row.push(std::mem::take(&mut field));
            } else {
                field.clear();
            }
            i += 1;
        } else if b == b'\r' || b == b'\n' {
            if row.len() < max_cols {
                row.push(std::mem::take(&mut field));
            } else {
                field.clear();
            }
            if !(row.len() == 1 && row[0].is_empty()) {
                rows.push(std::mem::take(&mut row));
            } else {
                row.clear();
            }
            if b == b'\r' && bytes.get(i + 1) == Some(&b'\n') {
                i += 2;
            } else {
                i += 1;
            }
        } else {
            let ch = text[i..].chars().next().unwrap();
            field.push(ch);
            i += ch.len_utf8();
        }
    }

    if rows.len() < max_rows && (!field.is_empty() || !row.is_empty()) {
        if row.len() < max_cols {
            row.push(field);
        }
        rows.push(row);
    }
    rows
}

#[cfg(test)]
mod tests {
    use super::{FileKind, format_bytes, parse_delimited};
    use std::path::Path;

    #[test]
    fn classifies_file_kinds() {
        assert_eq!(FileKind::from_path(Path::new("outline.md")), FileKind::Markdown);
        assert_eq!(FileKind::from_path(Path::new("index.HTML")), FileKind::Html);
        assert_eq!(FileKind::from_path(Path::new("diagram.svg")), FileKind::Svg);
        assert_eq!(FileKind::from_path(Path::new("report.pdf")), FileKind::Pdf);
        assert_eq!(FileKind::from_path(Path::new("shot.png")), FileKind::Image);
        assert_eq!(FileKind::from_path(Path::new("data.csv")), FileKind::Csv);
        assert_eq!(FileKind::from_path(Path::new("main.rs")), FileKind::Text);
        assert_eq!(FileKind::from_path(Path::new("archive.zip")), FileKind::Binary);
    }

    #[test]
    fn parses_quoted_csv() {
        let input = "name,note\r\n\"Alice, A.\",\"Line 1\n\"\"quoted\"\"\"\nBob,ok";
        let rows = parse_delimited(input, b',', 10, 10);
        assert_eq!(
            rows,
            vec![
                vec!["name", "note"],
                vec!["Alice, A.", "Line 1\n\"quoted\""],
                vec!["Bob", "ok"],
            ]
        );
    }

    #[test]
    fn formats_byte_sizes() {
        assert_eq!(format_bytes(512), "512 B");
        assert_eq!(format_bytes(1536), "1.5 KB");
        assert_eq!(format_bytes(2 * 1024 * 1024), "2.0 MB");
    }
}
