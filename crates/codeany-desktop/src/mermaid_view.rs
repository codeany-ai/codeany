//! Native GPUI renderer for fenced ```` ```mermaid ```` diagram blocks.
//!
//! Renders flowcharts, state diagrams, sequence diagrams, class diagrams, ER
//! diagrams, pie charts, mindmaps, and timelines using GPUI vector `canvas`
//! paths + native OS text shaping so CJK, Retina displays, light/dark themes,
//! and virtualized scrolling work seamlessly offline with zero WebView overhead.

use std::{
    cell::RefCell,
    collections::{HashMap, VecDeque, hash_map::DefaultHasher},
    hash::{Hash as _, Hasher as _},
    sync::Arc,
};

use codeany_core::mermaid::{
    ClassDiagram, EdgeArrowKind, EdgeLineStyle, ErDiagram, FlowchartDiagram, MermaidDiagram,
    MindmapDiagram, MindmapNode, NodeShape, PieDiagram, SeqArrowStyle, SeqItem, SeqNotePlacement,
    SequenceDiagram, TimelineDiagram, class_to_flowchart, er_to_flowchart, estimate_text_em,
    layout_flowchart, parse_mermaid,
};
use gpui_kit::assets::IconName;
use gpui_kit::component::{
    ActiveTheme as _, Icon, Sizable as _, Theme,
    button::{Button, ButtonVariants as _},
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

use crate::i18n::t;

const PALETTE: &[u32] = &[
    0x3b82f6, 0x10b981, 0xf59e0b, 0x8b5cf6, 0xec4899, 0x06b6d4, 0xef4444, 0x84cc16,
];

#[derive(Default)]
struct MermaidToggleState {
    show_source: bool,
}

/// Cached parsed Mermaid diagram so 120fps chat scrolling does not re-parse.
fn parse_mermaid_cached(code: &str) -> Option<Arc<MermaidDiagram>> {
    const MAX_ENTRIES: usize = 256;
    struct Cache {
        entries: HashMap<u64, (String, Option<Arc<MermaidDiagram>>)>,
        order: VecDeque<u64>,
    }
    thread_local! {
        static CACHE: RefCell<Cache> = RefCell::new(Cache {
            entries: HashMap::new(),
            order: VecDeque::new(),
        });
    }

    let mut hasher = DefaultHasher::new();
    code.len().hash(&mut hasher);
    code.hash(&mut hasher);
    let key = hasher.finish();

    let hit = CACHE.with(|c| {
        let c = c.borrow();
        c.entries
            .get(&key)
            .filter(|(raw, _)| raw == code)
            .map(|(_, parsed)| parsed.clone())
    });
    if let Some(res) = hit {
        return res;
    }

    let parsed = parse_mermaid(code).map(Arc::new);
    CACHE.with(|c| {
        let mut c = c.borrow_mut();
        if c.entries.insert(key, (code.to_string(), parsed.clone())).is_none() {
            c.order.push_back(key);
            while c.entries.len() > MAX_ENTRIES {
                if let Some(old) = c.order.pop_front() {
                    if old != key {
                        c.entries.remove(&old);
                    }
                } else {
                    break;
                }
            }
        }
    });
    parsed
}

/// Attempt to render a ` ```mermaid ` code block as an interactive Diagram/Source card.
/// Returns `Err(copy_button)` if the block is incomplete or not a supported Mermaid
/// diagram so callers fall back cleanly to the standard code block card.
pub(crate) fn try_render_mermaid_card(
    block_key: u64,
    code: &str,
    copy_button: AnyElement,
    source_body: impl FnOnce(&mut App) -> AnyElement,
    window: &mut Window,
    cx: &mut App,
) -> Result<AnyElement, AnyElement> {
    let Some(diagram) = parse_mermaid_cached(code) else {
        return Err(copy_button);
    };
    let theme = cx.theme().clone();
    let toggle_state = window.use_keyed_state(
        ("mermaid-view-mode", block_key),
        cx,
        |_, _| MermaidToggleState::default(),
    );
    let show_source = toggle_state.read(cx).show_source;

    let kind_icon = match diagram.as_ref() {
        MermaidDiagram::Pie(_) => IconName::ChartPie,
        MermaidDiagram::Sequence(_) | MermaidDiagram::Class(_) | MermaidDiagram::Er(_) => {
            IconName::Layers
        }
        _ => IconName::GitBranch,
    };
    let kind_label = diagram.kind_label();

    let toggle_button = {
        let toggle_state = toggle_state.clone();
        div()
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .child(
                Button::new(("mermaid-toggle-mode", block_key))
                    .ghost()
                    .xsmall()
                    .h(px(24.))
                    .px(px(7.))
                    .text_color(theme.muted_foreground)
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(4.))
                            .text_size(theme.font_size * 0.82)
                            .child(
                                Icon::new(if show_source {
                                    kind_icon
                                } else {
                                    IconName::Code
                                })
                                .size(px(13.)),
                            )
                            .child(if show_source {
                                t("Preview")
                            } else {
                                t("Source")
                            }),
                    )
                    .on_click(move |_, _, cx| {
                        cx.stop_propagation();
                        toggle_state.update(cx, |st, cx| {
                            st.show_source = !st.show_source;
                            cx.notify();
                        });
                    }),
            )
    };

    let body: AnyElement = if show_source {
        div()
            .w_full()
            .min_w_0()
            .bg(theme.muted)
            .child(source_body(cx))
            .into_any_element()
    } else {
        let font_px = f32::from(theme.font_size * 0.88).clamp(11.0, 15.0);
        let stage = match diagram.as_ref() {
            MermaidDiagram::Flowchart(flow) => {
                render_flowchart(block_key, flow, false, font_px, &theme)
            }
            MermaidDiagram::Sequence(seq) => render_sequence(block_key, seq, font_px, &theme),
            MermaidDiagram::Class(cls) => render_class_diagram(block_key, cls, font_px, &theme),
            MermaidDiagram::Er(er) => render_er_diagram(block_key, er, font_px, &theme),
            MermaidDiagram::Pie(pie) => render_pie(pie, font_px, &theme),
            MermaidDiagram::Mindmap(mm) => render_mindmap(block_key, mm, font_px, &theme),
            MermaidDiagram::Timeline(tl) => render_timeline(block_key, tl, font_px, &theme),
        };
        div()
            .w_full()
            .min_w_0()
            .bg(theme.background)
            .child(stage)
            .into_any_element()
    };

    let radius = theme.semantic_tokens().radius.md;
    Ok(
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
                    .pl(px(12.))
                    .pr(px(8.))
                    .flex()
                    .items_center()
                    .justify_between()
                    .border_b_1()
                    .border_color(theme.border.opacity(0.6))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(6.))
                            .font_family(theme.font_family.clone())
                            .text_size(theme.font_size * 0.86)
                            .text_color(theme.muted_foreground)
                            .child(Icon::new(kind_icon).size(px(13.)))
                            .child("mermaid")
                            .child(
                                div()
                                    .text_size(theme.font_size * 0.78)
                                    .text_color(theme.muted_foreground.opacity(0.75))
                                    .child(format!("· {kind_label}")),
                            ),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(2.))
                            .child(toggle_button)
                            .child(copy_button),
                    ),
            )
            .child(body)
            .into_any_element(),
    )
}

