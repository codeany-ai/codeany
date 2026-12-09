//! Pure data model, split-pane layout math, and persistence for Terminal mode.
//!
//! Structure:
//! - Each CodeAny workspace has a flat list of terminal Pages (matching Chats).
//! - Each Page owns multiple Tabs.
//! - Each Tab owns a recursive binary split tree of terminal panes.

use std::{collections::HashMap, path::PathBuf};

use serde::{Deserialize, Deserializer, Serialize};
use uuid::Uuid;

const STORE_SETTING_KEY: &str = "terminal_workspace";
const STORE_VERSION: u32 = 2;
pub const MIN_SPLIT_RATIO: f32 = 0.15;
pub const MAX_SPLIT_RATIO: f32 = 0.85;

fn default_version() -> u32 {
    STORE_VERSION
}

pub fn new_id() -> String {
    Uuid::now_v7().to_string()
}

/// Direction a split divides its container.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SplitAxis {
    /// Side-by-side: `first` on the left, `second` on the right.
    Horizontal,
    /// Stacked: `first` on top, `second` on the bottom.
    Vertical,
}

/// Spatial focus navigation between split panes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FocusDirection {
    Left,
    Right,
    Up,
    Down,
}

/// Target region when dragging a pane onto another pane card (Rex-style).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PaneDropZone {
    Left,
    Right,
    Top,
    Bottom,
    Center,
}

/// Floating pane card hovering over the split-pane canvas (Rex-style).
/// Position and size are stored normalized in `[0.0, 1.0]` relative to canvas
/// bounds so resizing the window scales floating cards smoothly.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct FloatingPane {
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    pub x: f32,
    pub y: f32,
    pub width: f32,
    pub height: f32,
    #[serde(default)]
    pub minimized: bool,
}

impl FloatingPane {
    pub const MIN_WIDTH: f32 = 0.24;
    pub const MIN_HEIGHT: f32 = 0.22;

    pub fn clamp_geometry(&mut self) {
        self.width = self.width.clamp(Self::MIN_WIDTH, 0.96);
        self.height = self.height.clamp(Self::MIN_HEIGHT, 0.94);
        self.x = self.x.clamp(0.0, (1.0 - self.width).max(0.0));
        self.y = self.y.clamp(0.0, (1.0 - self.height).max(0.0));
    }

    pub fn into_leaf(self) -> PaneNode {
        PaneNode::Leaf {
            id: self.id,
            cwd: self.cwd,
            title: self.title,
        }
    }

    pub fn clone_fresh(&self) -> Self {
        Self {
            id: new_id(),
            cwd: self.cwd.clone(),
            title: self.title.clone(),
            x: self.x,
            y: self.y,
            width: self.width,
            height: self.height,
            minimized: false,
        }
    }
}

/// Normalized rectangle in `[0.0, 1.0]^2` for spatial pane navigation.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PaneRect {
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
}

impl PaneRect {
    fn right(self) -> f32 {
        self.x + self.w
    }

    fn bottom(self) -> f32 {
        self.y + self.h
    }

    fn cx(self) -> f32 {
        self.x + self.w * 0.5
    }

    fn cy(self) -> f32 {
        self.y + self.h * 0.5
    }
}

/// Recursive binary split tree inside a terminal tab.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum PaneNode {
    Leaf {
        id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cwd: Option<PathBuf>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        title: Option<String>,
    },
    Split {
        id: String,
        axis: SplitAxis,
        ratio: f32,
        first: Box<PaneNode>,
        second: Box<PaneNode>,
    },
}

impl PaneNode {
    pub fn leaf(cwd: Option<PathBuf>) -> Self {
        Self::Leaf {
            id: new_id(),
            cwd,
            title: None,
        }
    }

    pub fn first_leaf_id(&self) -> String {
        match self {
            Self::Leaf { id, .. } => id.clone(),
            Self::Split { first, .. } => first.first_leaf_id(),
        }
    }

    pub fn leaf_ids(&self) -> Vec<String> {
        let mut out = Vec::new();
        self.collect_leaf_ids(&mut out);
        out
    }

    fn collect_leaf_ids(&self, out: &mut Vec<String>) {
        match self {
            Self::Leaf { id, .. } => out.push(id.clone()),
            Self::Split { first, second, .. } => {
                first.collect_leaf_ids(out);
                second.collect_leaf_ids(out);
            }
        }
    }

    pub fn leaf_count(&self) -> usize {
        match self {
            Self::Leaf { .. } => 1,
            Self::Split { first, second, .. } => first.leaf_count() + second.leaf_count(),
        }
    }

    pub fn contains_pane(&self, pane_id: &str) -> bool {
        match self {
            Self::Leaf { id, .. } => id == pane_id,
            Self::Split { first, second, .. } => {
                first.contains_pane(pane_id) || second.contains_pane(pane_id)
            }
        }
    }

    pub fn leaf_cwd(&self, pane_id: &str) -> Option<PathBuf> {
        match self {
            Self::Leaf { id, cwd, .. } if id == pane_id => cwd.clone(),
            Self::Leaf { .. } => None,
            Self::Split { first, second, .. } => {
                first.leaf_cwd(pane_id).or_else(|| second.leaf_cwd(pane_id))
            }
        }
    }

    pub fn set_leaf_cwd(&mut self, pane_id: &str, new_cwd: PathBuf) -> bool {
        match self {
            Self::Leaf { id, cwd, .. } if id == pane_id => {
                if cwd.as_ref() == Some(&new_cwd) {
                    false
                } else {
                    *cwd = Some(new_cwd);
                    true
                }
            }
            Self::Leaf { .. } => false,
            Self::Split { first, second, .. } => {
                first.set_leaf_cwd(pane_id, new_cwd.clone())
                    || second.set_leaf_cwd(pane_id, new_cwd)
            }
        }
    }

    /// Replace `target_id` with a `Split` containing the original leaf and a
    /// fresh leaf. Returns the new leaf's id.
    pub fn split_pane(
        &mut self,
        target_id: &str,
        axis: SplitAxis,
        new_cwd: Option<PathBuf>,
    ) -> Option<String> {
        match self {
            Self::Leaf { id, .. } if id == target_id => {
                let new_leaf = Self::leaf(new_cwd);
                let new_leaf_id = new_leaf.first_leaf_id();
                let original = std::mem::replace(
                    self,
                    Self::Leaf {
                        id: String::new(),
                        cwd: None,
                        title: None,
                    },
                );
                *self = Self::Split {
                    id: new_id(),
                    axis,
                    ratio: 0.5,
                    first: Box::new(original),
                    second: Box::new(new_leaf),
                };
                Some(new_leaf_id)
            }
            Self::Leaf { .. } => None,
            Self::Split { first, second, .. } => first
                .split_pane(target_id, axis, new_cwd.clone())
                .or_else(|| second.split_pane(target_id, axis, new_cwd)),
        }
    }

    /// Remove `target_id`, promoting its sibling in place of the parent split.
    /// Returns `(remaining_tree, suggested_focus_id)`.
    pub fn close_pane(self, target_id: &str) -> (Option<Self>, Option<String>) {
        match self {
            Self::Leaf { id, .. } if id == target_id => (None, None),
            leaf @ Self::Leaf { .. } => (Some(leaf), None),
            Self::Split {
                id,
                axis,
                ratio,
                first,
                second,
            } => {
                if first.contains_pane(target_id) {
                    let (next_first, focus) = first.close_pane(target_id);
                    match next_first {
                        None => {
                            let next_focus = second.first_leaf_id();
                            (Some(*second), Some(next_focus))
                        }
                        Some(remaining) => (
                            Some(Self::Split {
                                id,
                                axis,
                                ratio,
                                first: Box::new(remaining),
                                second,
                            }),
                            focus,
                        ),
                    }
                } else if second.contains_pane(target_id) {
                    let (next_second, focus) = second.close_pane(target_id);
                    match next_second {
                        None => {
                            let next_focus = first.first_leaf_id();
                            (Some(*first), Some(next_focus))
                        }
                        Some(remaining) => (
                            Some(Self::Split {
                                id,
                                axis,
                                ratio,
                                first,
                                second: Box::new(remaining),
                            }),
                            focus,
                        ),
                    }
                } else {
                    (
                        Some(Self::Split {
                            id,
                            axis,
                            ratio,
                            first,
                            second,
                        }),
                        None,
                    )
                }
            }
        }
    }

