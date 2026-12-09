//! The workspace's unified browser-style tab bar: each tab shows a chat/project/bot
//! thread, a new thread not sent yet, or a terminal canvas (with its own split panes
//! and floating panes). Each workspace keeps one unified row of tabs.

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

    /// Whether any tab shows a concrete thread or terminal (a lone empty new tab cannot be closed).
    pub fn has_open_content(&self) -> bool {
        self.tabs.iter().any(|t| !t.is_new_thread())
    }

    /// Show thread `id` in the active tab, as following a link does, or switch to
    /// the tab that already shows it. If the active tab is a terminal, opens a new
    /// tab instead of replacing the terminal.
    pub fn navigate(&mut self, id: u64) {
        self.normalize();
        if let Some(ix) = self.position_thread(id) {
            self.active = ix;
        } else if self.tabs[self.active].terminal_id().is_some() {
            self.open(id);
        } else {
            self.tabs[self.active] = TabItem::Thread(Some(id));
        }
    }

    /// Show thread `id` in a tab of its own, unless one already shows it. An empty
    /// active tab is used rather than opening another.
    pub fn open(&mut self, id: u64) {
        self.open_item(TabItem::Thread(Some(id)));
    }

    /// Show terminal `tab_id` in a tab of its own, unless one already shows it.
    pub fn open_terminal(&mut self, tab_id: String) {
        self.open_item(TabItem::Terminal { terminal: tab_id });
    }

    /// Show `item` in a tab of its own, unless one already shows it. An empty
    /// active tab is reused rather than opening another.
    pub fn open_item(&mut self, item: TabItem) {
        self.normalize();
        if let Some(ix) = self.tabs.iter().position(|t| *t == item) {
            self.active = ix;
        } else if self.tabs[self.active].is_new_thread() {
            self.tabs[self.active] = item;
        } else {
            self.active += 1;
            self.tabs.insert(self.active, item);
        }
    }

    /// Open the tab for a new thread, always the last one; an empty tab
    /// already open is reused.
    pub fn open_new(&mut self) {
        self.normalize();
        if !self.tabs.last().is_some_and(TabItem::is_new_thread) {
            self.tabs.push(TabItem::Thread(None));
        }
        self.active = self.tabs.len() - 1;
    }

    /// Close tab `ix`, returning its item if it held concrete content. The last
    /// tab closed leaves an empty one, as a window always shows something.
    pub fn close(&mut self, ix: usize) -> Option<TabItem> {
        if ix >= self.tabs.len() {
            return None;
        }
        let closed = self.tabs.remove(ix);
        if self.active > ix || (self.active == ix && ix == self.tabs.len()) {
            self.active = self.active.saturating_sub(1);
        }
        self.normalize();
        (!closed.is_new_thread()).then_some(closed)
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
                    self.close(ix);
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
                self.close(ix);
            } else {
                ix += 1;
            }
        }
        self.normalize();
    }

    /// Merge tabs from a legacy per-project `TabSet` into this unified workspace `TabSet`.
    pub fn merge_from(&mut self, other: TabSet) {
        for item in other.tabs {
            if !item.is_new_thread() && !self.tabs.contains(&item) {
                self.tabs.push(item);
            }
        }
        self.normalize();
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

    fn normalize(&mut self) {
        // The new thread's tab, if open, is the last one, and the only one.
        if let Some(ix) = self.tabs.iter().position(TabItem::is_new_thread) {
            if ix + 1 != self.tabs.len() || self.tabs.iter().filter(|t| t.is_new_thread()).count() > 1 {
                let active = self.tabs.get(self.active).cloned();
                self.tabs.retain(|t| !t.is_new_thread());
                self.tabs.push(TabItem::Thread(None));
                self.active = match active {
                    Some(ref item) if !item.is_new_thread() => {
                        self.tabs.iter().position(|t| t == item).unwrap_or(0)
                    }
                    _ => self.tabs.len() - 1,
                };
            }
        }
        if self.tabs.is_empty() {
            self.tabs.push(TabItem::Thread(None));
        }
        self.active = self.active.min(self.tabs.len() - 1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn behaves_like_browser_tabs() {
        let mut set = TabSet::new(None, None);
        set.navigate(1);
        assert_eq!(set.tabs, [TabItem::thread(1)]);
        set.open_new();
        assert_eq!((set.tabs.clone(), set.active), (vec![TabItem::thread(1), TabItem::new_thread()], 1));
        // A second new tab reuses the empty one.
        set.open_new();
        assert_eq!(set.tabs.len(), 2);
        set.navigate(2);
        set.open(3);
        assert_eq!(
            (set.tabs.clone(), set.active),
            (vec![TabItem::thread(1), TabItem::thread(2), TabItem::thread(3)], 2)
        );
        // An open thread is switched to, not opened twice.
        set.navigate(1);
        assert_eq!(set.active, 0);
        set.cycle(-1);
        assert_eq!(set.active, 2);
        set.cycle(1);
        assert_eq!(set.active, 0);

        assert_eq!(set.close(0), Some(TabItem::thread(1)));
        assert_eq!((set.tabs.clone(), set.active), (vec![TabItem::thread(2), TabItem::thread(3)], 0));
        set.select(1);
        set.close(1);
        assert_eq!((set.tabs.clone(), set.active), (vec![TabItem::thread(2)], 0));
        set.close(0);
        assert_eq!((set.tabs.clone(), set.active), (vec![TabItem::new_thread()], 0));
    }

    #[test]
    fn mixes_threads_and_terminals() {
        let mut set = TabSet::new(None, None);
        set.open(1);
        set.open_terminal("term-a".into());
        assert_eq!(
            (set.tabs.clone(), set.active),
            (vec![TabItem::thread(1), TabItem::terminal("term-a")], 1)
        );
        // Navigating to a thread while on a terminal opens a new tab instead of overwriting the terminal.
        set.navigate(2);
        assert_eq!(
            (set.tabs.clone(), set.active),
            (vec![TabItem::thread(1), TabItem::terminal("term-a"), TabItem::thread(2)], 2)
        );
        // Retaining threads keeps terminals untouched; retaining terminals keeps threads untouched.
        set.retain_threads(|id| id == 1);
        assert_eq!(set.tabs, vec![TabItem::thread(1), TabItem::terminal("term-a")]);
        set.retain_terminals(|id| id != "term-a");
        assert_eq!(set.tabs, vec![TabItem::thread(1)]);
    }

    #[test]
    fn serde_round_trips_legacy_and_terminal_tabs() {
        let legacy = r#"{"project":null,"workspace":"ws","tabs":[1,null,2],"active":0}"#;
        let mut set: TabSet = serde_json::from_str(legacy).unwrap();
        assert_eq!(set.tabs, vec![TabItem::thread(1), TabItem::new_thread(), TabItem::thread(2)]);
        set.open_terminal("t1".into());
        let json = serde_json::to_string(&set).unwrap();
        let back: TabSet = serde_json::from_str(&json).unwrap();
        assert_eq!(back, set);
    }

    #[test]
    fn the_new_tab_is_always_last() {
        let mut set = TabSet {
            project: None,
            workspace: None,
            tabs: vec![TabItem::thread(1), TabItem::new_thread(), TabItem::thread(2)],
            active: 0,
        };
        set.open_new();
        assert_eq!(
            (set.tabs.clone(), set.active),
            (vec![TabItem::thread(1), TabItem::thread(2), TabItem::new_thread()], 2)
        );
        set.select(0);
        set.open(3);
        assert_eq!(
            (set.tabs.clone(), set.active),
            (
                vec![TabItem::thread(1), TabItem::thread(3), TabItem::thread(2), TabItem::new_thread()],
                1
            )
        );
        set.open_new();
        assert_eq!(set.active, 3);
    }

    #[test]
    fn closes_others_and_to_the_right() {
        let mut set = TabSet {
            project: None,
            workspace: None,
            tabs: vec![TabItem::thread(1), TabItem::thread(2), TabItem::new_thread(), TabItem::thread(3)],
            active: 3,
        };
        assert_eq!(set.close_right(1), vec![TabItem::thread(3)]);
        assert_eq!((set.tabs.clone(), set.active), (vec![TabItem::thread(1), TabItem::thread(2)], 1));
        assert_eq!(set.close_others(1), vec![TabItem::thread(1)]);
        assert_eq!((set.tabs.clone(), set.active), (vec![TabItem::thread(2)], 0));
        assert!(set.close_right(0).is_empty());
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
        assert_eq!((set.tabs.clone(), set.active), (vec![TabItem::thread(1), TabItem::new_thread()], 1));
        set.retain_threads(|_| false);
        assert_eq!(set.tabs, [TabItem::new_thread()]);
    }
}