// -----------------------------------------------------------------------------
// Flowchart / State / Class / ER Renderer
// -----------------------------------------------------------------------------

fn render_class_diagram(
    block_key: u64,
    cls: &ClassDiagram,
    font_px: f32,
    theme: &Theme,
) -> AnyElement {
    let flow = class_to_flowchart(cls);
    render_flowchart(block_key, &flow, true, font_px, theme)
}

fn render_er_diagram(
    block_key: u64,
    er: &ErDiagram,
    font_px: f32,
    theme: &Theme,
) -> AnyElement {
    let flow = er_to_flowchart(er);
    render_flowchart(block_key, &flow, true, font_px, theme)
}

fn render_flowchart(
    block_key: u64,
    diagram: &FlowchartDiagram,
    compartment_cards: bool,
    font_px: f32,
    theme: &Theme,
) -> AnyElement {
    let layout = layout_flowchart(diagram, font_px);
    let dark = theme.is_dark();

    let node_bg_default = if dark {
        theme.secondary.opacity(0.72)
    } else {
        theme.primary.opacity(0.055)
    };
    let node_border_default = if dark {
        theme.border
    } else {
        theme.primary.opacity(0.28)
    };
    let edge_color = theme.muted_foreground.opacity(if dark { 0.78 } else { 0.68 });
    let thick_color = theme.primary.opacity(0.82);

    // Pre-collect edge paint descriptors for the vector canvas layer.
    let paint_edges: Vec<CanvasEdge> = layout
        .edges
        .iter()
        .map(|le| {
            let e = &diagram.edges[le.edge_index];
            CanvasEdge {
                points: le.points.clone(),
                dashed: e.line_style == EdgeLineStyle::Dashed,
                stroke_w: if e.line_style == EdgeLineStyle::Thick {
                    2.5
                } else {
                    1.6
                },
                color: if e.line_style == EdgeLineStyle::Thick {
                    thick_color
                } else {
                    edge_color
                },
                arrow: e.arrow,
                arrow_from: le.arrow_from,
                arrow_tip: le.arrow_tip,
                start_from: le.start_from,
                start_tip: le.start_tip,
            }
        })
        .collect();

    // Pre-collect special geometric node shapes (Diamond, Hexagon, Cylinder, Asymmetric)
    // to paint cleanly in the same vector canvas layer.
    let special_shapes: Vec<CanvasNodeShape> = layout
        .nodes
        .iter()
        .filter_map(|ln| {
            let node = &diagram.nodes[ln.index];
            let kind = match node.shape {
                NodeShape::Diamond => SpecialShapeKind::Diamond,
                NodeShape::Hexagon => SpecialShapeKind::Hexagon,
                NodeShape::Cylinder => SpecialShapeKind::Cylinder,
                NodeShape::Asymmetric => SpecialShapeKind::Asymmetric,
                _ => return None,
            };
            let fill = node
                .style
                .fill
                .map(|c| rgb(c).into())
                .unwrap_or(node_bg_default);
            let stroke = node
                .style
                .stroke
                .map(|c| rgb(c).into())
                .unwrap_or(node_border_default);
            Some(CanvasNodeShape {
                kind,
                x: ln.x,
                y: ln.y,
                w: ln.w,
                h: ln.h,
                fill,
                stroke,
            })
        })
        .collect();

    let vector_layer = canvas(
        |_, _, _| (),
        move |bounds, (), window, _| {
            let ox = f32::from(bounds.origin.x);
            let oy = f32::from(bounds.origin.y);

            // Paint special polygon/cylinder node shapes first.
            for sh in &special_shapes {
                paint_special_node_shape(ox, oy, sh, window);
            }

            // Paint edges and arrowheads.
            for edge in &paint_edges {
                let trim_end = matches!(edge.arrow, EdgeArrowKind::Arrow | EdgeArrowKind::Bidirectional);
                let trim_start = matches!(edge.arrow, EdgeArrowKind::Bidirectional);
                let stroke_pts = trim_polyline_ends(
                    &edge.points,
                    if trim_start { 4.5 } else { 0.0 },
                    if trim_end { 4.5 } else { 0.0 },
                );
                paint_polyline(ox, oy, &stroke_pts, edge.stroke_w, edge.dashed, edge.color, window);
                if let (Some(from), Some(tip)) = (edge.arrow_from, edge.arrow_tip) {
                    paint_edge_end(ox, oy, from, tip, edge.arrow, edge.color, window);
                }
                if let (Some(from), Some(tip)) = (edge.start_from, edge.start_tip) {
                    paint_arrowhead(ox, oy, from, tip, edge.color, window);
                }
            }
        },
    )
    .absolute()
    .inset_0()
    .size_full();

    let mut stage = div()
        .relative()
        .flex_none()
        .w(px(layout.width))
        .h(px(layout.height))
        .mx_auto();

    // Layer 0: Subgraph containers.
    for sg in &layout.subgraphs {
        let sg_data = &diagram.subgraphs[sg.index];
        stage = stage.child(
            div()
                .absolute()
                .left(px(sg.x))
                .top(px(sg.y))
                .w(px(sg.w))
                .h(px(sg.h))
                .rounded_lg()
                .border_1()
                .border_color(theme.border)
                .bg(theme.muted.opacity(if dark { 0.35 } else { 0.45 }))
                .child(
                    div()
                        .px(px(10.))
                        .pt(px(5.))
                        .text_size(px((font_px * 0.85).max(10.5)))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(theme.muted_foreground)
                        .child(sg_data.title.clone()),
                ),
        );
    }

    // Layer 1: Vector edges & special polygon shapes.
    stage = stage.child(vector_layer);

    // Layer 2: Native GPUI node boxes & text.
    for ln in &layout.nodes {
        let node = &diagram.nodes[ln.index];
        let el = render_flow_node(
            ln,
            node,
            compartment_cards,
            font_px,
            node_bg_default,
            node_border_default,
            theme,
        );
        stage = stage.child(el);
    }

    // Layer 3: Edge label pills.
    for le in &layout.edges {
        if let (Some((lx, ly)), Some(label)) = (le.label_pos, &diagram.edges[le.edge_index].label)
        {
            let lbl_font = (font_px * 0.82).max(10.5);
            let pill_w = (estimate_text_em(label) * lbl_font + 14.0).clamp(26.0, 180.0);
            let pill_h = (lbl_font * 1.45 + 4.0).max(18.0);
            stage = stage.child(
                div()
                    .absolute()
                    .left(px((lx - pill_w * 0.5).max(2.0)))
                    .top(px((ly - pill_h * 0.5).max(2.0)))
                    .w(px(pill_w))
                    .h(px(pill_h))
                    .rounded_md()
                    .border_1()
                    .border_color(theme.border.opacity(0.85))
                    .bg(theme.background)
                    .flex()
                    .items_center()
                    .justify_center()
                    .px(px(5.))
                    .text_size(px(lbl_font))
                    .text_color(theme.muted_foreground)
                    .overflow_hidden()
                    .whitespace_nowrap()
                    .child(label.clone()),
            );
        }
    }

    div()
        .id(("mermaid-flow-scroll", block_key))
        .w_full()
        .min_w_0()
        .h(px(layout.height + 24.0))
        .flex()
        .flex_row()
        .overflow_x_scroll()
        .px(px(10.))
        .py(px(12.))
        .child(stage)
        .into_any_element()
}