    pub fn set_split_ratio(&mut self, split_id: &str, ratio: f32) -> bool {
        let clamped = ratio.clamp(MIN_SPLIT_RATIO, MAX_SPLIT_RATIO);
        match self {
            Self::Leaf { .. } => false,
            Self::Split {
                id,
                ratio: slot,
                first,
                second,
                ..
            } => {
                if id == split_id {
                    if (*slot - clamped).abs() > f32::EPSILON {
                        *slot = clamped;
                        return true;
                    }
                    return false;
                }
                first.set_split_ratio(split_id, clamped) || second.set_split_ratio(split_id, clamped)
            }
        }
    }

    pub fn equalize(&mut self) {
        if let Self::Split {
            ratio,
            first,
            second,
            ..
        } = self
        {
            *ratio = 0.5;
            first.equalize();
            second.equalize();
        }
    }

    /// Deep-clone the split layout with fresh pane and split IDs.
    pub fn clone_fresh(&self) -> Self {
        match self {
            Self::Leaf { cwd, title, .. } => Self::Leaf {
                id: new_id(),
                cwd: cwd.clone(),
                title: title.clone(),
            },
            Self::Split {
                axis,
                ratio,
                first,
                second,
                ..
            } => Self::Split {
                id: new_id(),
                axis: *axis,
                ratio: *ratio,
                first: Box::new(first.clone_fresh()),
                second: Box::new(second.clone_fresh()),
            },
        }
    }

    pub fn pane_rects(&self) -> Vec<(String, PaneRect)> {
        let mut out = Vec::new();
        self.collect_rects(
            PaneRect {
                x: 0.0,
                y: 0.0,
                w: 1.0,
                h: 1.0,
            },
            &mut out,
        );
        out
    }

    fn collect_rects(&self, bounds: PaneRect, out: &mut Vec<(String, PaneRect)>) {
        match self {
            Self::Leaf { id, .. } => out.push((id.clone(), bounds)),
            Self::Split {
                axis,
                ratio,
                first,
                second,
                ..
            } => {
                let r = ratio.clamp(MIN_SPLIT_RATIO, MAX_SPLIT_RATIO);
                let (a, b) = match axis {
                    SplitAxis::Horizontal => {
                        let w1 = bounds.w * r;
                        (
                            PaneRect {
                                x: bounds.x,
                                y: bounds.y,
                                w: w1,
                                h: bounds.h,
                            },
                            PaneRect {
                                x: bounds.x + w1,
                                y: bounds.y,
                                w: bounds.w - w1,
                                h: bounds.h,
                            },
                        )
                    }
                    SplitAxis::Vertical => {
                        let h1 = bounds.h * r;
                        (
                            PaneRect {
                                x: bounds.x,
                                y: bounds.y,
                                w: bounds.w,
                                h: h1,
                            },
                            PaneRect {
                                x: bounds.x,
                                y: bounds.y + h1,
                                w: bounds.w,
                                h: bounds.h - h1,
                            },
                        )
                    }
                };
                first.collect_rects(a, out);
                second.collect_rects(b, out);
            }
        }
    }

    /// Find the closest pane in `dir` from `focused_id`.
    pub fn neighbor_in_direction(&self, focused_id: &str, dir: FocusDirection) -> Option<String> {
        let rects = self.pane_rects();
        let (_, src) = rects.iter().find(|(id, _)| id == focused_id)?;
        const EPS: f32 = 1e-4;

        let mut best: Option<(&str, f32, f32, f32)> = None;
        for (id, cand) in &rects {
            if id == focused_id {
                continue;
            }
            let (gap, overlap, perp_dist) = match dir {
                FocusDirection::Left => {
                    if cand.right() > src.x + EPS {
                        continue;
                    }
                    let gap = (src.x - cand.right()).max(0.0);
                    let overlap = (src.bottom().min(cand.bottom()) - src.y.max(cand.y)).max(0.0);
                    let perp = (src.cy() - cand.cy()).abs();
                    (gap, overlap, perp)
                }
                FocusDirection::Right => {
                    if cand.x < src.right() - EPS {
                        continue;
                    }
                    let gap = (cand.x - src.right()).max(0.0);
                    let overlap = (src.bottom().min(cand.bottom()) - src.y.max(cand.y)).max(0.0);
                    let perp = (src.cy() - cand.cy()).abs();
                    (gap, overlap, perp)
                }
                FocusDirection::Up => {
                    if cand.bottom() > src.y + EPS {
                        continue;
                    }
                    let gap = (src.y - cand.bottom()).max(0.0);
                    let overlap = (src.right().min(cand.right()) - src.x.max(cand.x)).max(0.0);
                    let perp = (src.cx() - cand.cx()).abs();
                    (gap, overlap, perp)
                }
                FocusDirection::Down => {
                    if cand.y < src.bottom() - EPS {
                        continue;
                    }
                    let gap = (cand.y - src.bottom()).max(0.0);
                    let overlap = (src.right().min(cand.right()) - src.x.max(cand.x)).max(0.0);
                    let perp = (src.cx() - cand.cx()).abs();
                    (gap, overlap, perp)
                }
            };

            let has_overlap = overlap > EPS;
            let better = match best {
                None => true,
                Some((_, best_gap, best_overlap, best_perp)) => {
                    let best_has_overlap = best_overlap > EPS;
                    if has_overlap != best_has_overlap {
                        has_overlap
                    } else if (gap - best_gap).abs() > EPS {
                        gap < best_gap
                    } else if (overlap - best_overlap).abs() > EPS {
                        overlap > best_overlap
                    } else {
                        perp_dist < best_perp
                    }
                }
            };
            if better {
                best = Some((id.as_str(), gap, overlap, perp_dist));
            }
        }
        best.map(|(id, ..)| id.to_string())
    }

    pub fn cycle_pane(&self, focused_id: &str, delta: isize) -> Option<String> {
        let ids = self.leaf_ids();
        if ids.len() <= 1 {
            return None;
        }
        let pos = ids.iter().position(|id| id == focused_id).unwrap_or(0);
        let len = ids.len() as isize;
        let next = (pos as isize + delta).rem_euclid(len) as usize;
        Some(ids[next].clone())
    }

    /// Extract the leaf `target_id` out of the split tree, promoting its sibling
    /// in place of the parent split. Returns `(remaining_tree, extracted_leaf)`.
    pub fn detach_pane(self, target_id: &str) -> (Option<Self>, Option<Self>) {
        match self {
            Self::Leaf { id, cwd, title } if id == target_id => {
                (None, Some(Self::Leaf { id, cwd, title }))
            }
            leaf @ Self::Leaf { .. } => (Some(leaf), None),
            Self::Split {
                id,
                axis,
                ratio,
                first,
                second,
            } => {
                if first.contains_pane(target_id) {
                    let (next_first, extracted) = first.detach_pane(target_id);
                    let remaining = match next_first {
                        None => Some(*second),
                        Some(r) => Some(Self::Split {
                            id,
                            axis,
                            ratio,
                            first: Box::new(r),
                            second,
                        }),
                    };
                    (remaining, extracted)
                } else if second.contains_pane(target_id) {
                    let (next_second, extracted) = second.detach_pane(target_id);
                    let remaining = match next_second {
                        None => Some(*first),
                        Some(r) => Some(Self::Split {
                            id,
                            axis,
                            ratio,
                            first,
                            second: Box::new(r),
                        }),
                    };
                    (remaining, extracted)
                } else {
                    (
                        Some(Self::Split {
                            id,
                            axis,
                            ratio,
                            first,
                            second,
                        }),
                        None,
                    )
                }
            }
        }
    }

    /// Insert `pane` next to `target_id` according to `zone` (Left/Right/Top/Bottom).
    pub fn insert_pane_at(&mut self, target_id: &str, pane: Self, zone: PaneDropZone) -> bool {
        match self {
            Self::Leaf { id, .. } if id == target_id => {
                let original = std::mem::replace(
                    self,
                    Self::Leaf {
                        id: String::new(),
                        cwd: None,
                        title: None,
                    },
                );
                let (axis, first, second) = match zone {
                    PaneDropZone::Left => (SplitAxis::Horizontal, pane, original),
                    PaneDropZone::Right | PaneDropZone::Center => {
                        (SplitAxis::Horizontal, original, pane)
                    }
                    PaneDropZone::Top => (SplitAxis::Vertical, pane, original),
                    PaneDropZone::Bottom => (SplitAxis::Vertical, original, pane),
                };
                *self = Self::Split {
                    id: new_id(),
                    axis,
                    ratio: 0.5,
                    first: Box::new(first),
                    second: Box::new(second),
                };
                true
            }
            Self::Leaf { .. } => false,
            Self::Split { first, second, .. } => {
                if first.contains_pane(target_id) {
                    first.insert_pane_at(target_id, pane, zone)
                } else if second.contains_pane(target_id) {
                    second.insert_pane_at(target_id, pane, zone)
                } else {
                    false
                }
            }
        }
    }

