//! The app's look: a calm palette for light and dark that follows the
//! system, or one of the built-in themes in [`crate::themes`].

use std::{
    cell::RefCell,
    collections::{HashMap, VecDeque, hash_map::DefaultHasher},
    hash::{Hash as _, Hasher as _},
    sync::RwLock,
};

use gpui_kit::assets::IconName;
use gpui_kit::component::{
    ActiveTheme as _, Icon, Selectable, Sizable as _, Theme, ThemeMode,
    button::{Button, ButtonVariants as _},
    menu::PopupMenuItem,
    text::{MarkdownNode, RenderedText, TextView, TextViewState, TextViewStyle},
};
use anyhow::Result;
use gpui_kit::*;

use crate::themes::{self, Palette, parse_color};

/// Text and action icons follow the window's typography setting.
pub mod size {
    use gpui_kit::component::ActiveTheme as _;
    use gpui_kit::{App, Pixels, Rems, px, rems};

    pub const TEXT: Rems = rems(1.);

    /// 16 px icons with the default 14 px text.
    pub const ICON: Rems = rems(8. / 7.);

    pub const TAB_ACTION_ICON: Pixels = px(14.);

    pub fn icon_pixels(cx: &App) -> Pixels {
        ICON.to_pixels(cx.theme().font_size)
    }
}

/// Shared geometry for the window, navigation and transcript.
/// Keep spacing on a 4 px grid; icon sizes live in `size` above.
pub mod layout {
    use gpui_kit::{Pixels, px};

    pub const SPACE_1: Pixels = px(4.);
    pub const SPACE_2: Pixels = px(8.);
    pub const SPACE_3: Pixels = px(12.);
    pub const SPACE_4: Pixels = px(16.);
    pub const SPACE_6: Pixels = px(24.);
    pub const CONTROL: Pixels = px(28.);
    // A 32 px control row below the top inset keeps its centre at 20 px.
    pub const HEADER: Pixels = px(36.);
    pub const HEADER_TOP_INSET: Pixels = SPACE_1;
    pub const RADIUS: Pixels = px(8.);
    pub const BUBBLE_RADIUS: Pixels = px(12.);
    pub const SIDEBAR_INSET: Pixels = SPACE_2;
    pub const ROW_INSET: Pixels = SPACE_2;
    pub const SIDEBAR_ROW: Pixels = px(30.);
    pub const SIDEBAR_ROW_INSET: Pixels = px(10.);
    pub const SIDEBAR_NAV_ROW: Pixels = px(32.);
}

/// A borderless icon button in the window chrome; they all share one size.
pub fn chrome_button(id: &'static str) -> Button {
    Button::new(id)
        .ghost()
        .size(layout::CONTROL)
        .w(layout::CONTROL)
        .h(layout::CONTROL)
        .p_0()
}

pub use crate::threads::{Typography, WidthPreset};

#[derive(Clone, Default)]
struct AppTypography(Typography);

impl Global for AppTypography {}

fn apply_typography(t: &Typography, theme: &mut Theme) {
    let family = t.family.as_deref().unwrap_or(".SystemUIFont");
    theme.font_family = family.to_owned().into();
    // Keep the theme's platform-resolved monospace family for code and terminals.
    theme.font_size = px(t.size.clamp(*Typography::SIZES.start(), *Typography::SIZES.end()) as f32);
    theme.mono_font_size = theme.font_size;
}

pub fn typography(cx: &App) -> Typography {
    cx.try_global::<AppTypography>().map(|g| g.0.clone()).unwrap_or_default()
}

pub fn content_max(cx: &App) -> Option<Pixels> {
    typography(cx).content_width.max_px().map(px)
}

pub fn composer_max(cx: &App) -> Option<Pixels> {
    typography(cx).composer_width.max_px().map(px)
}

pub fn set_typography(value: Typography, cx: &mut App) {
    cx.set_global(AppTypography(value.clone()));
    Theme::update(cx, |theme| apply_typography(&value, theme));
    changed(cx);
}

// ---- A theme per window -----------------------------------------------------
//
// The component library keeps one theme for the whole app, and changing it
// through its API repaints every window. Each window here shows its
// workspace's theme, so before a window draws, the theme it needs goes in
// place from a snapshot taken when that theme was first applied: no repaint
// of the others, which would then switch it back for themselves, and so on.

/// Bumped when what the themes look like changes (one picked, the text
/// size, the system's light or dark), not when another window draws. Views
/// that measure or cache what they draw observe this, not the theme.
#[derive(Default)]
pub struct ThemeEpoch(pub u64);

impl Global for ThemeEpoch {}

/// Tell every window that the themes look different now.
pub fn changed(cx: &mut App) {
    let next = cx.try_global::<ThemeEpoch>().map_or(0, |e| e.0) + 1;
    cx.set_global(ThemeEpoch(next));
    DRAWN.with(|d| *d.borrow_mut() = None);
}

/// A theme as applied: which, under which system appearance, at which epoch.
type ThemeKey = (String, bool, u64);
type Snapshot = (Theme, Option<[(u8, u8, u8); 16]>);

thread_local! {
    static SNAPSHOTS: std::cell::RefCell<std::collections::HashMap<ThemeKey, Snapshot>> = Default::default();
    /// The theme in place now.
    static DRAWN: std::cell::RefCell<Option<ThemeKey>> = const { std::cell::RefCell::new(None) };
}

thread_local! {
    /// Each window's theme, as it last drew.
    static WINDOW_THEMES: std::cell::RefCell<std::collections::HashMap<WindowId, String>> = Default::default();
}

/// Put the window's theme in place before its root draws: the root (and the
/// dialogs it hosts) passes the theme's colors down before the workspace's
/// own `render` gets to [`use_theme`].
pub struct WindowTheme;

impl Render for WindowTheme {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        Empty
    }
}

impl gpui_kit::base::RootPlugin for WindowTheme {
    fn prepare(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let choice = WINDOW_THEMES.with(|t| t.borrow().get(&window.window_handle().window_id()).cloned());
        if let Some(choice) = choice {
            use_theme(&choice, window, cx);
        }
    }
}

/// Call after `gpui_kit::init`, so it prepares after the library's own plugin.
pub fn init_window_themes(cx: &mut App) {
    gpui_kit::base::Root::register_plugin::<WindowTheme>(cx, |_, _| WindowTheme);
}

/// Put theme `choice` in place for the window about to draw.
pub fn use_theme(choice: &str, window: &mut Window, cx: &mut App) {
    WINDOW_THEMES.with(|t| {
        let id = window.window_handle().window_id();
        if t.borrow().get(&id).map(String::as_str) != Some(choice) {
            t.borrow_mut().insert(id, choice.to_string());
        }
    });
    let dark = matches!(window.appearance(), WindowAppearance::Dark | WindowAppearance::VibrantDark);
    let key: ThemeKey = (choice.to_string(), dark, cx.try_global::<ThemeEpoch>().map_or(0, |e| e.0));
    if DRAWN.with(|d| d.borrow().as_ref() == Some(&key)) {
        return;
    }
    match SNAPSHOTS.with(|s| s.borrow().get(&key).cloned()) {
        Some((theme, ansi)) => {
            cx.set_global(theme);
            Theme::sync_base(cx);
            *ANSI.write().unwrap() = ansi;
        }
        None => {
            // First use: apply it the library's way (this once repaints the
            // windows), then keep what it made.
            apply_choice(choice, window, cx);
            let snapshot = (Theme::global(cx).clone(), *ANSI.read().unwrap());
            SNAPSHOTS.with(|s| {
                let mut s = s.borrow_mut();
                s.retain(|k, _| k.2 == key.2);
                s.insert(key.clone(), snapshot);
            });
        }
    }
    DRAWN.with(|d| *d.borrow_mut() = Some(key));
}

