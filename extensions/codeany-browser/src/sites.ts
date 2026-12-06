// Which pages a call may touch (docs/design.md §12.4). The CodeAny server sends
// the sites the person allowed in this conversation with every call
// (`args._sites`); a page on any other site is neither read nor operated, and
// the call answers `site_approval_required` with that origin so the server
// can ask. Some pages are never touched at all (`site_blocked`).

import type { ToolError } from './protocol';

/** Browser and store pages: never read or operated, by anyone. */
const ALWAYS_BLOCKED_SCHEMES = ['chrome:', 'edge:', 'brave:', 'arc:', 'about:', 'chrome-extension:', 'devtools:', 'view-source:', 'chrome-search:', 'chrome-untrusted:'];
const ALWAYS_BLOCKED_ORIGINS = [
  'https://chrome.google.com', // the Web Store and Chrome's own pages there
  'https://chromewebstore.google.com',
  'https://microsoftedge.microsoft.com',
];

/** The origin a URL belongs to, as the server names sites
 *  (`https://x.com`), or null when it has none (about:blank, data:). */
export function originOf(url: string): string | null {
  try {
    const u = new URL(url);
    if (u.protocol !== 'http:' && u.protocol !== 'https:') return null;
    return u.origin;
  } catch {
    return null;
  }
}

function normalize(origin: string): string | null {
  return originOf(origin.endsWith('/') ? origin : `${origin}/`);
}

export interface SitePolicy {
  /** From the desktop's welcome. */
  blocked: string[];
}

/** Why a call may not touch `url`, or null when it may. `allowed` is the
 *  call's `_sites`. A page with no origin (a new tab, about:blank) is
 *  allowed: there is nothing on it to read. */
export function checkSite(url: string, allowed: readonly string[] | undefined, policy: SitePolicy): ToolError | null {
  // Where a new tab starts; other about: pages are blocked below.
  if (url === 'about:blank') return null;
  let scheme = '';
  try {
    scheme = new URL(url).protocol;
  } catch {
    return { code: 'invalid_request', message: `not a URL: ${url.slice(0, 200)}` };
  }
  if (ALWAYS_BLOCKED_SCHEMES.includes(scheme)) {
    return { code: 'site_blocked', message: 'browser pages are never operated', origin: scheme };
  }
  if (scheme !== 'http:' && scheme !== 'https:') {
    return { code: 'site_blocked', message: `${scheme} pages are not operated`, origin: scheme };
  }
  const origin = originOf(url)!;
  const blocked = [...ALWAYS_BLOCKED_ORIGINS, ...policy.blocked].map(normalize).filter(Boolean);
  if (blocked.includes(origin)) {
    return { code: 'site_blocked', message: `${origin} is never operated from here`, origin };
  }
  const ok = (allowed ?? []).map(normalize).filter(Boolean);
  if (!ok.includes(origin)) {
    return { code: 'site_approval_required', message: `the person has not allowed ${origin} in this conversation; nothing was read or done`, origin };
  }
  return null;
}