    /// Swap two leaves' identities and metadata in place without changing split ratios.
    pub fn swap_panes(&mut self, a: &str, b: &str) -> bool {
        if a == b || !self.contains_pane(a) || !self.contains_pane(b) {
            return false;
        }
        let leaf_a = self.find_leaf_clone(a);
        let leaf_b = self.find_leaf_clone(b);
        let (Some(leaf_a), Some(leaf_b)) = (leaf_a, leaf_b) else {
            return false;
        };
        self.replace_leaves_for_swap(a, &leaf_b, b, &leaf_a);
        true
    }

    fn find_leaf_clone(&self, target_id: &str) -> Option<(String, Option<PathBuf>, Option<String>)> {
        match self {
            Self::Leaf { id, cwd, title } if id == target_id => {
                Some((id.clone(), cwd.clone(), title.clone()))
            }
            Self::Leaf { .. } => None,
            Self::Split { first, second, .. } => first
                .find_leaf_clone(target_id)
                .or_else(|| second.find_leaf_clone(target_id)),
        }
    }

    fn replace_leaves_for_swap(
        &mut self,
        a: &str,
        with_b: &(String, Option<PathBuf>, Option<String>),
        b: &str,
        with_a: &(String, Option<PathBuf>, Option<String>),
    ) {
        match self {
            Self::Leaf { id, cwd, title } => {
                if id == a {
                    *id = with_b.0.clone();
                    *cwd = with_b.1.clone();
                    *title = with_b.2.clone();
                } else if id == b {
                    *id = with_a.0.clone();
                    *cwd = with_a.1.clone();
                    *title = with_a.2.clone();
                }
            }
            Self::Split { first, second, .. } => {
                first.replace_leaves_for_swap(a, with_b, b, with_a);
                second.replace_leaves_for_swap(a, with_b, b, with_a);
            }
        }
    }
}

/// One tab inside a terminal page.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct TerminalTab {
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    pub root: PaneNode,
    pub focused_pane: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub zoomed_pane: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub floating_panes: Vec<FloatingPane>,
}

impl TerminalTab {
    pub fn new(cwd: Option<PathBuf>) -> Self {
        let root = PaneNode::leaf(cwd);
        let focused_pane = root.first_leaf_id();
        Self {
            id: new_id(),
            title: None,
            root,
            focused_pane,
            zoomed_pane: None,
            floating_panes: Vec::new(),
        }
    }

    pub fn all_pane_ids(&self) -> Vec<String> {
        let mut ids = self.root.leaf_ids();
        for fp in &self.floating_panes {
            ids.push(fp.id.clone());
        }
        ids
    }

    pub fn contains_pane(&self, pane_id: &str) -> bool {
        self.root.contains_pane(pane_id)
            || self.floating_panes.iter().any(|fp| fp.id == pane_id)
    }

    pub fn pane_cwd(&self, pane_id: &str) -> Option<PathBuf> {
        self.root.leaf_cwd(pane_id).or_else(|| {
            self.floating_panes
                .iter()
                .find(|fp| fp.id == pane_id)
                .and_then(|fp| fp.cwd.clone())
        })
    }

    pub fn set_pane_cwd(&mut self, pane_id: &str, new_cwd: PathBuf) -> bool {
        if self.root.set_leaf_cwd(pane_id, new_cwd.clone()) {
            return true;
        }
        if let Some(fp) = self.floating_panes.iter_mut().find(|fp| fp.id == pane_id) {
            if fp.cwd.as_ref() != Some(&new_cwd) {
                fp.cwd = Some(new_cwd);
                return true;
            }
        }
        false
    }

    pub fn ensure_valid_focus(&mut self) {
        for fp in &mut self.floating_panes {
            fp.clamp_geometry();
        }
        if !self.contains_pane(&self.focused_pane) {
            self.focused_pane = self.root.first_leaf_id();
        }
        if self.root.leaf_count() <= 1
            || self
                .zoomed_pane
                .as_deref()
                .is_some_and(|id| !self.root.contains_pane(id))
        {
            self.zoomed_pane = None;
        }
    }

    pub fn split_focused(&mut self, axis: SplitAxis, fallback_cwd: Option<PathBuf>) -> Option<String> {
        self.split_focused_in(axis, None, fallback_cwd)
    }

    pub fn split_focused_in(
        &mut self,
        axis: SplitAxis,
        preferred_cwd: Option<PathBuf>,
        fallback_cwd: Option<PathBuf>,
    ) -> Option<String> {
        self.ensure_valid_focus();
        let target = if self.root.contains_pane(&self.focused_pane) {
            self.focused_pane.clone()
        } else {
            self.root.first_leaf_id()
        };
        let cwd = preferred_cwd
            .or_else(|| self.root.leaf_cwd(&target))
            .or(fallback_cwd);
        let new_pane_id = self.root.split_pane(&target, axis, cwd)?;
        self.focused_pane = new_pane_id.clone();
        self.zoomed_pane = None;
        Some(new_pane_id)
    }

    pub fn split_pane(
        &mut self,
        pane_id: &str,
        axis: SplitAxis,
        fallback_cwd: Option<PathBuf>,
    ) -> Option<String> {
        self.split_pane_in(pane_id, axis, None, fallback_cwd)
    }

    pub fn split_pane_in(
        &mut self,
        pane_id: &str,
        axis: SplitAxis,
        preferred_cwd: Option<PathBuf>,
        fallback_cwd: Option<PathBuf>,
    ) -> Option<String> {
        let cwd = preferred_cwd
            .or_else(|| self.root.leaf_cwd(pane_id))
            .or(fallback_cwd);
        let new_pane_id = self.root.split_pane(pane_id, axis, cwd)?;
        self.focused_pane = new_pane_id.clone();
        self.zoomed_pane = None;
        Some(new_pane_id)
    }

    /// Close `pane_id`. Returns `true` if panes remain in this tab, or `false`
    /// if the last pane was closed (the tab itself should close).
    pub fn close_pane(&mut self, pane_id: &str) -> bool {
        if let Some(pos) = self.floating_panes.iter().position(|fp| fp.id == pane_id) {
            self.floating_panes.remove(pos);
            if self.focused_pane == pane_id {
                self.focused_pane = self
                    .floating_panes
                    .iter()
                    .rev()
                    .find(|fp| !fp.minimized)
                    .map(|fp| fp.id.clone())
                    .unwrap_or_else(|| self.root.first_leaf_id());
            }
            self.ensure_valid_focus();
            return true;
        }

        let root = std::mem::replace(
            &mut self.root,
            PaneNode::Leaf {
                id: String::new(),
                cwd: None,
                title: None,
            },
        );
        let (remaining, suggested_focus) = root.close_pane(pane_id);
        match remaining {
            Some(next_root) => {
                self.root = next_root;
                if self.focused_pane == pane_id {
                    self.focused_pane = suggested_focus.unwrap_or_else(|| self.root.first_leaf_id());
                }
                self.ensure_valid_focus();
                true
            }
            None => {
                // If a floating pane exists, promote the topmost one to docked root.
                if let Some(promoted) = self.floating_panes.pop() {
                    let promoted_id = promoted.id.clone();
                    self.root = promoted.into_leaf();
                    self.focused_pane = promoted_id;
                    self.zoomed_pane = None;
                    self.ensure_valid_focus();
                    true
                } else {
                    false
                }
            }
        }
    }