/// App labels and icons use the same scale across button sizes.
pub trait AppButtonStyle {
    fn app_label(self, label: impl Into<SharedString>) -> Self;
    fn app_icon(self, icon: impl Into<Icon>) -> Self;
    fn app_tooltip(self, label: impl Into<SharedString>) -> AppTooltipButton;
}

impl AppButtonStyle for Button {
    fn app_label(self, label: impl Into<SharedString>) -> Self {
        let label = label.into();
        self.accessibility_label(label.clone()).child(
            div().min_w_0().truncate().text_size(size::TEXT).child(label),
        )
    }

    fn app_icon(self, icon: impl Into<Icon>) -> Self {
        // Button::icon applies its own size to the supplied icon.
        self.child(icon.into().size(size::ICON))
    }

    fn app_tooltip(self, label: impl Into<SharedString>) -> AppTooltipButton {
        AppTooltipButton { button: self, label: label.into() }
    }
}

#[derive(IntoElement)]
pub struct AppTooltipButton {
    button: Button,
    label: SharedString,
}

impl Selectable for AppTooltipButton {
    fn selected(mut self, selected: bool) -> Self {
        self.button = self.button.selected(selected);
        self
    }

    fn is_selected(&self) -> bool {
        self.button.is_selected()
    }

    fn open(mut self, open: bool) -> Self {
        self.button = self.button.open(open);
        self
    }

    fn is_open(&self) -> bool {
        self.button.is_open()
    }
}

impl RenderOnce for AppTooltipButton {
    fn render(self, _: &mut Window, _: &mut App) -> impl IntoElement {
        with_tooltip(self.button.accessibility_label(self.label.clone()), self.label)
    }
}

/// Once a button with a hover label; hover labels are off app-wide, so this
/// only keeps the wrapper (and its id) the callers lay out around.
pub fn with_tooltip(content: impl IntoElement, label: impl Into<SharedString>) -> impl IntoElement {
    let label = label.into();
    div()
        .id(SharedString::from(format!("button-tooltip:{label}")))
        .flex_none()
        .child(content)
}

pub fn menu_item(label: impl Into<SharedString>) -> PopupMenuItem {
    let label = label.into();
    PopupMenuItem::element(move |_, _| {
        div()
            .id("menu-item-label")
            .role(accesskit::Role::Label)
            .aria_label(label.clone())
            .flex_1()
            .text_size(size::TEXT)
            .child(label.clone())
    })
}

/// A menu item with a small tag after its label, like "This device".
pub fn menu_item_with_badge(label: impl Into<SharedString>, badge: impl Into<SharedString>) -> PopupMenuItem {
    let label = label.into();
    let badge = badge.into();
    PopupMenuItem::element(move |_, cx| {
        use gpui_kit::component::ActiveTheme as _;
        let theme = cx.theme();
        div()
            .id("menu-item-label")
            .role(accesskit::Role::Label)
            .aria_label(label.clone())
            .flex_1()
            .flex()
            .items_center()
            .gap(layout::SPACE_2)
            .text_size(size::TEXT)
            .child(label.clone())
            .child(
                div()
                    .px(px(6.))
                    .rounded_md()
                    .bg(theme.secondary)
                    .text_color(theme.muted_foreground)
                    .child(badge.clone()),
            )
    })
}

/// A menu item with an icon at the app's icon size (the menu's own
/// `.icon()` draws it smaller than icons elsewhere).
pub fn menu_item_with_icon(label: impl Into<SharedString>, icon: impl Into<Icon> + Clone + 'static) -> PopupMenuItem {
    let label = label.into();
    PopupMenuItem::element(move |_, _| {
        div()
            .id("menu-item-label")
            .role(accesskit::Role::Label)
            .aria_label(label.clone())
            .flex_1()
            .flex()
            .items_center()
            .gap(layout::SPACE_2)
            .text_size(size::TEXT)
            .child(icon.clone().into().size(size::ICON).flex_none())
            .child(label.clone())
    })
}

const CODE_BLOCK_NODE: &str = "codeany-code-block";

#[derive(Clone, PartialEq, Eq)]
struct MarkdownCodeBlock {
    lang: SharedString,
    code: SharedString,
}

#[derive(Default)]
struct CodeBlockCopy {
    seq: u64,
    copied: bool,
}

fn fenced_markdown(lang: Option<&str>, code: &str) -> String {
    let mut max_run = 0usize;
    let mut cur_run = 0usize;
    for byte in code.bytes() {
        if byte == b'`' {
            cur_run += 1;
            max_run = max_run.max(cur_run);
        } else {
            cur_run = 0;
        }
    }
    let fence = "`".repeat(max_run.max(2) + 1);
    let info = lang.unwrap_or("").trim();
    format!("{fence}{info}\n{code}\n{fence}")
}

fn element_id_hash(id: &ElementId) -> u64 {
    let mut hasher = DefaultHasher::new();
    format!("{id:?}").hash(&mut hasher);
    hasher.finish()
}

fn code_block_key(owner_hash: u64, span_start: usize) -> u64 {
    let mut hasher = DefaultHasher::new();
    owner_hash.hash(&mut hasher);
    span_start.hash(&mut hasher);
    hasher.finish()
}

struct CachedCodeBlock {
    owner_hash: u64,
    source: SharedString,
    state: Entity<TextViewState>,
    last_rendered: RenderedText,
    _observe: Subscription,
}

/// Persistent `TextViewState` cache for fenced code blocks rendered inside
/// markdown messages. Keeping code block states off `window.use_keyed_state`
/// prevents eviction when a row leaves overdraw and avoids measuring >4 KB code
/// blocks at 0 px on their first layout pass.
#[derive(Default)]
struct CodeBlockMarkdownCache {
    entries: HashMap<u64, CachedCodeBlock>,
    order: VecDeque<u64>,
}

impl Global for CodeBlockMarkdownCache {}

const MAX_CACHED_CODE_BLOCKS: usize = 256;

