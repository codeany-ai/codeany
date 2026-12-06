// chrome.debugger, attached on demand per tab and detached after a minute
// without a call. While attached, Chrome shows its "is debugging this
// browser" bar on that window: the person sees the agent working, and
// cancelling it is a stop (debugger.onDetach, reason canceled_by_user).

export interface DebuggerApi {
  attach(target: { tabId: number }, version: string): Promise<void>;
  detach(target: { tabId: number }): Promise<void>;
  sendCommand(target: { tabId: number }, method: string, params?: object): Promise<unknown>;
  onDetach: { addListener(cb: (source: { tabId?: number }, reason: string) => void): void };
  onEvent: { addListener(cb: (source: { tabId?: number }, method: string, params?: unknown) => void): void };
}

export interface CdpEvents {
  /** The person cancelled debugging on this tab. */
  cancelled(tabId: number): void;
  /** The main frame navigated or its document was replaced. */
  navigated(tabId: number): void;
}

const IDLE_MS = 60_000;
const COMMAND_TIMEOUT_MS = 15_000;

export class Cdp {
  private attached = new Set<number>();
  private idle = new Map<number, ReturnType<typeof setTimeout>>();

  constructor(
    private readonly api: DebuggerApi,
    private readonly events: CdpEvents,
  ) {
    api.onDetach.addListener((source, reason) => {
      if (source.tabId === undefined) return;
      this.dropTab(source.tabId);
      if (reason === 'canceled_by_user') events.cancelled(source.tabId);
    });
    api.onEvent.addListener((source, method, params) => {
      const tabId = source.tabId;
      if (tabId === undefined) return;
      const p = (params ?? {}) as { frame?: { parentId?: string } };
      if ((method === 'Page.frameNavigated' && !p.frame?.parentId) || method === 'DOM.documentUpdated') {
        events.navigated(tabId);
      }
    });
  }

  isAttached(tabId: number): boolean {
    return this.attached.has(tabId);
  }

  private dropTab(tabId: number): void {
    this.attached.delete(tabId);
    const t = this.idle.get(tabId);
    if (t) clearTimeout(t);
    this.idle.delete(tabId);
  }

  private touch(tabId: number): void {
    const t = this.idle.get(tabId);
    if (t) clearTimeout(t);
    this.idle.set(
      tabId,
      setTimeout(() => {
        void this.detach(tabId);
      }, IDLE_MS),
    );
  }

  async attach(tabId: number): Promise<void> {
    if (!this.attached.has(tabId)) {
      await this.api.attach({ tabId }, '1.3');
      this.attached.add(tabId);
      // Page and DOM events tell a navigation: the numbers go stale.
      await this.api.sendCommand({ tabId }, 'Page.enable');
      await this.api.sendCommand({ tabId }, 'DOM.enable');
    }
    this.touch(tabId);
  }

  async detach(tabId: number): Promise<void> {
    if (!this.attached.has(tabId)) return;
    this.dropTab(tabId);
    await this.api.detach({ tabId }).catch(() => undefined);
  }

  async detachAll(): Promise<void> {
    await Promise.all([...this.attached].map((t) => this.detach(t)));
  }

  /** One command, attaching first; fails after 15 s. */
  async send<T = unknown>(tabId: number, method: string, params?: object): Promise<T> {
    await this.attach(tabId);
    let timer: ReturnType<typeof setTimeout> | undefined;
    try {
      return (await Promise.race([
        this.api.sendCommand({ tabId }, method, params),
        new Promise((_, reject) => {
          timer = setTimeout(() => reject(new Error(`timeout: ${method}`)), COMMAND_TIMEOUT_MS);
        }),
      ])) as T;
    } finally {
      if (timer) clearTimeout(timer);
    }
  }
}