    /// Rearrange `source_pane_id` onto `target_pane_id` at `zone`.
    /// Works for both docked-to-docked moves and floating-to-docked drops.
    pub fn move_pane(
        &mut self,
        source_pane_id: &str,
        target_pane_id: &str,
        zone: PaneDropZone,
    ) -> bool {
        if source_pane_id == target_pane_id || !self.root.contains_pane(target_pane_id) {
            return false;
        }
        // Floating pane dragged onto a docked pane: dock it directly into that zone.
        if let Some(pos) = self.floating_panes.iter().position(|fp| fp.id == source_pane_id) {
            let fp = self.floating_panes.remove(pos);
            let pane_id = fp.id.clone();
            let leaf = fp.into_leaf();
            if self.root.insert_pane_at(target_pane_id, leaf, zone) {
                self.focused_pane = pane_id;
                self.zoomed_pane = None;
                self.ensure_valid_focus();
                return true;
            }
            return false;
        }
        if !self.root.contains_pane(source_pane_id) {
            return false;
        }
        if zone == PaneDropZone::Center {
            let swapped = self.root.swap_panes(source_pane_id, target_pane_id);
            if swapped {
                self.focused_pane = source_pane_id.to_string();
                self.zoomed_pane = None;
            }
            return swapped;
        }
        let root = std::mem::replace(
            &mut self.root,
            PaneNode::Leaf {
                id: String::new(),
                cwd: None,
                title: None,
            },
        );
        let (remaining, extracted) = root.detach_pane(source_pane_id);
        let (Some(mut next_root), Some(leaf)) = (remaining, extracted) else {
            // Shouldn't happen when source != target and both exist.
            return false;
        };
        let inserted = next_root.insert_pane_at(target_pane_id, leaf, zone);
        self.root = next_root;
        if inserted {
            self.focused_pane = source_pane_id.to_string();
            self.zoomed_pane = None;
            self.ensure_valid_focus();
        }
        inserted
    }

    /// Pop a docked pane out into a floating card hovering over the canvas.
    /// Requires at least 2 docked panes so the canvas keeps a base docked pane.
    pub fn float_pane(&mut self, pane_id: &str) -> bool {
        if self.root.leaf_count() <= 1 || !self.root.contains_pane(pane_id) {
            return false;
        }
        let root = std::mem::replace(
            &mut self.root,
            PaneNode::Leaf {
                id: String::new(),
                cwd: None,
                title: None,
            },
        );
        let (remaining, extracted) = root.detach_pane(pane_id);
        let (Some(next_root), Some(PaneNode::Leaf { id, cwd, title })) = (remaining, extracted)
        else {
            return false;
        };
        self.root = next_root;
        let cascade = (self.floating_panes.len() as f32) * 0.035;
        let mut fp = FloatingPane {
            id: id.clone(),
            cwd,
            title,
            x: (0.42 - cascade).max(0.06),
            y: (0.14 + cascade).min(0.32),
            width: 0.52,
            height: 0.68,
            minimized: false,
        };
        fp.clamp_geometry();
        self.floating_panes.push(fp);
        self.focused_pane = id;
        self.zoomed_pane = None;
        self.ensure_valid_focus();
        true
    }

    /// Snap a floating pane back into the docked split tree (splits horizontally on the right).
    pub fn dock_floating_pane(&mut self, pane_id: &str) -> bool {
        let Some(pos) = self.floating_panes.iter().position(|fp| fp.id == pane_id) else {
            return false;
        };
        let fp = self.floating_panes.remove(pos);
        let target_id = if self.root.contains_pane(&self.focused_pane) {
            self.focused_pane.clone()
        } else {
            self.root.first_leaf_id()
        };
        let leaf = fp.into_leaf();
        let inserted = self.root.insert_pane_at(&target_id, leaf, PaneDropZone::Right);
        if inserted {
            self.focused_pane = pane_id.to_string();
            self.zoomed_pane = None;
            self.ensure_valid_focus();
        }
        inserted
    }

    pub fn bring_floating_to_front(&mut self, pane_id: &str) -> bool {
        let Some(pos) = self.floating_panes.iter().position(|fp| fp.id == pane_id) else {
            return false;
        };
        if pos + 1 < self.floating_panes.len() {
            let fp = self.floating_panes.remove(pos);
            self.floating_panes.push(fp);
            return true;
        }
        false
    }

    pub fn set_floating_minimized(&mut self, pane_id: &str, minimized: bool) -> bool {
        let Some(fp) = self.floating_panes.iter_mut().find(|fp| fp.id == pane_id) else {
            return false;
        };
        if fp.minimized == minimized {
            return false;
        }
        fp.minimized = minimized;
        if minimized && self.focused_pane == pane_id {
            self.focused_pane = self
                .floating_panes
                .iter()
                .rev()
                .find(|fp| !fp.minimized)
                .map(|fp| fp.id.clone())
                .unwrap_or_else(|| self.root.first_leaf_id());
        } else if !minimized {
            self.bring_floating_to_front(pane_id);
            self.focused_pane = pane_id.to_string();
        }
        true
    }

    pub fn toggle_zoom(&mut self) -> bool {
        self.ensure_valid_focus();
        if self.root.leaf_count() <= 1 || !self.root.contains_pane(&self.focused_pane) {
            self.zoomed_pane = None;
            return false;
        }
        if self.zoomed_pane.is_some() {
            self.zoomed_pane = None;
        } else {
            self.zoomed_pane = Some(self.focused_pane.clone());
        }
        true
    }

    pub fn clone_fresh(&self) -> Self {
        let root = self.root.clone_fresh();
        let focused_pane = root.first_leaf_id();
        let floating_panes = self.floating_panes.iter().map(FloatingPane::clone_fresh).collect();
        Self {
            id: new_id(),
            title: self.title.clone(),
            root,
            focused_pane,
            zoomed_pane: None,
            floating_panes,
        }
    }
}

/// One terminal page in the sidebar. Every page owns its own multi-tab strip,
/// and each tab owns a recursive binary split tree of panes.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct TerminalPage {
    pub id: String,
    pub name: String,
    /// `Some(true)` when explicitly named by the user, `Some(false)` when the
    /// sidebar should follow the active tab / focused pane's live title, and
    /// `None` for legacy persisted pages (inferred via `is_legacy_auto_name`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub custom_name: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<PathBuf>,
    #[serde(default)]
    pub tabs: Vec<TerminalTab>,
    #[serde(default)]
    pub active_tab: usize,
    /// Whether this page/group is collapsed in the sidebar tree.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub collapsed: bool,
}

impl TerminalPage {
    pub fn new(name: String, cwd: Option<PathBuf>) -> Self {
        let tab = TerminalTab::new(cwd.clone());
        Self {
            id: new_id(),
            name,
            custom_name: Some(false),
            cwd,
            tabs: vec![tab],
            active_tab: 0,
            collapsed: false,
        }
    }

    pub fn has_custom_name(&self) -> bool {
        if let Some(custom) = self.custom_name {
            return custom;
        }
        !is_legacy_auto_name(&self.name, self.cwd.as_deref())
    }

    pub fn ensure_tab(&mut self) {
        if self.tabs.is_empty() {
            self.active_tab = 0;
        } else if self.active_tab >= self.tabs.len() {
            self.active_tab = self.tabs.len() - 1;
        }
        for tab in &mut self.tabs {
            tab.ensure_valid_focus();
        }
    }

    pub fn active_tab(&self) -> Option<&TerminalTab> {
        self.tabs.get(self.active_tab)
    }

    pub fn active_tab_mut(&mut self) -> Option<&mut TerminalTab> {
        self.tabs.get_mut(self.active_tab)
    }

    pub fn add_tab(&mut self) -> usize {
        self.add_tab_with_cwd(None)
    }

    pub fn add_tab_with_cwd(&mut self, cwd: Option<PathBuf>) -> usize {
        let tab = TerminalTab::new(cwd.or_else(|| self.cwd.clone()));
        self.tabs.push(tab);
        self.active_tab = self.tabs.len() - 1;
        self.active_tab
    }

    /// Reorder a tab within this page, keeping `active_tab` tracking the same tab.
    pub fn move_tab(&mut self, from_index: usize, to_index: usize) -> bool {
        let len = self.tabs.len();
        if len < 2 || from_index >= len {
            return false;
        }
        let target = to_index.min(len - 1);
        if from_index == target {
            return false;
        }
        let active_id = self.tabs.get(self.active_tab).map(|t| t.id.clone());
        let tab = self.tabs.remove(from_index);
        self.tabs.insert(target, tab);
        if let Some(aid) = active_id {
            if let Some(pos) = self.tabs.iter().position(|t| t.id == aid) {
                self.active_tab = pos;
            }
        }
        true
    }

    /// Pane IDs directly in this page's tabs (docked and floating).
    pub fn own_pane_ids(&self) -> Vec<String> {
        self.tabs.iter().flat_map(TerminalTab::all_pane_ids).collect()
    }

    pub fn collect_subtree_pane_ids(&self, out: &mut Vec<String>) {
        out.extend(self.own_pane_ids());
    }

    /// Clone this page using fresh IDs.
    pub fn clone_fresh(&self, name: String) -> Self {
        let tabs: Vec<TerminalTab> = if self.tabs.is_empty() {
            vec![TerminalTab::new(self.cwd.clone())]
        } else {
            self.tabs.iter().map(TerminalTab::clone_fresh).collect()
        };
        let active_tab = self.active_tab.min(tabs.len().saturating_sub(1));
        Self {
            id: new_id(),
            name,
            custom_name: Some(self.has_custom_name()),
            cwd: self.cwd.clone(),
            tabs,
            active_tab,
            collapsed: false,
        }
    }
}