impl CodeBlockMarkdownCache {
    fn get_or_insert(
        block_key: u64,
        owner_hash: u64,
        markdown_source: SharedString,
        cx: &mut App,
    ) -> Entity<TextViewState> {
        let existing = cx.try_global::<Self>().and_then(|cache| {
            cache
                .entries
                .get(&block_key)
                .map(|entry| (entry.state.clone(), entry.source == markdown_source))
        });

        if let Some((state, same_source)) = existing {
            if !same_source {
                state.update(cx, |s, cx| s.set_text(markdown_source.as_ref(), cx));
                let rendered = state.read(cx).rendered_text();
                if cx.has_global::<Self>()
                    && let Some(entry) = cx.global_mut::<Self>().entries.get_mut(&block_key)
                {
                    entry.owner_hash = owner_hash;
                    entry.source = markdown_source;
                    entry.last_rendered = rendered;
                }
            }
            return state;
        }

        let state = cx.new(|cx| TextViewState::markdown(markdown_source.as_ref(), cx));
        let last_rendered = state.read(cx).rendered_text();
        let observe = cx.observe(&state, move |state, cx| {
            let rendered = state.read(cx).rendered_text();
            let changed = cx
                .has_global::<CodeBlockMarkdownCache>()
                .then(|| cx.global_mut::<CodeBlockMarkdownCache>().entries.get_mut(&block_key))
                .flatten()
                .is_some_and(|entry| {
                    if rendered == entry.last_rendered {
                        false
                    } else {
                        entry.last_rendered = rendered;
                        true
                    }
                });
            if changed {
                cx.refresh_windows();
            }
        });

        let cache = cx.default_global::<Self>();
        cache.entries.insert(
            block_key,
            CachedCodeBlock {
                owner_hash,
                source: markdown_source,
                state: state.clone(),
                last_rendered,
                _observe: observe,
            },
        );
        cache.order.push_back(block_key);
        while cache.entries.len() > MAX_CACHED_CODE_BLOCKS {
            if let Some(oldest) = cache.order.pop_front() {
                if oldest != block_key {
                    cache.entries.remove(&oldest);
                }
            } else {
                break;
            }
        }
        state
    }
}

/// Whether every cached fenced code block belonging to `owner_hash` has
/// committed the parse for its current source text.
pub(crate) fn code_blocks_ready(owner_hash: u64, cx: &App) -> bool {
    let Some(cache) = cx.try_global::<CodeBlockMarkdownCache>() else {
        return true;
    };
    cache
        .entries
        .values()
        .filter(|entry| entry.owner_hash == owner_hash)
        .all(|entry| entry.state.read(cx).rendered_text().source() == entry.source.as_ref())
}

fn render_code_block_card(
    owner_hash: u64,
    node: &MarkdownNode,
    window: &mut Window,
    cx: &mut App,
) -> AnyElement {
    let Some(block) = node.data::<MarkdownCodeBlock>() else {
        return div().child(node.as_text().to_string()).into_any_element();
    };
    let theme = cx.theme().clone();
    let block_key = code_block_key(owner_hash, node.source_range().map_or(0, |r| r.start));
    let copy_state = window.use_keyed_state(("code-block-copy-state", block_key), cx, |_, _| CodeBlockCopy::default());
    let copied = copy_state.read(cx).copied;
    let code = block.code.clone();
    let copy_button = div()
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
        .child(
            Button::new(("code-block-copy", block_key))
                .ghost()
                .xsmall()
                .size(px(24.))
                .text_color(if copied { theme.foreground } else { theme.muted_foreground })
                .child(Icon::new(if copied { IconName::Check } else { IconName::Copy }).size(px(14.)))
                .on_click(move |_, _, cx| {
                    cx.stop_propagation();
                    cx.write_to_clipboard(ClipboardItem::new_string(code.to_string()));
                    let seq = copy_state.update(cx, |state, cx| {
                        state.seq = state.seq.wrapping_add(1);
                        state.copied = true;
                        cx.notify();
                        state.seq
                    });
                    let weak = copy_state.downgrade();
                    cx.spawn(async move |cx| {
                        cx.background_executor()
                            .timer(std::time::Duration::from_millis(1500))
                            .await;
                        let _ = weak.update(cx, |state, cx| {
                            if state.seq == seq {
                                state.copied = false;
                                cx.notify();
                            }
                        });
                    })
                    .detach();
                })
                .app_tooltip(if copied { crate::i18n::t("Copied") } else { crate::i18n::t("Copy") }),
        );

    let build_source_body = |cx: &mut App| {
        let body_style = StyleRefinement::default()
            .text_size(size::TEXT)
            .border_0()
            .rounded_none()
            .bg(gpui_kit::transparent_black())
            .px(px(14.))
            .pt(px(10.))
            .pb(px(12.));
        let block_state = CodeBlockMarkdownCache::get_or_insert(
            block_key,
            owner_hash,
            SharedString::from(node.as_markdown().to_string()),
            cx,
        );
        TextView::new(&block_state)
            .style(TextViewStyle::default().code_block(body_style))
            .code_block_actions(|_, _, _| div())
            .into_any_element()
    };

    let copy_button = if block.lang.eq_ignore_ascii_case("mermaid") {
        match crate::mermaid_view::try_render_mermaid_card(
            block_key,
            block.code.as_ref(),
            copy_button.into_any_element(),
            &build_source_body,
            window,
            cx,
        ) {
            Ok(mermaid_card) => return mermaid_card,
            Err(copy_btn) => copy_btn,
        }
    } else {
        copy_button.into_any_element()
    };

    let body = build_source_body(cx);

    let radius = theme.semantic_tokens().radius.md;
    div()
        .w_full()
        .min_w_0()
        .rounded(radius)
        .border_1()
        .border_color(theme.border)
        .bg(theme.muted)
        .overflow_hidden()
        .flex()
        .flex_col()
        .child(
            div()
                .h(px(32.))
                .pl(px(14.))
                .pr(px(8.))
                .flex()
                .items_center()
                .justify_between()
                .border_b_1()
                .border_color(theme.border.opacity(0.6))
                .child(
                    div()
                        .font_family(theme.font_family.clone())
                        .text_size(theme.font_size * 0.86)
                        .text_color(theme.muted_foreground)
                        .child(block.lang.clone()),
                )
                .child(copy_button),
        )
        .child(div().w_full().min_w_0().child(body))
        .into_any_element()
}

