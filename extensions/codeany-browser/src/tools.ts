// The browser tools (docs/design.md §12.3), run against tabs in the CodeAny
// group. Every call that reads or acts on a page checks its site first
// (sites.ts) and does nothing when it is not allowed. Every action returns
// the page after it — the tree, plus a screenshot only when asked.
//
// A page is reached through one of two engines (engine.ts): CDP, defined
// here, or the DOM engine of dom.ts for tabs where Chrome refuses the
// debugger. No tool runs JavaScript the model wrote: the only functions run
// in a page are fixed ones of this file (`SELECT_OPTION`) and dom.ts.

import { formatTree, type AXNode, type Element, type Formatted } from './axtree';
import { Gone, isForeignFrameError, type Engine, type Engines, type KeyPress, type Shot, type Target } from './engine';
import type { Call, ErrorCode, PageState, ToolError, ToolResult } from './protocol';
import { checkSite, originOf, type SitePolicy } from './sites';
import type { SnapshotStore } from './state';
import type { CodeAnyTabs, TabInfo } from './tabs';

export interface CdpLike {
  send<T = unknown>(tabId: number, method: string, params?: object): Promise<T>;
}

export class ToolFailure extends Error {
  constructor(
    readonly error: ToolError,
  ) {
    super(error.message);
  }
}

const fail = (code: ErrorCode, message: string, extra: Partial<ToolError> = {}): never => {
  throw new ToolFailure({ code, message, ...extra });
};

/** Longest screenshot edge in pixels. */
export const MAX_SHOT_EDGE = 1280;
const LOAD_WAIT_MS = 10_000;
const MAX_WAIT_MS = 30_000;
const READ_PAGE_CHARS = 8_000;
/** Added to what an action did when the DOM engine did it. */
const SIMULATED = ' (simulated in the page: this tab cannot be debugged)';

type Args = Record<string, unknown>;
const num = (v: unknown): number | undefined => (typeof v === 'number' && Number.isFinite(v) ? v : undefined);
const text = (v: unknown): string | undefined => (typeof v === 'string' ? v : undefined);

export interface ExecutorDeps {
  engines: Engines;
  tabs: CodeAnyTabs;
  store: SnapshotStore;
  policy: () => SitePolicy;
}

export class Executor {
  /** CSS pixels per screenshot pixel, per tab: x/y arguments are in the
   *  last screenshot's pixels. */
  private shotScale = new Map<number, number>();

  constructor(private readonly d: ExecutorDeps) {}

  private on<T>(tab: TabInfo, fn: (e: Engine) => Promise<T>): Promise<T> {
    return this.d.engines.run(tab, fn);
  }

  private simulated(tab: TabInfo): string {
    return this.d.engines.modeOf(tab.id) === 'dom' ? SIMULATED : '';
  }

  async run(call: Call): Promise<ToolResult> {
    const a = call.args ?? {};
    const sites = Array.isArray(a._sites) ? a._sites.filter((s): s is string => typeof s === 'string') : [];
    switch (call.tool) {
      case 'browser_tabs':
        return { tabs: (await this.d.tabs.list()).map((t) => ({ tab_id: t.id, url: t.url, title: t.title, active: t.active })) };
      case 'browser_open':
        return this.open(a, sites);
      case 'browser_navigate':
        return this.navigate(a, sites);
      case 'browser_snapshot':
        return this.snapshot(await this.tab(a, sites), { screenshot: a.screenshot === true, maxElements: num(a.max_elements) });
      case 'browser_read':
        return this.read(await this.tab(a, sites), num(a.offset) ?? 0);
      case 'browser_click':
        return this.click(await this.tab(a, sites), a);
      case 'browser_type':
        return this.type(await this.tab(a, sites), a);
      case 'browser_key':
        return this.key(await this.tab(a, sites), a);
      case 'browser_scroll':
        return this.scroll(await this.tab(a, sites), a);
      case 'browser_select':
        return this.select(await this.tab(a, sites), a);
      case 'browser_wait':
        return this.wait(await this.tab(a, sites), a, sites);
      case 'browser_screenshot': {
        const tab = await this.tab(a, sites);
        const shot = await this.shoot(tab);
        const base = { tab_id: tab.id, url: tab.url, origin: originOf(tab.url) ?? '' };
        if ('note' in shot) return { ...base, note: shot.note };
        return { ...base, screenshot: { width: shot.width, height: shot.height }, images: [shot.image] };
      }
      case 'browser_close': {
        // Closing reads nothing: any tab of the group may be closed.
        const tab = await this.groupTab(a);
        await this.d.tabs.close(tab.id);
        this.d.store.forget(tab.id);
        this.d.engines.reset(tab.id);
        this.shotScale.delete(tab.id);
        return { closed: tab.id };
      }
      default:
        return fail('invalid_request', `unknown tool ${String(call.tool)}`);
    }
  }

