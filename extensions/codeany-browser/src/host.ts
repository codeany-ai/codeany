// The connection to the CodeAny desktop app (native messaging, docs/design.md
// §12.2): hello → welcome, then calls in and results out. The port drops
// whenever the desktop app quits; it reconnects with backoff, and "host not
// found" means the desktop app is not installed (or too old).

import { PROTOCOL, type BrowserName, type Call, type FromExtension, type ToDesktop } from './protocol';
import { ToolFailure } from './tools';
import type { Sessions } from './sessions';
import type { SitePolicy } from './sites';

export interface Port {
  postMessage(msg: unknown): void;
  disconnect(): void;
  onMessage: { addListener(cb: (msg: unknown) => void): void };
  onDisconnect: { addListener(cb: () => void): void };
}

export type ConnectionState = 'connecting' | 'connected' | 'not_installed' | 'disconnected' | 'incompatible';

export interface HostDeps {
  hostName: string;
  extensionVersion: string;
  browser: BrowserName;
  connect(name: string): Port;
  /** chrome.runtime.lastError's message after a disconnect. */
  lastError(): string | undefined;
  run(call: Call): Promise<Record<string, unknown>>;
  sessions: Sessions;
  onState?(state: ConnectionState): void;
  setTimeout?: (fn: () => void, ms: number) => unknown;
}

const BACKOFF_MS = [1_000, 2_000, 5_000, 10_000, 30_000, 60_000];

export class Host {
  state: ConnectionState = 'disconnected';
  policy: SitePolicy = { blocked: [] };
  private port: Port | null = null;
  private attempt = 0;
  private timer: unknown = null;

  constructor(private readonly d: HostDeps) {}

  private setState(s: ConnectionState): void {
    this.state = s;
    this.d.onState?.(s);
  }

  connect(): void {
    if (this.port) return;
    this.timer = null;
    this.setState('connecting');
    let port: Port;
    try {
      port = this.d.connect(this.d.hostName);
    } catch {
      this.dropped('not_installed');
      return;
    }
    this.port = port;
    port.onMessage.addListener((m) => void this.onMessage(m as ToDesktop));
    port.onDisconnect.addListener(() => {
      const err = this.d.lastError() ?? '';
      this.port = null;
      this.dropped(/not found|not registered|forbidden/i.test(err) ? 'not_installed' : 'disconnected');
    });
    this.send({ type: 'hello', protocol: PROTOCOL, extension_version: this.d.extensionVersion, browser: this.d.browser });
  }

  private dropped(state: ConnectionState): void {
    if (this.state !== 'incompatible') this.setState(state);
    const wait = BACKOFF_MS[Math.min(this.attempt, BACKOFF_MS.length - 1)]!;
    this.attempt += 1;
    const schedule = this.d.setTimeout ?? ((fn, ms) => setTimeout(fn, ms));
    if (!this.timer) this.timer = schedule(() => this.connect(), wait);
  }

  /** The popup's "Retry": try now. */
  retry(): void {
    this.attempt = 0;
    this.port?.disconnect();
    this.port = null;
    this.connect();
  }

  private send(msg: FromExtension): void {
    this.port?.postMessage(msg);
  }

  /** A stop: tell the desktop about every session it ended. */
  stop(scope: { tabId: number } | 'all'): string[] {
    const stopped = this.d.sessions.stop(scope);
    for (const session of stopped) this.send({ type: 'stopped', session });
    return stopped;
  }

  async onMessage(msg: ToDesktop): Promise<void> {
    if (!msg || typeof msg !== 'object') return;
    switch (msg.type) {
      case 'welcome':
        if (msg.protocol !== PROTOCOL) {
          // A peer on another protocol: say so instead of misreading it.
          this.setState('incompatible');
          this.port?.disconnect();
          return;
        }
        this.policy = { blocked: Array.isArray(msg.blocked_origins) ? msg.blocked_origins.filter((o) => typeof o === 'string') : [] };
        this.attempt = 0;
        this.setState('connected');
        return;
      case 'reset':
        this.d.sessions.reset(msg.session);
        return;
      case 'call':
        await this.onCall(msg);
        return;
    }
  }

  private async onCall(call: Call): Promise<void> {
    if (this.state !== 'connected') {
      this.send({ type: 'result', id: call.id, error: { code: 'failed', message: 'the extension has not finished connecting' } });
      return;
    }
    if (this.d.sessions.isStopped(call.session)) {
      this.send({
        type: 'result',
        id: call.id,
        error: { code: 'stopped_by_user', message: 'the person stopped the browser in this conversation; wait for them' },
      });
      return;
    }
    const tabId = typeof call.args?.tab_id === 'number' ? call.args.tab_id : null;
    this.d.sessions.record(call.session, call.tool, tabId);
    try {
      const result = await this.d.run(call);
      // The person may have stopped it while it ran.
      if (this.d.sessions.isStopped(call.session)) {
        this.send({ type: 'result', id: call.id, error: { code: 'stopped_by_user', message: 'the person stopped the browser while this ran' } });
        return;
      }
      if (typeof result.tab_id === 'number') this.d.sessions.record(call.session, call.tool, result.tab_id);
      this.send({ type: 'result', id: call.id, result });
    } catch (e) {
      const error =
        e instanceof ToolFailure
          ? e.error
          : { code: /timeout/i.test(String((e as Error)?.message)) ? ('timeout' as const) : ('failed' as const), message: String((e as Error)?.message ?? e).slice(0, 500) };
      this.send({ type: 'result', id: call.id, error });
    }
  }
}
