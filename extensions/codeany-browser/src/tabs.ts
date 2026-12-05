// The "CodeAny" tab group: the only tabs an agent sees or operates. Tabs the
// agent opens go into it; the person can hand a tab over from the popup.
// Tabs outside it do not exist as far as calls are concerned.

export const GROUP_TITLE = 'CodeAny';

export interface TabInfo {
  id: number;
  url: string;
  title: string;
  active: boolean;
  groupId: number;
  windowId: number;
  /** chrome.tabs status: 'loading' or 'complete'. */
  status?: string;
}

/** The slice of chrome.tabs / chrome.tabGroups this uses (faked in tests). */
export interface TabsApi {
  query(q: { groupId?: number }): Promise<TabInfo[]>;
  get(tabId: number): Promise<TabInfo>;
  create(p: { url: string; active: boolean }): Promise<TabInfo>;
  remove(tabId: number): Promise<void>;
  update(tabId: number, p: { url: string }): Promise<TabInfo>;
  goBack(tabId: number): Promise<void>;
  goForward(tabId: number): Promise<void>;
  reload(tabId: number): Promise<void>;
  group(p: { tabIds: number[]; groupId?: number; createProperties?: { windowId: number } }): Promise<number>;
  queryGroups(q: { title: string }): Promise<Array<{ id: number; windowId: number }>>;
  updateGroup(groupId: number, p: { title: string; color: string; collapsed?: boolean }): Promise<void>;
}

export class CodeAnyTabs {
  constructor(private readonly api: TabsApi) {}

  private async groups(): Promise<Array<{ id: number; windowId: number }>> {
    return this.api.queryGroups({ title: GROUP_TITLE });
  }

  async list(): Promise<TabInfo[]> {
    const out: TabInfo[] = [];
    for (const g of await this.groups()) out.push(...(await this.api.query({ groupId: g.id })));
    return out;
  }

  /** The tab, when it is in the CodeAny group; null otherwise (or gone). */
  async get(tabId: number): Promise<TabInfo | null> {
    const tab = await this.api.get(tabId).catch(() => null);
    if (!tab) return null;
    const ids = new Set((await this.groups()).map((g) => g.id));
    return ids.has(tab.groupId) ? tab : null;
  }

  /** Puts a tab in its window's CodeAny group, making the group if needed. */
  async adopt(tab: TabInfo): Promise<void> {
    const existing = (await this.groups()).find((g) => g.windowId === tab.windowId);
    if (existing) {
      await this.api.group({ tabIds: [tab.id], groupId: existing.id });
      return;
    }
    const groupId = await this.api.group({ tabIds: [tab.id], createProperties: { windowId: tab.windowId } });
    await this.api.updateGroup(groupId, { title: GROUP_TITLE, color: 'blue' });
  }

  navigate(tabId: number, url: string): Promise<TabInfo> {
    return this.api.update(tabId, { url });
  }

  back(tabId: number): Promise<void> {
    return this.api.goBack(tabId);
  }

  forward(tabId: number): Promise<void> {
    return this.api.goForward(tabId);
  }

  reload(tabId: number): Promise<void> {
    return this.api.reload(tabId);
  }

  close(tabId: number): Promise<void> {
    return this.api.remove(tabId);
  }

  /** Waits for the tab to finish loading: first for a load to start (a
   *  navigation just asked for may not have begun), unless `started`, then
   *  for it to complete. False when `ms` passed first. */
  async waitLoaded(tabId: number, ms: number, opts: { started?: boolean; sleep?: (ms: number) => Promise<void> } = {}): Promise<boolean> {
    const sleep = opts.sleep ?? ((t: number) => new Promise<void>((r) => setTimeout(r, t)));
    const until = Date.now() + ms;
    let seenLoading = opts.started === true;
    for (;;) {
      const tab = await this.api.get(tabId).catch(() => null);
      if (!tab) return false;
      if (tab.status === 'loading') seenLoading = true;
      // A load that never visibly started (an instant same-document change)
      // counts as done after the first second.
      if (tab.status === 'complete' && (seenLoading || Date.now() > until - ms + 1000)) return true;
      if (Date.now() >= until) return false;
      await sleep(150);
    }
  }

  /** A new background tab in the CodeAny group. */
  async open(url: string): Promise<TabInfo> {
    const tab = await this.api.create({ url, active: false });
    await this.adopt(tab);
    return (await this.api.get(tab.id).catch(() => tab)) ?? tab;
  }
}