  // ---- tabs and sites ----

  private async groupTab(a: Args): Promise<TabInfo> {
    const id = num(a.tab_id);
    if (id === undefined) return fail('invalid_request', '"tab_id" is required (from browser_tabs or browser_open)');
    const tab = await this.d.tabs.get(id);
    if (!tab) return fail('no_tab', `no tab ${id} in the CodeAny group (it was closed, or the person moved it out)`);
    return tab;
  }

  /** A group tab whose site this call may touch. */
  private async tab(a: Args, sites: string[]): Promise<TabInfo> {
    const tab = await this.groupTab(a);
    const blocked = checkSite(tab.url, sites, this.d.policy());
    if (blocked) throw new ToolFailure(blocked);
    return tab;
  }

  private gate(url: string, sites: string[]): void {
    const blocked = checkSite(url, sites, this.d.policy());
    if (blocked) throw new ToolFailure(blocked);
  }

  /** After a navigation: the page, or — when it ended on a site the
   *  conversation has not allowed — only where it ended, unread. */
  private async landed(tabId: number, sites: string[], done: string): Promise<ToolResult> {
    const tab = await this.d.tabs.get(tabId);
    if (!tab) return fail('no_tab', 'the tab closed');
    const blocked = checkSite(tab.url, sites, this.d.policy());
    if (blocked) {
      return {
        tab_id: tab.id,
        url: tab.url,
        origin: originOf(tab.url) ?? '',
        title: '',
        done,
        note:
          blocked.code === 'site_approval_required'
            ? `The page is now on ${blocked.origin}, which this conversation has not allowed: nothing on it was read. The next call on this tab asks the person.`
            : `The page is now on ${blocked.origin ?? 'a page'} that is never operated.`,
      };
    }
    return this.snapshot(tab, { done });
  }

  private async open(a: Args, sites: string[]): Promise<ToolResult> {
    const url = text(a.url);
    if (!url) return fail('invalid_request', '"url" is required');
    this.gate(url, sites);
    const tab = await this.d.tabs.open(url);
    await this.d.tabs.waitLoaded(tab.id, LOAD_WAIT_MS, { started: true });
    return this.landed(tab.id, sites, `opened ${url}`);
  }

  private async navigate(a: Args, sites: string[]): Promise<ToolResult> {
    const tab = await this.groupTab(a);
    const url = text(a.url);
    if (url) {
      // Leaving a page reads nothing; the destination must be allowed.
      this.gate(url, sites);
      await this.d.tabs.navigate(tab.id, url);
    } else {
      this.gate(tab.url, sites);
      if (a.back === true) await this.d.tabs.back(tab.id);
      else if (a.forward === true) await this.d.tabs.forward(tab.id);
      else if (a.reload === true) await this.d.tabs.reload(tab.id);
      else return fail('invalid_request', 'pass "url", or one of "back", "forward", "reload": true');
    }
    await this.d.tabs.waitLoaded(tab.id, LOAD_WAIT_MS);
    this.d.store.invalidate(tab.id);
    this.d.engines.reset(tab.id);
    return this.landed(tab.id, sites, url ? `went to ${url}` : a.back ? 'went back' : a.forward ? 'went forward' : 'reloaded');
  }

  // ---- reading ----

