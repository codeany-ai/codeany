---
name: codeany
description: Operate CodeAny across local and connected remote devices via `codeany` CLI or `codeany mcp` — devices, SSH servers, workspaces, projects, coding-agent threads, approvals, bots, group chats, scheduled tasks, Connany connectors, persistent terminals, local/remote files, browser automation, and macOS computer use.
---

# CodeAny Skill

CodeAny runs a unified headless engine (`codeany serve` / `codeany-core`) on every local computer and connected remote server. Both `codeany` CLI and `codeany mcp` expose the exact same capabilities.

## When to Use `codeany`

Use `codeany` whenever the user asks to:
- **Devices & SSH**: list connected devices, add/test SSH servers, pair devices, send/fetch files between devices, or run work on another device (`--device <name>`).
- **Projects & Threads**: list/create/rename workspaces, add/remove projects, start/inspect/message/watch/stop/configure/delete coding-agent threads (locally or on another device), or answer pending permission approvals.
- **Bots & Group Chats**: list/create/edit/delete bots, inspect/update bot memory, privately ask a peer bot/agent (`ask`), or manage and message group chats (`groups`).
- **Scheduled Tasks**: create/list/update/delete/run reminders or recurring jobs (never use system cron).
- **Third-Party Connectors**: authorize and call external SaaS tools managed by Connany (`connectors`).
- **Persistent Terminals**: inspect, create, split, send input to, and read output from managed terminal panes (`term`).
- **Local & Remote Files**: read, list, stat, search, write, edit, mkdir, or remove files on this or another connected device (`fs`).
- **Browser Use & Computer Use**: inspect or operate the user's real browser (via CodeAny extension) or headless Chromium (`browser`), or operate macOS desktop apps (`computer`).

## Global Conventions

- **Machine-readable output**: Pass `--json` to any CLI command when parsing output programmatically.
- **Cross-device targeting**: Almost every command accepts `--device <name>` to execute on another connected device instead of the current machine.
- **MCP vs CLI**:
  - Prefer CodeAny MCP tools when attached (especially for `browser` and `computer`, which return inline screenshots directly in tool results).
  - Otherwise invoke `codeany ... --json` directly via shell.
- **Never edit `~/.codeany/` files directly**: Always use `codeany` CLI or MCP so state stays synchronized across the background service, desktop UI, and paired devices.

## Detailed References

Read a specific reference on demand via `codeany skills show <topic>`:

| Topic | Covers |
|---|---|
| `devices-ssh` | `status`, `doctor`, `devices`, `device`, `ssh`, `pair`, `invite`, `send`, `fetch` |
| `threads-projects` | `workspaces`, `workspace`, `project`, `threads`, `run`, `say`, `show`, `watch`, `stop`, `approve`, `thread configure/delete`, `agents`, `usage` |
| `bots-groups` | `peers`, `ask`, `bots`, `groups` |
| `tasks-connectors` | `tasks`, `connectors` (including OAuth Connect flow) |
| `terminal-fs` | `term` (persistent terminal panes) and `fs` (local & cross-device file operations) |
| `browser-computer` | `browser` (user Chrome extension & headless fallback) and `computer` (macOS desktop automation & approvals) |
