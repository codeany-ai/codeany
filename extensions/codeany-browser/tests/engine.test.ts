import { describe, expect, it } from 'vitest';
import { Engines, type Engine } from '../src/engine';
import type { TabInfo } from '../src/tabs';

const tab: TabInfo = { id: 1, url: 'https://example.com/', title: '', active: true, groupId: 1, windowId: 1 };

describe('Engines without a debugger', () => {
  it('uses the DOM engine for every tab', async () => {
    const dom = { kind: 'dom' } as Engine;
    const engines = new Engines({ cdp: null, dom, removeForeignFrames: async () => 0 });
    expect(engines.modeOf(tab.id)).toBe('dom');
    expect(await engines.run(tab, async (e) => e.kind)).toBe('dom');
    engines.reset(tab.id);
    expect(engines.modeOf(tab.id)).toBe('dom');
  });
});
