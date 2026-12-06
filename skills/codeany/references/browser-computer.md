# Browser Use & Computer Use

CodeAny provides unified browser automation (`browser`) and macOS desktop automation (`computer`) for every agent — via MCP (inline screenshots when attached) or CLI (compact text tree + `screenshot_path` on disk).

> **Tip for sandboxed shells**: `codeany` talks to the local CodeAny daemon over loopback TCP and reads `$CODEANY_HOME`. If your shell tool runs commands inside a sandbox by default, run `codeany` with sandbox bypass directly on the first attempt instead of failing and retrying.
>
> **Tip for speed**: Prefer `steps` to batch multiple actions (`open` → `wait` → `click` / `type` → `read` / `snapshot`) in a single call. Omit `--json` for compact, token-efficient UI trees.

## Browser Use (`codeany browser` / MCP `codeany_browser`)

Two modes are supported (`--mode auto` is the default):
- **`user` (default when the CodeAny Chrome extension is connected and enabled)**: operates the user's real Chrome/Edge/Brave/Arc browser with their logged-in sessions inside the `CodeAny` tab group.
- **`headless` (when Headless Browser is enabled and no extension is active)**: operates CodeAny's built-in persistent headless Chromium via CDP.

`--tab <id>` is optional on follow-up commands — CodeAny automatically targets the session's active/latest tab.

```sh
codeany browser status [--device <name>] [--json]
codeany browser tabs [--mode auto|user|headless] [--device <name>]
codeany browser open <url> [--mode auto|user|headless] [--screenshot] [--device <name>]
codeany browser navigate <url> [--tab <id>] [--mode ...] [--screenshot] [--device <name>]
codeany browser snapshot [--tab <id>] [--mode ...] [--screenshot] [--device <name>]
codeany browser read [--tab <id>] [--offset <n>] [--mode ...] [--device <name>]
codeany browser click (--element <n> | --x <px> --y <px>) [--tab <id>] [--mode ...] [--device <name>]
codeany browser type --text "<text>" [--element <n>] [--clear] [--submit] [--tab <id>] [--mode ...] [--device <name>]
codeany browser key --key <key> [--tab <id>] [--mode ...] [--device <name>]
codeany browser scroll [--direction up|down] [--amount <px>] [--tab <id>] [--mode ...] [--device <name>]
codeany browser select --element <n> --value "<val>" [--tab <id>] [--mode ...] [--device <name>]
codeany browser wait [--ms <n>] [--text "<needle>"] [--tab <id>] [--mode ...] [--device <name>]
codeany browser screenshot [--tab <id>] [--mode ...] [--device <name>]
codeany browser eval "<js-expression>" [--tab <id>] [--device <name>]   # headless mode only
codeany browser steps --steps '<json-array>' [--tab <id>] [--mode ...] [--device <name>]
codeany browser close [--tab <id>] [--mode ...] [--device <name>]
codeany browser stop [--device <name>]
```

Batch example (`steps` — 1 call instead of 3):
```sh
codeany browser steps --steps '[{"action":"open","url":"https://news.ycombinator.com"},{"action":"wait","ms":1000},{"action":"read"}]'
```

## Computer Use (`codeany computer` / MCP `codeany_computer`, macOS)

Controls native macOS apps via Accessibility + Screen Recording, with built-in blocked-app protection (password managers, System Settings) and an on-screen Stop bar. Interactive commands (`click`, `type`, `key`, `scroll`, `drag`, `steps`) automatically bring the target app window to the foreground (pass `--no-foreground` to opt out).

```sh
codeany computer permissions [--request] [--device <name>] [--json]
codeany computer apps [--device <name>]
codeany computer open --app "<AppNameOrBundleId>" [--no-screenshot] [--device <name>]
codeany computer state --app "<AppNameOrBundleId>" [--window <id>] [--no-screenshot] [--device <name>]
codeany computer click --app "<AppName>" (--element <n> | --x <px> --y <px>) [--state <id>] [--double] [--right] [--no-screenshot] [--device <name>]
codeany computer type --app "<AppName>" --text "<text>" [--element <n>] [--state <id>] [--clear] [--submit] [--no-screenshot] [--device <name>]
codeany computer key --app "<AppName>" --key "<combo>" [--state <id>] [--no-screenshot] [--device <name>]
codeany computer scroll --app "<AppName>" [--direction up|down|left|right] [--amount <n>] [--x <px> --y <px>] [--no-screenshot] [--device <name>]
codeany computer drag --app "<AppName>" --from-x <x1> --from-y <y1> --to-x <x2> --to-y <y2> [--device <name>]
codeany computer set-value --app "<AppName>" --element <n> --value "<val>" [--state <id>] [--no-screenshot] [--device <name>]
codeany computer action --app "<AppName>" --element <n> --action "<ax_action>" [--state <id>] [--no-screenshot] [--device <name>]
codeany computer steps --app "<AppName>" --steps '<json-array>' [--state <id>] [--no-screenshot] [--device <name>]
codeany computer stop [--device <name>]
```

Batch example (`steps` — supports `click`, `type`, `key`, `scroll`, `set_value`, `action`, `wait` in one call):
```sh
codeany computer steps --app "Termany" --steps '[{"action":"key","key":"cmd+t"},{"action":"type","text":"codex \"what day is today?\"","submit":true},{"action":"wait","ms":1200}]'
```

## Authorization & Safety

- Accessing a new website origin in `user` browser mode or controlling a new macOS app in Computer Use may prompt the user in CodeAny Desktop to approve (`Allow once`, `Allow for session`, `Always allow`, or `Deny`).
- If the user clicks Stop or denies access, report it plainly and do not attempt workarounds (such as raw AppleScript or bypassing approvals).