/// One CodeAny workspace's flat list of multi-tab terminal pages.
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct WorkspaceTerminals {
    #[serde(default)]
    pub pages: Vec<TerminalPage>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_page: Option<String>,
}

/// Backwards-compatible deserializer that flattens legacy nested `children`,
/// v1 tagged `folder`/`page` nodes, and grouped layouts without losing pages.
impl<'de> Deserialize<'de> for WorkspaceTerminals {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum RawNode {
            LegacyTagged(LegacyTreeNode),
            Page(RawPage),
        }

        #[derive(Deserialize)]
        struct RawPage {
            id: String,
            name: String,
            #[serde(default)]
            custom_name: Option<bool>,
            #[serde(default)]
            cwd: Option<PathBuf>,
            #[serde(default)]
            tabs: Vec<TerminalTab>,
            #[serde(default)]
            active_tab: usize,
            #[serde(default)]
            collapsed: bool,
            #[serde(default)]
            children: Vec<RawNode>,
        }

        #[derive(Deserialize)]
        #[serde(tag = "kind", rename_all = "snake_case")]
        enum LegacyTreeNode {
            Folder {
                #[serde(default)]
                children: Vec<RawNode>,
            },
            Page {
                id: String,
                name: String,
                #[serde(default)]
                cwd: Option<PathBuf>,
                #[serde(default)]
                tabs: Vec<TerminalTab>,
                #[serde(default)]
                active_tab: usize,
            },
        }

        #[derive(Deserialize)]
        struct RawWorkspace {
            #[serde(default, alias = "nodes")]
            pages: Vec<RawNode>,
            #[serde(default)]
            active_page: Option<String>,
        }

        fn ingest(raw: RawNode, pages: &mut Vec<TerminalPage>) {
            match raw {
                RawNode::LegacyTagged(LegacyTreeNode::Folder { children }) => {
                    for child in children {
                        ingest(child, pages);
                    }
                }
                RawNode::LegacyTagged(LegacyTreeNode::Page {
                    id,
                    name,
                    cwd,
                    tabs,
                    active_tab,
                }) => {
                    let mut page = TerminalPage {
                        id,
                        name,
                        custom_name: None,
                        cwd,
                        tabs,
                        active_tab,
                        collapsed: false,
                    };
                    page.ensure_tab();
                    pages.push(page);
                }
                RawNode::Page(raw_page) => {
                    let mut page = TerminalPage {
                        id: raw_page.id,
                        name: raw_page.name,
                        custom_name: raw_page.custom_name,
                        cwd: raw_page.cwd,
                        tabs: raw_page.tabs,
                        active_tab: raw_page.active_tab,
                        collapsed: raw_page.collapsed,
                    };
                    page.ensure_tab();
                    pages.push(page);
                    for child in raw_page.children {
                        ingest(child, pages);
                    }
                }
            }
        }

        let raw = RawWorkspace::deserialize(deserializer)?;
        let mut pages = Vec::new();
        for node in raw.pages {
            ingest(node, &mut pages);
        }
        let mut ws = WorkspaceTerminals {
            pages,
            active_page: raw.active_page,
        };
        ws.ensure_valid();
        Ok(ws)
    }
}

impl WorkspaceTerminals {
    pub fn ensure_valid(&mut self) {
        for page in &mut self.pages {
            page.ensure_tab();
        }
        if self
            .active_page
            .as_deref()
            .is_none_or(|id| self.find_page(id).is_none())
        {
            self.active_page = self.pages.first().map(|p| p.id.clone());
        }
    }

    /// Create an initial page (and at least one tab) if this workspace has none yet.
    pub fn ensure_initial_page(&mut self, default_cwd: Option<PathBuf>) -> String {
        self.ensure_valid();
        if let Some(id) = self.active_page.clone() {
            if let Some(page) = self.find_page_mut(&id) {
                if page.tabs.is_empty() {
                    page.add_tab_with_cwd(default_cwd);
                }
            }
            return id;
        }
        self.create_page(None, None, default_cwd)
    }

    pub fn page_count(&self) -> usize {
        self.pages.len()
    }

    pub fn next_page_name(&self) -> String {
        default_shell_name()
    }

    /// Create a new flat terminal page.
    pub fn create_page(
        &mut self,
        _parent_unused: Option<&str>,
        name: Option<String>,
        cwd: Option<PathBuf>,
    ) -> String {
        let explicit_name = name
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        let has_explicit = explicit_name.is_some();
        let name = explicit_name.unwrap_or_else(|| self.next_page_name());
        let mut page = TerminalPage::new(name, cwd);
        page.custom_name = Some(has_explicit);
        let page_id = page.id.clone();
        self.pages.push(page);
        self.active_page = Some(page_id.clone());
        page_id
    }

    pub fn duplicate_page(&mut self, page_id: &str) -> Option<String> {
        let pos = self.pages.iter().position(|p| p.id == page_id)?;
        let existing = &self.pages[pos];
        let copy_name = if existing.has_custom_name() {
            format!("{} copy", existing.name)
        } else {
            self.next_page_name()
        };
        let copy = existing.clone_fresh(copy_name);
        let copy_id = copy.id.clone();
        self.pages.insert(pos + 1, copy);
        self.active_page = Some(copy_id.clone());
        Some(copy_id)
    }

    pub fn rename_page(&mut self, page_id: &str, new_name: &str) -> bool {
        let trimmed = new_name.trim();
        let Some(page) = self.find_page_mut(page_id) else {
            return false;
        };
        if trimmed.is_empty() {
            page.custom_name = Some(false);
            return true;
        }
        page.name = trimmed.to_string();
        page.custom_name = Some(true);
        true
    }

    pub fn set_page_cwd(&mut self, page_id: &str, cwd: Option<PathBuf>) -> bool {
        let Some(page) = self.find_page_mut(page_id) else {
            return false;
        };
        page.cwd = cwd;
        true
    }

    /// Delete a page. Returns all pane IDs that were removed.
    pub fn delete_page(&mut self, page_id: &str) -> Vec<String> {
        let Some(pos) = self.pages.iter().position(|p| p.id == page_id) else {
            return Vec::new();
        };
        let removed = self.pages.remove(pos);
        let pane_ids = removed.own_pane_ids();
        self.ensure_valid();
        pane_ids
    }

    /// Reorder a page in the sidebar list.
    pub fn move_page(&mut self, page_id: &str, to_index: usize) -> bool {
        let len = self.pages.len();
        if len < 2 {
            return false;
        }
        let Some(from_index) = self.pages.iter().position(|p| p.id == page_id) else {
            return false;
        };
        let target = to_index.min(len - 1);
        if from_index == target {
            return false;
        }
        let page = self.pages.remove(from_index);
        self.pages.insert(target, page);
        true
    }

    /// Move a tab from `source_page_id` into `target_page_id` (activating it there).
    /// Preserves all live pane IDs so running shells/agents never restart.
    pub fn move_tab_to_page(
        &mut self,
        source_page_id: &str,
        tab_id: &str,
        target_page_id: &str,
    ) -> bool {
        if source_page_id == target_page_id {
            return false;
        }
        if self.find_page(target_page_id).is_none() {
            return false;
        }
        let extracted = {
            let Some(src) = self.find_page_mut(source_page_id) else {
                return false;
            };
            let Some(pos) = src.tabs.iter().position(|t| t.id == tab_id) else {
                return false;
            };
            let tab = src.tabs.remove(pos);
            if src.tabs.is_empty() {
                src.active_tab = 0;
            } else if src.active_tab >= src.tabs.len() {
                src.active_tab = src.tabs.len() - 1;
            } else if pos < src.active_tab {
                src.active_tab -= 1;
            }
            tab
        };
        if let Some(dst) = self.find_page_mut(target_page_id) {
            dst.collapsed = false;
            dst.tabs.push(extracted);
            dst.active_tab = dst.tabs.len() - 1;
            self.active_page = Some(target_page_id.to_string());
            return true;
        }
        false
    }

