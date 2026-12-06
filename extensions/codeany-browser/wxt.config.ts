// The build (WXT): one source tree, one output per browser under dist/.
//
// Two flavors, as before: the default is the development flavor (native host
// `ai.codeany.browser.dev`, and on Chromium the dev `key`, so the extension id
// stays the same on every machine); CODEANY_RELEASE=1 is the store flavor (host
// `ai.codeany.browser`, no key — the store assigns the id).
import { defineConfig } from 'wxt';
import { manifestKey } from './scripts/dev-key.mjs';

const release = process.env.CODEANY_RELEASE === '1';

export default defineConfig({
  srcDir: 'src',
  publicDir: 'static',
  outDir: 'dist',
  // Firefox builds are MV3 too (WXT's default for it is MV2).
  manifestVersion: 3,
  // Explicit imports only: every module but the entrypoints takes its
  // browser APIs as parameters.
  imports: false,
  // No throwaway browser profile in `pnpm dev`: the desktop app registers the
  // native host with the person's real profiles, so load dist/ there.
  webExt: { disabled: true },
  vite: () => ({
    define: { __HOST_NAME__: JSON.stringify(release ? 'ai.codeany.browser' : 'ai.codeany.browser.dev') },
  }),
  manifest: ({ browser }) => {
    const firefox = browser === 'firefox';
    const icons = { 16: 'icons/16.png', 32: 'icons/32.png', 48: 'icons/48.png', 128: 'icons/128.png' };
    return {
      name: release ? '__MSG_extName__' : 'CodeAny (dev)',
      description: '__MSG_extDescription__',
      default_locale: 'en',
      // Firefox has no `debugger`: every tab uses the DOM engine there.
      permissions: [...(firefox ? [] : ['debugger']), 'scripting', 'tabs', 'tabGroups', 'nativeMessaging', 'storage'],
      host_permissions: ['<all_urls>'],
      action: { default_icon: { 16: icons[16], 32: icons[32] } },
      icons,
      ...(firefox
        ? {
            browser_specific_settings: {
              // The native host's `allowed_extensions` names this id.
              // Tab groups need Firefox 139.
              gecko: { id: release ? 'browser@codeany.ai' : 'browser-dev@codeany.ai', strict_min_version: '139.0' },
            },
          }
        : { minimum_chrome_version: '116', ...(release ? {} : { key: manifestKey() }) }),
    };
  },
});
