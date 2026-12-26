//! The workspace's unified top tab bar: shows at most one active tab at a time
//! (a chat/project/bot thread, an unsent new thread, or a terminal canvas).
//! Switching threads, bots, or terminals replaces the active tab instead of
//! accumulating multiple tabs.

use std::path::PathBuf;

use serde::{Deserialize, Serialize};

/// One entry in a workspace's unified tab strip.
///
/// Serialized untagged for seamless backwards compatibility with legacy
/// `Vec<Option<u64>>` tab lists (`42` -> `Thread(Some(42))`, `null` -> `Thread(None)`,
/// `{"terminal":"..."}` -> `Terminal`).
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(untagged)]
pub enum TabItem {
    /// A terminal canvas (`TerminalTab.id`) from `TerminalWorkspaceStore`.
    Terminal { terminal: String },
    /// A chat / project / bot thread (`Some(id)`), or an unsent new thread (`None`).
    Thread(Option<u64>),
}

impl TabItem {
    pub fn thread(id: u64) -> Self {
        Self::Thread(Some(id))
    }

    pub fn new_thread() -> Self {
        Self::Thread(None)
    }

    pub fn terminal(id: impl Into<String>) -> Self {
        Self::Terminal { terminal: id.into() }
    }

    pub fn thread_id(&self) -> Option<u64> {
        match self {
            Self::Thread(id) => *id,
            Self::Terminal { .. } => None,
        }
    }

    pub fn terminal_id(&self) -> Option<&str> {
        match self {
            Self::Terminal { terminal } => Some(terminal.as_str()),
            Self::Thread(_) => None,
        }
    }