    /// Move a live pane into another tab (splitting right) or into a new tab
    /// (`target_tab_id == None`), preserving its pane ID and running PTY.
    pub fn move_pane_to_tab(
        &mut self,
        source_page_id: &str,
        source_tab_id: &str,
        pane_id: &str,
        target_page_id: &str,
        target_tab_id: Option<&str>,
    ) -> bool {
        if source_page_id == target_page_id && target_tab_id == Some(source_tab_id) {
            return false;
        }
        if self.find_page(target_page_id).is_none() {
            return false;
        }
        // If dragging the sole pane of a tab onto the same page's `+` button, nothing to detach.
        if source_page_id == target_page_id && target_tab_id.is_none() {
            let is_sole_pane = self
                .find_page(source_page_id)
                .and_then(|p| p.tabs.iter().find(|t| t.id == source_tab_id))
                .is_some_and(|t| t.root.leaf_count() == 1 && t.floating_panes.is_empty());
            if is_sole_pane {
                return false;
            }
        }

        // Extract the pane leaf from source tab without killing its PTY.
        let extracted_leaf = {
            let Some(src_page) = self.find_page_mut(source_page_id) else {
                return false;
            };
            let Some(tab_pos) = src_page.tabs.iter().position(|t| t.id == source_tab_id) else {
                return false;
            };
            let tab = &mut src_page.tabs[tab_pos];
            if let Some(fpos) = tab.floating_panes.iter().position(|fp| fp.id == pane_id) {
                let fp = tab.floating_panes.remove(fpos);
                if tab.focused_pane == pane_id {
                    tab.focused_pane = tab.root.first_leaf_id();
                }
                tab.ensure_valid_focus();
                fp.into_leaf()
            } else if tab.root.contains_pane(pane_id) {
                let root = std::mem::replace(
                    &mut tab.root,
                    PaneNode::Leaf {
                        id: String::new(),
                        cwd: None,
                        title: None,
                    },
                );
                let (remaining, extracted) = root.detach_pane(pane_id);
                let Some(leaf) = extracted else {
                    if let Some(r) = remaining {
                        tab.root = r;
                    }
                    return false;
                };
                match remaining {
                    Some(next_root) => {
                        tab.root = next_root;
                        if tab.focused_pane == pane_id {
                            tab.focused_pane = tab.root.first_leaf_id();
                        }
                        tab.ensure_valid_focus();
                    }
                    None => {
                        if let Some(promoted) = tab.floating_panes.pop() {
                            let pid = promoted.id.clone();
                            tab.root = promoted.into_leaf();
                            tab.focused_pane = pid;
                            tab.zoomed_pane = None;
                            tab.ensure_valid_focus();
                        } else {
                            src_page.tabs.remove(tab_pos);
                            if src_page.tabs.is_empty() {
                                src_page.active_tab = 0;
                            } else if src_page.active_tab >= src_page.tabs.len() {
                                src_page.active_tab = src_page.tabs.len() - 1;
                            } else if tab_pos < src_page.active_tab {
                                src_page.active_tab -= 1;
                            }
                        }
                    }
                }
                leaf
            } else {
                return false;
            }
        };

        let Some(dst_page) = self.find_page_mut(target_page_id) else {
            return false;
        };
        if let Some(dst_tab_id) = target_tab_id {
            if let Some(dst_pos) = dst_page.tabs.iter().position(|t| t.id == dst_tab_id) {
                let dst_tab = &mut dst_page.tabs[dst_pos];
                let anchor = if dst_tab.root.contains_pane(&dst_tab.focused_pane) {
                    dst_tab.focused_pane.clone()
                } else {
                    dst_tab.root.first_leaf_id()
                };
                dst_tab.root.insert_pane_at(&anchor, extracted_leaf, PaneDropZone::Right);
                dst_tab.focused_pane = pane_id.to_string();
                dst_tab.zoomed_pane = None;
                dst_tab.ensure_valid_focus();
                dst_page.active_tab = dst_pos;
                self.active_page = Some(target_page_id.to_string());
                return true;
            }
        }
        let new_tab = TerminalTab {
            id: new_id(),
            title: None,
            root: extracted_leaf,
            focused_pane: pane_id.to_string(),
            zoomed_pane: None,
            floating_panes: Vec::new(),
        };
        dst_page.collapsed = false;
        dst_page.tabs.push(new_tab);
        dst_page.active_tab = dst_page.tabs.len() - 1;
        self.active_page = Some(target_page_id.to_string());
        true
    }

    pub fn find_page(&self, page_id: &str) -> Option<&TerminalPage> {
        self.pages.iter().find(|p| p.id == page_id)
    }

    pub fn find_page_mut(&mut self, page_id: &str) -> Option<&mut TerminalPage> {
        self.pages.iter_mut().find(|p| p.id == page_id)
    }

    pub fn active_page(&self) -> Option<&TerminalPage> {
        self.active_page.as_deref().and_then(|id| self.find_page(id))
    }

    pub fn active_page_mut(&mut self) -> Option<&mut TerminalPage> {
        let id = self.active_page.clone()?;
        self.find_page_mut(&id)
    }

    pub fn toggle_page_collapsed(&mut self, page_id: &str) -> bool {
        let Some(page) = self.find_page_mut(page_id) else {
            return false;
        };
        page.collapsed = !page.collapsed;
        true
    }

    pub fn set_page_collapsed(&mut self, page_id: &str, collapsed: bool) -> bool {
        let Some(page) = self.find_page_mut(page_id) else {
            return false;
        };
        if page.collapsed == collapsed {
            return false;
        }
        page.collapsed = collapsed;
        true
    }

    pub fn find_tab(&self, tab_id: &str) -> Option<(&TerminalPage, usize, &TerminalTab)> {
        for page in &self.pages {
            if let Some((ix, tab)) = page.tabs.iter().enumerate().find(|(_, t)| t.id == tab_id) {
                return Some((page, ix, tab));
            }
        }
        None
    }

    pub fn find_tab_by_id_mut(&mut self, tab_id: &str) -> Option<&mut TerminalTab> {
        for page in &mut self.pages {
            if let Some(tab) = page.tabs.iter_mut().find(|t| t.id == tab_id) {
                return Some(tab);
            }
        }
        None
    }

    pub fn contains_tab(&self, tab_id: &str) -> bool {
        self.find_tab(tab_id).is_some()
    }

    /// Make `tab_id` the active tab in its owning page, and make that page the active page.
    pub fn activate_tab(&mut self, tab_id: &str) -> bool {
        for page in &mut self.pages {
            if let Some(ix) = page.tabs.iter().position(|t| t.id == tab_id) {
                page.active_tab = ix;
                self.active_page = Some(page.id.clone());
                return true;
            }
        }
        false
    }

    pub fn active_tab_id(&self) -> Option<String> {
        self.active_page()
            .and_then(TerminalPage::active_tab)
            .map(|t| t.id.clone())
    }

    /// Delete a specific terminal tab from a page. Returns its removed pane IDs.
    pub fn delete_tab(&mut self, page_id: &str, tab_id: &str) -> Option<Vec<String>> {
        let page = self.find_page_mut(page_id)?;
        let pos = page.tabs.iter().position(|t| t.id == tab_id)?;
        let removed = page.tabs.remove(pos);
        if page.tabs.is_empty() {
            page.active_tab = 0;
        } else if page.active_tab >= page.tabs.len() {
            page.active_tab = page.tabs.len() - 1;
        } else if pos < page.active_tab {
            page.active_tab -= 1;
        }
        Some(removed.all_pane_ids())
    }

    /// Duplicate a specific terminal tab inside `page_id`, returning the new tab's id.
    pub fn duplicate_tab_by_id(&mut self, page_id: &str, tab_id: &str) -> Option<String> {
        let page = self.find_page_mut(page_id)?;
        let pos = page.tabs.iter().position(|t| t.id == tab_id)?;
        let copy = page.tabs[pos].clone_fresh();
        let copy_id = copy.id.clone();
        let insert_at = (pos + 1).min(page.tabs.len());
        page.tabs.insert(insert_at, copy);
        page.active_tab = insert_at;
        page.collapsed = false;
        self.active_page = Some(page_id.to_string());
        Some(copy_id)
    }

    pub fn set_pane_cwd(&mut self, pane_id: &str, cwd: PathBuf) -> bool {
        for page in &mut self.pages {
            for tab in &mut page.tabs {
                if tab.set_pane_cwd(pane_id, cwd.clone()) {
                    return true;
                }
            }
        }
        false
    }

    /// Every page as `(id, name, cwd)` for search palette.
    pub fn all_pages(&self) -> Vec<(String, String, Option<PathBuf>)> {
        self.pages
            .iter()
            .map(|p| (p.id.clone(), p.name.clone(), p.cwd.clone()))
            .collect()
    }
}

