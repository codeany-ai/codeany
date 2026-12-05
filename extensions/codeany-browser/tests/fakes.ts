import { Cdp, type DebuggerApi } from '../src/cdp';
import { DomEngine, type ScriptRunner } from '../src/dom';
import { Engines } from '../src/engine';
import { SnapshotStore } from '../src/state';
import { CodeAnyTabs, type TabInfo, type TabsApi } from '../src/tabs';
import { CdpEngine, Executor } from '../src/tools';
import type { AXNode } from '../src/axtree';
import { composePage } from './fixtures';

export class FakeDebugger implements DebuggerApi {
  attached = new Set<number>();
  commands: Array<{ tabId: number; method: string; params?: object }> = [];
  page: AXNode[] = composePage();
  metrics = { cssVisualViewport: { clientWidth: 1440, clientHeight: 900 }, visualViewport: { clientWidth: 2880 } };
  missing = new Set<number>();
  private detachCbs: Array<(s: { tabId?: number }, r: string) => void> = [];
  private eventCbs: Array<(s: { tabId?: number }, m: string, p?: unknown) => void> = [];
  onDetach = { addListener: (cb: (s: { tabId?: number }, r: string) => void) => void this.detachCbs.push(cb) };
  onEvent = { addListener: (cb: (s: { tabId?: number }, m: string, p?: unknown) => void) => void this.eventCbs.push(cb) };

  /** How many more attaches Chrome refuses because another extension's
   *  frame is in the page. */
  refuseAttach = 0;
  attempts = 0;

  async attach(t: { tabId: number }) {
    this.attempts += 1;
    if (this.refuseAttach > 0) {
      this.refuseAttach -= 1;
      throw new Error('Cannot access a chrome-extension:// URL of different extension');
    }
    this.attached.add(t.tabId);
  }
  async detach(t: { tabId: number }) {
    this.attached.delete(t.tabId);
  }
  async sendCommand(t: { tabId: number }, method: string, params?: object) {
    this.commands.push({ tabId: t.tabId, method, params });
    switch (method) {
      case 'Accessibility.getFullAXTree':
        return { nodes: this.page };
      case 'DOM.getBoxModel': {
        const id = (params as { backendNodeId: number }).backendNodeId;
        if (this.missing.has(id)) throw new Error('No node with given id found');
        return { model: { content: [100, 200, 140, 200, 140, 220, 100, 220] } };
      }
      case 'Page.getLayoutMetrics':
        return this.metrics;
      case 'Page.captureScreenshot':
        return { data: 'JPEGDATA' };
      default:
        return {};
    }
  }
  /** The person pressed Cancel on Chrome's debugging bar. */
  cancel(tabId: number) {
    this.drop(tabId, 'canceled_by_user');
  }
  /** Chrome detached on its own (e.g. `target_closed`). */
  drop(tabId: number, reason: string) {
    this.attached.delete(tabId);
    for (const cb of this.detachCbs) cb({ tabId }, reason);
  }
  emit(tabId: number, method: string, params?: unknown) {
    for (const cb of this.eventCbs) cb({ tabId }, method, params);
  }
  sent(method: string) {
    return this.commands.filter((c) => c.method === method);
  }
}

export class FakeTabs implements TabsApi {
  tabs = new Map<number, TabInfo>();
  groups: Array<{ id: number; windowId: number; title: string }> = [];
  nextId = 100;
  /** Where a URL ends up after loading (a redirect). */
  redirects = new Map<string, string>();

  add(url: string, inGroup: boolean): TabInfo {
    const id = this.nextId++;
    if (inGroup && !this.groups.length) this.groups.push({ id: 7, windowId: 1, title: 'CodeAny' });
    const tab: TabInfo = { id, url, title: 'Home / X', active: false, groupId: inGroup ? 7 : -1, windowId: 1, status: 'complete' };
    this.tabs.set(id, tab);
    return tab;
  }
  async query(q: { groupId?: number }) {
    return [...this.tabs.values()].filter((t) => q.groupId === undefined || t.groupId === q.groupId);
  }
  async get(id: number) {
    const t = this.tabs.get(id);
    if (!t) throw new Error('No tab');
    return { ...t };
  }
  async create(p: { url: string }) {
    const t = this.add(this.redirects.get(p.url) ?? p.url, false);
    return t;
  }
  async remove(id: number) {
    this.tabs.delete(id);
  }
  async update(id: number, p: { url: string }) {
    const t = this.tabs.get(id)!;
    t.url = this.redirects.get(p.url) ?? p.url;
    return { ...t };
  }
  async goBack() {}
  async goForward() {}
  async reload() {}
  async group(p: { tabIds: number[]; groupId?: number }) {
    let gid = p.groupId;
    if (gid === undefined) {
      gid = 7;
      this.groups.push({ id: gid, windowId: 1, title: '' });
    }
    for (const id of p.tabIds) this.tabs.get(id)!.groupId = gid;
    return gid;
  }
  async queryGroups(q: { title: string }) {
    return this.groups.filter((g) => g.title === q.title);
  }
  async updateGroup(id: number, p: { title: string }) {
    this.groups.find((g) => g.id === id)!.title = p.title;
  }
}

/** chrome.scripting: runs the fixed page function right here, against the
 *  test's own document (a DOM test environment), and records the call. */
export class FakeScripting implements ScriptRunner {
  calls: Array<{ tabId: number; func: string; args: unknown[]; allFrames: boolean }> = [];
  async run<A extends unknown[], R>(tabId: number, func: (...args: A) => R, args: A, opts?: { allFrames?: boolean }): Promise<R[]> {
    this.calls.push({ tabId, func: func.name, args, allFrames: opts?.allFrames === true });
    // Chrome serializes the function: it must not need anything around it.
    const copy = new Function(`return (${func.toString()})`)() as (...a: A) => R;
    return [structuredClone(copy(...args))];
  }
  ran(func: string) {
    return this.calls.filter((c) => c.func === func);
  }
}

export function rig(blocked: string[] = []) {
  const dbg = new FakeDebugger();
  const fakeTabs = new FakeTabs();
  const store = new SnapshotStore(() => 'x');
  const cancelled: number[] = [];
  const cdp = new Cdp(dbg, { cancelled: (t) => cancelled.push(t), navigated: (t) => store.invalidate(t) });
  const tabs = new CodeAnyTabs(fakeTabs);
  const scripting = new FakeScripting();
  const captures: number[] = [];
  const dom = new DomEngine({
    scripting,
    capture: async (windowId) => {
      captures.push(windowId);
      return { data: 'DOMJPEG', width: 1280, height: 800 };
    },
    extensionId: 'ourextensionid',
  });
  const engines = new Engines({ cdp: new CdpEngine(cdp), dom, removeForeignFrames: (t) => dom.removeForeignFrames(t) });
  const exec = new Executor({ engines, tabs, store, policy: () => ({ blocked }) });
  return { dbg, fakeTabs, store, cdp, tabs, exec, cancelled, scripting, engines, captures };
}
