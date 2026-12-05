# Browser Use & Computer Use

CodeAny provides unified browser automation (`browser`) and macOS desktop automation (`computer`) for every agent — via MCP (preferred, inline screenshots) or CLI (saves screenshots to disk and returns `screenshot_path`).

## Browser Use (`codeany browser` / MCP `codeany_browser`)

Two modes are supported:
- **`user` (default when the CodeAny Chrome extension is connected)**: operates the user's real Chrome/Edge/Brave/Arc browser with their logged-in sessions, isolated inside the `CodeAny` tab group and gated by per-origin site approval.
- **`headless` (automatic fallback on headless servers or when no extension is connected)**: operates CodeAny's built-in persistent Chromium instance via CDP (great for `localhost` testing and VPS automation).

```sh
codeany browser status [--device <name>] --json
codeany browser tabs [--mode user|headless] [--device <name>] --json
codeany browser open <url> [--mode user|headless] [--device <name>] --json
codeany browser snapshot [tab_id] [--mode user|headless] [--screenshot] [--device <name>] --json
codeany browser click <target> [--tab <id>] [--mode user|headless] --json
codeany browser type <text> [--target <ref>] [--tab <id>] [--submit] [--mode user|headless] --json
codeany browser key <key> [--tab <id>] [--mode user|headless] --json
codeany browser scroll <delta_y> [--tab <id>] [--mode user|headless] --json
codeany browser screenshot [tab_id] [--mode user|headless] --json
codeany browser close <tab_id> [--mode user|headless] --json
codeany browser stop [--device <name>] --json
```

## Computer Use (`codeany computer` / MCP `codeany_computer`, macOS)

Controls native macOS apps via Accessibility + Screen Recording, with built-in blocked-app protection (terminals, password managers, System Settings) and an on-screen Stop bar.

```sh
codeany computer permissions [--request] [--device <name>] --json
codeany computer apps [--device <name>] --json
codeany computer state [--app <bundle_id>] [--screenshot] [--device <name>] --json
codeany computer open <app_name_or_bundle_id> [--device <name>] --json
codeany computer click --app <bundle_id> (--ref <id> | --x <px> --y <px>) [--double] [--right] --json
codeany computer type --app <bundle_id> "<text>" [--ref <id>] [--submit] --json
codeany computer key --app <bundle_id> "<key_chord>" --json
codeany computer scroll --app <bundle_id> --dy <px> [--x <px> --y <px>] --json
codeany computer steps --app <bundle_id> --steps '<json_array>' --json
codeany computer stop [--device <name>] --json
```

## Authorization & Safety

- Accessing a new website origin in `user` browser mode or controlling a new macOS app in Computer Use may prompt the user in CodeAny Desktop to approve (`Allow once`, `Allow for session`, `Always allow`, or `Deny`).
- If the user clicks Stop or denies access, report it plainly and do not attempt workarounds (such as raw AppleScript or bypassing approvals).