  async snapshot(tab: TabInfo, opts: { screenshot?: boolean; maxElements?: number; done?: string } = {}): Promise<ToolResult> {
    const formatted = await this.on(tab, (e) => e.tree(tab, opts.maxElements));
    const stateId = this.d.store.record(tab.id, tab.url, formatted.elements);
    const state: PageState & ToolResult = {
      tab_id: tab.id,
      url: tab.url,
      origin: originOf(tab.url) ?? '',
      title: tab.title,
      state_id: stateId,
      tree: formatted.tree,
      truncated: formatted.truncated,
      elements: formatted.elements.length,
      ...(opts.done ? { done: opts.done } : {}),
    };
    if (opts.screenshot) {
      const shot = await this.shoot(tab);
      if ('note' in shot) state.note = shot.note;
      else {
        state.screenshot = { width: shot.width, height: shot.height };
        state.images = [shot.image];
      }
    }
    return state;
  }

  private async read(tab: TabInfo, offset: number): Promise<ToolResult> {
    const md = await this.on(tab, (e) => e.markdown(tab));
    const start = Math.max(0, Math.floor(offset));
    const page = md.slice(start, start + READ_PAGE_CHARS);
    const next = start + page.length < md.length ? start + page.length : null;
    return { tab_id: tab.id, url: tab.url, origin: originOf(tab.url) ?? '', title: tab.title, text: page, offset: start, next_offset: next, total: md.length };
  }

  private async shoot(tab: TabInfo): Promise<Shot | { note: string }> {
    const shot = await this.on(tab, (e) => e.screenshot(tab));
    if (!('note' in shot)) this.shotScale.set(tab.id, shot.cssPerPixel);
    return shot;
  }

  // ---- acting ----

  /** The element `a.element` names in the tab's newest snapshot; answers
   *  stale_state (doing nothing) when that number means nothing now. */
  private async element(tab: TabInfo, a: Args): Promise<{ element: Element; label: string }> {
    const n = num(a.element);
    if (n === undefined) return fail('invalid_request', '"element" is required');
    const found = this.d.store.lookup(tab.id, n, text(a.state_id));
    if (!found.ok) return this.stale(tab, found.reason === 'no_element' ? `there is no element [${n}] in that state` : undefined);
    const el = found.element;
    return { element: el, label: `[${n}] ${el.role}${el.name ? ` "${el.name}"` : ''}` };
  }

  /** Runs an engine step on an element; the element being gone is stale. */
  private async act<T>(tab: TabInfo, fn: (e: Engine) => Promise<T>): Promise<T> {
    try {
      return await this.on(tab, fn);
    } catch (e) {
      if (e instanceof Gone) return this.stale(tab);
      throw e;
    }
  }

  private async stale(tab: TabInfo, why?: string): Promise<never> {
    const state = (await this.snapshot(tab)) as unknown as PageState;
    throw new ToolFailure({
      code: 'stale_state',
      message: `${why ?? 'the page changed since that state_id'}: nothing was done. This is the page now.`,
      state,
    });
  }

  private async click(tab: TabInfo, a: Args): Promise<ToolResult> {
    let target: Target;
    let label: string;
    if (num(a.element) !== undefined) {
      const found = await this.element(tab, a);
      target = { element: found.element };
      label = found.label;
    } else {
      const x = num(a.x);
      const y = num(a.y);
      if (x === undefined || y === undefined) return fail('invalid_request', 'pass "element", or both "x" and "y" (pixels of the last screenshot)');
      const k = this.shotScale.get(tab.id) ?? 1;
      target = { x: x * k, y: y * k };
      label = `(${x}, ${y})`;
    }
    const button = text(a.button) === 'right' ? 'right' : text(a.button) === 'middle' ? 'middle' : 'left';
    const clickCount = Math.min(3, Math.max(1, num(a.count) ?? 1));
    await this.act(tab, (e) => e.click(tab, target, button, clickCount));
    return this.after(tab, `clicked ${label}${clickCount > 1 ? ` ×${clickCount}` : ''}${this.simulated(tab)}`, a);
  }