fn render_flow_node(
    ln: &codeany_core::mermaid::LayoutNode,
    node: &codeany_core::mermaid::FlowNode,
    compartment_cards: bool,
    font_px: f32,
    default_bg: Hsla,
    default_border: Hsla,
    theme: &Theme,
) -> AnyElement {
    if node.shape == NodeShape::StateStart {
        return div()
            .absolute()
            .left(px(ln.x + 2.0))
            .top(px(ln.y + 2.0))
            .size(px(18.))
            .rounded_full()
            .bg(theme.foreground)
            .into_any_element();
    }
    if node.shape == NodeShape::StateEnd {
        return div()
            .absolute()
            .left(px(ln.x + 1.0))
            .top(px(ln.y + 1.0))
            .size(px(20.))
            .rounded_full()
            .border_2()
            .border_color(theme.foreground)
            .flex()
            .items_center()
            .justify_center()
            .child(div().size(px(10.)).rounded_full().bg(theme.foreground))
            .into_any_element();
    }

    let custom_bg = node.style.fill.map(|c| Hsla::from(rgb(c)));
    let bg = custom_bg.unwrap_or(default_bg);
    let border = node
        .style
        .stroke
        .map(|c| Hsla::from(rgb(c)))
        .unwrap_or(default_border);
    let fg = node
        .style
        .text
        .map(|c| Hsla::from(rgb(c)))
        .or_else(|| custom_bg.map(contrasting_text_color))
        .unwrap_or(theme.foreground);
    let sub_fg = if custom_bg.is_some() {
        fg.opacity(0.82)
    } else {
        theme.muted_foreground
    };

    // Structured compartment card for Class / ER diagrams.
    if compartment_cards && ln.wrapped_lines.len() >= 2 {
        let mut header_ix = 0usize;
        let annotation = if ln.wrapped_lines[0].starts_with("<<")
            && ln.wrapped_lines[0].ends_with(">>")
            && ln.wrapped_lines.len() >= 2
        {
            header_ix = 1;
            Some(ln.wrapped_lines[0].clone())
        } else {
            None
        };
        let title = ln.wrapped_lines[header_ix].clone();
        let members = &ln.wrapped_lines[header_ix + 1..];

        let mut card = div()
            .absolute()
            .left(px(ln.x))
            .top(px(ln.y))
            .w(px(ln.w))
            .min_h(px(ln.h))
            .rounded_lg()
            .border_1()
            .border_color(border)
            .bg(theme.background)
            .overflow_hidden()
            .flex()
            .flex_col()
            .child(
                div()
                    .w_full()
                    .px(px(10.))
                    .py(px(6.))
                    .bg(bg)
                    .border_b_1()
                    .border_color(border.opacity(0.8))
                    .flex()
                    .flex_col()
                    .items_center()
                    .when_some(annotation, |col, ann| {
                        col.child(
                            div()
                                .text_size(px((font_px * 0.78).max(10.0)))
                                .text_color(sub_fg)
                                .child(ann),
                        )
                    })
                    .child(
                        div()
                            .text_size(px(font_px))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(fg)
                            .child(title),
                    ),
            );
        if !members.is_empty() {
            let mut body = div()
                .w_full()
                .px(px(10.))
                .py(px(5.))
                .flex()
                .flex_col()
                .gap(px(2.));
            for m in members {
                body = body.child(
                    div()
                        .text_size(px((font_px * 0.86).max(10.5)))
                        .text_color(theme.muted_foreground)
                        .child(m.clone()),
                );
            }
            card = card.child(body);
        }
        return card.into_any_element();
    }

    // Build centered multi-line label stack.
    let mut text_col = div()
        .w_full()
        .flex()
        .flex_col()
        .items_center()
        .justify_center()
        .gap(px(2.));

    let multi_line = ln.wrapped_lines.len() > 1;
    for (idx, line) in ln.wrapped_lines.iter().enumerate() {
        let is_sub = idx > 0
            && (line.starts_with('(')
                || line.starts_with('（')
                || (multi_line && ln.wrapped_lines[0].chars().next().is_some_and(|c| c.is_ascii_digit())));
        let line_el = div()
            .w_full()
            .text_center()
            .text_size(px(if is_sub {
                (font_px * 0.88).max(10.5)
            } else {
                font_px
            }))
            .line_height(relative(1.32))
            .font_weight(if multi_line && idx == 0 {
                FontWeight::MEDIUM
            } else {
                FontWeight::NORMAL
            })
            .text_color(if is_sub { sub_fg } else { fg })
            .child(line.clone());
        text_col = text_col.child(line_el);
    }

    // Canvas-painted polygon/cylinder shapes use a transparent text overlay.
    if matches!(
        node.shape,
        NodeShape::Diamond | NodeShape::Hexagon | NodeShape::Cylinder | NodeShape::Asymmetric
    ) {
        let pad_top = if node.shape == NodeShape::Cylinder {
            px(8.)
        } else {
            px(0.)
        };
        return div()
            .absolute()
            .left(px(ln.x))
            .top(px(ln.y))
            .w(px(ln.w))
            .h(px(ln.h))
            .px(px(14.))
            .pt(pad_top)
            .flex()
            .items_center()
            .justify_center()
            .child(text_col)
            .into_any_element();
    }

    let mut box_div = div()
        .absolute()
        .left(px(ln.x))
        .top(px(ln.y))
        .w(px(ln.w))
        .h(px(ln.h))
        .border_1()
        .border_color(border)
        .bg(bg)
        .px(px(12.))
        .py(px(6.))
        .flex()
        .items_center()
        .justify_center();

    box_div = match node.shape {
        NodeShape::Rounded => box_div.rounded(px(12.)),
        NodeShape::Stadium | NodeShape::Circle | NodeShape::DoubleCircle => box_div.rounded_full(),
        _ => box_div.rounded_lg(),
    };

    if node.shape == NodeShape::DoubleCircle {
        return box_div
            .p(px(3.))
            .child(
                div()
                    .size_full()
                    .rounded_full()
                    .border_1()
                    .border_color(border)
                    .px(px(8.))
                    .flex()
                    .items_center()
                    .justify_center()
                    .child(text_col),
            )
            .into_any_element();
    }

    if node.shape == NodeShape::Subroutine {
        return box_div
            .px(px(5.))
            .py(px(0.))
            .child(
                div()
                    .size_full()
                    .border_l_1()
                    .border_r_1()
                    .border_color(border)
                    .px(px(10.))
                    .py(px(6.))
                    .flex()
                    .items_center()
                    .justify_center()
                    .child(text_col),
            )
            .into_any_element();
    }

    box_div.child(text_col).into_any_element()
}

fn contrasting_text_color(bg: Hsla) -> Hsla {
    if bg.l > 0.56 {
        rgb(0x111827).into()
    } else {
        rgb(0xf9fafb).into()
    }
}

// -----------------------------------------------------------------------------
// Sequence Diagram Renderer
// -----------------------------------------------------------------------------

