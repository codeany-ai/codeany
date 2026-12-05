import { describe, expect, it } from 'vitest';
import { SnapshotStore } from '../src/state';

const el = (n: number) => ({ n, role: 'button', name: `b${n}`, backendNodeId: 100 + n });

describe('state ids', () => {
  it('finds an element of the newest snapshot, with or without its state_id', () => {
    const s = new SnapshotStore(() => 'x');
    const id = s.record(1, 'https://a.example/', [el(1), el(2)]);
    expect(s.lookup(1, 2, id)).toEqual({ ok: true, element: el(2) });
    expect(s.lookup(1, 2)).toEqual({ ok: true, element: el(2) });
    expect(s.lookup(1, 9, id)).toEqual({ ok: false, reason: 'no_element' });
    expect(s.lookup(2, 1)).toEqual({ ok: false, reason: 'no_snapshot' });
  });

  it('refuses an older state_id, and every number once the page navigated', () => {
    const s = new SnapshotStore(() => 'x');
    const old = s.record(1, 'https://a.example/', [el(1)]);
    const fresh = s.record(1, 'https://a.example/', [el(1)]);
    expect(old).not.toBe(fresh);
    expect(s.lookup(1, 1, old)).toEqual({ ok: false, reason: 'stale' });
    s.invalidate(1);
    expect(s.lookup(1, 1, fresh)).toEqual({ ok: false, reason: 'stale' });
    expect(s.lookup(1, 1)).toEqual({ ok: false, reason: 'stale' });
    s.record(1, 'https://a.example/next', [el(1)]);
    expect(s.lookup(1, 1).ok).toBe(true);
  });
});