  private async type(tab: TabInfo, a: Args): Promise<ToolResult> {
    const value = text(a.text);
    if (value === undefined || value === '') return fail('invalid_request', '"text" is required');
    let label = 'the focused element';
    if (num(a.element) !== undefined) {
      const found = await this.element(tab, a);
      await this.act(tab, (e) => e.focus(tab, found.element));
      label = found.label;
    }
    await this.on(tab, (e) => e.insertText(tab, value));
    if (a.submit === true) await this.pressKeys(tab, 'enter');
    return this.after(tab, `typed ${value.length} characters into ${label}${a.submit === true ? ' and pressed Enter' : ''}${this.simulated(tab)}`, a);
  }

  private async key(tab: TabInfo, a: Args): Promise<ToolResult> {
    const keys = text(a.keys)?.trim();
    if (!keys) return fail('invalid_request', '"keys" is required, like "enter" or "cmd+a"');
    await this.pressKeys(tab, keys);
    return this.after(tab, `pressed ${keys}${this.simulated(tab)}`, a);
  }

  private async pressKeys(tab: TabInfo, keys: string): Promise<void> {
    const presses: KeyPress[] = [];
    for (const combo of keys.split(/\s+/).filter(Boolean)) {
      const k = parseCombo(combo);
      if (!k) return fail('invalid_request', `unknown key "${combo}"`);
      presses.push(k);
    }
    await this.on(tab, (e) => e.press(tab, presses));
  }

  private async scroll(tab: TabInfo, a: Args): Promise<ToolResult> {
    const direction = text(a.direction);
    if (!direction || !['up', 'down', 'left', 'right'].includes(direction)) return fail('invalid_request', '"direction" is up, down, left or right');
    const amount = Math.min(50, Math.max(1, num(a.amount) ?? 3));
    const element = num(a.element) !== undefined ? (await this.element(tab, a)).element : null;
    const step = 100 * amount;
    const dx = direction === 'left' ? -step : direction === 'right' ? step : 0;
    const dy = direction === 'up' ? -step : direction === 'down' ? step : 0;
    await this.act(tab, (e) => e.scroll(tab, element, dx, dy));
    return this.after(tab, `scrolled ${direction} ${amount}${this.simulated(tab)}`, a);
  }

  private async select(tab: TabInfo, a: Args): Promise<ToolResult> {
    const value = text(a.value);
    if (value === undefined) return fail('invalid_request', '"value" is required (the option\'s visible text or value)');
    const { element, label } = await this.element(tab, a);
    const ok = await this.act(tab, (e) => e.select(tab, element, value));
    if (!ok) return fail('failed', `${label} has no option "${value}" (or is not a select)`);
    return this.after(tab, `selected "${value}" in ${label}`, a);
  }

  private async wait(tab: TabInfo, a: Args, sites: string[]): Promise<ToolResult> {
    const timeout = Math.min(MAX_WAIT_MS, Math.max(500, num(a.timeout_ms) ?? 10_000));
    if (a.navigation === true) {
      const loaded = await this.d.tabs.waitLoaded(tab.id, timeout);
      this.d.store.invalidate(tab.id);
      return this.landed(tab.id, sites, loaded ? 'the page loaded' : `no load within ${timeout} ms`);
    }
    const wanted = text(a.text);
    if (!wanted) return fail('invalid_request', 'pass "text" to wait for, or "navigation": true');
    const until = Date.now() + timeout;
    for (;;) {
      const md = await this.on(tab, (e) => e.markdown(tab));
      if (md.includes(wanted)) return this.snapshot(tab, { done: `"${wanted}" appeared` });
      if (Date.now() >= until) return this.snapshot(tab, { done: `"${wanted}" did not appear within ${timeout} ms` });
      await new Promise((r) => setTimeout(r, 500));
    }
  }

