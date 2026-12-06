# CodeAny Browser Extension

Lets any CodeAny agent (Claude, Codex, Antigravity, Gemini, Pi, or external MCP/CLI clients) inspect and operate tabs inside your real Chrome/Edge/Brave/Arc browser — isolated to the **CodeAny** tab group, with per-origin user approvals and an instant Stop button.

## Quick Start (Unpacked Dev Load)

1. Install dependencies & build:
   ```bash
   cd extensions/codeany-browser
   pnpm install
   pnpm build
   ```
2. Load the unpacked extension in Chrome / Edge / Brave / Arc:
   - Open `chrome://extensions`
   - Enable **Developer mode**
   - Click **Load unpacked** and select `extensions/codeany-browser/dist/chrome-mv3`
3. Register the Native Messaging host from CodeAny (or click **Register Native Host** in Settings → Browser & Computer Use):
   ```bash
   codeany browser install-host
   ```
   (If you use a custom extension ID, pass `--extension-id <id>`.)
4. Verify the connection:
   ```bash
   codeany browser status --json
   ```

## Security Model

- Agents only see and operate tabs inside the **CodeAny** tab group (tabs opened by the agent, or tabs you explicitly hand over via **Give this tab to CodeAny** in the popup).
- Every website origin requires approval (once, for the session, or always) before any content is read or acted on.
- Browser internal pages (`chrome://`, `edge://`, extension stores, etc.) are always blocked.
- Click **Stop** in the extension popup (or **Cancel** on Chrome's debugging banner) to immediately halt browser automation for the session.

## Development & Tests

```bash
pnpm typecheck
pnpm test
pnpm build          # dev flavor (host: ai.codeany.browser.dev)
pnpm build:release  # direct-distribution release (host: ai.codeany.browser, fixed extension ID)
pnpm zip            # direct-distribution release zip (load unpacked without binding commands)
pnpm zip:store      # Chrome Web Store zip (omits manifest key)
```