/// Repair CommonMark `**bold**` / `***bold italic***` runs that fail flanking
/// rules when CJK/word characters directly touch punctuation at boundaries (e.g.
/// `这是**（推荐）**方案`, `**已暂停：**每天`, `` 调用**`Compact`**小芯片 ``),
/// and escape unescaped currency `$` in prose blocks that also contain inline
/// Markdown delimiters so `gpui-base`'s always-on `math_text` parser does not
/// swallow closing `**` across dollar signs (e.g. `**$10 / $15 / $20** (年付 $8)`).
///
/// Code blocks, display math blocks (`$$...$$`), inline code, raw HTML, and
/// link/image URLs are left untouched.
pub(crate) fn normalize_markdown_bold(text: &str) -> std::borrow::Cow<'_, str> {
    use markdown::{ParseOptions, mdast::Node, to_mdast};
    use std::sync::LazyLock;

    if !text.contains("**") && !text.contains('$') {
        return text.into();
    }

    static UNICODE_PUNCT: LazyLock<regex::Regex> =
        LazyLock::new(|| regex::Regex::new(r"^[\p{P}\p{S}]$").unwrap());

    fn is_markdown_punctuation(c: char) -> bool {
        if c.is_ascii() {
            c.is_ascii_punctuation()
        } else {
            let mut buf = [0u8; 4];
            UNICODE_PUNCT.is_match(c.encode_utf8(&mut buf))
        }
    }

    fn is_word_char(c: char) -> bool {
        !c.is_whitespace() && !is_markdown_punctuation(c)
    }

    fn collect_protected(node: &Node, text: &str, out: &mut Vec<(usize, usize)>) {
        match node {
            Node::InlineCode(n) => {
                if let Some(pos) = &n.position {
                    out.push((pos.start.offset, pos.end.offset));
                }
            }
            Node::Html(n) => {
                if let Some(pos) = &n.position {
                    out.push((pos.start.offset, pos.end.offset));
                }
            }
            Node::Image(n) => {
                if let Some(pos) = &n.position {
                    out.push((pos.start.offset, pos.end.offset));
                }
            }
            Node::ImageReference(n) => {
                if let Some(pos) = &n.position {
                    out.push((pos.start.offset, pos.end.offset));
                }
            }
            Node::Link(n) => {
                if let Some(pos) = &n.position {
                    let slice = text.get(pos.start.offset..pos.end.offset).unwrap_or("");
                    if !slice.starts_with('[') {
                        // Autolink (`<url>` or GFM bare URL): protect the entire URL.
                        out.push((pos.start.offset, pos.end.offset));
                        return;
                    }
                    for child in &n.children {
                        collect_protected(child, text, out);
                    }
                    let tail_start = n
                        .children
                        .last()
                        .and_then(|c| c.position())
                        .map(|p| p.end.offset)
                        .unwrap_or(pos.start.offset);
                    if tail_start < pos.end.offset {
                        out.push((tail_start, pos.end.offset));
                    }
                }
            }
            Node::LinkReference(n) => {
                if let Some(pos) = &n.position {
                    for child in &n.children {
                        collect_protected(child, text, out);
                    }
                    let tail_start = n
                        .children
                        .last()
                        .and_then(|c| c.position())
                        .map(|p| p.end.offset)
                        .unwrap_or(pos.start.offset);
                    if tail_start < pos.end.offset {
                        out.push((tail_start, pos.end.offset));
                    }
                }
            }
            _ => {
                if let Some(children) = node.children() {
                    for child in children {
                        collect_protected(child, text, out);
                    }
                }
            }
        }
    }

    #[derive(Clone, Copy)]
    struct StarRun {
        start: usize,
        end: usize,
        len: usize,
        can_open: bool,
        can_close: bool,
        needs_space_before_open: bool,
        needs_space_after_close: bool,
    }

    fn scan_block(
        text: &str,
        block_start: usize,
        block_end: usize,
        protected: &[(usize, usize)],
        insertions: &mut Vec<(usize, char)>,
    ) {
        let bytes = text.as_bytes();
        let mut i = block_start;
        let mut prot_ix = 0;
        let mut open: Option<StarRun> = None;
        let mut dollar_offsets: Vec<usize> = Vec::new();
        let mut has_inline_markup = false;

        while i < block_end {
            while prot_ix < protected.len() && protected[prot_ix].1 <= i {
                prot_ix += 1;
            }
            if let Some(&(p_start, p_end)) = protected.get(prot_ix)
                && i >= p_start
                && i < p_end
            {
                i = p_end;
                continue;
            }
            let b = bytes[i];
            if b == b'$' {
                let backslashes = bytes[block_start..i]
                    .iter()
                    .rev()
                    .take_while(|&&ch| ch == b'\\')
                    .count();
                if backslashes % 2 == 0 {
                    dollar_offsets.push(i);
                }
                i += 1;
                continue;
            }
            if matches!(b, b'*' | b'_' | b'~' | b'[' | b'<') {
                has_inline_markup = true;
            }
            if b != b'*' {
                i += 1;
                continue;
            }
            let run_start = i;
            let limit = protected
                .get(prot_ix)
                .map_or(block_end, |&(p_start, _)| p_start.min(block_end));
            while i < limit && bytes[i] == b'*' {
                i += 1;
            }
            let run_end = i;
            let run_len = run_end - run_start;
            if run_len != 2 && run_len != 3 {
                continue;
            }
            let backslashes = bytes[block_start..run_start]
                .iter()
                .rev()
                .take_while(|&&ch| ch == b'\\')
                .count();
            if backslashes % 2 == 1 {
                continue;
            }

            let prev_char = text[block_start..run_start].chars().next_back();
            let next_char = text[run_end..block_end].chars().next();
            let run = StarRun {
                start: run_start,
                end: run_end,
                len: run_len,
                can_open: next_char.is_some_and(|c| !c.is_whitespace()),
                can_close: prev_char.is_some_and(|c| !c.is_whitespace()),
                needs_space_before_open: prev_char.is_some_and(is_word_char)
                    && next_char.is_some_and(is_markdown_punctuation),
                needs_space_after_close: prev_char.is_some_and(is_markdown_punctuation)
                    && next_char.is_some_and(is_word_char),
            };

            if let Some(opener) = open {
                if run.can_close && opener.len == run.len {
                    if opener.needs_space_before_open {
                        insertions.push((opener.start, ' '));
                    }
                    if run.needs_space_after_close {
                        insertions.push((run.end, ' '));
                    }
                    open = None;
                } else if run.can_open {
                    open = Some(run);
                }
            } else if run.can_open {
                open = Some(run);
            }
        }

        // Prevent `gpui-base`'s always-on `math_text` parser from pairing currency
        // `$` signs across inline markup delimiters (e.g. `**$10 / $15 / $20** (年付 $8)`).
        if has_inline_markup && dollar_offsets.len() >= 2 {
            for pos in dollar_offsets {
                insertions.push((pos, '\\'));
            }
        }
    }

    fn walk(node: &Node, text: &str, insertions: &mut Vec<(usize, char)>) {
        match node {
            Node::Paragraph(_) | Node::Heading(_) | Node::TableCell(_) => {
                let Some(pos) = node.position() else {
                    return;
                };
                let start = pos.start.offset.min(text.len());
                let end = pos.end.offset.min(text.len());
                if start >= end {
                    return;
                }
                let slice = &text[start..end];
                if !slice.contains("**") && !slice.contains('$') {
                    return;
                }
                let mut protected = Vec::new();
                if let Some(children) = node.children() {
                    for child in children {
                        collect_protected(child, text, &mut protected);
                    }
                }
                protected.sort_unstable();
                let mut merged: Vec<(usize, usize)> = Vec::with_capacity(protected.len());
                for (s, e) in protected {
                    if let Some(last) = merged.last_mut()
                        && s <= last.1
                    {
                        last.1 = last.1.max(e);
                    } else {
                        merged.push((s, e));
                    }
                }
                scan_block(text, start, end, &merged, insertions);
            }
            Node::Code(_) | Node::Html(_) | Node::Definition(_) | Node::Math(_) => {}
            _ => {
                if let Some(children) = node.children() {
                    for child in children {
                        walk(child, text, insertions);
                    }
                }
            }
        }
    }

    let mut parse_opts = ParseOptions::gfm();
    // Preserve standalone `$$ ... $$` display math blocks as `Node::Math` so they stay untouched.
    parse_opts.constructs.math_flow = true;
    let Ok(root) = to_mdast(text, &parse_opts) else {
        return text.into();
    };
    let mut insertions = Vec::new();
    walk(&root, text, &mut insertions);
    if insertions.is_empty() {
        return text.into();
    }
    insertions.sort_unstable();
    insertions.dedup();

    let mut normalized = String::with_capacity(text.len() + insertions.len());
    let mut start = 0;
    for (end, ch) in insertions {
        normalized.push_str(&text[start..end]);
        normalized.push(ch);
        start = end;
    }
    normalized.push_str(&text[start..]);
    normalized.into()
}