  /** The page after an action: give it a moment to react, then read it. */
  private async after(tab: TabInfo, done: string, a: Args): Promise<ToolResult> {
    await new Promise((r) => setTimeout(r, 300));
    const fresh = (await this.d.tabs.get(tab.id)) ?? tab;
    if (originOf(fresh.url) !== originOf(tab.url)) {
      this.d.store.invalidate(tab.id);
      const sites = Array.isArray(a._sites) ? (a._sites as string[]) : [];
      return this.landed(tab.id, sites, done);
    }
    return this.snapshot(fresh, { screenshot: a.screenshot === true, done });
  }
}

// ---- the CDP engine ----

export class CdpEngine implements Engine {
  readonly kind = 'cdp' as const;

  constructor(private readonly cdp: CdpLike) {}

  async tree(tab: TabInfo, maxElements?: number): Promise<Formatted> {
    const { nodes } = await this.cdp.send<{ nodes: AXNode[] }>(tab.id, 'Accessibility.getFullAXTree');
    return formatTree(nodes, { maxElements });
  }

  async markdown(tab: TabInfo): Promise<string> {
    const { nodes } = await this.cdp.send<{ nodes: AXNode[] }>(tab.id, 'Accessibility.getFullAXTree');
    return toMarkdown(nodes);
  }

  async screenshot(tab: TabInfo): Promise<Shot> {
    const m = await this.cdp.send<{ cssVisualViewport: { clientWidth: number; clientHeight: number }; visualViewport?: { clientWidth: number } }>(tab.id, 'Page.getLayoutMetrics');
    const cssW = m.cssVisualViewport.clientWidth;
    const cssH = m.cssVisualViewport.clientHeight;
    const dpr = m.visualViewport && cssW ? m.visualViewport.clientWidth / cssW : 1;
    // Pixels out = CSS pixels × scale × device ratio; cap the long edge.
    const longest = Math.max(cssW, cssH) * dpr;
    const scale = longest > MAX_SHOT_EDGE ? MAX_SHOT_EDGE / longest : 1;
    const { data } = await this.cdp.send<{ data: string }>(tab.id, 'Page.captureScreenshot', {
      format: 'jpeg',
      quality: 70,
      clip: { x: 0, y: 0, width: cssW, height: cssH, scale },
    });
    return {
      image: { mime_type: 'image/jpeg', data },
      width: Math.round(cssW * scale * dpr),
      height: Math.round(cssH * scale * dpr),
      cssPerPixel: 1 / (scale * dpr),
    };
  }

  private node(element: Element): number {
    if (element.backendNodeId === undefined) throw new Gone();
    return element.backendNodeId;
  }

  /** An element's center in CSS pixels, scrolled into view. */
  private async center(tabId: number, element: Element): Promise<{ x: number; y: number }> {
    const backendNodeId = this.node(element);
    try {
      await this.cdp.send(tabId, 'DOM.scrollIntoViewIfNeeded', { backendNodeId });
      const { model } = await this.cdp.send<{ model: { content: number[] } }>(tabId, 'DOM.getBoxModel', { backendNodeId });
      const q = model.content;
      return { x: (q[0]! + q[2]! + q[4]! + q[6]!) / 4, y: (q[1]! + q[3]! + q[5]! + q[7]!) / 4 };
    } catch (e) {
      // The node is gone or has no box: the page changed under the number.
      if (isForeignFrameError(e)) throw e;
      throw new Gone();
    }
  }

  async click(tab: TabInfo, target: Target, button: 'left' | 'right' | 'middle', count: number): Promise<void> {
    const p = 'element' in target ? await this.center(tab.id, target.element) : target;
    await this.cdp.send(tab.id, 'Input.dispatchMouseEvent', { type: 'mouseMoved', x: p.x, y: p.y });
    for (let i = 1; i <= count; i++) {
      await this.cdp.send(tab.id, 'Input.dispatchMouseEvent', { type: 'mousePressed', x: p.x, y: p.y, button, clickCount: i });
      await this.cdp.send(tab.id, 'Input.dispatchMouseEvent', { type: 'mouseReleased', x: p.x, y: p.y, button, clickCount: i });
    }
  }

  async focus(tab: TabInfo, element: Element): Promise<void> {
    await this.center(tab.id, element);
    await this.cdp.send(tab.id, 'DOM.focus', { backendNodeId: this.node(element) });
  }

