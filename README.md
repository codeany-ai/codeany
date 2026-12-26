# CodeAny

A local-first desktop app for working with coding agents across projects and devices.
Run Claude Code, Codex, Gemini, OpenCode, Kimi, Cursor, and other agents from one workspace.

[Download CodeAny](https://codeany.ai/download) · [Website](https://codeany.ai)

![CodeAny desktop workspace with project conversations and an agent chat](assets/screenshots/desktop-light.webp)

## Features

- **Agent mode** keeps project conversations, approvals and queued messages in the CodeAny service on the machine running the agent.
- **Editor window** (⌘E, or the editor icon at the bottom of the sidebar): the project in a
  separate window with a file tree, tabbed code editor, Git diff panel, and terminal.
- **Surfaces** (⌥⌘T): panels that open beside a conversation: browser, terminal, files, diff,
  pull request, and device. Drag a file from the local project tree into the chat composer
  to attach it to your next message.
- **Remote devices**: access shared agents and conversations on another machine over
  a direct connection or the CodeAny cloud relay.
- **Search palette** (⌘K): run a command, open a thread or switch project from one box.
- **Settings** (⌘, or the gear at the bottom of the sidebar): a modal over a dimmed window with
  General, Appearance, Agents, Shortcuts and About sections. Appearance has 13 themes
  (Codex, Default Dark, Solarized Dark, Daylight, Meadow, Charcoal, Gruvbox Dark/Light,
  Rosé Pine / Dawn, Aurora, Horizon, Phosphor) plus System, which follows macOS.

![CodeAny editor window with a project file tree and source code](assets/screenshots/editor-light.webp)

## Running without a desktop

`codeany serve` runs the same background service the desktop uses. Closing the app keeps agents and scheduled jobs running when **Keep running after closing** is enabled. Opening the app reconnects to that service. **Quit CodeAny Completely** stops both processes.

Build the standalone binary from this checkout with `cargo build --release --locked --no-default-features`. Server releases include a checksum-verified installer for Linux and macOS at `https://cdn.codeany.ai/scripts/headless-codeany/install.sh`, one for Windows x64 at `https://cdn.codeany.ai/scripts/headless-codeany/install.ps1`, and an AI agent installation skill at `https://cdn.codeany.ai/skills/headless-codeany/SKILL.md`. The coding agent must be installed and signed in on the computer doing the work.

To connect a server through the cloud relay, sign in on the desktop and open **Settings → Devices → Script connection**, next to **SSH servers**. Copy the command for the server's operating system and run it in that user's terminal before the displayed expiry time. It installs CodeAny, starts the background service and links the server to your account. Each command can register one server. Find it under **Shared devices**, then select it when adding a workspace or pass its name to `codeany run --device`. The server only needs an outbound connection to the relay.

```sh
codeany service install
codeany pair '<authorization code from Settings → Devices>'
codeany threads --json
codeany run --device build-server --project /srv/project --agent codex --wait "Summarize the tests"
codeany say --device build-server 123456789 --wait "Run those tests"
codeany service status
```

Accept the pairing request on the inviting device. A paired connection requires a reachable network route. A server linked to your relay account can also be reached by your other authorized devices. For a direct SSH connection, select the server's workspace in the desktop and start a conversation there. The server owns its transcript and working directory.

To use CodeAny from an MCP client, register the local executable as a stdio server with `command: "codeany"` and `args: ["mcp"]`. Its tools list devices, workspaces and threads, start or continue conversations, read replies and stop a turn. Pass the device name to target that machine.

### Searching and running commands in split execution

When the agent and the project run on different devices, the agent can use the `codeany_workspace` MCP tools to search and execute commands on the project device. Update CodeAny on both devices to use the extended tools.

| Tool | Project-device behavior |
| --- | --- |
| `Grep` | Combine a ripgrep `type` and `glob`, enable `multiline`, or pass `-A`, `-B`, `-C`, `-i`, `-n` and `-o`. Page through content, filenames or counts with `head_limit` and `offset`. The default is 100 lines, with up to 200 per page. |
| `Glob` | Set `include_generated` to include directories such as `node_modules`, `dist` and `target`. Set `follow_symlinks` to follow links within the granted workspace. Results are sorted by modification time. |
| `Bash` | Set `run_in_background` to get a task ID immediately, or `background_on_timeout` to continue the same process after the foreground wait expires. Foreground commands default to two minutes and allow up to ten. Background commands allow up to 30 minutes. |
| `Monitor` | Supply a `command` such as `tail -f build.log`, or a `ws` object with a public WebSocket URL and optional subprotocols. The default deadline is five minutes, with a maximum of 30. MCP logging notifications carry output as it arrives. The originating chat receives a notice when it can act on new output. |
| `TaskList`, `TaskOutput`, `TaskStop` | List the session's jobs, resume reading stdout and stderr with independent byte offsets, or stop a job. AGL retains up to 16 MiB per stream and flags truncated output. Revoking the grant or switching to read-only access cancels its jobs. |

## Development

CodeAny is built with [GPUI](https://gpui.rs) and [gpui-kit](https://gpui-kit.com).
On macOS, use the following commands to build and preview the app.

```sh
make dev                       # rebuild and restart on source changes
make dev PROJECT=~/code/foo    # …opened on another project
make run                       # build and open the debug app once
make release                   # build the release app
make test                      # run the test suite
```

`make dev` launches the bundled dev app and logs to the terminal. Saving a source file rebuilds and relaunches the development app and service. A failed build leaves the running instance available. Ctrl-C stops the development session.

| Shortcut      | Action              |
| ------------- | ------------------- |
| ⌘E            | Editor window (from it: back to the agent) |
| ⌘N            | New thread          |
| ⌘K            | Search palette      |
| ⌘T            | New chat tab        |
| ⌥⌘T           | Open a surface      |
| ⌘,            | Settings            |
| ⌘O            | Open folder         |
| ⌘S / ⌘W       | Save / close tab    |
| ⌘B            | Toggle file tree    |
| ⌘⇧G           | Toggle git changes  |
| ⌘J or ⌃\`     | Toggle terminal     |
| ⌘C / ⌘V / ⇧⌘K | Terminal copy / paste / clear |

## Devices

Manage connections in **Settings → Devices**.

![CodeAny device settings for connecting and sharing machines](assets/screenshots/devices-pane.webp)

- **Account**: sign in with codeany.ai on each machine. While signed in a machine is online
  on the nex relay, and the account's machines reach each other with no pairing: directly
  over the same Wi-Fi or Tailscale network when that answers (the relay hands out a
  short-lived key for it), through the relay otherwise or when it is clearly faster.
- **Account invitation**: use **Add a device to the account** to generate a one-time
  code. On a machine that has yet to sign in, choose **Join with an account code**
  to register it as a separate device under the same account.
- **Authorization code**: connect two machines without an account, or end-to-end encrypt
  two in the same account. Paste one machine's authorization code into **Connect a device**
  on the other, then type the connection code it shows into **Verify access** on the first.
  Paired machines talk directly over the same Wi-Fi or Tailscale network (TCP port 47430,
  47431 for `make dev`), and through the relay otherwise; either way the link is a Noise
  session (X25519, ChaCha20-Poly1305) with keys only the two machines hold. **Only end-to-end
  encrypted devices** keeps every unpaired device out.
- **Share this machine**: lets your other devices run agents here and see this machine's
  threads. Threads live on the machine their agent runs on; the others list them in the
  sidebar under that machine's name, and continuing one there writes it back, so both
  machines see the same conversation.
- **SSH servers** on Linux and macOS run CodeAny without an account. Add a host, port and sign-in
  method in Settings → Devices. On the first connection CodeAny installs its server
  under `~/.codeany/remote` and starts `codeany serve`. The system SSH client
  forwards authenticated connections to the server's loopback listeners. Install
  and sign in to the coding agents on the server. The server owns its workspaces
  and conversations, including legacy records transferred from the connecting
  machine. Choose **Share with my account** on the SSH server row to make
  it available to other devices on your same account. You can also sign in
  over SSH and run `~/.codeany/remote/codeany link <relay-url> <account-invitation-code>`.
  SSH settings and any saved password live in the client's private
  `ssh.json`. OpenSSH remembers the host key on the first connection.

Each device row shows how it is reached (LAN / Tailscale and cloud round trips, like a
ping), and lets you rename it here, turn end-to-end encryption on or off, or remove it.
Keys and paired devices live in `nex-identity.json` and `nex-peers.json` (mode 0600).

Release builds store data in `~/.codeany`. Debug builds, including `make run` and
`make dev`, use `~/.codeany-dev`. Each directory holds its own settings, threads,
and device credentials, so both builds can sign in to the same account and stay
online as separate devices. Set `CODEANY_HOME` to use a custom directory.
`make dev` serves on port 18022.

## macOS distribution

The signed releases are built separately for Apple Silicon (`arm64`) and Intel
(`x86_64`) Macs running macOS 12 or later. Install
the first updater-enabled release from its DMG. CodeAny checks for updates on
launch and every four hours while open. When an update is available, click
**Update to …** above the settings row at the bottom of the Chat sidebar to
open the installer. You can also check manually from **CodeAny → Check for Updates…**.

GitHub Actions builds and tests on both Apple Silicon (`macos-15`) and Intel
(`macos-15-intel`). Configure the following
secrets in the repository's `macos-release` environment before pushing a
release tag:

| Secret | Value |
| --- | --- |
| `THINKANY_CERTIFICATE` | Base64-encoded Developer ID Application `.p12` for ThinkAny, LLC (`8PL52G56V9`) |
| `THINKANY_CERTIFICATE_PASSWORD` | Password for the `.p12` |
| `THINKANY_API_KEY` | ThinkAny App Store Connect team API `.p8` contents for Apple notarization |
| `THINKANY_API_KEY_ID` | App Store Connect API key ID |
| `THINKANY_API_ISSUER` | App Store Connect team issuer ID |
| `CODEANY_SPARKLE_PRIVATE_KEY` | Contents of the existing Sparkle key export for `ai.codeany.desktop` |
| `CLOUDFLARE_ACCOUNT_ID` | Cloudflare account hosting the `codeany-desktop` R2 bucket |
| `CLOUDFLARE_API_TOKEN` | Token authorized to write to that R2 bucket with Wrangler |

The macOS workflow signs and notarizes both DMGs (`arm64` and `x86_64`), attaches
them to the GitHub release, and publishes the signed Sparkle feeds on the existing
CDN. To add macOS packages (or a single architecture via the `arch` input) to an
existing release, run the **macOS** workflow from `main` with its tag. If the
publish job fails after uploading to R2, rerun only failed jobs to reuse the same
notarized artifacts.

To package and publish manually from a configured release Mac:

1. Bump `version` in `Cargo.toml` and update `Cargo.lock` with `cargo check`.
2. Run `make release-package`. This uses the **ThinkAny, LLC** Developer ID
   Application certificate (team `8PL52G56V9`) and the Sparkle key for
   `ai.codeany.desktop` in the login Keychain. For Apple notarization it uses
   the `codeany-thinkany` Keychain profile. On a new release Mac, run
   `xcrun notarytool store-credentials codeany-thinkany --team-id 8PL52G56V9`
   and enter the Apple ID and app-specific password at the prompts.
3. Review `target/distribution/<version>/`, then run `make release-publish`
   from the release Mac. Wrangler needs access to the `codeany-desktop` R2
   bucket on the ThinkAny account. Use the existing Wrangler login or set
   `CLOUDFLARE_ACCOUNT_ID` and an authorized `CLOUDFLARE_API_TOKEN`. The script
   verifies the files on `cdn.codeany.ai` before publishing the signed appcast.

The Apple Silicon appcast is served at `https://cdn.codeany.ai/appcast.xml` and
the Intel appcast at `https://cdn.codeany.ai/appcast-x86_64.xml`. Versioned files
are served at `https://cdn.codeany.ai/releases/<version>/`, including the
per-architecture DMGs (`CodeAny_<version>_arm64.dmg` and
`CodeAny_<version>_x86_64.dmg`) for fresh installs and ZIPs for Sparkle updates.
Keep a secure backup of the CodeAny Sparkle private key for future releases.

## Linux and Windows

The `Linux & Windows` GitHub Actions workflow (`.github/workflows/linux-windows.yml`)
builds, tests and packages CodeAny on each push to `main`, each `v*` tag and on
demand. Its artifacts are a `.deb` and a `.tar.gz` for x86_64 Linux, and an
Inno Setup installer (`*_setup.exe`) and a `.zip` for x64 Windows. These builds
are not signed. Release builds check `releases/desktop/latest.json` on the CDN
and install a newer version from Settings → About (Windows: the installer, run
silently; Linux: the `.deb` through `pkexec`, or the tarball's executable
replaced in place). Linux needs WebKitGTK 4.1 and
Vulkan; packaging files live in `packaging/`.

On a `v*` tag the packages are attached to the GitHub Release and also uploaded
to `https://cdn.codeany.ai/releases/<version>/` (the job uses the Cloudflare
secrets of the `macos-release` environment). It then writes
`releases/desktop/latest.json`, e.g.
`{"windows":{"version":"0.2.0","files":[{"kind":"setup","url":…,"sha256":…}]},"linux":{…}}`,
which the codeany.ai download page and the in-app updater read; macOS comes
from `appcast.xml` (Apple Silicon) and `appcast-x86_64.xml` (Intel).

## Layout

| File | What it does |
| ---- | ------------ |
| `src/agl_bridge.rs` | tokio runtime owning agl's `Manager` |
| `src/agent_panel.rs` | threads, chat, approvals |
| `src/threads.rs` + `src/db.rs` | transcript and SQLite persistence |
| `src/model_picker.rs` | agent and model picker |
| `src/workspace.rs` | window, tabs, panels |
| `src/file_tree.rs` | lazy-loaded file tree |
| `src/git.rs` + `src/git_panel.rs` | `git` CLI + gpui-component `Diff` |
| `src/terminal.rs` | `alacritty_terminal` PTY, rendered as styled text rows |
| `src/surface_host.rs` + `src/surfaces/` | surface panel and its extensions |
| `src/search_palette.rs` | ⌘K palette |
| `src/settings.rs` | settings dialog |
| `src/themes.rs` + `src/style.rs` | theme palettes and how they map onto the component theme |

## Dependencies

[agl](https://github.com/thinkany-ai/agl) (agent sessions) and
[nex](https://github.com/thinkany-ai/nex) (device relay) come from GitHub at the commits
pinned in `Cargo.toml`. To work on them side by side, check them out next to this repo and
copy `.cargo/config.local.example.toml` to `.cargo/config.toml`. That rewrites `Cargo.lock`
to the local paths: remove the file and run `cargo check` before committing, after bumping the
`rev`s to your pushed changes (`scripts/bundle.sh` builds with `--locked`).

## License

[MIT](LICENSE) © 2026 ThinkAny, LLC.
