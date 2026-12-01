//! Ids of what CodeAny makes, but threads: `<prefix>_<UUIDv7>`, such as
//! `bot_0193…`. The prefix says what it names; UUIDv7 starts with the time
//! it was made, so ids sort by age, and is random after, so two devices
//! never make the same one. Threads (a group's chat among them) keep their
//! numeric ids, which the database, sync and the mobile API are built on.
//!
//! Ids made before carry other forms; nothing reads meaning into an id.

pub const AGENT: &str = "agt";
pub const BOT: &str = "bot";
pub const GROUP: &str = "grp";
pub const WORKTREE: &str = "wt";
pub const WORKSPACE: &str = "ws";
pub const TASK: &str = "task";

/// A new id for a thing of kind `prefix`.
pub fn new(prefix: &str) -> String {
    format!("{prefix}_{}", uuid::Uuid::now_v7().simple())
}

#[cfg(test)]
mod tests {
    use super::{BOT, new};

    #[test]
    fn ids_name_their_kind_and_sort_by_age() {
        let (a, b) = (new(BOT), new(BOT));
        assert!(a.starts_with("bot_") && a.len() == 4 + 32, "{a}");
        assert!(a.chars().skip(4).all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase()));
        assert_ne!(a, b);
        assert!(a < b);
    }
}