/// Top-level persisted store across all CodeAny workspaces.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct TerminalWorkspaceStore {
    #[serde(default = "default_version")]
    pub version: u32,
    #[serde(default)]
    pub workspaces: HashMap<String, WorkspaceTerminals>,
}

impl Default for TerminalWorkspaceStore {
    fn default() -> Self {
        Self {
            version: STORE_VERSION,
            workspaces: HashMap::new(),
        }
    }
}

impl TerminalWorkspaceStore {
    pub fn workspace_key(workspace_id: Option<&str>) -> String {
        workspace_id
            .filter(|id| !id.is_empty())
            .unwrap_or("local")
            .to_string()
    }

    pub fn load() -> Self {
        let mut store: Self = crate::db::Db::open(&crate::paths::database())
            .ok()
            .and_then(|db| db.setting(STORE_SETTING_KEY))
            .unwrap_or_default();
        for ws in store.workspaces.values_mut() {
            ws.ensure_valid();
        }
        store
    }

    pub fn save(&self) {
        if let Ok(db) = crate::db::Db::open(&crate::paths::database()) {
            db.set_setting(STORE_SETTING_KEY, self);
        }
    }

    pub fn workspace_mut(&mut self, workspace_id: Option<&str>) -> &mut WorkspaceTerminals {
        let key = Self::workspace_key(workspace_id);
        self.workspaces.entry(key).or_default()
    }

    pub fn workspace(&self, workspace_id: Option<&str>) -> Option<&WorkspaceTerminals> {
        let key = Self::workspace_key(workspace_id);
        self.workspaces.get(&key)
    }
}

// ---- Recursive page tree helpers --------------------------------------------

/// Default shell name (e.g. `zsh`, `bash`, `fish`, `PowerShell`) used as the
/// default title for pages/tabs before a live terminal title arrives.
pub fn default_shell_name() -> String {
    if cfg!(windows) {
        return "PowerShell".into();
    }
    std::env::var("SHELL")
        .ok()
        .and_then(|shell| {
            std::path::Path::new(&shell)
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
        })
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "sh".into())
}

/// Condense noisy shell OSC titles like `user@host:~/a/b/project` or
/// `/Users/me/code/project` into the short basename (`project` or `~`),
/// while preserving agent and command titles (`Claude Code`, `vim main.rs`, etc.).
pub fn shorten_terminal_title(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let path_part = if let Some((prefix, rest)) = trimmed.split_once(':') {
        let rest = rest.trim();
        let is_user_host = prefix.contains('@')
            && !prefix.chars().any(char::is_whitespace)
            && !prefix.is_empty();
        if is_user_host
            && (rest == "~"
                || rest.starts_with("~/")
                || rest.starts_with('/')
                || rest.starts_with("\\\\"))
        {
            Some(rest)
        } else {
            None
        }
    } else if trimmed == "~" || trimmed.starts_with("~/") || trimmed.starts_with('/') {
        if !trimmed.contains(" — ") && !trimmed.contains(" - ") {
            Some(trimmed)
        } else {
            None
        }
    } else {
        None
    };

    if let Some(path) = path_part {
        let stripped = path.trim_end_matches(['/', '\\']);
        if stripped.is_empty() {
            return "/".to_string();
        }
        if stripped == "~" {
            return "~".to_string();
        }
        if let Some(base) = stripped.rsplit(['/', '\\']).next().filter(|s| !s.is_empty()) {
            return base.to_string();
        }
    }

    trimmed.to_string()
}

/// Format a local path with `~` replacing the user's home directory
/// (e.g. `/Users/me/code/app` → `~/code/app`, `/Users/me` → `~`).
pub fn abbreviate_home_path(path: &std::path::Path) -> String {
    let home = crate::paths::user_home();
    if path == home {
        return "~".to_string();
    }
    if let Ok(rel) = path.strip_prefix(&home) {
        let rel_str = rel.to_string_lossy();
        if rel_str.is_empty() {
            return "~".to_string();
        }
        return format!("~/{rel_str}");
    }
    path.to_string_lossy().into_owned()
}

/// Extract an abbreviated working directory string (like `~` or `~/code/app`)
/// from a shell OSC title (`user@host:~/code/app` or `~/code/app`) or fallback `cwd`.
pub fn extract_terminal_path(
    raw_title: Option<&str>,
    fallback_cwd: Option<&std::path::Path>,
) -> Option<String> {
    if let Some(raw) = raw_title.map(str::trim).filter(|s| !s.is_empty()) {
        if let Some((prefix, rest)) = raw.split_once(':') {
            let rest = rest.trim();
            let is_user_host = prefix.contains('@')
                && !prefix.chars().any(char::is_whitespace)
                && !prefix.is_empty();
            if is_user_host
                && (rest == "~" || rest.starts_with("~/") || rest.starts_with('/'))
            {
                return Some(if rest.starts_with('/') {
                    abbreviate_home_path(std::path::Path::new(rest))
                } else {
                    rest.to_string()
                });
            }
        } else if (raw == "~" || raw.starts_with("~/") || raw.starts_with('/'))
            && !raw.contains(" — ")
            && !raw.contains(" - ")
        {
            return Some(if raw.starts_with('/') {
                abbreviate_home_path(std::path::Path::new(raw))
            } else {
                raw.to_string()
            });
        }
    }
    fallback_cwd.map(abbreviate_home_path)
}