  async insertText(tab: TabInfo, value: string): Promise<void> {
    await this.cdp.send(tab.id, 'Input.insertText', { text: value });
  }

  async press(tab: TabInfo, keys: KeyPress[]): Promise<void> {
    for (const k of keys) {
      await this.cdp.send(tab.id, 'Input.dispatchKeyEvent', { type: 'rawKeyDown', ...k.event, ...(k.commands.length ? { commands: k.commands } : {}) });
      if (k.event.text) await this.cdp.send(tab.id, 'Input.dispatchKeyEvent', { type: 'char', ...k.event });
      await this.cdp.send(tab.id, 'Input.dispatchKeyEvent', { type: 'keyUp', ...k.event });
    }
  }

  async scroll(tab: TabInfo, element: Element | null, dx: number, dy: number): Promise<void> {
    let p: { x: number; y: number };
    if (element) p = await this.center(tab.id, element);
    else {
      const m = await this.cdp.send<{ cssVisualViewport: { clientWidth: number; clientHeight: number } }>(tab.id, 'Page.getLayoutMetrics');
      p = { x: m.cssVisualViewport.clientWidth / 2, y: m.cssVisualViewport.clientHeight / 2 };
    }
    await this.cdp.send(tab.id, 'Input.dispatchMouseEvent', { type: 'mouseWheel', x: p.x, y: p.y, deltaX: dx, deltaY: dy });
  }

  async select(tab: TabInfo, element: Element, value: string): Promise<boolean> {
    await this.center(tab.id, element);
    const { object } = await this.cdp.send<{ object: { objectId?: string } }>(tab.id, 'DOM.resolveNode', { backendNodeId: this.node(element) });
    if (!object.objectId) throw new Gone();
    const { result } = await this.cdp.send<{ result: { value?: unknown } }>(tab.id, 'Runtime.callFunctionOn', {
      objectId: object.objectId,
      functionDeclaration: SELECT_OPTION,
      arguments: [{ value }],
      returnByValue: true,
    });
    return result.value === true;
  }
}

// ---- helpers ----

/** Sets a <select> to the option whose value or visible text matches, and
 *  tells the page, as a person's choice would. A fixed function: no model
 *  text is ever run as code. */
const SELECT_OPTION = `function (wanted) {
  if (!(this instanceof HTMLSelectElement)) return false;
  const opt = Array.from(this.options).find((o) => o.value === wanted || o.text.trim() === wanted);
  if (!opt) return false;
  this.value = opt.value;
  this.dispatchEvent(new Event('input', { bubbles: true }));
  this.dispatchEvent(new Event('change', { bubbles: true }));
  return true;
}`;

const MODIFIERS: Record<string, number> = { alt: 1, option: 1, ctrl: 2, control: 2, cmd: 4, command: 4, meta: 4, shift: 8 };

const NAMED: Record<string, { key: string; code: string; keyCode: number; text?: string }> = {
  enter: { key: 'Enter', code: 'Enter', keyCode: 13, text: '\r' },
  return: { key: 'Enter', code: 'Enter', keyCode: 13, text: '\r' },
  tab: { key: 'Tab', code: 'Tab', keyCode: 9 },
  escape: { key: 'Escape', code: 'Escape', keyCode: 27 },
  esc: { key: 'Escape', code: 'Escape', keyCode: 27 },
  backspace: { key: 'Backspace', code: 'Backspace', keyCode: 8 },
  delete: { key: 'Delete', code: 'Delete', keyCode: 46 },
  space: { key: ' ', code: 'Space', keyCode: 32, text: ' ' },
  up: { key: 'ArrowUp', code: 'ArrowUp', keyCode: 38 },
  down: { key: 'ArrowDown', code: 'ArrowDown', keyCode: 40 },
  left: { key: 'ArrowLeft', code: 'ArrowLeft', keyCode: 37 },
  right: { key: 'ArrowRight', code: 'ArrowRight', keyCode: 39 },
  home: { key: 'Home', code: 'Home', keyCode: 36 },
  end: { key: 'End', code: 'End', keyCode: 35 },
  pageup: { key: 'PageUp', code: 'PageUp', keyCode: 33 },
  pagedown: { key: 'PageDown', code: 'PageDown', keyCode: 34 },
};