    pub fn is_new_thread(&self) -> bool {
        matches!(self, Self::Thread(None))
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct TabSet {
    #[serde(default)]
    pub project: Option<PathBuf>,
    /// The workspace these tabs belong to; `None` for tabs saved before
    /// workspaces, which the first workspace to open them adopts.
    #[serde(default)]
    pub workspace: Option<String>,
    /// Each tab's content (thread, empty new thread, or terminal canvas).
    pub tabs: Vec<TabItem>,
    pub active: usize,
}

impl TabSet {
    pub fn new(project: Option<PathBuf>, workspace: Option<String>) -> Self {
        Self {
            project,
            workspace,
            tabs: vec![TabItem::Thread(None)],
            active: 0,
        }
    }

    /// The active tab item.
    pub fn current_item(&self) -> Option<&TabItem> {
        self.tabs.get(self.active)
    }

    /// The active tab's thread, if it shows a thread.
    pub fn current(&self) -> Option<u64> {
        self.current_item().and_then(TabItem::thread_id)
    }

    /// The active tab's terminal id, if it shows a terminal.
    pub fn current_terminal(&self) -> Option<&str> {
        self.current_item().and_then(TabItem::terminal_id)
    }

    /// Whether the tab shows a concrete thread or terminal (a lone empty new tab cannot be closed).
    pub fn has_open_content(&self) -> bool {
        self.current_item().is_some_and(|t| !t.is_new_thread())
    }

    /// Show thread `id` in the single active tab.
    pub fn navigate(&mut self, id: u64) {
        self.open_item(TabItem::Thread(Some(id)));
    }

    /// Show thread `id` in the single active tab.
    pub fn open(&mut self, id: u64) {
        self.open_item(TabItem::Thread(Some(id)));
    }

    /// Show terminal `tab_id` in the single active tab.
    pub fn open_terminal(&mut self, tab_id: String) {
        self.open_item(TabItem::Terminal { terminal: tab_id });
    }

    /// Replace the active tab with `item`, keeping at most one tab open.
    pub fn open_item(&mut self, item: TabItem) {
        self.tabs.clear();
        self.tabs.push(item);
        self.active = 0;
    }

    /// Switch the single tab to an empty new thread.
    pub fn open_new(&mut self) {
        self.open_item(TabItem::Thread(None));
    }

    /// Close tab `ix`, returning its item if it held concrete content. The last
    /// tab closed leaves an empty one, as a window always shows something.
    pub fn close(&mut self, ix: usize) -> Option<TabItem> {
        let closed = self.remove_at(ix)?;
        self.normalize();
        (!closed.is_new_thread()).then_some(closed)
    }

    fn remove_at(&mut self, ix: usize) -> Option<TabItem> {
        if ix >= self.tabs.len() {
            return None;
        }
        let closed = self.tabs.remove(ix);
        if self.active > ix || (self.active == ix && ix == self.tabs.len()) {
            self.active = self.active.saturating_sub(1);
        }
        Some(closed)
    }

    /// Close every tab but `ix`; returns the concrete items that were closed.
    pub fn close_others(&mut self, ix: usize) -> Vec<TabItem> {
        if ix >= self.tabs.len() {
            return Vec::new();
        }
        let kept = self.tabs[ix].clone();
        let closed = self
            .tabs
            .iter()
            .enumerate()
            .filter(|(i, _)| *i != ix)
            .filter(|(_, t)| !t.is_new_thread())
            .map(|(_, t)| t.clone())
            .collect();
        self.tabs = vec![kept];
        self.active = 0;
        closed
    }

    /// Close the tabs after `ix`; returns the concrete items that were closed.
    pub fn close_right(&mut self, ix: usize) -> Vec<TabItem> {
        if ix + 1 >= self.tabs.len() {
            return Vec::new();
        }
        let closed = self
            .tabs
            .split_off(ix + 1)
            .into_iter()
            .filter(|t| !t.is_new_thread())
            .collect();
        self.active = self.active.min(ix);
        closed
    }

    pub fn select(&mut self, ix: usize) {
        if ix < self.tabs.len() {
            self.active = ix;
        }
    }

    /// Move `delta` tabs along, wrapping around.
    pub fn cycle(&mut self, delta: isize) {
        self.normalize();
        let len = self.tabs.len() as isize;
        self.active = (self.active as isize + delta).rem_euclid(len) as usize;
    }

    /// Close every thread tab for which `keep` is false (terminal tabs are untouched).
    pub fn retain_threads(&mut self, keep: impl Fn(u64) -> bool) {
        let mut ix = 0;
        while ix < self.tabs.len() {
            match self.tabs[ix] {
                TabItem::Thread(Some(id)) if !keep(id) => {
                    self.remove_at(ix);
                }
                _ => ix += 1,
            }
        }
        self.normalize();
    }

    /// Close every terminal tab for which `keep` is false (thread tabs are untouched).
    pub fn retain_terminals(&mut self, keep: impl Fn(&str) -> bool) {
        let mut ix = 0;
        while ix < self.tabs.len() {
            let drop_it = matches!(&self.tabs[ix], TabItem::Terminal { terminal } if !keep(terminal));
            if drop_it {
                self.remove_at(ix);
            } else {
                ix += 1;
            }
        }
        self.normalize();
    }

    /// Merge a legacy per-project `TabSet` into this unified workspace `TabSet`,
    /// keeping at most one active tab.
    pub fn merge_from(&mut self, mut other: TabSet) {
        self.normalize();
        other.normalize();
        if self.tabs[0].is_new_thread() && !other.tabs[0].is_new_thread() {
            self.tabs[0] = other.tabs.remove(0);
        }
        self.active = 0;
    }

    pub fn contains_thread(&self, id: u64) -> bool {
        self.position_thread(id).is_some()
    }

    pub fn contains_terminal(&self, tab_id: &str) -> bool {
        self.tabs.iter().any(|t| t.terminal_id() == Some(tab_id))
    }

    fn position_thread(&self, id: u64) -> Option<usize> {
        self.tabs.iter().position(|t| *t == TabItem::Thread(Some(id)))
    }

    /// Enforce the single-tab invariant: keep only the active tab, or an empty
    /// new-thread tab when none exists.
    pub fn normalize(&mut self) {
        if self.tabs.is_empty() {
            self.tabs.push(TabItem::Thread(None));
            self.active = 0;
            return;
        }
        if self.tabs.len() == 1 {
            self.active = 0;
            return;
        }
        let ix = self.active.min(self.tabs.len() - 1);
        let active = self.tabs.swap_remove(ix);
        self.tabs.clear();
        self.tabs.push(active);
        self.active = 0;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keeps_at_most_one_tab() {
        let mut set = TabSet::new(None, None);
        set.navigate(1);
        assert_eq!((set.tabs.clone(), set.active), (vec![TabItem::thread(1)], 0));
        set.open_new();
        assert_eq!((set.tabs.clone(), set.active), (vec![TabItem::new_thread()], 0));
        set.open(2);
        assert_eq!((set.tabs.clone(), set.active), (vec![TabItem::thread(2)], 0));
        set.open(3);
        assert_eq!((set.tabs.clone(), set.active), (vec![TabItem::thread(3)], 0));
        set.cycle(-1);
        assert_eq!(set.active, 0);
        set.cycle(1);
        assert_eq!(set.active, 0);

        assert_eq!(set.close(0), Some(TabItem::thread(3)));
        assert_eq!((set.tabs.clone(), set.active), (vec![TabItem::new_thread()], 0));
        assert_eq!(set.close(0), None);
        assert_eq!((set.tabs.clone(), set.active), (vec![TabItem::new_thread()], 0));
    }

    #[test]
    fn switches_between_threads_and_terminals_in_single_tab() {
        let mut set = TabSet::new(None, None);
        set.open(1);
        set.open_terminal("term-a".into());
        assert_eq!(
            (set.tabs.clone(), set.active),
            (vec![TabItem::terminal("term-a")], 0)
        );
        // Navigating to a thread replaces the active terminal tab in the top bar.
        set.navigate(2);
        assert_eq!(
            (set.tabs.clone(), set.active),
            (vec![TabItem::thread(2)], 0)
        );
        set.open_terminal("term-a".into());
        set.retain_threads(|_| false);
        assert_eq!(set.tabs, vec![TabItem::terminal("term-a")]);
        set.retain_terminals(|id| id != "term-a");
        assert_eq!(set.tabs, vec![TabItem::new_thread()]);
    }

    #[test]
    fn serde_round_trips_legacy_and_terminal_tabs() {
        let legacy = r#"{"project":null,"workspace":"ws","tabs":[1,null,2],"active":2}"#;
        let mut set: TabSet = serde_json::from_str(legacy).unwrap();
        set.normalize();
        assert_eq!((set.tabs.clone(), set.active), (vec![TabItem::thread(2)], 0));
        set.open_terminal("t1".into());
        let json = serde_json::to_string(&set).unwrap();
        let back: TabSet = serde_json::from_str(&json).unwrap();
        assert_eq!(back, set);
    }

    #[test]
    fn drops_tabs_of_gone_threads() {
        let mut set = TabSet {
            project: None,
            workspace: None,
            tabs: vec![TabItem::thread(1), TabItem::thread(2), TabItem::new_thread(), TabItem::thread(3)],
            active: 3,
        };
        set.retain_threads(|id| id != 2 && id != 3);
        assert_eq!((set.tabs.clone(), set.active), (vec![TabItem::new_thread()], 0));
        set.open(1);
        set.retain_threads(|_| false);
        assert_eq!(set.tabs, [TabItem::new_thread()]);
    }
}
