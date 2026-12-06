// @vitest-environment happy-dom
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import type { Call } from '../src/protocol';
import { ToolFailure } from '../src/tools';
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

/** A page Chrome will not debug: Chrome refuses every attach. */
function refused() {
  const r = rig();
  r.dbg.refuseAttach = Infinity;
  const tab = r.fakeTabs.add('https://x.com/compose', true);
  return { ...r, tab };
}

beforeEach(() => {
  // The test DOM lays nothing out: give every element a box.
  vi.spyOn(HTMLElement.prototype, 'getBoundingClientRect').mockReturnValue({ x: 10, y: 20, left: 10, top: 20, width: 100, height: 20, right: 110, bottom: 40, toJSON: () => ({}) } as DOMRect);
  document.title = 'Home / X';
  document.body.innerHTML = `
    <nav aria-label="Primary"><a href="/home">Home</a></nav>
    <h2>What's happening</h2>
    <form id="f">
      <label for="q">Search</label><input id="q" type="text" value="">
      <button type="submit">Go</button>
    </form>
    <p>Trending <b>in Tech</b></p>
    <div style="display:none"><button>Hidden</button></div>
    <div aria-hidden="true"><a href="/x">Ignored</a></div>
    <select id="s"><option value="a">Apple</option><option value="b">Banana</option></select>
  `;
  delete (globalThis as { __codeany?: unknown }).__codeany;
});

afterEach(() => {
  vi.restoreAllMocks();
});