fn render_sequence(
    block_key: u64,
    seq: &SequenceDiagram,
    font_px: f32,
    theme: &Theme,
) -> AnyElement {
    let n = seq.participants.len();
    let dark = theme.is_dark();
    let pad_x = 24.0f32;
    let pad_y = 18.0f32;
    let head_h = 36.0f32;

    // Determine participant box widths and horizontal spacing.
    let box_w: Vec<f32> = seq
        .participants
        .iter()
        .map(|p| (estimate_text_em(&p.label) * font_px + 28.0).clamp(84.0, 180.0))
        .collect();
    let mut col_gap = vec![48.0f32; n.saturating_sub(1)];

    // Widen gaps if adjacent message labels are wide.
    for item in &seq.items {
        if let SeqItem::Message {
            from,
            to,
            label,
            number,
            ..
        } = item
            && from != to
        {
            let lo = (*from).min(*to);
            let hi = (*from).max(*to);
            let num_extra = if number.is_some() { 20.0 } else { 0.0 };
            let needed = estimate_text_em(label) * (font_px * 0.86) + 34.0 + num_extra;
            if hi == lo + 1 {
                let cur_span = (box_w[lo] + box_w[hi]) * 0.5 + col_gap[lo];
                if needed > cur_span {
                    col_gap[lo] = (col_gap[lo] + (needed - cur_span)).min(240.0);
                }
            }
        }
    }

    let mut cx_pos = vec![0.0f32; n];
    let mut cur_x = pad_x;
    for i in 0..n {
        if i > 0 {
            cur_x += col_gap[i - 1];
        }
        cx_pos[i] = cur_x + box_w[i] * 0.5;
        cur_x += box_w[i];
    }
    let mut total_w = cur_x + pad_x;

    // Assign Y coordinates to every sequence item and block frame.
    let mut cur_y = pad_y + head_h + 22.0;
    struct PositionedMsg {
        from: usize,
        to: usize,
        y: f32,
        label: String,
        style: SeqArrowStyle,
        number: Option<usize>,
    }
    struct PositionedNote {
        x: f32,
        y: f32,
        w: f32,
        h: f32,
        text: String,
    }
    struct BlockFrame {
        kind: String,
        label: String,
        y_top: f32,
        y_bottom: f32,
        dividers: Vec<(f32, String)>,
        depth: usize,
    }

    let mut msgs = Vec::new();
    let mut notes = Vec::new();
    let mut frames: Vec<BlockFrame> = Vec::new();
    let mut open_frames: Vec<usize> = Vec::new();

    for item in &seq.items {
        match item {
            SeqItem::Message {
                from,
                to,
                label,
                style,
                number,
            } => {
                let is_self = from == to;
                let lines = label.lines().count().max(1) as f32;
                let row_h = if is_self {
                    44.0 + (lines - 1.0) * 14.0
                } else {
                    36.0 + (lines - 1.0) * 14.0
                };
                msgs.push(PositionedMsg {
                    from: *from,
                    to: *to,
                    y: cur_y + 16.0,
                    label: label.clone(),
                    style: *style,
                    number: *number,
                });
                if is_self {
                    let right_edge = cx_pos[*from] + 46.0 + estimate_text_em(label) * (font_px * 0.84) + 20.0;
                    if right_edge > total_w {
                        total_w = right_edge;
                    }
                }
                cur_y += row_h;
            }
            SeqItem::Note { placement, text } => {
                let lines = text.lines().count().max(1) as f32;
                let max_line = text
                    .lines()
                    .map(estimate_text_em)
                    .fold(4.0f32, f32::max);
                let nw = (max_line * (font_px * 0.86) + 22.0).clamp(90.0, 240.0);
                let nh = (lines * (font_px * 1.35) + 14.0).max(30.0);
                let nx = match placement {
                    SeqNotePlacement::LeftOf(p) => (cx_pos[*p] - nw - 14.0).max(8.0),
                    SeqNotePlacement::RightOf(p) => cx_pos[*p] + 14.0,
                    SeqNotePlacement::Over(a, b) => (cx_pos[*a] + cx_pos[*b]) * 0.5 - nw * 0.5,
                };
                if nx + nw + 16.0 > total_w {
                    total_w = nx + nw + 16.0;
                }
                notes.push(PositionedNote {
                    x: nx.max(8.0),
                    y: cur_y,
                    w: nw,
                    h: nh,
                    text: text.clone(),
                });
                cur_y += nh + 14.0;
            }
            SeqItem::BlockStart { kind, label } => {
                let depth = open_frames.len();
                let idx = frames.len();
                frames.push(BlockFrame {
                    kind: kind.clone(),
                    label: label.clone(),
                    y_top: cur_y,
                    y_bottom: cur_y + 30.0,
                    dividers: Vec::new(),
                    depth,
                });
                open_frames.push(idx);
                cur_y += 28.0;
            }
            SeqItem::BlockDivider { kind, label } => {
                if let Some(&fi) = open_frames.last() {
                    let lbl = if label.is_empty() {
                        kind.clone()
                    } else {
                        format!("[{label}]")
                    };
                    frames[fi].dividers.push((cur_y, lbl));
                }
                cur_y += 22.0;
            }
            SeqItem::BlockEnd => {
                if let Some(fi) = open_frames.pop() {
                    frames[fi].y_bottom = cur_y + 4.0;
                }
                cur_y += 14.0;
            }
        }
    }
    for fi in open_frames {
        frames[fi].y_bottom = cur_y + 4.0;
    }

    let lifeline_top = pad_y + head_h;
    let lifeline_bot = cur_y + 12.0;
    let total_h = lifeline_bot + head_h + pad_y;

    let lifeline_color = theme.border;
    let arrow_color = theme.muted_foreground.opacity(if dark { 0.85 } else { 0.78 });
    let frame_border = theme.border;

    // Prepare canvas data.
    let lifelines: Vec<f32> = cx_pos.clone();
    let canvas_msgs: Vec<(f32, f32, f32, SeqArrowStyle)> = msgs
        .iter()
        .map(|m| (cx_pos[m.from], cx_pos[m.to], m.y, m.style))
        .collect();
    let canvas_dividers: Vec<(f32, f32, f32)> = frames
        .iter()
        .flat_map(|f| {
            let inset = 10.0 + f.depth as f32 * 8.0;
            f.dividers
                .iter()
                .map(move |(dy, _)| (inset, total_w - inset, *dy))
        })
        .collect();

    let vector_layer = canvas(
        |_, _, _| (),
        move |bounds, (), window, _| {
            let ox = f32::from(bounds.origin.x);
            let oy = f32::from(bounds.origin.y);

            // Vertical dashed lifelines.
            for &x in &lifelines {
                paint_polyline(
                    ox,
                    oy,
                    &[(x, lifeline_top), (x, lifeline_bot)],
                    1.2,
                    true,
                    lifeline_color,
                    window,
                );
            }

            // Block divider dashed lines.
            for &(x1, x2, y) in &canvas_dividers {
                paint_polyline(ox, oy, &[(x1, y), (x2, y)], 1.1, true, frame_border, window);
            }

            // Message arrows.
            for &(x1, x2, y, style) in &canvas_msgs {
                let dashed = matches!(
                    style,
                    SeqArrowStyle::DashedArrow
                        | SeqArrowStyle::DashedLine
                        | SeqArrowStyle::DashedCross
                );
                if (x1 - x2).abs() < 1.0 {
                    // Self-message U-loop.
                    let pts = vec![(x1, y), (x1 + 36.0, y), (x1 + 36.0, y + 18.0), (x1, y + 18.0)];
                    paint_polyline(ox, oy, &pts, 1.6, dashed, arrow_color, window);
                    paint_arrowhead(ox, oy, (x1 + 36.0, y + 18.0), (x1, y + 18.0), arrow_color, window);
                } else {
                    paint_polyline(ox, oy, &[(x1, y), (x2, y)], 1.6, dashed, arrow_color, window);
                    match style {
                        SeqArrowStyle::SolidArrow | SeqArrowStyle::DashedArrow => {
                            paint_arrowhead(ox, oy, (x1, y), (x2, y), arrow_color, window);
                        }
                        SeqArrowStyle::SolidCross | SeqArrowStyle::DashedCross => {
                            paint_cross(ox + x2, oy + y, arrow_color, window);
                        }
                        SeqArrowStyle::SolidLine | SeqArrowStyle::DashedLine => {}
                    }
                }
            }
        },
    )
    .absolute()
    .inset_0()
    .size_full();

    let mut stage = div()
        .relative()
        .flex_none()
        .w(px(total_w))
        .h(px(total_h))
        .mx_auto();

    // Block frame boxes.
    for f in &frames {
        let inset = 10.0 + f.depth as f32 * 8.0;
        let mut frame_div = div()
            .absolute()
            .left(px(inset))
            .top(px(f.y_top))
            .w(px((total_w - inset * 2.0).max(80.0)))
            .h(px((f.y_bottom - f.y_top).max(24.0)))
            .rounded_md()
            .border_1()
            .border_color(theme.border)
            .bg(theme.muted.opacity(if dark { 0.22 } else { 0.30 }))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(6.))
                    .child(
                        div()
                            .px(px(7.))
                            .py(px(2.))
                            .rounded_br_md()
                            .bg(theme.secondary)
                            .text_size(px((font_px * 0.78).max(10.0)))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(theme.foreground)
                            .child(f.kind.clone()),
                    )
                    .when(!f.label.is_empty(), |row| {
                        row.child(
                            div()
                                .text_size(px((font_px * 0.80).max(10.0)))
                                .text_color(theme.muted_foreground)
                                .child(format!("[{}]", f.label)),
                        )
                    }),
            );
        for (dy, dlbl) in &f.dividers {
            frame_div = frame_div.child(
                div()
                    .absolute()
                    .left(px(8.))
                    .top(px(dy - f.y_top + 3.0))
                    .text_size(px((font_px * 0.78).max(10.0)))
                    .text_color(theme.muted_foreground)
                    .child(dlbl.clone()),
            );
        }
        stage = stage.child(frame_div);
    }

    stage = stage.child(vector_layer);

    // Top & bottom participant boxes.
    let card_bg = if dark {
        theme.secondary.opacity(0.75)
    } else {
        theme.primary.opacity(0.06)
    };
    let card_border = if dark {
        theme.border
    } else {
        theme.primary.opacity(0.28)
    };
    for (i, p) in seq.participants.iter().enumerate() {
        let bx = cx_pos[i] - box_w[i] * 0.5;
        for &by in &[pad_y, lifeline_bot] {
            stage = stage.child(
                div()
                    .absolute()
                    .left(px(bx))
                    .top(px(by))
                    .w(px(box_w[i]))
                    .h(px(head_h))
                    .rounded_lg()
                    .border_1()
                    .border_color(card_border)
                    .bg(card_bg)
                    .px(px(8.))
                    .flex()
                    .items_center()
                    .justify_center()
                    .gap(px(5.))
                    .when(p.is_actor, |el| {
                        el.child(
                            Icon::new(IconName::Users)
                                .size(px(13.))
                                .text_color(theme.primary),
                        )
                    })
                    .child(
                        div()
                            .text_size(px(font_px))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(theme.foreground)
                            .overflow_hidden()
                            .text_ellipsis()
                            .whitespace_nowrap()
                            .child(p.label.clone()),
                    ),
            );
        }
    }

    // Message labels.
    for m in &msgs {
        if m.label.is_empty() && m.number.is_none() {
            continue;
        }
        let x1 = cx_pos[m.from];
        let x2 = cx_pos[m.to];
        let lbl_font = (font_px * 0.85).max(10.5);
        let text = match m.number {
            Some(num) => format!("{num}. {}", m.label),
            None => m.label.clone(),
        };
        if m.from == m.to {
            stage = stage.child(
                div()
                    .absolute()
                    .left(px(x1 + 42.0))
                    .top(px(m.y - 2.0))
                    .text_size(px(lbl_font))
                    .text_color(theme.foreground)
                    .child(text),
            );
        } else {
            let left = x1.min(x2) + 8.0;
            let width = (x1 - x2).abs() - 16.0;
            stage = stage.child(
                div()
                    .absolute()
                    .left(px(left))
                    .top(px(m.y - 18.0))
                    .w(px(width.max(40.0)))
                    .flex()
                    .justify_center()
                    .child(
                        div()
                            .px(px(4.))
                            .rounded_sm()
                            .bg(theme.background.opacity(0.92))
                            .text_size(px(lbl_font))
                            .text_color(theme.foreground)
                            .text_center()
                            .child(text),
                    ),
            );
        }
    }

    // Notes.
    for note in &notes {
        stage = stage.child(
            div()
                .absolute()
                .left(px(note.x))
                .top(px(note.y))
                .w(px(note.w))
                .min_h(px(note.h))
                .rounded_md()
                .border_1()
                .border_color(Hsla::from(rgb(0xf59e0b)).opacity(0.45))
                .bg(Hsla::from(rgb(0xf59e0b)).opacity(if dark { 0.14 } else { 0.11 }))
                .px(px(8.))
                .py(px(5.))
                .text_size(px((font_px * 0.84).max(10.5)))
                .text_color(theme.foreground)
                .child(note.text.clone()),
        );
    }

    div()
        .id(("mermaid-seq-scroll", block_key))
        .w_full()
        .min_w_0()
        .h(px(total_h + 20.0))
        .flex()
        .flex_row()
        .overflow_x_scroll()
        .px(px(10.))
        .py(px(10.))
        .child(stage)
        .into_any_element()
}

