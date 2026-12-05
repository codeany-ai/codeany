// The extension's background (a service worker on Chromium, an event page on
// Firefox): wires the browser's extension APIs to the host connection, the
// CodeAny tab group, the two page engines (CDP and DOM) and the tools. An open
// native-messaging port keeps the worker alive (Chrome 105+).
//
// Everything runs inside `main`: WXT imports this file in Node at build time,
// where there is no extension API.

import { defineBackground } from 'wxt/utils/define-background';
import { browser, type Browser } from 'wxt/browser';
import { Cdp } from '../cdp';
import { DomEngine, type ScriptRunner } from '../dom';
import { Engines } from '../engine';
import { Host, type ConnectionState } from '../host';
import type { BrowserName } from '../protocol';
import { Sessions } from '../sessions';
import { SnapshotStore } from '../state';
import { GROUP_TITLE, CodeAnyTabs, type TabInfo, type TabsApi } from '../tabs';
import { CdpEngine, Executor } from '../tools';

declare const __HOST_NAME__: string;

function browserName(): BrowserName {
  if (import.meta.env.FIREFOX) return 'firefox';
  const ua = navigator.userAgent;
  if (/\bEdg\//.test(ua)) return 'edge';
  if ((navigator as Navigator & { brave?: unknown }).brave) return 'brave';
  return 'chrome';
}

const info = (t: Browser.tabs.Tab): TabInfo => ({
  id: t.id ?? -1,
  url: t.url ?? t.pendingUrl ?? '',
  title: t.title ?? '',
  active: !!t.active,
  groupId: t.groupId ?? -1,
  windowId: t.windowId ?? -1,
  status: t.status,
});

function base64(bytes: Uint8Array): string {
  let s = '';
  for (let i = 0; i < bytes.length; i += 0x8000) s += String.fromCharCode(...bytes.subarray(i, i + 0x8000));
  return btoa(s);
}

/** The visible tab of a window as JPEG, scaled so its long edge is at most
 *  `maxEdge`. */
async function capture(windowId: number, maxEdge: number): Promise<{ data: string; width: number; height: number }> {
  const url = await browser.tabs.captureVisibleTab(windowId, { format: 'jpeg', quality: 70 });
  const bitmap = await createImageBitmap(await (await fetch(url)).blob());
  const scale = Math.min(1, maxEdge / Math.max(bitmap.width, bitmap.height));
  if (scale === 1) return { data: url.slice(url.indexOf(',') + 1), width: bitmap.width, height: bitmap.height };
  const width = Math.round(bitmap.width * scale);
  const height = Math.round(bitmap.height * scale);
  const canvas = new OffscreenCanvas(width, height);
  canvas.getContext('2d')!.drawImage(bitmap, 0, 0, width, height);
  const blob = await canvas.convertToBlob({ type: 'image/jpeg', quality: 0.7 });
  return { data: base64(new Uint8Array(await blob.arrayBuffer())), width, height };
}

export default defineBackground(() => {
  const tabsApi: TabsApi = {
    query: async (q) => (await browser.tabs.query(q.groupId !== undefined ? { groupId: q.groupId } : {})).map(info),
    get: async (id) => info(await browser.tabs.get(id)),
    create: async (p) => info(await browser.tabs.create(p)),
    remove: (id) => browser.tabs.remove(id),
    update: async (id, p) => info((await browser.tabs.update(id, p))!),
    goBack: (id) => browser.tabs.goBack(id),
    goForward: (id) => browser.tabs.goForward(id),
    reload: (id) => browser.tabs.reload(id),
    group: (p) => browser.tabs.group(p as Browser.tabs.GroupOptions),
    queryGroups: async (q) => (await browser.tabGroups.query({ title: q.title })).map((g) => ({ id: g.id, windowId: g.windowId })),
    updateGroup: async (id, p) => {
      await browser.tabGroups.update(id, p as Browser.tabGroups.UpdateProperties);
    },
  };

  const sessions = new Sessions();
  const store = new SnapshotStore();
  const tabs = new CodeAnyTabs(tabsApi);

  let host: Host;
  // Firefox has no `debugger` API: no CDP there, the DOM engine does all the work.
  const cdp = browser.debugger
    ? new Cdp(browser.debugger as never, {
        // The person cancelled Chrome's debugging bar: a stop.
        cancelled: (tabId) => host.stop({ tabId }),
        navigated: (tabId) => store.invalidate(tabId),
      })
    : null;

  const scripting: ScriptRunner = {
    run: async (tabId, func, args, opts) => {
      const results = await browser.scripting.executeScript({
        target: { tabId, allFrames: opts?.allFrames === true },
        world: 'ISOLATED',
        func: func as never,
        args: args as never,
      });
      // The top frame first.
      return results.sort((a, b) => (a.frameId === 0 ? -1 : b.frameId === 0 ? 1 : 0)).map((r) => r.result as never);
    },
  };

  const dom = new DomEngine({ scripting, capture, extensionId: browser.runtime.id });
  const engines = new Engines({ cdp: cdp && new CdpEngine(cdp), dom, removeForeignFrames: (tabId) => dom.removeForeignFrames(tabId) });
  const executor = new Executor({ engines, tabs, store, policy: () => host.policy });

  host = new Host({
    hostName: __HOST_NAME__,
    extensionVersion: browser.runtime.getManifest().version,
    browser: browserName(),
    connect: (name) => browser.runtime.connectNative(name) as never,
    lastError: () => browser.runtime.lastError?.message,
    run: (call) => executor.run(call),
    sessions,
    onState: (state: ConnectionState) => {
      void browser.action.setBadgeText({ text: state === 'connected' ? '' : '!' });
      void browser.action.setBadgeBackgroundColor({ color: '#d97706' });
    },
  });

  browser.tabs.onRemoved.addListener((tabId) => {
    store.forget(tabId);
    sessions.forgetTab(tabId);
    engines.reset(tabId);
    void cdp?.detach(tabId);
  });
  browser.tabs.onUpdated.addListener((tabId, change) => {
    if (change.url) store.invalidate(tabId);
    // A new page may let the debugger in again.
    if (change.url || change.status === 'loading') engines.reset(tabId);
  });
  // Closing the CodeAny group stops whatever was working in it.
  browser.tabGroups.onRemoved.addListener((group) => {
    if (group.title === GROUP_TITLE) {
      host.stop('all');
      void cdp?.detachAll();
    }
  });

  type PopupMessage = { type: 'status' } | { type: 'stop' } | { type: 'adopt' } | { type: 'retry' };

  browser.runtime.onMessage.addListener((msg: PopupMessage, _sender, reply) => {
    void (async () => {
      switch (msg.type) {
        case 'status':
          reply({ state: host.state, activity: sessions.current() });
          return;
        case 'stop':
          host.stop('all');
          await cdp?.detachAll();
          reply({ ok: true });
          return;
        case 'adopt': {
          const [active] = await browser.tabs.query({ active: true, currentWindow: true });
          if (active?.id !== undefined) await tabs.adopt(info(active));
          reply({ ok: active?.id !== undefined });
          return;
        }
        case 'retry':
          host.retry();
          reply({ ok: true });
          return;
      }
    })();
    return true;
  });

  browser.runtime.onStartup.addListener(() => host.connect());
  browser.runtime.onInstalled.addListener(() => host.connect());
  host.connect();
});