/** Editing commands Chrome runs for these shortcuts on a Mac, where a
 *  synthetic Cmd+key alone does nothing. */
const MAC_COMMANDS: Record<string, string> = { a: 'selectAll', c: 'copy', v: 'paste', x: 'cut', z: 'undo' };

export function parseCombo(combo: string): { event: Record<string, unknown> & { text?: string }; commands: string[] } | null {
  const parts = combo.toLowerCase().split('+').filter(Boolean);
  const last = parts.pop();
  if (!last) return null;
  let modifiers = 0;
  for (const m of parts) {
    const bit = MODIFIERS[m];
    if (bit === undefined) return null;
    modifiers |= bit;
  }
  let base: { key: string; code: string; keyCode: number; text?: string };
  if (NAMED[last]) base = NAMED[last]!;
  else if (/^[a-z0-9]$/.test(last)) {
    const upper = last.toUpperCase();
    base = { key: last, code: /\d/.test(last) ? `Digit${last}` : `Key${upper}`, keyCode: upper.charCodeAt(0), text: last };
  } else if (/^f([1-9]|1[0-2])$/.test(last)) {
    base = { key: last.toUpperCase(), code: last.toUpperCase(), keyCode: 111 + Number(last.slice(1)) };
  } else return null;
  // A shortcut types nothing.
  const typing = (modifiers & ~8) === 0;
  const event: Record<string, unknown> & { text?: string } = {
    key: base.key,
    code: base.code,
    windowsVirtualKeyCode: base.keyCode,
    modifiers,
    ...(typing && base.text ? { text: modifiers & 8 ? base.text.toUpperCase() : base.text } : {}),
  };
  const commands = modifiers === 4 && MAC_COMMANDS[last] ? [MAC_COMMANDS[last]!] : [];
  return { event, commands };
}

/** A page's readable text as plain Markdown, from its accessibility tree:
 *  headings, list items and paragraphs, in document order. */
export function toMarkdown(nodes: AXNode[]): string {
  const byId = new Map(nodes.map((n) => [n.nodeId, n]));
  const root = nodes.find((n) => n.role?.value === 'RootWebArea') ?? nodes.find((n) => !n.parentId);
  const out: string[] = [];
  let para: string[] = [];
  const flush = () => {
    const t = para.join(' ').replace(/\s+/g, ' ').trim();
    if (t) out.push(t);
    para = [];
  };
  const walk = (id: string) => {
    const node = byId.get(id);
    if (!node) return;
    const role = typeof node.role?.value === 'string' ? node.role.value : '';
    const name = typeof node.name?.value === 'string' ? node.name.value : '';
    if (node.properties?.some((p) => p.name === 'hidden' && p.value.value === true)) return;
    if (!node.ignored && role === 'heading') {
      flush();
      const level = node.properties?.find((p) => p.name === 'level')?.value.value;
      out.push(`${'#'.repeat(typeof level === 'number' ? Math.min(6, level) : 2)} ${name.trim()}`);
      return;
    }
    if (!node.ignored && role === 'listitem') {
      flush();
      for (const c of node.childIds ?? []) walk(c);
      const t = para.join(' ').replace(/\s+/g, ' ').trim();
      para = [];
      if (t) out.push(`- ${t}`);
      return;
    }
    if (!node.ignored && (role === 'StaticText' || role === 'text')) {
      if (name.trim()) para.push(name.trim());
      return;
    }
    if (!node.ignored && (role === 'paragraph' || role === 'article' || role === 'section' || role === 'blockquote')) {
      flush();
      for (const c of node.childIds ?? []) walk(c);
      flush();
      return;
    }
    for (const c of node.childIds ?? []) walk(c);
  };
  if (root) walk(root.nodeId);
  flush();
  return out.join('\n\n');
}