// -----------------------------------------------------------------------------
// Pie Chart Renderer
// -----------------------------------------------------------------------------

fn render_pie(pie: &PieDiagram, font_px: f32, theme: &Theme) -> AnyElement {
    let total: f64 = pie.slices.iter().map(|s| s.value).sum();
    let total = if total > 0.0 { total } else { 1.0 };
    let fracs: Vec<(f32, Hsla)> = pie
        .slices
        .iter()
        .enumerate()
        .map(|(i, s)| {
            (
                (s.value / total) as f32,
                Hsla::from(rgb(PALETTE[i % PALETTE.len()])),
            )
        })
        .collect();
    let bg = theme.background;

    let donut = canvas(
        |_, _, _| (),
        move |bounds, (), window, _| {
            let cx = f32::from(bounds.origin.x) + f32::from(bounds.size.width) * 0.5;
            let cy = f32::from(bounds.origin.y) + f32::from(bounds.size.height) * 0.5;
            let outer_r = (f32::from(bounds.size.width).min(f32::from(bounds.size.height)) * 0.5 - 6.0).max(20.0);
            let inner_r = outer_r * 0.46;

            let mut angle = -std::f32::consts::FRAC_PI_2;
            for &(frac, color) in &fracs {
                let sweep = frac * std::f32::consts::TAU;
                if sweep <= 0.002 {
                    continue;
                }
                let steps = ((sweep / std::f32::consts::TAU) * 64.0).ceil().max(6.0) as usize;
                let mut pb = PathBuilder::fill();
                for step in 0..=steps {
                    let a = angle + sweep * (step as f32 / steps as f32);
                    let pt = point(px(cx + outer_r * a.cos()), px(cy + outer_r * a.sin()));
                    if step == 0 {
                        pb.move_to(pt);
                    } else {
                        pb.line_to(pt);
                    }
                }
                for step in (0..=steps).rev() {
                    let a = angle + sweep * (step as f32 / steps as f32);
                    pb.line_to(point(px(cx + inner_r * a.cos()), px(cy + inner_r * a.sin())));
                }
                pb.close();
                if let Ok(path) = pb.build() {
                    window.paint_path(path, color);
                }
                // Crisp separator spoke
                let mut sep = PathBuilder::stroke(px(1.6));
                sep.move_to(point(px(cx + inner_r * angle.cos()), px(cy + inner_r * angle.sin())));
                sep.line_to(point(px(cx + outer_r * angle.cos()), px(cy + outer_r * angle.sin())));
                if let Ok(path) = sep.build() {
                    window.paint_path(path, bg);
                }
                angle += sweep;
            }
        },
    )
    .size(px(164.))
    .flex_none();

    let mut legend = div().flex_1().min_w(px(160.)).flex().flex_col().gap(px(6.));
    for (i, s) in pie.slices.iter().enumerate() {
        let color = Hsla::from(rgb(PALETTE[i % PALETTE.len()]));
        let pct = (s.value / total) * 100.0;
        let val_str = if (s.value - s.value.round()).abs() < 1e-6 {
            format!("{}", s.value.round() as i64)
        } else {
            format!("{:.1}", s.value)
        };
        legend = legend.child(
            div()
                .flex()
                .items_center()
                .justify_between()
                .gap(px(12.))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(8.))
                        .min_w_0()
                        .child(div().flex_none().size(px(9.)).rounded_full().bg(color))
                        .child(
                            div()
                                .text_size(px(font_px))
                                .text_color(theme.foreground)
                                .child(s.label.clone()),
                        ),
                )
                .child(
                    div()
                        .flex_none()
                        .text_size(px((font_px * 0.88).max(10.5)))
                        .text_color(theme.muted_foreground)
                        .child(format!("{val_str} ({pct:.1}%)")),
                ),
        );
    }

    div()
        .w_full()
        .px(px(18.))
        .py(px(16.))
        .flex()
        .flex_col()
        .gap(px(10.))
        .when(!pie.title.is_empty(), |col| {
            col.child(
                div()
                    .text_size(px(font_px * 1.05))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(theme.foreground)
                    .child(pie.title.clone()),
            )
        })
        .child(
            div()
                .w_full()
                .flex()
                .flex_wrap()
                .items_center()
                .gap(px(24.))
                .child(donut)
                .child(legend),
        )
        .into_any_element()
}