/// Cached wrapper around [`normalize_markdown_bold`] so repeated renders
/// during scrolling do not re-parse unchanged messages with `markdown::to_mdast`.
pub(crate) fn normalize_markdown_bold_cached(text: SharedString) -> SharedString {
    if !text.contains("**") && !text.contains('$') {
        return text;
    }

    const MAX_ENTRIES: usize = 512;
    struct BoldCache {
        entries: HashMap<u64, (SharedString, SharedString)>,
        order: VecDeque<u64>,
    }

    thread_local! {
        static CACHE: RefCell<BoldCache> = RefCell::new(BoldCache {
            entries: HashMap::new(),
            order: VecDeque::new(),
        });
    }

    let mut hasher = DefaultHasher::new();
    text.len().hash(&mut hasher);
    text.as_str().hash(&mut hasher);
    let key = hasher.finish();

    let hit = CACHE.with(|cache| {
        let cache = cache.borrow();
        cache
            .entries
            .get(&key)
            .filter(|(raw, _)| raw.as_str() == text.as_str())
            .map(|(_, normalized)| normalized.clone())
    });
    if let Some(normalized) = hit {
        return normalized;
    }

    let normalized = match normalize_markdown_bold(text.as_ref()) {
        std::borrow::Cow::Borrowed(_) => text.clone(),
        std::borrow::Cow::Owned(out) => SharedString::from(out),
    };

    CACHE.with(|cache| {
        let mut cache = cache.borrow_mut();
        if cache.entries.insert(key, (text, normalized.clone())).is_none() {
            cache.order.push_back(key);
            while cache.entries.len() > MAX_ENTRIES {
                if let Some(oldest) = cache.order.pop_front() {
                    if oldest != key {
                        cache.entries.remove(&oldest);
                    }
                } else {
                    break;
                }
            }
        }
    });

    normalized
}

fn configure_markdown_view(view: TextView, owner_hash: u64, cx: &App) -> TextView {
    let font_size = cx.theme().font_size;
    let text_style = StyleRefinement::default().text_size(size::TEXT);
    view.style(
        TextViewStyle::default()
            .heading_font_size(move |_, _| font_size)
            .code_block(text_style.clone())
            .table_cell(text_style.clone()),
    )
    .inline_code_style(text_style)
    .markdown_block_parser(|node, _| {
        let markdown::mdast::Node::Code(code) = node else {
            return None;
        };
        let lang = code
            .lang
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("text");
        let fenced = fenced_markdown(code.lang.as_deref(), &code.value);
        Some(
            MarkdownNode::new(
                CODE_BLOCK_NODE,
                MarkdownCodeBlock {
                    lang: SharedString::from(lang.to_string()),
                    code: SharedString::from(code.value.clone()),
                },
            )
            .text(code.value.clone())
            .markdown(fenced),
        )
    })
    .markdown_block_renderer(CODE_BLOCK_NODE, move |node, window, cx| {
        render_code_block_card(owner_hash, node, window, cx)
    })
    .on_link_click(|url, _, _, cx| open_link(url, cx))
}

pub fn markdown(id: impl Into<ElementId>, text: impl Into<SharedString>, cx: &App) -> TextView {
    let id: ElementId = id.into();
    let owner_hash = element_id_hash(&id);
    let text = normalize_markdown_bold_cached(text.into());
    configure_markdown_view(TextView::markdown(id, text), owner_hash, cx)
}

/// Render a persistent [`TextViewState`] with CodeAny's markdown styling and
/// code-block cards.
pub(crate) fn markdown_with_state(state: &Entity<TextViewState>, cx: &App) -> TextView {
    let owner_hash = state.entity_id().as_u64();
    configure_markdown_view(TextView::new(state), owner_hash, cx)
}

/// Open a link from an answer. Agents often link files by path
/// (`/Users/me/out/cat.png`, `~/notes.md`, `file:///…`, `src/main.rs:12`);
/// those open in their default app, as the system cannot open them as URLs.
pub fn open_link(url: &str, cx: &mut App) {
    open_link_from(url, None, cx);
}

pub(crate) fn open_link_from(url: &str, workspace: Option<&std::path::Path>, cx: &mut App) {
    match local_path(url, workspace) {
        Some(path) => cx.open_with_system(&path),
        None => cx.open_url(url),
    }
}

/// A file link extracted from Markdown or clicked by the user.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ResolvedFileLink {
    pub path: std::path::PathBuf,
    /// True when the link carried a line or fragment anchor (`:12`, `:12:5`, `#L12`),
    /// which usually indicates an inline code citation rather than a deliverable file.
    pub has_line_anchor: bool,
}

/// Strip trailing `:line`, `:line:col`, or `#...` anchors from a path string.
fn strip_position_anchor(raw: &str) -> (&str, bool) {
    let mut trimmed = raw;
    let mut anchored = false;
    if let Some((head, tail)) = trimmed.split_once('#')
        && !head.is_empty()
        && !tail.is_empty()
    {
        trimmed = head;
        anchored = true;
    }
    for _ in 0..2 {
        match trimmed.rsplit_once(':') {
            Some((head, tail)) if !head.is_empty() && !tail.is_empty() && tail.chars().all(|c| c.is_ascii_digit()) => {
                trimmed = head;
                anchored = true;
            }
            _ => break,
        }
    }
    (trimmed, anchored)
}

