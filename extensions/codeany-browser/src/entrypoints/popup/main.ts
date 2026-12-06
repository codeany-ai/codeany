// The toolbar popup: connection state, what is running, Stop, and handing
// the current tab to the CodeAny group. All copy is in _locales.

import { browser } from 'wxt/browser';
import type { ConnectionState } from '../../host';
import type { Activity } from '../../sessions';

// Keys come from the markup too, so they are plain strings here.
const t = (key: string, sub?: string) => browser.i18n.getMessage(key as never, sub) || key;
const $ = <T extends HTMLElement>(id: string) => document.getElementById(id) as T;

for (const el of document.querySelectorAll<HTMLElement>('[data-i18n]')) el.textContent = t(el.dataset.i18n!);

const STATUS: Record<ConnectionState, string> = {
  connected: 'statusConnected',
  connecting: 'statusConnecting',
  not_installed: 'statusNotInstalled',
  disconnected: 'statusDisconnected',
  incompatible: 'statusIncompatible',
};

async function refresh(): Promise<void> {
  const s = (await browser.runtime.sendMessage({ type: 'status' })) as { state: ConnectionState; activity: Activity | null };
  const status = $('status');
  status.textContent = t(STATUS[s.state]);
  status.classList.toggle('bad', s.state !== 'connected');
  $('retry').hidden = s.state === 'connected' || s.state === 'connecting';
  $('activity').textContent = s.activity ? t('activityWorking', s.activity.tool.replace(/^browser_/, '')) : t('activityIdle');
}

$('stop').addEventListener('click', async () => {
  await browser.runtime.sendMessage({ type: 'stop' });
  const notice = $('notice');
  notice.textContent = t('stopped');
  notice.hidden = false;
  await refresh();
});
$('adopt').addEventListener('click', async () => {
  await browser.runtime.sendMessage({ type: 'adopt' });
  window.close();
});
$('retry').addEventListener('click', async () => {
  await browser.runtime.sendMessage({ type: 'retry' });
  setTimeout(() => void refresh(), 800);
});

// Chrome's "started debugging this browser" bar, explained once (where there
// is a debugger at all).
void browser.storage.local.get('seenDebugNote').then((v) => {
  $('debug-note').hidden = !browser.debugger || !!v.seenDebugNote;
});
$('dismiss').addEventListener('click', () => {
  void browser.storage.local.set({ seenDebugNote: true });
  $('debug-note').hidden = true;
});

void refresh();