// -----------------------------------------------------------------------------
// Mindmap Renderer
// -----------------------------------------------------------------------------

fn render_mindmap(
    block_key: u64,
    mm: &MindmapDiagram,
    font_px: f32,
    theme: &Theme,
) -> AnyElement {
    struct MmBox {
        x: f32,
        y: f32,
        w: f32,
        h: f32,
        label: String,
        depth: usize,
        branch_color: Hsla,
    }
    struct MmLink {
        p0: (f32, f32),
        p1: (f32, f32),
        color: Hsla,
    }

    fn subtree_height(node: &MindmapNode, row_h: f32, gap_y: f32) -> f32 {
        if node.children.is_empty() {
            return row_h;
        }
        let sum: f32 = node
            .children
            .iter()
            .map(|c| subtree_height(c, row_h, gap_y))
            .sum();
        (sum + gap_y * node.children.len().saturating_sub(1) as f32).max(row_h)
    }

    #[allow(clippy::too_many_arguments)]
    fn place(
        node: &MindmapNode,
        x: f32,
        y_top: f32,
        depth: usize,
        branch_color: Hsla,
        font_px: f32,
        row_h: f32,
        gap_y: f32,
        boxes: &mut Vec<MmBox>,
        links: &mut Vec<MmLink>,
    ) -> (f32, f32) {
        let sh = subtree_height(node, row_h, gap_y);
        let w = (estimate_text_em(&node.label) * font_px + 26.0).clamp(64.0, 230.0);
        let h = if depth == 0 { row_h + 6.0 } else { row_h };
        let y = y_top + (sh - h) * 0.5;
        boxes.push(MmBox {
            x,
            y,
            w,
            h,
            label: node.label.clone(),
            depth,
            branch_color,
        });

        let mut max_x = x + w;
        let mut cy = y_top;
        for (idx, child) in node.children.iter().enumerate() {
            let child_color = if depth == 0 {
                Hsla::from(rgb(PALETTE[idx % PALETTE.len()]))
            } else {
                branch_color
            };
            let child_sh = subtree_height(child, row_h, gap_y);
            let child_x = x + w + 40.0;
            let (child_cy, child_max_x) = place(
                child,
                child_x,
                cy,
                depth + 1,
                child_color,
                font_px,
                row_h,
                gap_y,
                boxes,
                links,
            );
            links.push(MmLink {
                p0: (x + w, y + h * 0.5),
                p1: (child_x, child_cy),
                color: child_color.opacity(0.65),
            });
            max_x = max_x.max(child_max_x);
            cy += child_sh + gap_y;
        }
        (y + h * 0.5, max_x)
    }

    let row_h = (font_px * 1.4 + 14.0).max(32.0);
    let gap_y = 10.0f32;
    let total_h = subtree_height(&mm.root, row_h, gap_y) + 32.0;
    let mut boxes = Vec::new();
    let mut links = Vec::new();
    let (_, max_x) = place(
        &mm.root,
        20.0,
        16.0,
        0,
        theme.primary,
        font_px,
        row_h,
        gap_y,
        &mut boxes,
        &mut links,
    );
    let total_w = (max_x + 24.0).max(180.0);
    let dark = theme.is_dark();

    let curves: Vec<(Vec<(f32, f32)>, Hsla)> = links
        .into_iter()
        .map(|l| {
            let dx = (l.p1.0 - l.p0.0) * 0.5;
            let mut pts = Vec::with_capacity(17);
            for i in 0..=16 {
                let t = i as f32 / 16.0;
                let u = 1.0 - t;
                let px = u * u * u * l.p0.0
                    + 3.0 * u * u * t * (l.p0.0 + dx)
                    + 3.0 * u * t * t * (l.p1.0 - dx)
                    + t * t * t * l.p1.0;
                let py = u * u * u * l.p0.1
                    + 3.0 * u * u * t * l.p0.1
                    + 3.0 * u * t * t * l.p1.1
                    + t * t * t * l.p1.1;
                pts.push((px, py));
            }
            (pts, l.color)
        })
        .collect();

    let vector_layer = canvas(
        |_, _, _| (),
        move |bounds, (), window, _| {
            let ox = f32::from(bounds.origin.x);
            let oy = f32::from(bounds.origin.y);
            for (pts, color) in &curves {
                paint_polyline(ox, oy, pts, 1.8, false, *color, window);
            }
        },
    )
    .absolute()
    .inset_0()
    .size_full();

    let mut stage = div()
        .relative()
        .flex_none()
        .w(px(total_w))
        .h(px(total_h))
        .mx_auto()
        .child(vector_layer);

    for b in boxes {
        let bg = if b.depth == 0 {
            theme.primary.opacity(if dark { 0.24 } else { 0.14 })
        } else {
            b.branch_color.opacity(if dark { 0.16 } else { 0.09 })
        };
        let border = if b.depth == 0 {
            theme.primary.opacity(0.6)
        } else {
            b.branch_color.opacity(0.42)
        };
        stage = stage.child(
            div()
                .absolute()
                .left(px(b.x))
                .top(px(b.y))
                .w(px(b.w))
                .h(px(b.h))
                .rounded_full()
                .border_1()
                .border_color(border)
                .bg(bg)
                .px(px(12.))
                .flex()
                .items_center()
                .justify_center()
                .text_size(px(font_px))
                .font_weight(if b.depth == 0 {
                    FontWeight::SEMIBOLD
                } else {
                    FontWeight::NORMAL
                })
                .text_color(theme.foreground)
                .child(b.label),
        );
    }

    div()
        .id(("mermaid-mm-scroll", block_key))
        .w_full()
        .min_w_0()
        .h(px(total_h + 20.0))
        .flex()
        .flex_row()
        .overflow_x_scroll()
        .px(px(10.))
        .py(px(10.))
        .child(stage)
        .into_any_element()
}

