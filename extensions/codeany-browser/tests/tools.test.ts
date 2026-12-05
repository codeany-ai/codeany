import { describe, expect, it, vi } from 'vitest';
import type { Call } from '../src/protocol';
import { parseCombo, toMarkdown, ToolFailure } from '../src/tools';
import { composePage } from './fixtures';
import { rig } from './fakes';

vi.useFakeTimers({ shouldAdvanceTime: true });

const call = (tool: Call['tool'], args: Record<string, unknown>): Call => ({ type: 'call', id: '1', tool, session: 's', args });
const X = ['https://x.com'];

async function failure(p: Promise<unknown>) {
  try {
    await p;
  } catch (e) {
    if (e instanceof ToolFailure) return e.error;
    throw e;
  }
  throw new Error('expected a failure');
}

describe('reading a page', () => {
  it('returns the tree and a state_id for an allowed site', async () => {
    const r = rig();
    const tab = r.fakeTabs.add('https://x.com/compose/post', true);
    const out = await r.exec.run(call('browser_snapshot', { tab_id: tab.id, _sites: X }));
    expect(out).toMatchObject({ tab_id: tab.id, origin: 'https://x.com', state_id: 's_1x', elements: 5 });
    expect(out.tree).toContain('textbox "Post text" value="" [3] focused');
    expect(out.images).toBeUndefined();
  });

  it('reads nothing on a site the conversation has not allowed — not even attaching', async () => {
    const r = rig();
    const tab = r.fakeTabs.add('https://mail.example/inbox', true);
    const err = await failure(r.exec.run(call('browser_snapshot', { tab_id: tab.id, _sites: X })));
    expect(err).toMatchObject({ code: 'site_approval_required', origin: 'https://mail.example' });
    expect(r.dbg.commands).toHaveLength(0);
    expect(r.dbg.attached.size).toBe(0);
  });

  it('sees only tabs in the CodeAny group', async () => {
    const r = rig();
    const mine = r.fakeTabs.add('https://x.com/', true);
    const theirs = r.fakeTabs.add('https://x.com/', false);
    expect((await r.exec.run(call('browser_tabs', {}))).tabs).toEqual([{ tab_id: mine.id, url: 'https://x.com/', title: 'Home / X', active: false }]);
    expect(await failure(r.exec.run(call('browser_snapshot', { tab_id: theirs.id, _sites: X })))).toMatchObject({ code: 'no_tab' });
  });

  it('reads the page as Markdown, paged', () => {
    expect(toMarkdown(composePage())).toBe("Home\n\n## What's happening\n\nTrending in Tech");
  });
});

describe('acting on a page', () => {
  it('clicks an element at the center of its box', async () => {
    const r = rig();
    const tab = r.fakeTabs.add('https://x.com/', true);
    const s = await r.exec.run(call('browser_snapshot', { tab_id: tab.id, _sites: X }));
    const out = await r.exec.run(call('browser_click', { tab_id: tab.id, element: 4, state_id: s.state_id, _sites: X }));
    const mouse = r.dbg.sent('Input.dispatchMouseEvent').map((c) => c.params);
    expect(mouse).toEqual([
      { type: 'mouseMoved', x: 120, y: 210 },
      { type: 'mousePressed', x: 120, y: 210, button: 'left', clickCount: 1 },
      { type: 'mouseReleased', x: 120, y: 210, button: 'left', clickCount: 1 },
    ]);
    expect(out.done).toBe('clicked [4] button "Post"');
  });

  it('does nothing on a stale state and answers with the page as it is now', async () => {
    const r = rig();
    const tab = r.fakeTabs.add('https://x.com/', true);
    const s = await r.exec.run(call('browser_snapshot', { tab_id: tab.id, _sites: X }));
    r.dbg.emit(tab.id, 'Page.frameNavigated', { frame: {} });
    const err = await failure(r.exec.run(call('browser_click', { tab_id: tab.id, element: 4, state_id: s.state_id, _sites: X })));
    expect(err.code).toBe('stale_state');
    expect(err.state?.state_id).toBe('s_2x');
    expect(r.dbg.sent('Input.dispatchMouseEvent')).toHaveLength(0);
  });

  it('treats an element whose node is gone as stale', async () => {
    const r = rig();
    const tab = r.fakeTabs.add('https://x.com/', true);
    await r.exec.run(call('browser_snapshot', { tab_id: tab.id, _sites: X }));
    const found = r.store.lookup(tab.id, 4);
    if (!found.ok) throw new Error('no element 4');
    r.dbg.missing.add(found.element.backendNodeId!);
    expect((await failure(r.exec.run(call('browser_click', { tab_id: tab.id, element: 4, _sites: X })))).code).toBe('stale_state');
  });

  it('types with insertText and submits with Enter', async () => {
    const r = rig();
    const tab = r.fakeTabs.add('https://x.com/', true);
    await r.exec.run(call('browser_snapshot', { tab_id: tab.id, _sites: X }));
    const out = await r.exec.run(call('browser_type', { tab_id: tab.id, element: 3, text: 'happy weekend', submit: true, _sites: X }));
    expect(r.dbg.sent('DOM.focus')).toHaveLength(1);
    expect(r.dbg.sent('Input.insertText').map((c) => c.params)).toEqual([{ text: 'happy weekend' }]);
    expect(r.dbg.sent('Input.dispatchKeyEvent').map((c) => (c.params as { key: string; type: string }).type)).toEqual(['rawKeyDown', 'char', 'keyUp']);
    expect(out.done).toBe('typed 13 characters into [3] textbox "Post text" and pressed Enter');
  });

  it('caps screenshots at 1280 px and maps x/y from them to the page', async () => {
    const r = rig();
    const tab = r.fakeTabs.add('https://x.com/', true);
    const shot = await r.exec.run(call('browser_screenshot', { tab_id: tab.id, _sites: X }));
    expect(shot.screenshot).toEqual({ width: 1280, height: 800 });
    expect(shot.images).toEqual([{ mime_type: 'image/jpeg', data: 'JPEGDATA' }]);
    await r.exec.run(call('browser_click', { tab_id: tab.id, x: 640, y: 400, _sites: X }));
    expect(r.dbg.sent('Input.dispatchMouseEvent')[0]!.params).toEqual({ type: 'mouseMoved', x: 720, y: 450 });
  });
});

