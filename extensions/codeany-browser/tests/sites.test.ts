import { describe, expect, it } from 'vitest';
import { checkSite, originOf } from '../src/sites';

const policy = { blocked: ['https://codeany.im', 'http://localhost:3000'] };

describe('site checks', () => {
  it('lets a call touch only the sites the conversation allowed', () => {
    expect(checkSite('https://x.com/compose/post', ['https://x.com'], policy)).toBeNull();
    expect(checkSite('https://x.com/home', ['https://x.com/'], policy)).toBeNull();
    expect(checkSite('https://mail.example/inbox', ['https://x.com'], policy)).toEqual(
      expect.objectContaining({ code: 'site_approval_required', origin: 'https://mail.example' }),
    );
    // Subdomains and ports are other sites.
    expect(checkSite('https://api.x.com/', ['https://x.com'], policy)?.code).toBe('site_approval_required');
    expect(checkSite('https://x.com:8443/', ['https://x.com'], policy)?.code).toBe('site_approval_required');
    expect(checkSite('https://x.com/', undefined, policy)?.code).toBe('site_approval_required');
  });

  it('never touches browser pages, the stores, or the CodeAny sites, even when allowed', () => {
    for (const url of ['chrome://settings', 'edge://extensions', 'chrome-extension://abc/popup.html', 'about:config', 'file:///etc/hosts']) {
      expect(checkSite(url, ['chrome://settings'], policy)?.code).toBe('site_blocked');
    }
    expect(checkSite('https://chromewebstore.google.com/detail/x', ['https://chromewebstore.google.com'], policy)?.code).toBe('site_blocked');
    expect(checkSite('https://codeany.im/app', ['https://codeany.im'], policy)?.code).toBe('site_blocked');
    expect(checkSite('http://localhost:3000/app', ['http://localhost:3000'], policy)?.code).toBe('site_blocked');
  });

  it('allows a blank new tab, and names origins as the server does', () => {
    expect(checkSite('about:blank', [], policy)).toBeNull();
    expect(originOf('https://X.com:443/a?b')).toBe('https://x.com');
    expect(originOf('data:text/plain,hi')).toBeNull();
    expect(checkSite('not a url', [], policy)?.code).toBe('invalid_request');
  });
});