// -----------------------------------------------------------------------------
// Timeline Renderer
// -----------------------------------------------------------------------------

fn render_timeline(
    block_key: u64,
    tl: &TimelineDiagram,
    font_px: f32,
    theme: &Theme,
) -> AnyElement {
    let dark = theme.is_dark();
    let mut row = div().flex().items_start().gap(px(16.)).px(px(16.)).py(px(14.));

    for (idx, period) in tl.periods.iter().enumerate() {
        let accent = Hsla::from(rgb(PALETTE[idx % PALETTE.len()]));
        let mut col = div()
            .flex_none()
            .w(px(176.))
            .flex()
            .flex_col()
            .gap(px(8.))
            .when_some(period.section.clone(), |c, sec| {
                c.child(
                    div()
                        .text_size(px((font_px * 0.78).max(10.0)))
                        .text_color(theme.muted_foreground)
                        .child(sec),
                )
            })
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(8.))
                    .child(div().flex_none().size(px(10.)).rounded_full().bg(accent))
                    .child(
                        div()
                            .text_size(px(font_px))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(theme.foreground)
                            .child(period.label.clone()),
                    ),
            )
            .child(div().w_full().h(px(2.)).rounded_full().bg(accent.opacity(0.45)));

        for ev in &period.events {
            col = col.child(
                div()
                    .w_full()
                    .rounded_lg()
                    .border_1()
                    .border_color(theme.border)
                    .bg(if dark {
                        theme.secondary.opacity(0.6)
                    } else {
                        theme.muted.opacity(0.55)
                    })
                    .px(px(10.))
                    .py(px(7.))
                    .text_size(px((font_px * 0.90).max(10.5)))
                    .text_color(theme.foreground)
                    .child(ev.clone()),
            );
        }
        row = row.child(col);
    }

    div()
        .w_full()
        .flex()
        .flex_col()
        .when(!tl.title.is_empty(), |col| {
            col.child(
                div()
                    .px(px(16.))
                    .pt(px(12.))
                    .text_size(px(font_px * 1.05))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(theme.foreground)
                    .child(tl.title.clone()),
            )
        })
        .child(
            div()
                .id(("mermaid-tl-scroll", block_key))
                .w_full()
                .min_w_0()
                .overflow_x_scroll()
                .child(row),
        )
        .into_any_element()
}

// -----------------------------------------------------------------------------
// Low-level GPUI Path Painting Helpers
// -----------------------------------------------------------------------------

struct CanvasEdge {
    points: Vec<(f32, f32)>,
    dashed: bool,
    stroke_w: f32,
    color: Hsla,
    arrow: EdgeArrowKind,
    arrow_from: Option<(f32, f32)>,
    arrow_tip: Option<(f32, f32)>,
    start_from: Option<(f32, f32)>,
    start_tip: Option<(f32, f32)>,
}

enum SpecialShapeKind {
    Diamond,
    Hexagon,
    Cylinder,
    Asymmetric,
}

struct CanvasNodeShape {
    kind: SpecialShapeKind,
    x: f32,
    y: f32,
    w: f32,
    h: f32,
    fill: Hsla,
    stroke: Hsla,
}

fn paint_special_node_shape(ox: f32, oy: f32, sh: &CanvasNodeShape, window: &mut Window) {
    let x = ox + sh.x;
    let y = oy + sh.y;
    let w = sh.w;
    let h = sh.h;

    match sh.kind {
        SpecialShapeKind::Diamond => {
            let pts = [
                (x + w * 0.5, y),
                (x + w, y + h * 0.5),
                (x + w * 0.5, y + h),
                (x, y + h * 0.5),
            ];
            paint_polygon(&pts, sh.fill, sh.stroke, 1.4, window);
        }
        SpecialShapeKind::Hexagon => {
            let cut = (h * 0.34).min(18.0);
            let pts = [
                (x + cut, y),
                (x + w - cut, y),
                (x + w, y + h * 0.5),
                (x + w - cut, y + h),
                (x + cut, y + h),
                (x, y + h * 0.5),
            ];
            paint_polygon(&pts, sh.fill, sh.stroke, 1.4, window);
        }
        SpecialShapeKind::Asymmetric => {
            let notch = 12.0f32.min(w * 0.18);
            let pts = [
                (x, y),
                (x + w, y),
                (x + w, y + h),
                (x, y + h),
                (x + notch, y + h * 0.5),
            ];
            paint_polygon(&pts, sh.fill, sh.stroke, 1.4, window);
        }
        SpecialShapeKind::Cylinder => {
            let ry = 7.0f32.min(h * 0.18);
            let body_top = y + ry;
            let body_bot = y + h - ry;
            let body = Bounds {
                origin: point(px(x), px(body_top)),
                size: size(px(w), px((body_bot - body_top).max(1.0))),
            };
            window.paint_quad(fill(body, sh.fill));
            paint_ellipse(x + w * 0.5, body_bot, w * 0.5, ry, sh.fill, sh.stroke, window);
            // Side borders
            paint_polyline(0.0, 0.0, &[(x, body_top), (x, body_bot)], 1.4, false, sh.stroke, window);
            paint_polyline(
                0.0,
                0.0,
                &[(x + w, body_top), (x + w, body_bot)],
                1.4,
                false,
                sh.stroke,
                window,
            );
            // Top cap ellipse
            paint_ellipse(x + w * 0.5, body_top, w * 0.5, ry, sh.fill, sh.stroke, window);
        }
    }
}