/// Resolve a Markdown link URL to a previewable file path (local or on a remote device).
///
/// For local workspaces (`remote == false`), the target must exist on disk as a regular file.
/// For remote workspaces (`remote == true`), existence cannot be probed synchronously, so we
/// accept `file://` URLs, absolute paths, or workspace-relative paths that look like files.
pub(crate) fn resolve_file_link(
    url: &str,
    workspace: Option<&std::path::Path>,
    remote: bool,
) -> Option<ResolvedFileLink> {
    use std::path::PathBuf;
    let trimmed = url.trim();
    if trimmed.is_empty() || trimmed.starts_with('#') {
        return None;
    }

    let (mut path, mut has_line_anchor) = if trimmed.starts_with("file://") {
        let parsed = url::Url::parse(trimmed).ok()?;
        let anchored = parsed.fragment().is_some();
        let file_path = parsed.to_file_path().ok()?;
        let file_path = if remote {
            // `file:///D:/code/demo/index.html` parses to `/D:/code/demo/index.html` on Unix;
            // normalize it back to a Windows path when targeting a remote device.
            let s = file_path.to_string_lossy();
            let bytes = s.as_bytes();
            if bytes.len() >= 4
                && bytes[0] == b'/'
                && bytes[1].is_ascii_alphabetic()
                && bytes[2] == b':'
                && bytes[3] == b'/'
            {
                PathBuf::from(s[1..].replace('/', "\\"))
            } else {
                file_path
            }
        } else {
            file_path
        };
        (file_path, anchored)
    } else {
        // Reject explicit non-file URL schemes (https://, mailto:, tel:, etc.),
        // without mistaking `Cargo.toml:12:5` for a URI scheme.
        let lower = trimmed.to_ascii_lowercase();
        if trimmed.contains("://")
            || lower.starts_with("mailto:")
            || lower.starts_with("tel:")
            || lower.starts_with("data:")
            || lower.starts_with("javascript:")
            || lower.starts_with("about:")
        {
            return None;
        }
        let decoded = percent_decode(trimmed);
        let (clean, anchored) = strip_position_anchor(&decoded);
        let path = if !remote {
            match clean.strip_prefix("~/") {
                Some(rest) => PathBuf::from(std::env::var_os("HOME")?).join(rest),
                None => PathBuf::from(clean),
            }
        } else {
            PathBuf::from(clean)
        };
        (path, anchored)
    };

    if !crate::paths::is_any_absolute(&path) {
        let base = workspace?;
        path = crate::paths::remote_join(base, &path.to_string_lossy());
    }

    if !remote {
        if path.is_file() {
            return Some(ResolvedFileLink { path, has_line_anchor });
        }
        // Retry after stripping `:line` / `#L...` on `file://` paths if the literal name didn't exist.
        let text = path.to_string_lossy();
        let (clean, anchored) = strip_position_anchor(&text);
        if anchored {
            has_line_anchor = true;
            let stripped = PathBuf::from(clean);
            if stripped.is_file() {
                return Some(ResolvedFileLink {
                    path: stripped,
                    has_line_anchor,
                });
            }
        }
        return None;
    }

    // Remote file: require it to look like a file (extension or well-known extensionless file).
    let text = path.to_string_lossy();
    let (clean, anchored) = strip_position_anchor(&text);
    if anchored {
        has_line_anchor = true;
        path = PathBuf::from(clean);
    }
    if looks_like_file_path(&path) {
        Some(ResolvedFileLink { path, has_line_anchor })
    } else {
        None
    }
}

fn looks_like_file_path(path: &std::path::Path) -> bool {
    let raw = path.to_string_lossy();
    if raw.ends_with('/') || raw.ends_with('\\') {
        return false;
    }
    let Some(name) = crate::paths::remote_file_name(path) else {
        return false;
    };
    if name.is_empty() {
        return false;
    }
    if crate::paths::remote_extension(path).is_some_and(|e| !e.is_empty() && e.len() <= 12) {
        return true;
    }
    matches!(
        name.to_ascii_lowercase().as_str(),
        "makefile" | "dockerfile" | "readme" | "license" | "changelog" | "justfile" | "procfile"
    )
}

/// The existing local file or folder a link points to, if it is one.
pub(crate) fn local_path(url: &str, workspace: Option<&std::path::Path>) -> Option<std::path::PathBuf> {
    use std::path::PathBuf;
    let mut path = if url.starts_with("file://") {
        url::Url::parse(url).ok()?.to_file_path().ok()?
    } else {
        let raw = percent_decode(url);
        let path = match raw.strip_prefix("~/") {
            Some(rest) => PathBuf::from(std::env::var_os("HOME")?).join(rest),
            None => PathBuf::from(&raw),
        };
        if !path.is_absolute() && url::Url::parse(url).is_ok() {
            return None;
        }
        path
    };
    if !path.is_absolute() {
        path = workspace?.join(path);
    }
    if path.exists() {
        return Some(path);
    }
    // `file.rs:12`, `file.rs:12:5`, or `file.rs#L12`: the file, without the position.
    let text = path.to_string_lossy();
    let (trimmed, _) = strip_position_anchor(&text);
    let path = PathBuf::from(trimmed);
    path.exists().then_some(path)
}

