import { describe, expect, it } from 'vitest';
import { Host, type Port } from '../src/host';
import { PROTOCOL, type Call } from '../src/protocol';
import { Sessions } from '../src/sessions';
import { ToolFailure } from '../src/tools';

class FakePort implements Port {
  sent: unknown[] = [];
  private msgCbs: Array<(m: unknown) => void> = [];
  private discCbs: Array<() => void> = [];
  onMessage = { addListener: (cb: (m: unknown) => void) => void this.msgCbs.push(cb) };
  onDisconnect = { addListener: (cb: () => void) => void this.discCbs.push(cb) };
  postMessage(m: unknown) {
    this.sent.push(m);
  }
  disconnect() {
    for (const cb of this.discCbs) cb();
  }
  deliver(m: unknown) {
    for (const cb of this.msgCbs) cb(m);
  }
}

function setup(run: (c: Call) => Promise<Record<string, unknown>> = async () => ({ tab_id: 5, tree: '' })) {
  const port = new FakePort();
  const sessions = new Sessions();
  const timers: Array<{ ms: number }> = [];
  let lastError: string | undefined;
  const states: string[] = [];
  const host = new Host({
    hostName: 'ai.codeany.browser.dev',
    extensionVersion: '0.1.0',
    browser: 'chrome',
    connect: () => port,
    lastError: () => lastError,
    run,
    sessions,
    onState: (s) => states.push(s),
    setTimeout: (_fn, ms) => timers.push({ ms }),
  });
  host.connect();
  return { host, port, sessions, timers, states, setError: (e: string) => (lastError = e) };
}

const call = (session = 's1'): Call => ({ type: 'call', id: 'c1', tool: 'browser_snapshot', session, args: { tab_id: 5 } });
const welcome = { type: 'welcome', protocol: PROTOCOL, blocked_origins: ['https://codeany.im', 42] };

describe('the desktop connection', () => {
  it('says hello, then takes the welcome and its blocked origins', async () => {
    const { host, port, states } = setup();
    expect(port.sent[0]).toEqual({ type: 'hello', protocol: PROTOCOL, extension_version: '0.1.0', browser: 'chrome' });
    await host.onMessage(welcome as never);
    expect(host.state).toBe('connected');
    expect(host.policy).toEqual({ blocked: ['https://codeany.im'] });
    expect(states).toEqual(['connecting', 'connected']);
  });

  it('answers calls with results and tool errors as errors', async () => {
    let fail = false;
    const { host, port } = setup(async () => {
      if (fail) throw new ToolFailure({ code: 'site_approval_required', message: 'no', origin: 'https://a.example' });
      return { tab_id: 5, tree: 'page' };
    });
    await host.onMessage(call());
    expect(port.sent.at(-1)).toMatchObject({ type: 'result', id: 'c1', error: { code: 'failed' } });
    await host.onMessage(welcome as never);
    await host.onMessage(call());
    expect(port.sent.at(-1)).toEqual({ type: 'result', id: 'c1', result: { tab_id: 5, tree: 'page' } });
    fail = true;
    await host.onMessage(call());
    expect(port.sent.at(-1)).toEqual({ type: 'result', id: 'c1', error: { code: 'site_approval_required', message: 'no', origin: 'https://a.example' } });
  });

  it('refuses calls of a stopped session until the desktop resets it', async () => {
    const { host, port } = setup();
    await host.onMessage(welcome as never);
    await host.onMessage(call('s1'));
    expect(host.stop({ tabId: 5 })).toEqual(['s1']);
    expect(port.sent.at(-1)).toEqual({ type: 'stopped', session: 's1' });
    await host.onMessage(call('s1'));
    expect(port.sent.at(-1)).toMatchObject({ error: { code: 'stopped_by_user' } });
    await host.onMessage({ type: 'reset', session: 's1' });
    await host.onMessage(call('s1'));
    expect(port.sent.at(-1)).toMatchObject({ result: { tab_id: 5 } });
  });

  it('knows a missing desktop app from a dropped one, and retries with backoff', () => {
    const { host, port, timers, setError } = setup();
    setError('Specified native messaging host not found.');
    port.disconnect();
    expect(host.state).toBe('not_installed');
    expect(timers.map((t) => t.ms)).toEqual([1000]);
  });

  it('stops talking to a desktop app on another protocol', async () => {
    const { host } = setup();
    await host.onMessage({ type: 'welcome', protocol: PROTOCOL + 1, blocked_origins: [] });
    expect(host.state).toBe('incompatible');
  });
});

describe('sessions', () => {
  it('stops every recently working session from the popup', () => {
    let now = 0;
    const s = new Sessions(() => now);
    s.record('a', 'browser_click', 1);
    now = 10 * 60_000;
    s.record('b', 'browser_click', 2);
    expect(s.stop('all')).toEqual(['b']);
    expect(s.current()).toMatchObject({ session: 'b' });
  });
});
