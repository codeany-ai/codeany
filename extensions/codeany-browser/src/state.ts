// The element numbers of a page's last snapshot, per tab. An action names an
// element by its number and the `state_id` it came from; when that is not the
// tab's newest snapshot, or the page navigated since, the action does nothing
// and answers `stale_state` with the page as it is now — it never clicks
// whatever now sits under an old number.

import type { Element } from './axtree';

interface Snapshot {
  stateId: string;
  url: string;
  elements: Map<number, Element>;
  /** The page navigated (or was replaced) after this snapshot. */
  invalid: boolean;
}

export type Lookup =
  | { ok: true; element: Element }
  | { ok: false; reason: 'no_snapshot' | 'stale' | 'no_element' };

export class SnapshotStore {
  private tabs = new Map<number, Snapshot>();
  private seq = 0;

  constructor(private readonly newId: () => string = () => Math.random().toString(36).slice(2, 8)) {}

  /** Records a snapshot; returns its state_id. */
  record(tabId: number, url: string, elements: readonly Element[]): string {
    this.seq += 1;
    const stateId = `s_${this.seq.toString(36)}${this.newId()}`;
    this.tabs.set(tabId, { stateId, url, elements: new Map(elements.map((e) => [e.n, e])), invalid: false });
    return stateId;
  }

  /** The page in this tab changed under its snapshot (navigation, a new
   *  document): its numbers no longer mean anything. */
  invalidate(tabId: number): void {
    const s = this.tabs.get(tabId);
    if (s) s.invalid = true;
  }

  forget(tabId: number): void {
    this.tabs.delete(tabId);
  }

  latest(tabId: number): string | null {
    return this.tabs.get(tabId)?.stateId ?? null;
  }

  /** Element `n` of the snapshot `stateId` names (the newest one when
   *  omitted). */
  lookup(tabId: number, n: number, stateId?: string): Lookup {
    const s = this.tabs.get(tabId);
    if (!s) return { ok: false, reason: 'no_snapshot' };
    if (s.invalid || (stateId !== undefined && stateId !== s.stateId)) return { ok: false, reason: 'stale' };
    const element = s.elements.get(n);
    return element ? { ok: true, element } : { ok: false, reason: 'no_element' };
  }
}