fn percent_decode(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let Ok(byte) = u8::from_str_radix(&text[i + 1..i + 3], 16)
        {
            out.push(byte);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

#[cfg(test)]
mod link_tests {
    use super::{local_path, percent_decode, resolve_file_link};
    use std::path::Path;

    #[test]
    fn finds_local_files_behind_links() {
        let manifest = Path::new(env!("CARGO_MANIFEST_DIR"));
        let cargo = manifest.join("Cargo.toml");
        let cargo_url = url::Url::from_file_path(&cargo).unwrap();
        assert_eq!(local_path(cargo.to_str().unwrap(), None).unwrap(), cargo);
        assert_eq!(local_path(&format!("{}:12:5", cargo.display()), None).unwrap(), cargo);
        assert_eq!(local_path(cargo_url.as_str(), None).unwrap(), cargo);
        assert_eq!(local_path("Cargo.toml", Some(manifest)).unwrap(), cargo);
        assert!(local_path("https://example.com/a.png", Some(manifest)).is_none());
        assert!(local_path("/no/such/file.png", None).is_none());
        assert!(local_path("relative/file.md", None).is_none());
        assert_eq!(percent_decode("%E7%8C%AB.png"), "猫.png");
    }

    #[test]
    fn resolves_local_and_remote_file_links_with_anchors() {
        let manifest = Path::new(env!("CARGO_MANIFEST_DIR"));
        let cargo = manifest.join("Cargo.toml");

        let plain = resolve_file_link("Cargo.toml", Some(manifest), false).unwrap();
        assert_eq!(plain.path, cargo);
        assert!(!plain.has_line_anchor);

        let line = resolve_file_link("Cargo.toml:12:5", Some(manifest), false).unwrap();
        assert_eq!(line.path, cargo);
        assert!(line.has_line_anchor);

        let hash = resolve_file_link("Cargo.toml#L10-L20", Some(manifest), false).unwrap();
        assert_eq!(hash.path, cargo);
        assert!(hash.has_line_anchor);

        // Directories are not file cards.
        assert!(resolve_file_link("src", Some(manifest), false).is_none());

        // Remote paths do not check local disk.
        let remote = resolve_file_link(
            "docs/outline.md",
            Some(Path::new("/Users/remote/project")),
            true,
        )
        .unwrap();
        assert_eq!(remote.path, Path::new("/Users/remote/project/docs/outline.md"));
        assert!(!remote.has_line_anchor);

        // Remote Windows absolute, file://, and relative paths on a Unix host.
        let win_abs = resolve_file_link(
            r"D:\code\demo\index.html",
            Some(Path::new(r"D:\code\demo")),
            true,
        )
        .unwrap();
        assert_eq!(win_abs.path, Path::new(r"D:\code\demo\index.html"));
        assert!(!win_abs.has_line_anchor);

        let win_rel = resolve_file_link(
            "sub/index.html",
            Some(Path::new(r"D:\code\demo")),
            true,
        )
        .unwrap();
        assert_eq!(win_rel.path, Path::new(r"D:\code\demo\sub\index.html"));

        let win_url = resolve_file_link(
            "file:///D:/code/demo/index.html",
            Some(Path::new(r"D:\code\demo")),
            true,
        )
        .unwrap();
        assert_eq!(win_url.path, Path::new(r"D:\code\demo\index.html"));

        assert!(resolve_file_link("https://example.com/a.md", Some(manifest), true).is_none());
        assert!(resolve_file_link("#section", Some(manifest), true).is_none());
    }
}

/// Lucide's icons drawn with a lighter stroke, closer to the system's.
pub struct Assets;

impl AssetSource for Assets {
    fn load(&self, path: &str) -> Result<Option<std::borrow::Cow<'static, [u8]>>> {
        let data = gpui_kit::assets::AllAssets.load(path)?;
        if !path.ends_with(".svg") {
            return Ok(data);
        }
        Ok(data.map(|svg| match std::str::from_utf8(&svg) {
            Ok(text) if text.contains("stroke-width=\"2\"") => {
                text.replace("stroke-width=\"2\"", "stroke-width=\"1.75\"").into_bytes().into()
            }
            _ => svg,
        }))
    }

    fn list(&self, path: &str) -> Result<Vec<SharedString>> {
        gpui_kit::assets::AllAssets.list(path)
    }
}

/// The chosen theme: `"system"` or a [`themes::THEMES`] id.
pub struct ThemeChoice(pub String);

impl Global for ThemeChoice {}

/// The terminal's ANSI colors under the current theme, when it sets them.
static ANSI: RwLock<Option<[(u8, u8, u8); 16]>> = RwLock::new(None);

/// ANSI color `index` (0..16) as the current theme defines it.
pub fn ansi(index: usize) -> Option<(u8, u8, u8)> {
    ANSI.read().ok()?.as_ref()?.get(index).copied()
}

pub fn choice(cx: &App) -> String {
    cx.try_global::<ThemeChoice>()
        .map(|c| c.0.clone())
        .unwrap_or_else(|| "system".into())
}

/// Switch the theme new workspaces start with, and repaint.
pub fn set_choice(id: String, window: &mut Window, cx: &mut App) {
    cx.set_global(ThemeChoice(id));
    apply(window, cx);
    changed(cx);
}

fn color(text: &str) -> Hsla {
    let (r, g, b, a) = parse_color(text).unwrap_or((0., 0., 0., 1.));
    Rgba { r, g, b, a }.into()
}

fn hex(value: u32) -> Hsla {
    rgb(value).into()
}

fn hexa(value: u32) -> Hsla {
    rgba(value).into()
}

/// The dim layer behind modal dialogs, strong enough to set them apart.
fn overlay(dark: bool) -> Hsla {
    if dark { hexa(0x00000099) } else { hexa(0x00000059) }
}

/// Apply the app's theme (what new workspaces start with) on top of the
/// component library's defaults; a window puts its own in place as it draws.
pub fn apply(window: &mut Window, cx: &mut App) {
    apply_choice(&choice(cx), window, cx);
    DRAWN.with(|d| *d.borrow_mut() = None);
}

/// Apply theme `choice`: `"system"` or a [`themes::THEMES`] id.
fn apply_choice(choice: &str, window: &mut Window, cx: &mut App) {
    if let Some(palette) = themes::find(choice) {
        apply_palette(palette, window, cx);
        return;
    }
    *ANSI.write().unwrap() = None;
    Theme::sync_system_appearance(Some(window), cx);
    let dark = Theme::global(cx).is_dark();
    let typography = typography(cx);

    Theme::update(cx, |theme| {
        theme.overlay = overlay(dark);
        apply_typography(&typography, theme);
        theme.radius = px(8.);
        theme.radius_lg = px(12.);

        if dark {
            theme.background = hex(0x18181b);
            theme.foreground = hex(0xececee);
            theme.sidebar = hex(0x121214);
            theme.sidebar_foreground = hex(0xececee);
            theme.sidebar_border = hex(0x232327);
            theme.border = hex(0x2a2a2f);
            theme.input = hex(0x2f2f35);
            theme.muted = hex(0x202024);
            theme.muted_foreground = hex(0x8b8b94);
            theme.secondary = hex(0x242428);
            theme.secondary_hover = hex(0x2c2c31);
            theme.secondary_active = hex(0x323238);
            theme.popover = hex(0x1f1f23);
            theme.list_hover = hexa(0xffffff0c);
            theme.list_active = hexa(0xffffff14);
            theme.list_active_border = hexa(0x00000000);
            theme.accent = hexa(0xffffff10);
            theme.primary = hex(0x7c83ff);
            theme.primary_hover = hex(0x8c92ff);
            theme.primary_active = hex(0x6c73f0);
            theme.primary_foreground = hex(0xffffff);
            theme.ring = hexa(0x7c83ff99);
            theme.selection = hexa(0x7c83ff40);
            theme.caret = hex(0xc7c9ff);
            theme.link = hex(0x9ea4ff);
            theme.title_bar = hex(0x18181b);
            theme.title_bar_border = hex(0x232327);
            theme.status_bar = hex(0x121214);
            theme.tab_bar = hex(0x121214);
            theme.tab = hex(0x121214);
            theme.tab_active = hex(0x18181b);
            theme.success = hex(0x4ade80);
            theme.warning = hex(0xfbbf24);
            theme.danger = hex(0xf87171);
            theme.scrollbar_thumb = hexa(0xffffff26);
            theme.scrollbar_thumb_hover = hexa(0xffffff40);
        } else {
            theme.background = hex(0xffffff);
            theme.foreground = hex(0x1c1c1f);
            theme.sidebar = hex(0xebebee);
            theme.sidebar_foreground = hex(0x1c1c1f);
            theme.sidebar_border = hex(0xebebee);
            theme.border = hex(0xe7e7ea);
            theme.input = hex(0xdedee3);
            theme.muted = hex(0xf4f4f5);
            theme.muted_foreground = hex(0x86868f);
            theme.secondary = hex(0xf2f2f4);
            theme.secondary_hover = hex(0xeaeaed);
            theme.secondary_active = hex(0xe2e2e6);
            theme.popover = hex(0xffffff);
            theme.list_hover = hexa(0x0000000a);
            theme.list_active = hexa(0x00000010);
            theme.list_active_border = hexa(0x00000000);
            theme.accent = hexa(0x0000000a);
            theme.primary = hex(0x6370f0);
            theme.primary_hover = hex(0x5562e8);
            theme.primary_active = hex(0x4955d8);
            theme.primary_foreground = hex(0xffffff);
            theme.ring = hexa(0x6370f080);
            theme.selection = hexa(0x6370f033);
            theme.caret = hex(0x4955d8);
            theme.link = hex(0x4f5bd5);
            theme.title_bar = hex(0xffffff);
            theme.title_bar_border = hex(0xebebee);
            theme.status_bar = hex(0xf7f7f8);
            theme.tab_bar = hex(0xf7f7f8);
            theme.tab = hex(0xf7f7f8);
            theme.tab_active = hex(0xffffff);
            theme.success = hex(0x16a34a);
            theme.warning = hex(0xd97706);
            theme.danger = hex(0xdc2626);
            theme.scrollbar_thumb = hexa(0x00000026);
            theme.scrollbar_thumb_hover = hexa(0x00000040);
        }
    });
}

/// Map a Termany-style palette onto the component theme.
fn apply_palette(p: &Palette, window: &mut Window, cx: &mut App) {
    Theme::change(if p.dark { ThemeMode::Dark } else { ThemeMode::Light }, Some(window), cx);
    *ANSI.write().unwrap() = p.ansi.map(|ansi| {
        ansi.map(|c| {
            let (r, g, b, _) = parse_color(c).unwrap_or_default();
            ((r * 255.) as u8, (g * 255.) as u8, (b * 255.) as u8)
        })
    });

    let (bg, bg2, bg3) = (color(p.bg), color(p.bg2), color(p.bg3));
    let (fg, fg_dim, border) = (color(p.fg), color(p.fg_dim), color(p.border));
    let accent = color(p.accent);
    let sidebar = p.sidebar.map(color).unwrap_or(bg2);
    // Text on the accent: dark on light accents, white otherwise.
    let on_accent = if accent.l > 0.62 { hex(0x111111) } else { hex(0xffffff) };
    let typography = typography(cx);

    Theme::update(cx, |theme| {
        theme.overlay = overlay(p.dark);
        apply_typography(&typography, theme);
        theme.radius = px(8.);
        theme.radius_lg = px(12.);

        theme.background = bg;
        theme.foreground = fg;
        theme.sidebar = sidebar;
        theme.sidebar_foreground = fg;
        theme.sidebar_border = border;
        theme.border = border;
        theme.input = border;
        theme.muted = bg3;
        theme.muted_foreground = fg_dim;
        theme.secondary = bg3;
        theme.secondary_hover = fg.opacity(0.1);
        theme.secondary_active = fg.opacity(0.14);
        // Popovers float above the page: raised in dark themes, the page itself in light ones.
        theme.popover = if p.dark { bg2 } else { bg };
        theme.list_hover = fg.opacity(0.05);
        theme.list_active = fg.opacity(0.09);
        theme.list_active_border = gpui_kit::transparent_black();
        theme.accent = fg.opacity(0.07);
        theme.primary = accent;
        theme.primary_hover = accent.opacity(0.88);
        theme.primary_active = accent.opacity(0.78);
        theme.primary_foreground = on_accent;
        theme.ring = accent.opacity(0.6);
        theme.selection = color(p.accent_soft).opacity(0.6_f32.max(color(p.accent_soft).a));
        theme.caret = p.cursor.map(color).unwrap_or(accent);
        theme.link = accent;
        theme.title_bar = bg;
        theme.title_bar_border = border;
        theme.status_bar = sidebar;
        theme.tab_bar = sidebar;
        theme.tab = sidebar;
        theme.tab_active = bg;
        theme.scrollbar_thumb = fg.opacity(0.18);
        theme.scrollbar_thumb_hover = fg.opacity(0.3);
        if let Some(ansi) = p.ansi {
            theme.success = color(ansi[2]);
            theme.warning = color(ansi[3]);
            theme.danger = color(ansi[1]);
        }
    });
}

#[cfg(test)]
mod code_block_tests {
    use super::{fenced_markdown, normalize_markdown_bold};

    #[test]
    fn fences_grow_past_backticks_inside_code() {
        assert_eq!(fenced_markdown(Some("rust"), "let x = 1;"), "```rust\nlet x = 1;\n```");
        assert_eq!(fenced_markdown(None, "echo ```hi```"), "````\necho ```hi```\n````");
    }

    #[test]
    fn normalizes_cjk_bold_with_adjacent_punctuation_without_breaking_code() {
        use markdown::{ParseOptions, mdast::Node, to_mdast};

        fn collect_text_nodes(node: &Node, out: &mut Vec<String>) {
            match node {
                Node::Text(t) => out.push(t.value.clone()),
                Node::Code(_) | Node::InlineCode(_) => {}
                _ => {
                    if let Some(children) = node.children() {
                        for child in children {
                            collect_text_nodes(child, out);
                        }
                    }
                }
            }
        }

        fn count_strong(node: &Node) -> usize {
            let self_count = usize::from(matches!(node, Node::Strong(_)));
            self_count
                + node
                    .children()
                    .map(|kids| kids.iter().map(count_strong).sum())
                    .unwrap_or(0)
        }

        // Match `gpui-base`'s exact parse options (GFM + math_text + math_flow).
        let mut gpui_opts = ParseOptions::gfm();
        gpui_opts.constructs.math_text = true;
        gpui_opts.constructs.math_flow = true;

        for (source, expected_strongs) in [
            ("- **已暂停：**每天检查\n- **周一 09:00 可能有两个任务：**10 月 26 日创建", 2),
            ("这是**（推荐）**方案", 1),
            ("我看了**《设计文档》**里的**“自动归档”**和**99%**指标", 3),
            ("这是**（方案A）**和**（方案B）**区别", 2),
            ("调用**`Compact`**小芯片", 1),
            ("在**~/.codeany**目录下", 1),
            ("确认**自动归档（7天）**生效", 1),
            ("点击[**（这里）**查看](https://example.com/**raw**)", 1),
            ("**自动归档**(前面那版方案): 默认是 **7 天** 还是 **默认关闭**?", 3),
            ("这是***（重要）***提示", 1),
            ("月付**$10**，年付**$8**", 2),
            (
                "| 档位 | 月付价格 | 每月积分 |\n| --- | --- | --- |\n| **Starter** | **$10 / $15 / $20** (年付 $8 / $12 / $16) | **3,000 / 4,500 / 6,000** |\n| **Pro (推荐)** | **$25 / $50 / $75**(年付 $20 / $40 / $60) | **9,000 / 18,000 / 27,000** |",
                6,
            ),
        ] {
            let normalized = normalize_markdown_bold(source);
            let root = to_mdast(&normalized, &gpui_opts).expect("valid markdown");
            let mut texts = Vec::new();
            collect_text_nodes(&root, &mut texts);
            assert!(
                texts.iter().all(|t| !t.contains("**") && !t.contains(r"\$")),
                "leftover literal ** or \\$ in {source:?} -> {normalized:?}: {texts:?}"
            );
            assert_eq!(
                count_strong(&root),
                expected_strongs,
                "strong count mismatch for {source:?} -> {normalized:?}"
            );
        }

        // Code, escaped markers, link URLs, plain currency without markup, and display math stay untouched.
        for untouched in [
            "`**已暂停：**每天`",
            "`**$10 / $15**`",
            "```text\n**已暂停：**每天\n```",
            "```bash\necho $FOO **$BAR**\n```",
            r"\**已暂停：**每天",
            "**已暂停：** 每天",
            "**自动归档**(前面那版方案)",
            "https://example.com/**foo**bar",
            "https://example.com/$a/$b?x=*1*",
            "a ** b ** c",
            "300 积分 /$ (年付 375/$)",
            "$$\na * b = c\n$$",
        ] {
            assert_eq!(normalize_markdown_bold(untouched), untouched);
        }
    }

    #[test]
    fn normalize_markdown_bold_cached_returns_consistent_results() {
        let input = super::SharedString::from("这是**（推荐）**方案");
        let first = super::normalize_markdown_bold_cached(input.clone());
        let second = super::normalize_markdown_bold_cached(input);
        assert_eq!(first, second);
        assert_eq!(first.as_ref(), normalize_markdown_bold("这是**（推荐）**方案").as_ref());

        let plain = super::SharedString::from("没有加粗语法的普通文本");
        assert_eq!(super::normalize_markdown_bold_cached(plain.clone()), plain);
    }
}