describe('opening and navigating', () => {
  it('opens an allowed URL in a new tab of the CodeAny group', async () => {
    const r = rig();
    const out = await r.exec.run(call('browser_open', { url: 'https://x.com/compose/post', _sites: X }));
    const tab = r.fakeTabs.tabs.get(out.tab_id as number)!;
    expect(tab.groupId).toBe(7);
    expect(r.fakeTabs.groups[0]!.title).toBe('CodeAny');
    expect(out.tree).toBeDefined();
  });

  it('opens nothing on a site not allowed', async () => {
    const r = rig();
    expect(await failure(r.exec.run(call('browser_open', { url: 'https://bank.example/', _sites: X })))).toMatchObject({
      code: 'site_approval_required',
      origin: 'https://bank.example',
    });
    expect(r.fakeTabs.tabs.size).toBe(0);
  });

  it('reports a redirect to another site without reading it', async () => {
    const r = rig();
    r.fakeTabs.redirects.set('https://x.com/login', 'https://accounts.example/sso');
    const out = await r.exec.run(call('browser_open', { url: 'https://x.com/login', _sites: X }));
    expect(out).toMatchObject({ origin: 'https://accounts.example' });
    expect(out.tree).toBeUndefined();
    expect(String(out.note)).toContain('has not allowed');
    expect(r.dbg.sent('Accessibility.getFullAXTree')).toHaveLength(0);
  });
});

describe('keys', () => {
  it('turns combos into key events, with Mac editing commands for shortcuts', () => {
    expect(parseCombo('cmd+a')).toEqual({ event: { key: 'a', code: 'KeyA', windowsVirtualKeyCode: 65, modifiers: 4 }, commands: ['selectAll'] });
    expect(parseCombo('shift+tab')!.event).toMatchObject({ key: 'Tab', modifiers: 8 });
    expect(parseCombo('enter')!.event).toMatchObject({ key: 'Enter', text: '\r' });
    expect(parseCombo('hyper+x')).toBeNull();
  });
});

describe('stopping from Chrome', () => {
  it("treats Cancel on Chrome's debugging bar as a stop", async () => {
    const r = rig();
    const tab = r.fakeTabs.add('https://x.com/', true);
    await r.exec.run(call('browser_snapshot', { tab_id: tab.id, _sites: X }));
    r.dbg.cancel(tab.id);
    expect(r.cancelled).toEqual([tab.id]);
    expect(r.cdp.isAttached(tab.id)).toBe(false);
  });

  it('only drops the attachment when Chrome detaches for another reason', async () => {
    const r = rig();
    const tab = r.fakeTabs.add('https://x.com/', true);
    await r.exec.run(call('browser_snapshot', { tab_id: tab.id, _sites: X }));
    r.dbg.drop(tab.id, 'target_closed');
    expect(r.cancelled).toEqual([]);
    expect(r.cdp.isAttached(tab.id)).toBe(false);
    // The next call attaches again.
    await r.exec.run(call('browser_snapshot', { tab_id: tab.id, _sites: X }));
    expect(r.cdp.isAttached(tab.id)).toBe(true);
  });
});
