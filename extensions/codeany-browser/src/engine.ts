// How the tools reach a page. Two engines do the same work:
//
// - CDP (chrome.debugger, tools.ts `CdpEngine`): the accessibility tree and
//   trusted input events. Preferred whenever it attaches.
// - DOM (chrome.scripting, dom.ts `DomEngine`): fixed page functions in the
//   extension's isolated world. Used for a tab where Chrome refuses the
//   debugger — it does that while any frame of the page is another
//   extension's `chrome-extension://` page, which extensions inject into
//   pages all the time.
//
// `Engines` picks one per tab: CDP first; when it fails with that refusal it
// removes the other extensions' frames and tries once more, and when that
// fails too the tab uses the DOM engine until it navigates.

import type { Element, Formatted } from './axtree';
import type { Image } from './protocol';
import type { TabInfo } from './tabs';

/** The element a number named is no longer on the page (or the page is
 *  another document now): the action answers `stale_state`. */
export class Gone extends Error {
  constructor() {
    super('the element is gone');
  }
}

/** Where to act: an element of the tab's last snapshot, or a point in CSS
 *  pixels of the viewport. */
export type Target = { element: Element } | { x: number; y: number };

export interface Shot {
  image: Image;
  width: number;
  height: number;
  /** CSS pixels per screenshot pixel: x/y of the screenshot times this. */
  cssPerPixel: number;
}

/** A key of `parseCombo` (tools.ts). */
export interface KeyPress {
  event: Record<string, unknown> & { text?: string };
  commands: string[];
}

export interface Engine {
  readonly kind: 'cdp' | 'dom';
  tree(tab: TabInfo, maxElements?: number): Promise<Formatted>;
  /** The page's readable text as Markdown. */
  markdown(tab: TabInfo): Promise<string>;
  /** A screenshot, or why there is none. */
  screenshot(tab: TabInfo): Promise<Shot | { note: string }>;
  click(tab: TabInfo, target: Target, button: 'left' | 'right' | 'middle', count: number): Promise<void>;
  focus(tab: TabInfo, element: Element): Promise<void>;
  insertText(tab: TabInfo, text: string): Promise<void>;
  press(tab: TabInfo, keys: KeyPress[]): Promise<void>;
  /** Scrolls what is under the element, or under the viewport's center. */
  scroll(tab: TabInfo, element: Element | null, dx: number, dy: number): Promise<void>;
  /** False when the element has no such option (or is not a select). */
  select(tab: TabInfo, element: Element, value: string): Promise<boolean>;
}

/** Chromium's refusal to debug a page that holds another extension's frame
 *  (on attach, or on a command after it detached us). */
export function isForeignFrameError(e: unknown): boolean {
  const message = e instanceof Error ? e.message : String(e);
  return /chrome-extension:\/\/ URL of different extension/i.test(message);
}

export interface EngineDeps {
  /** Null where the browser has no debugger API (Firefox): DOM only. */
  cdp: Engine | null;
  dom: Engine;
  /** Removes other extensions' frames from the page; how many went. */
  removeForeignFrames(tabId: number): Promise<number>;
}

export class Engines {
  /** Tabs that use the DOM engine until they navigate. */
  private domTabs = new Set<number>();

  constructor(private readonly d: EngineDeps) {}

  modeOf(tabId: number): 'cdp' | 'dom' {
    return !this.d.cdp || this.domTabs.has(tabId) ? 'dom' : 'cdp';
  }

  /** The tab navigated or closed: try the debugger again next time. */
  reset(tabId: number): void {
    this.domTabs.delete(tabId);
  }

  /** Runs `fn` with the tab's engine, falling back as described above. */
  async run<T>(tab: TabInfo, fn: (engine: Engine) => Promise<T>): Promise<T> {
    const cdp = this.d.cdp;
    if (!cdp || this.domTabs.has(tab.id)) return fn(this.d.dom);
    try {
      return await fn(cdp);
    } catch (e) {
      if (!isForeignFrameError(e)) throw e;
    }
    await this.d.removeForeignFrames(tab.id).catch(() => 0);
    try {
      return await fn(cdp);
    } catch (e) {
      if (!isForeignFrameError(e)) throw e;
    }
    this.domTabs.add(tab.id);
    return fn(this.d.dom);
  }
}