fn paint_polygon(pts: &[(f32, f32)], fill_color: Hsla, stroke_color: Hsla, stroke_w: f32, window: &mut Window) {
    if pts.len() < 3 {
        return;
    }
    let mut pb = PathBuilder::fill();
    pb.move_to(point(px(pts[0].0), px(pts[0].1)));
    for &(x, y) in &pts[1..] {
        pb.line_to(point(px(x), px(y)));
    }
    pb.close();
    if let Ok(path) = pb.build() {
        window.paint_path(path, fill_color);
    }

    let mut sp = PathBuilder::stroke(px(stroke_w));
    sp.move_to(point(px(pts[0].0), px(pts[0].1)));
    for &(x, y) in &pts[1..] {
        sp.line_to(point(px(x), px(y)));
    }
    sp.line_to(point(px(pts[0].0), px(pts[0].1)));
    if let Ok(path) = sp.build() {
        window.paint_path(path, stroke_color);
    }
}

fn paint_ellipse(cx: f32, cy: f32, rx: f32, ry: f32, fill_color: Hsla, stroke_color: Hsla, window: &mut Window) {
    let steps = 28usize;
    let mut pts = Vec::with_capacity(steps);
    for i in 0..steps {
        let a = std::f32::consts::TAU * (i as f32 / steps as f32);
        pts.push((cx + rx * a.cos(), cy + ry * a.sin()));
    }
    paint_polygon(&pts, fill_color, stroke_color, 1.3, window);
}

fn trim_polyline_ends(pts: &[(f32, f32)], trim_start: f32, trim_end: f32) -> Vec<(f32, f32)> {
    let mut out = pts.to_vec();
    if out.len() < 2 {
        return out;
    }
    if trim_start > 0.0 {
        let (x0, y0) = out[0];
        let (x1, y1) = out[1];
        let len = ((x1 - x0).powi(2) + (y1 - y0).powi(2)).sqrt();
        if len > trim_start + 1.0 {
            let frac = trim_start / len;
            out[0] = (x0 + (x1 - x0) * frac, y0 + (y1 - y0) * frac);
        }
    }
    if trim_end > 0.0 {
        let last = out.len() - 1;
        let (x0, y0) = out[last - 1];
        let (x1, y1) = out[last];
        let len = ((x1 - x0).powi(2) + (y1 - y0).powi(2)).sqrt();
        if len > trim_end + 1.0 {
            let frac = trim_end / len;
            out[last] = (x1 - (x1 - x0) * frac, y1 - (y1 - y0) * frac);
        }
    }
    out
}

fn paint_polyline(
    ox: f32,
    oy: f32,
    pts: &[(f32, f32)],
    stroke_w: f32,
    dashed: bool,
    color: Hsla,
    window: &mut Window,
) {
    if pts.len() < 2 {
        return;
    }
    if !dashed {
        let mut pb = PathBuilder::stroke(px(stroke_w));
        pb.move_to(point(px(ox + pts[0].0), px(oy + pts[0].1)));
        for &(x, y) in &pts[1..] {
            pb.line_to(point(px(ox + x), px(oy + y)));
        }
        if let Ok(path) = pb.build() {
            window.paint_path(path, color);
        }
        return;
    }

    // Crisp manual dash sampling (6px dash, 4px gap) along the polyline.
    let dash_len = 6.0f32;
    let gap_len = 4.0f32;
    let mut drawing = true;
    let mut rem = dash_len;

    for w in pts.windows(2) {
        let mut x0 = w[0].0;
        let mut y0 = w[0].1;
        let dx = w[1].0 - x0;
        let dy = w[1].1 - y0;
        let mut seg_len = (dx * dx + dy * dy).sqrt();
        if seg_len < 0.01 {
            continue;
        }
        let ux = dx / seg_len;
        let uy = dy / seg_len;

        while seg_len > 0.01 {
            let step = seg_len.min(rem);
            let x1 = x0 + ux * step;
            let y1 = y0 + uy * step;
            if drawing {
                let mut pb = PathBuilder::stroke(px(stroke_w));
                pb.move_to(point(px(ox + x0), px(oy + y0)));
                pb.line_to(point(px(ox + x1), px(oy + y1)));
                if let Ok(path) = pb.build() {
                    window.paint_path(path, color);
                }
            }
            x0 = x1;
            y0 = y1;
            seg_len -= step;
            rem -= step;
            if rem <= 0.01 {
                drawing = !drawing;
                rem = if drawing { dash_len } else { gap_len };
            }
        }
    }
}

fn paint_edge_end(
    ox: f32,
    oy: f32,
    from: (f32, f32),
    tip: (f32, f32),
    kind: EdgeArrowKind,
    color: Hsla,
    window: &mut Window,
) {
    match kind {
        EdgeArrowKind::Arrow | EdgeArrowKind::Bidirectional => {
            paint_arrowhead(ox, oy, from, tip, color, window);
        }
        EdgeArrowKind::Cross => {
            paint_cross(ox + tip.0, oy + tip.1, color, window);
        }
        EdgeArrowKind::Circle => {
            let r = 3.5f32;
            let b = Bounds {
                origin: point(px(ox + tip.0 - r), px(oy + tip.1 - r)),
                size: size(px(r * 2.0), px(r * 2.0)),
            };
            window.paint_quad(fill(b, color).corner_radii(px(r)));
        }
        EdgeArrowKind::None => {}
    }
}

fn paint_arrowhead(
    ox: f32,
    oy: f32,
    from: (f32, f32),
    tip: (f32, f32),
    color: Hsla,
    window: &mut Window,
) {
    let dx = tip.0 - from.0;
    let dy = tip.1 - from.1;
    let len = (dx * dx + dy * dy).sqrt();
    if len < 0.01 {
        return;
    }
    let ux = dx / len;
    let uy = dy / len;
    let px_n = -uy;
    let py_n = ux;

    let head_len = 8.5f32;
    let half_w = 4.0f32;
    let tx = ox + tip.0;
    let ty = oy + tip.1;
    let bx = tx - ux * head_len;
    let by = ty - uy * head_len;

    let mut pb = PathBuilder::fill();
    pb.move_to(point(px(tx), px(ty)));
    pb.line_to(point(px(bx + px_n * half_w), px(by + py_n * half_w)));
    pb.line_to(point(px(bx - px_n * half_w), px(by - py_n * half_w)));
    pb.close();
    if let Ok(path) = pb.build() {
        window.paint_path(path, color);
    }
}

fn paint_cross(x: f32, y: f32, color: Hsla, window: &mut Window) {
    let r = 4.5f32;
    for &(x0, y0, x1, y1) in &[
        (x - r, y - r, x + r, y + r),
        (x - r, y + r, x + r, y - r),
    ] {
        let mut pb = PathBuilder::stroke(px(1.8));
        pb.move_to(point(px(x0), px(y0)));
        pb.line_to(point(px(x1), px(y1)));
        if let Ok(path) = pb.build() {
            window.paint_path(path, color);
        }
    }
}
