// The native-messaging protocol between this extension and the CodeAny desktop
// app (docs/design.md §12.2). Bump PROTOCOL for any change a peer on the
// other version would misread; both sides refuse a protocol they don't know.

export const PROTOCOL = 1;

export type BrowserName = 'chrome' | 'edge' | 'brave' | 'arc' | 'chromium' | 'firefox';

// ---- Extension → desktop ----

export interface Hello {
  type: 'hello';
  protocol: number;
  extension_version: string;
  browser: BrowserName;
}

export interface ResultOk {
  type: 'result';
  id: string;
  result: ToolResult;
}

export interface ResultErr {
  type: 'result';
  id: string;
  error: ToolError;
}

export interface Stopped {
  type: 'stopped';
  session: string;
}

export type FromExtension = Hello | ResultOk | ResultErr | Stopped;

// ---- Desktop → extension ----

export interface Welcome {
  type: 'welcome';
  protocol: number;
  /** Origins never read or operated, whatever a call allows (the CodeAny
   *  sites the desktop app talks to, and anything else it adds). */
  blocked_origins: string[];
}

export interface Call {
  type: 'call';
  id: string;
  tool: ToolName;
  args: Record<string, unknown> & { _sites?: string[] };
  session: string;
}

export interface Reset {
  type: 'reset';
  session: string;
}

export type ToDesktop = Welcome | Call | Reset;

// ---- Tools (§12.3) ----

export const TOOLS = [
  'browser_tabs',
  'browser_open',
  'browser_navigate',
  'browser_snapshot',
  'browser_read',
  'browser_click',
  'browser_type',
  'browser_key',
  'browser_scroll',
  'browser_select',
  'browser_wait',
  'browser_screenshot',
  'browser_close',
] as const;
export type ToolName = (typeof TOOLS)[number];

export type ErrorCode =
  | 'site_approval_required'
  | 'site_blocked'
  | 'stale_state'
  | 'no_tab'
  | 'stopped_by_user'
  | 'timeout'
  | 'invalid_request'
  | 'failed';

export interface ToolError {
  code: ErrorCode;
  message: string;
  /** site_approval_required / site_blocked: the origin concerned. */
  origin?: string;
  /** stale_state: the page as it is now (nothing was done). */
  state?: PageState;
}

export interface Image {
  mime_type: string;
  data: string;
}

/** A page after an action (or as read): what every action returns. */
export interface PageState {
  tab_id: number;
  url: string;
  origin: string;
  title: string;
  state_id: string;
  /** The accessibility tree as text; elements numbered `[n]`. */
  tree: string;
  truncated: boolean;
  elements: number;
  /** Pixels of the screenshot, when one was taken; x/y are in these. */
  screenshot?: { width: number; height: number };
  /** What the action did, e.g. "clicked [12] button \"Post\"". */
  done?: string;
}

export type ToolResult = Record<string, unknown> & { images?: Image[] };
