// Which conversations (sessions) are stopped, and what is happening now.
// A stop — the person cancelled Chrome's debugging bar, closed the CodeAny
// group, or pressed Stop in the popup — holds until the desktop sends a
// `reset` for that session (the person's next message).

export interface Activity {
  session: string;
  tool: string;
  tabId: number | null;
  at: number;
}

/** How long a session counts as "working" after its last call. */
const ACTIVE_MS = 5 * 60_000;

export class Sessions {
  private stopped = new Set<string>();
  private recent = new Map<string, Activity>();
  /** Which session last used each tab. */
  private tabSession = new Map<number, string>();

  constructor(private readonly now: () => number = Date.now) {}

  isStopped(session: string): boolean {
    return this.stopped.has(session);
  }

  record(session: string, tool: string, tabId: number | null): void {
    this.recent.set(session, { session, tool, tabId, at: this.now() });
    if (tabId !== null) this.tabSession.set(tabId, session);
  }

  /** The sessions to stop: one tab's, or every recently working one.
   *  Returns those newly stopped. */
  stop(scope: { tabId: number } | 'all'): string[] {
    const cutoff = this.now() - ACTIVE_MS;
    const targets =
      scope === 'all'
        ? [...this.recent.values()].filter((a) => a.at >= cutoff).map((a) => a.session)
        : [this.tabSession.get(scope.tabId)].filter((s): s is string => !!s);
    const fresh = targets.filter((s) => !this.stopped.has(s));
    for (const s of fresh) this.stopped.add(s);
    return fresh;
  }

  reset(session: string): void {
    this.stopped.delete(session);
  }

  forgetTab(tabId: number): void {
    this.tabSession.delete(tabId);
  }

  /** The newest activity within the last five minutes, for the popup. */
  current(): Activity | null {
    const cutoff = this.now() - ACTIVE_MS;
    let best: Activity | null = null;
    for (const a of this.recent.values()) if (a.at >= cutoff && (!best || a.at > best.at)) best = a;
    return best;
  }
}