fn is_legacy_auto_name(name: &str, cwd: Option<&std::path::Path>) -> bool {
    let trimmed = name.trim();
    if trimmed.is_empty() {
        return true;
    }
    if matches!(
        trimmed.to_ascii_lowercase().as_str(),
        "zsh" | "bash" | "sh" | "fish" | "nu" | "pwsh" | "powershell" | "cmd"
    ) {
        return true;
    }
    if let Some(rest) = trimmed.strip_prefix("Terminal ") {
        if !rest.is_empty() && rest.chars().all(|c| c.is_ascii_digit()) {
            return true;
        }
    }
    if let Some(dir_name) = cwd.and_then(|p| p.file_name()).and_then(|n| n.to_str()) {
        if trimmed == dir_name {
            return true;
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn split_close_and_focus_navigation_work() {
        let mut tab = TerminalTab::new(Some(PathBuf::from("/tmp")));
        let p1 = tab.focused_pane.clone();
        assert_eq!(tab.root.leaf_count(), 1);

        let p2 = tab.split_focused(SplitAxis::Horizontal, None).unwrap();
        assert_eq!(tab.focused_pane, p2);
        assert_eq!(tab.root.leaf_count(), 2);
        assert_eq!(tab.root.leaf_cwd(&p2), Some(PathBuf::from("/tmp")));

        let p3 = tab.split_focused(SplitAxis::Vertical, None).unwrap();
        assert_eq!(tab.focused_pane, p3);
        assert_eq!(tab.root.leaf_count(), 3);

        assert_eq!(
            tab.root.neighbor_in_direction(&p3, FocusDirection::Up).as_deref(),
            Some(p2.as_str())
        );
        assert_eq!(
            tab.root.neighbor_in_direction(&p3, FocusDirection::Left).as_deref(),
            Some(p1.as_str())
        );
        assert_eq!(
            tab.root.neighbor_in_direction(&p2, FocusDirection::Down).as_deref(),
            Some(p3.as_str())
        );
        assert_eq!(
            tab.root.neighbor_in_direction(&p1, FocusDirection::Right).as_deref(),
            Some(p2.as_str())
        );
        assert_eq!(tab.root.neighbor_in_direction(&p1, FocusDirection::Left), None);

        assert_eq!(tab.root.cycle_pane(&p1, 1).as_deref(), Some(p2.as_str()));
        assert_eq!(tab.root.cycle_pane(&p3, 1).as_deref(), Some(p1.as_str()));
        assert_eq!(tab.root.cycle_pane(&p1, -1).as_deref(), Some(p3.as_str()));

        assert!(tab.toggle_zoom());
        assert_eq!(tab.zoomed_pane.as_deref(), Some(p3.as_str()));
        assert!(tab.toggle_zoom());
        assert_eq!(tab.zoomed_pane, None);

        assert!(tab.close_pane(&p3));
        assert_eq!(tab.root.leaf_count(), 2);
        assert_eq!(tab.focused_pane, p2);

        assert!(tab.close_pane(&p2));
        assert_eq!(tab.root.leaf_count(), 1);
        assert_eq!(tab.focused_pane, p1);
        assert!(!tab.close_pane(&p1));
    }

    #[test]
    fn flat_pages_and_roundtrip() {
        let mut ws = WorkspaceTerminals::default();
        let p_hello = ws.create_page(None, Some("hello".into()), Some(PathBuf::from("/app")));
        let p_zsh = ws.create_page(None, None, Some(PathBuf::from("/tmp")));

        assert_eq!(ws.page_count(), 2);
        assert!(ws.find_page(&p_hello).unwrap().has_custom_name());
        assert!(!ws.find_page(&p_zsh).unwrap().has_custom_name());

        let tab_ix = ws.find_page_mut(&p_hello).unwrap().add_tab();
        assert_eq!(tab_ix, 1);
        assert_eq!(ws.find_page(&p_hello).unwrap().tabs.len(), 2);

        let json = serde_json::to_string(&ws).unwrap();
        let decoded: WorkspaceTerminals = serde_json::from_str(&json).unwrap();
        assert_eq!(decoded, ws);
    }

    #[test]
    fn flattens_legacy_nested_and_grouped_pages() {
        let legacy = serde_json::json!({
            "groups": [{ "id": "g1", "name": "Work", "expanded": true }],
            "pages": [
                {
                    "id": "p_root",
                    "name": "Work",
                    "group_id": "g1",
                    "tabs": [],
                    "children": [
                        { "id": "p_child", "name": "API", "tabs": [] }
                    ]
                },
                { "id": "p_solo", "name": "Terminal 1", "tabs": [] }
            ],
            "active_page": "p_child"
        });
        let ws: WorkspaceTerminals = serde_json::from_value(legacy).unwrap();
        assert_eq!(ws.page_count(), 3);
        assert_eq!(ws.active_page.as_deref(), Some("p_child"));
        assert!(!ws.find_page("p_solo").unwrap().has_custom_name());
        assert!(ws.find_page("p_child").unwrap().has_custom_name());
    }

    #[test]
    fn shortens_shell_path_titles_and_extracts_paths() {
        assert_eq!(
            shorten_terminal_title("idoubi@mini:~/code/codeany-desktop"),
            "codeany-desktop"
        );
        assert_eq!(shorten_terminal_title("idoubi@mini:~"), "~");
        assert_eq!(shorten_terminal_title("Claude Code"), "Claude Code");
        assert_eq!(
            extract_terminal_path(Some("idoubi@mini:~/code/app"), None).as_deref(),
            Some("~/code/app")
        );
        assert_eq!(
            extract_terminal_path(Some("idoubi@mini:~"), None).as_deref(),
            Some("~")
        );
        assert_eq!(
            extract_terminal_path(Some("Claude Code"), Some(std::path::Path::new("/tmp"))).as_deref(),
            Some("/tmp")
        );
    }

    #[test]
    fn drag_reorders_pages_tabs_and_panes_and_floats_cleanly() {
        let mut ws = WorkspaceTerminals::default();
        let p1 = ws.create_page(None, Some("One".into()), None);
        let p2 = ws.create_page(None, Some("Two".into()), None);
        let p3 = ws.create_page(None, Some("Three".into()), None);

        // Reorder pages.
        assert!(ws.move_page(&p3, 0));
        let ids: Vec<&str> = ws.pages.iter().map(|p| p.id.as_str()).collect();
        assert_eq!(ids, vec![p3.as_str(), p1.as_str(), p2.as_str()]);

        // Reorder tabs within a page while preserving active_tab identity.
        let page = ws.find_page_mut(&p1).unwrap();
        let t0 = page.tabs[0].id.clone();
        page.add_tab();
        let t1 = page.tabs[1].id.clone();
        page.add_tab();
        let t2 = page.tabs[2].id.clone();
        page.active_tab = 1; // t1
        assert!(page.move_tab(1, 0));
        assert_eq!(page.tabs[0].id, t1);
        assert_eq!(page.tabs[1].id, t0);
        assert_eq!(page.tabs[2].id, t2);
        assert_eq!(page.active_tab, 0);

        // Split, swap, move, float, minimize, and dock panes.
        let tab = &mut page.tabs[0];
        let pane_a = tab.focused_pane.clone();
        let pane_b = tab.split_focused(SplitAxis::Horizontal, None).unwrap();
        let pane_c = tab.split_focused(SplitAxis::Vertical, None).unwrap();
        assert_eq!(tab.root.leaf_count(), 3);

        // Center drop swaps A and C in place.
        assert!(tab.move_pane(&pane_a, &pane_c, PaneDropZone::Center));
        assert_eq!(tab.root.leaf_count(), 3);
        assert!(tab.root.contains_pane(&pane_a));
        assert!(tab.root.contains_pane(&pane_c));

        // Edge drop moves A to top of B.
        assert!(tab.move_pane(&pane_a, &pane_b, PaneDropZone::Top));
        assert_eq!(tab.root.leaf_count(), 3);
        assert_eq!(tab.focused_pane, pane_a);

        // Float pane A, minimize, restore, then dock back onto C.
        assert!(tab.float_pane(&pane_a));
        assert_eq!(tab.root.leaf_count(), 2);
        assert_eq!(tab.floating_panes.len(), 1);
        assert!(tab.set_floating_minimized(&pane_a, true));
        assert!(tab.floating_panes[0].minimized);
        assert!(tab.set_floating_minimized(&pane_a, false));
        assert!(!tab.floating_panes[0].minimized);
        assert!(tab.move_pane(&pane_a, &pane_c, PaneDropZone::Bottom));
        assert_eq!(tab.root.leaf_count(), 3);
        assert!(tab.floating_panes.is_empty());

        // Move a pane across tabs preserving its pane ID.
        assert!(ws.move_pane_to_tab(&p1, &t1, &pane_a, &p1, Some(&t0)));
        let p1_ref = ws.find_page(&p1).unwrap();
        assert!(p1_ref.tabs.iter().find(|t| t.id == t0).unwrap().contains_pane(&pane_a));
        assert!(!p1_ref.tabs.iter().find(|t| t.id == t1).unwrap().contains_pane(&pane_a));

        // Move a tab across pages.
        assert!(ws.move_tab_to_page(&p1, &t0, &p2));
        assert!(ws.find_page(&p2).unwrap().tabs.iter().any(|t| t.id == t0));
        assert!(!ws.find_page(&p1).unwrap().tabs.iter().any(|t| t.id == t0));
    }

    #[test]
    fn live_cwd_sync_and_inheritance_for_splits_and_new_tabs() {
        let mut ws = WorkspaceTerminals::default();
        let page_id = ws.create_page(None, None, Some(PathBuf::from("/Users/test")));
        let p1 = ws
            .find_page(&page_id)
            .unwrap()
            .active_tab()
            .unwrap()
            .focused_pane
            .clone();

        // Preferred live cwd overrides stale static leaf_cwd on split.
        let live_dir = PathBuf::from("/Users/test/code/app");
        let p2 = ws
            .find_page_mut(&page_id)
            .unwrap()
            .active_tab_mut()
            .unwrap()
            .split_focused_in(
                SplitAxis::Vertical,
                Some(live_dir.clone()),
                Some(PathBuf::from("/Users/test")),
            )
            .unwrap();
        assert_eq!(
            ws.find_page(&page_id).unwrap().active_tab().unwrap().pane_cwd(&p2),
            Some(live_dir.clone())
        );

        // set_pane_cwd updates the leaf cwd and is idempotent on repeat.
        let sub_dir = PathBuf::from("/Users/test/code/app/sub");
        assert!(ws.set_pane_cwd(&p1, sub_dir.clone()));
        assert!(!ws.set_pane_cwd(&p1, sub_dir.clone()));
        assert_eq!(
            ws.find_page(&page_id).unwrap().active_tab().unwrap().pane_cwd(&p1),
            Some(sub_dir.clone())
        );

        // split_pane_in inherits preferred_cwd when provided, or updated leaf_cwd otherwise.
        let p3 = ws
            .find_page_mut(&page_id)
            .unwrap()
            .active_tab_mut()
            .unwrap()
            .split_pane_in(&p1, SplitAxis::Horizontal, None, Some(PathBuf::from("/Users/test")))
            .unwrap();
        assert_eq!(
            ws.find_page(&page_id).unwrap().active_tab().unwrap().pane_cwd(&p3),
            Some(sub_dir.clone())
        );

        // add_tab_with_cwd starts the new tab in the provided live cwd instead of page.cwd.
        let tab_ix = ws
            .find_page_mut(&page_id)
            .unwrap()
            .add_tab_with_cwd(Some(sub_dir.clone()));
        let new_tab = &ws.find_page(&page_id).unwrap().tabs[tab_ix];
        assert_eq!(new_tab.pane_cwd(&new_tab.focused_pane), Some(sub_dir));
    }
}