describe('a page that refuses the debugger', () => {
  it('removes other extensions’ frames, then attaches again', async () => {
    // The test DOM does not load frames; it only says so.
    vi.spyOn(console, 'error').mockImplementation(() => undefined);
    document.body.insertAdjacentHTML(
      'beforeend',
      '<iframe src="chrome-extension://someoneelse/panel.html"></iframe><div id="host"></div><iframe src="chrome-extension://ourextensionid/own.html"></iframe>',
    );
    const shadow = document.querySelector('#host')!.attachShadow({ mode: 'open' });
    shadow.innerHTML = '<embed src="chrome-extension://another/x.html">';
    const r = rig();
    r.dbg.refuseAttach = 1;
    const tab = r.fakeTabs.add('https://x.com/', true);
    const out = await r.exec.run(call('browser_snapshot', { tab_id: tab.id, _sites: X }));
    expect(r.scripting.ran('removeForeignFrames')).toMatchObject([{ allFrames: true, args: ['ourextensionid'] }]);
    const frames = Array.from(document.querySelectorAll('iframe')).map((f) => f.getAttribute('src'));
    expect(frames).toEqual(['chrome-extension://ourextensionid/own.html']);
    expect(shadow.querySelector('embed')).toBeNull();
    expect(r.dbg.attempts).toBe(2);
    expect(r.engines.modeOf(tab.id)).toBe('cdp');
    // The CDP fixture's tree.
    expect(out.tree).toContain('textbox "Post text"');
  });

  it('reads the page through the DOM when the debugger still cannot attach', async () => {
    const r = refused();
    const out = await r.exec.run(call('browser_snapshot', { tab_id: r.tab.id, _sites: X }));
    expect(r.engines.modeOf(r.tab.id)).toBe('dom');
    expect(out).toMatchObject({ tab_id: r.tab.id, origin: 'https://x.com', state_id: 's_1x', truncated: false });
    expect(out.tree).toBe(
      [
        'page "Home / X"',
        '  navigation "Primary"',
        '    link "Home" [1]',
        "  heading2 \"What's happening\"",
        '  text "Search"',
        '  textbox "Search" value="" [2]',
        '  button "Go" [3]',
        '  text "Trending in Tech"',
        '  combobox value="Apple" [4]',
        '    option "Apple" [5] selected',
        '    option "Banana" [6]',
      ].join('\n'),
    );
    expect(out.elements).toBe(6);
    // Nothing was written into the page.
    expect(document.querySelector('[data-codeany]')).toBeNull();
    // Once in DOM mode, the debugger is not tried again until the tab navigates.
    const attempts = r.dbg.attempts;
    await r.exec.run(call('browser_snapshot', { tab_id: r.tab.id, _sites: X }));
    expect(r.dbg.attempts).toBe(attempts);
    r.engines.reset(r.tab.id);
    await r.exec.run(call('browser_snapshot', { tab_id: r.tab.id, _sites: X }));
    expect(r.dbg.attempts).toBeGreaterThan(attempts);
  });

  it('clicks an element with mouse events', async () => {
    const r = refused();
    const seen: string[] = [];
    const button = document.querySelector('button[type=submit]')!;
    for (const t of ['pointerdown', 'mousedown', 'pointerup', 'mouseup', 'click']) button.addEventListener(t, (e) => {
      seen.push(`${t}@${(e as MouseEvent).clientX},${(e as MouseEvent).clientY}`);
      e.preventDefault();
    });
    const s = await r.exec.run(call('browser_snapshot', { tab_id: r.tab.id, _sites: X }));
    const out = await r.exec.run(call('browser_click', { tab_id: r.tab.id, element: 3, state_id: s.state_id, _sites: X }));
    expect(seen).toEqual(['pointerdown@60,30', 'mousedown@60,30', 'pointerup@60,30', 'mouseup@60,30', 'click@60,30']);
    expect(out.done).toMatch(/^clicked \[3\] button "Go" \(simulated/);
    expect(out.state_id).toBe('s_2x');
  });

  it('types into an input the way a framework notices, and submits with Enter', async () => {
    const r = refused();
    const input = document.querySelector<HTMLInputElement>('#q')!;
    const events: string[] = [];
    input.addEventListener('input', (e) => events.push(`input:${(e as InputEvent).data}`));
    let submitted = 0;
    document.querySelector('form')!.addEventListener('submit', (e) => {
      submitted += 1;
      e.preventDefault();
    });
    await r.exec.run(call('browser_snapshot', { tab_id: r.tab.id, _sites: X }));
    const out = await r.exec.run(call('browser_type', { tab_id: r.tab.id, element: 2, text: 'happy weekend', submit: true, _sites: X }));
    expect(input.value).toBe('happy weekend');
    expect(events).toEqual(['input:happy weekend']);
    expect(submitted).toBe(1);
    expect(out.done).toMatch(/^typed 13 characters into \[2\] textbox "Search" and pressed Enter/);
    expect(out.tree).toContain('textbox "Search" value="happy weekend" [2] focused');
  });

  it('selects an option', async () => {
    const r = refused();
    await r.exec.run(call('browser_snapshot', { tab_id: r.tab.id, _sites: X }));
    await r.exec.run(call('browser_select', { tab_id: r.tab.id, element: 4, value: 'Banana', _sites: X }));
    expect(document.querySelector<HTMLSelectElement>('#s')!.value).toBe('b');
  });

  it('reads the page as Markdown', async () => {
    const r = refused();
    const out = await r.exec.run(call('browser_read', { tab_id: r.tab.id, _sites: X }));
    expect(out.text).toContain("## What's happening");
    expect(out.text).toContain('Trending in Tech');
  });

  it('answers stale_state once the page is another document', async () => {
    const r = refused();
    const s = await r.exec.run(call('browser_snapshot', { tab_id: r.tab.id, _sites: X }));
    let clicked = 0;
    document.querySelector('button[type=submit]')!.addEventListener('click', (e) => {
      clicked += 1;
      e.preventDefault();
    });
    // A new document: the isolated world's globals start over.
    delete (globalThis as { __codeany?: unknown }).__codeany;
    const err = await failure(r.exec.run(call('browser_click', { tab_id: r.tab.id, element: 3, state_id: s.state_id, _sites: X })));
    expect(err.code).toBe('stale_state');
    expect(err.state?.state_id).toBe('s_2x');
    expect(clicked).toBe(0);
  });

  it('answers stale_state for numbers of a CDP snapshot', async () => {
    const r = rig();
    const tab = r.fakeTabs.add('https://x.com/', true);
    await r.exec.run(call('browser_snapshot', { tab_id: tab.id, _sites: X }));
    // A foreign frame appears: Chrome detaches and refuses from now on.
    r.dbg.drop(tab.id, 'target_closed');
    r.dbg.refuseAttach = Infinity;
    const err = await failure(r.exec.run(call('browser_click', { tab_id: tab.id, element: 4, _sites: X })));
    expect(err.code).toBe('stale_state');
    expect(err.state?.tree).toContain('button "Go"');
    expect(r.cancelled).toEqual([]);
  });

  it('takes a screenshot only of the tab in front', async () => {
    const r = refused();
    const back = await r.exec.run(call('browser_screenshot', { tab_id: r.tab.id, _sites: X }));
    expect(back.images).toBeUndefined();
    expect(String(back.note)).toContain('front');
    expect(r.captures).toEqual([]);
    r.fakeTabs.tabs.get(r.tab.id)!.active = true;
    const front = await r.exec.run(call('browser_screenshot', { tab_id: r.tab.id, _sites: X }));
    expect(front).toMatchObject({ screenshot: { width: 1280, height: 800 }, images: [{ mime_type: 'image/jpeg', data: 'DOMJPEG' }] });
    expect(r.captures).toEqual([1]);
  });
});
