// The DOM engine (engine.ts): reads and acts on a page with fixed functions
// of this file, run by chrome.scripting in the extension's isolated world of
// the top frame. Used where Chrome refuses the debugger (another extension's
// frame is in the page).
//
// Every function below that runs in the page (`pageTree`, `pageAct`,
// `removeForeignFrames`) is self-contained — Chrome serializes it, so it may
// not use anything outside its own body — and takes only data as arguments.
// No model-written code ever runs here.
//
// Element numbers: a snapshot keeps the elements it numbered in the isolated
// world's globals (`globalThis.__codeany`: a random document token and weak
// references), never in the page's DOM. A new document has no globals, or
// another token, so its old numbers answer `stale_state`.
//
// Limits: the events are synthetic (`isTrusted` false); sites that require a
// real gesture (starting audio, opening a popup, a file chooser) ignore them.
// Cross-origin frames are not read. A screenshot needs the tab in front.

import { formatTree, type AXNode, type Element, type Formatted } from './axtree';
import { Gone, type Engine, type KeyPress, type Shot, type Target } from './engine';
import type { TabInfo } from './tabs';
import { MAX_SHOT_EDGE, toMarkdown, ToolFailure } from './tools';

/** chrome.scripting.executeScript, isolated world: one result per frame,
 *  the top frame first. */
export interface ScriptRunner {
  run<A extends unknown[], R>(tabId: number, func: (...args: A) => R, args: A, opts?: { allFrames?: boolean }): Promise<R[]>;
}

export interface DomDeps {
  scripting: ScriptRunner;
  /** The visible tab of a window as JPEG (base64), long edge ≤ `maxEdge`. */
  capture(windowId: number, maxEdge: number): Promise<{ data: string; width: number; height: number }>;
  /** This extension's id: its own frames are never removed. */
  extensionId: string;
}

/** Elements visited per snapshot at most. */
const MAX_NODES = 20_000;

export const NO_SHOT_NOTE =
  'No screenshot: this tab cannot be debugged, and then only the tab in front of its window can be captured. Ask the person to bring the tab to the front if you need one.';

// ---- page side: shapes ----

/** One node of a page's tree: index, parent index, role, name, value,
 *  flags, and the element's reference when it can be numbered. */
export interface PageNode {
  i: number;
  p: number;
  r: string;
  n: string;
  v?: string;
  f?: Record<string, unknown>;
  ref?: number;
}

export interface PageTree {
  doc: string;
  nodes: PageNode[];
  truncated: boolean;
}

export interface PageKey {
  key: string;
  code: string;
  keyCode: number;
  text?: string;
  alt: boolean;
  ctrl: boolean;
  meta: boolean;
  shift: boolean;
}

export type PageOp =
  | { kind: 'click'; x?: number; y?: number; button: number; count: number }
  | { kind: 'focus' }
  | { kind: 'insert'; text: string }
  | { kind: 'keys'; keys: PageKey[] }
  | { kind: 'scroll'; dx: number; dy: number }
  | { kind: 'select'; value: string }
  | { kind: 'viewport' };

export type PageResult = { ok: true; w?: number; h?: number } | { ok: false; gone?: boolean; message?: string };

// ---- page side: functions (run in the page; self-contained) ----

/** The page as a tree of roles and names, like the accessibility tree.
 *  `tree` numbers elements (and replaces the previous numbers); `read`
 *  keeps every text, for reading. */
export function pageTree(mode: 'tree' | 'read', maxNodes: number): PageTree {
  type Globals = { doc: string; refs: Array<WeakRef<globalThis.Element>> };
  const g0 = globalThis as unknown as { __codeany?: Globals };
  if (!g0.__codeany) g0.__codeany = { doc: Math.random().toString(36).slice(2) + Date.now().toString(36), refs: [] };
  const g = g0.__codeany;
  if (mode === 'tree') g.refs = [];

  const nodes: PageNode[] = [{ i: 0, p: -1, r: 'RootWebArea', n: document.title || '' }];
  let visited = 0;
  let truncated = false;

  let active: globalThis.Element | null = document.activeElement;
  for (;;) {
    const inner: globalThis.Element | null | undefined =
      active?.shadowRoot?.activeElement ?? (active && (active.localName === 'iframe' || active.localName === 'frame') ? safeDoc(active)?.activeElement : null);
    if (!inner || inner === active) break;
    active = inner;
  }
  function safeDoc(el: globalThis.Element): Document | null {
    try {
      return (el as HTMLIFrameElement).contentDocument;
    } catch {
      return null;
    }
  }

  const SKIP = new Set(['script', 'style', 'noscript', 'template', 'head', 'meta', 'link', 'base']);
  const NAME_FROM_CONTENT = new Set(['link', 'button', 'heading', 'option', 'tab', 'menuitem', 'menuitemcheckbox', 'menuitemradio', 'treeitem', 'cell', 'columnheader', 'rowheader', 'switch', 'checkbox', 'radio', 'tooltip']);
  const NUMBERED = new Set(['button', 'link', 'textbox', 'searchbox', 'combobox', 'checkbox', 'radio', 'switch', 'menuitem', 'menuitemcheckbox', 'menuitemradio', 'tab', 'option', 'slider', 'spinbutton', 'listbox', 'treeitem']);
  const clip = (s: string, n: number) => {
    const t = s.replace(/\s+/g, ' ').trim();
    return t.length > n ? t.slice(0, n) : t;
  };
  const textOf = (el: globalThis.Element): string => {
    const h = el as HTMLElement;
    return clip(typeof h.innerText === 'string' && h.innerText ? h.innerText : el.textContent || '', 300);
  };
  const styleOf = (el: globalThis.Element): CSSStyleDeclaration => (el.ownerDocument.defaultView ?? window).getComputedStyle(el);

  const roleOf = (el: globalThis.Element, st: CSSStyleDeclaration, parentCursor: string): string => {
    const explicit = (el.getAttribute('role') || '').trim().split(/\s+/)[0] || '';
    if (explicit && explicit !== 'presentation' && explicit !== 'none' && explicit !== 'generic') return explicit;
    const tag = el.localName;
    switch (tag) {
      case 'a':
      case 'area':
        if (el.hasAttribute('href')) return 'link';
        break;
      case 'button':
      case 'summary':
        return 'button';
      case 'input': {
        const type = (el.getAttribute('type') || 'text').toLowerCase();
        if (type === 'hidden') return '';
        if (['button', 'submit', 'reset', 'image', 'file'].includes(type)) return 'button';
        if (type === 'checkbox' || type === 'radio') return type;
        if (type === 'range') return 'slider';
        if (type === 'number') return 'spinbutton';
        if (type === 'search') return 'searchbox';
        return 'textbox';
      }
      case 'textarea':
        return 'textbox';
      case 'select':
        return (el as HTMLSelectElement).multiple || (el as HTMLSelectElement).size > 1 ? 'listbox' : 'combobox';
      case 'option':
        return 'option';
      case 'h1':
      case 'h2':
      case 'h3':
      case 'h4':
      case 'h5':
      case 'h6':
        return 'heading';
      case 'img':
        if (el.getAttribute('alt') || el.getAttribute('title') || el.getAttribute('aria-label')) return 'img';
        break;
      case 'svg':
        if (el.getAttribute('aria-label') || el.querySelector(':scope > title')) return 'img';
        break;
      case 'dialog':
        return 'dialog';
      case 'nav':
        return 'navigation';
      case 'main':
        return 'main';
      case 'form':
        return 'form';
      case 'aside':
        return 'complementary';
      case 'ul':
      case 'ol':
        return 'list';
      case 'li':
        return 'listitem';
      case 'table':
        return 'table';
      case 'tr':
        return 'row';
      case 'td':
        return 'cell';
      case 'th':
        return 'columnheader';
      case 'article':
        return 'article';
      case 'section':
        return 'region';
      case 'p':
        return 'paragraph';
      case 'blockquote':
        return 'blockquote';
    }
    const h = el as HTMLElement;
    if (h.isContentEditable && !(el.parentElement as HTMLElement | null)?.isContentEditable) return 'textbox';
    // Something the page made clickable: its pointer cursor starts here.
    if (st.cursor === 'pointer' && parentCursor !== 'pointer') return 'button';
    return 'generic';
  };

  const nameOf = (el: globalThis.Element, role: string): string => {
    const aria = el.getAttribute('aria-label');
    if (aria && aria.trim()) return clip(aria, 300);
    const by = el.getAttribute('aria-labelledby');
    if (by) {
      const root = el.getRootNode() as Document | ShadowRoot;
      const t = by
        .split(/\s+/)
        .map((id) => (root.getElementById ? root.getElementById(id) : null)?.textContent || '')
        .join(' ');
      if (t.trim()) return clip(t, 300);
    }
    const tag = el.localName;
    if (tag === 'input' || tag === 'textarea' || tag === 'select') {
      const input = el as HTMLInputElement;
      const type = (input.getAttribute('type') || '').toLowerCase();
      if (['button', 'submit', 'reset'].includes(type) && input.value) return clip(input.value, 300);
      if (type === 'image' && input.alt) return clip(input.alt, 300);
      const labels = input.labels ? Array.from(input.labels) : [];
      const t = labels.map((l) => l.textContent || '').join(' ');
      if (t.trim()) return clip(t, 300);
      const ph = el.getAttribute('placeholder') || el.getAttribute('title');
      return ph ? clip(ph, 300) : '';
    }
    if (tag === 'img') return clip(el.getAttribute('alt') || el.getAttribute('title') || '', 300);
    if (tag === 'svg') return clip(el.querySelector(':scope > title')?.textContent || '', 300);
    if (NAME_FROM_CONTENT.has(role) || role === 'heading') {
      const t = textOf(el);
      if (t) return t;
    }
    return clip(el.getAttribute('title') || '', 300);
  };

  const valueOf = (el: globalThis.Element, role: string): string | undefined => {
    const tag = el.localName;
    if (tag === 'input') {
      const input = el as HTMLInputElement;
      if (role === 'checkbox' || role === 'radio' || role === 'button') return undefined;
      return input.type === 'password' ? '•'.repeat(input.value.length) : clip(input.value, 300);
    }
    if (tag === 'textarea') return clip((el as HTMLTextAreaElement).value, 300);
    if (tag === 'select') {
      const s = el as HTMLSelectElement;
      return clip(s.selectedOptions?.[0]?.text ?? '', 300);
    }
    if (role === 'textbox' || role === 'searchbox') return textOf(el);
    const now = el.getAttribute('aria-valuetext') || el.getAttribute('aria-valuenow');
    return now ?? undefined;
  };

  const flagsOf = (el: globalThis.Element, role: string): Record<string, unknown> | undefined => {
    const f: Record<string, unknown> = {};
    const a = (n: string) => el.getAttribute(n);
    const input = el as HTMLInputElement;
    if (el === active) f.focused = true;
    if (input.disabled === true || a('aria-disabled') === 'true') f.disabled = true;
    if (el.localName === 'input' && (role === 'checkbox' || role === 'radio')) {
      if (input.indeterminate) f.checked = 'mixed';
      else if (input.checked) f.checked = true;
    } else if (a('aria-checked')) f.checked = a('aria-checked');
    if (a('aria-pressed') === 'true') f.pressed = true;
    if (el.localName === 'option' ? (el as HTMLOptionElement).selected : a('aria-selected') === 'true') f.selected = true;
    const expanded = a('aria-expanded');
    if (expanded === 'true') f.expanded = true;
    else if (expanded === 'false') f.expanded = false;
    else if (el.localName === 'summary' && el.parentElement?.localName === 'details') f.expanded = (el.parentElement as HTMLDetailsElement).open;
    if (input.required === true || a('aria-required') === 'true') f.required = true;
    if ((input.readOnly === true && (el.localName === 'input' || el.localName === 'textarea')) || a('aria-readonly') === 'true') f.readonly = true;
    if (a('aria-invalid') === 'true') f.invalid = true;
    if (role === 'heading') {
      const m = /^h([1-6])$/.exec(el.localName);
      const level = Number(a('aria-level')) || (m ? Number(m[1]) : 2);
      f.level = level;
    }
    return Object.keys(f).length ? f : undefined;
  };

  /** What is rendered under a node: a shadow root's content, a slot's
   *  assigned nodes, a same-origin frame's body. */
  const kids = (n: Node): Node[] => {
    if (n.nodeType !== 1) return Array.from(n.childNodes);
    const el = n as globalThis.Element;
    if (el.shadowRoot) return Array.from(el.shadowRoot.childNodes);
    if (el.localName === 'slot') {
      const assigned = (el as HTMLSlotElement).assignedNodes({ flatten: true });
      return assigned.length ? assigned : Array.from(el.childNodes);
    }
    if (el.localName === 'iframe' || el.localName === 'frame') {
      const d = safeDoc(el);
      return d?.body ? [d.body] : [];
    }
    return Array.from(el.childNodes);
  };

  const walk = (n: Node, parent: number, visible: boolean, cursor: string, quiet: boolean): void => {
    if (visited++ > maxNodes) {
      truncated = true;
      return;
    }
    if (n.nodeType === 3) {
      if (!visible || quiet) return;
      const t = (n as Text).data.replace(/\s+/g, ' ').trim();
      if (t) nodes.push({ i: nodes.length, p: parent, r: 'StaticText', n: t.slice(0, 2000) });
      return;
    }
    if (n.nodeType !== 1) return;
    const el = n as globalThis.Element;
    if (SKIP.has(el.localName)) return;
    if (el.getAttribute('aria-hidden') === 'true' || el.hasAttribute('inert')) return;
    const st = styleOf(el);
    if (st.display === 'none') return;
    const shown = st.visibility !== 'hidden' && st.visibility !== 'collapse';
    const role = shown ? roleOf(el, st, cursor) : 'generic';
    if (role === '') return;
    let here = parent;
    let hush = quiet;
    if (role !== 'generic') {
      const name = nameOf(el, role);
      const node: PageNode = { i: nodes.length, p: parent, r: role, n: name };
      const v = valueOf(el, role);
      if (v !== undefined) node.v = v;
      const f = flagsOf(el, role);
      if (f) node.f = f;
      if (mode === 'tree' && NUMBERED.has(role)) {
        const r = el.getBoundingClientRect();
        if (r.width > 0 || r.height > 0) {
          node.ref = g.refs.length;
          g.refs.push(new WeakRef(el));
        }
      }
      nodes.push(node);
      here = node.i;
      // A control named by its content, or an editable box (its text is its
      // value), says it all on its own line.
      if (mode === 'tree' && name && (NAME_FROM_CONTENT.has(role) || role === 'heading')) hush = true;
      if (role === 'textbox' || role === 'searchbox') hush = true;
    }
    if (el.localName === 'svg' || el.localName === 'input' || el.localName === 'textarea') return;
    for (const c of kids(el)) {
      walk(c, here, shown, st.cursor, hush);
      if (truncated) return;
    }
  };

  if (document.body) for (const c of kids(document.body)) walk(c, 0, true, 'auto', false);
  return { doc: g.doc, nodes, truncated };
}

/** One action on the page: on element `ref` of the snapshot of document
 *  `doc` (or on a point / the focused element when `ref` is null). */
export function pageAct(doc: string, ref: number | null, op: PageOp): PageResult {
  type Globals = { doc: string; refs: Array<WeakRef<globalThis.Element>> };
  const g = (globalThis as unknown as { __codeany?: Globals }).__codeany;
  let el: globalThis.Element | null = null;
  if (ref !== null) {
    if (!g || g.doc !== doc) return { ok: false, gone: true };
    el = g.refs[ref]?.deref() ?? null;
    if (!el || !el.isConnected) return { ok: false, gone: true };
  }

  const frameDoc = (f: globalThis.Element): Document | null => {
    try {
      return (f as HTMLIFrameElement).contentDocument;
    } catch {
      return null;
    }
  };
  const deepActive = (): globalThis.Element | null => {
    let a: globalThis.Element | null = document.activeElement;
    for (;;) {
      const inner: globalThis.Element | null | undefined =
        a?.shadowRoot?.activeElement ?? (a && (a.localName === 'iframe' || a.localName === 'frame') ? frameDoc(a)?.activeElement : null);
      if (!inner || inner === a) return a;
      a = inner;
    }
  };
  /** The element at a viewport point, through open shadow roots and
   *  same-origin frames, with the point in that element's own viewport. */
  const atPoint = (x: number, y: number): { el: globalThis.Element; x: number; y: number } | null => {
    let d: Document = document;
    for (;;) {
      let hit = d.elementFromPoint(x, y);
      while (hit?.shadowRoot) {
        const inner = hit.shadowRoot.elementFromPoint(x, y);
        if (!inner || inner === hit) break;
        hit = inner;
      }
      if (!hit) return null;
      const inner = hit.localName === 'iframe' || hit.localName === 'frame' ? frameDoc(hit) : null;
      if (!inner) return { el: hit, x, y };
      const r = hit.getBoundingClientRect();
      x -= r.left + hit.clientLeft;
      y -= r.top + hit.clientTop;
      d = inner;
    }
  };
  /** b is a or inside it, across shadow boundaries. */
  const within = (a: globalThis.Element, b: Node | null): boolean => {
    for (let n: Node | null = b; n; n = n.parentNode ?? (n as ShadowRoot).host ?? null) if (n === a) return true;
    return false;
  };
  const isText = (t: globalThis.Element | null): t is HTMLInputElement | HTMLTextAreaElement => {
    if (!t) return false;
    if (t.localName === 'textarea') return true;
    if (t.localName !== 'input') return false;
    const type = ((t as HTMLInputElement).type || 'text').toLowerCase();
    return !['button', 'submit', 'reset', 'image', 'file', 'checkbox', 'radio', 'range', 'color', 'hidden'].includes(type);
  };
  const editable = (t: globalThis.Element | null): boolean => !!t && (isText(t) || (t as HTMLElement).isContentEditable === true);
  const focusIn = (t: globalThis.Element) => {
    const f = t.closest('a[href],button,input,select,textarea,summary,[tabindex],[contenteditable]') as HTMLElement | null;
    if (f && !(f as HTMLButtonElement).disabled) f.focus({ preventScroll: true });
  };
  /** Inserts text where the caret is, as typing would. */
  const insert = (t: globalThis.Element | null, text: string): boolean => {
    if (!t) return false;
    const d = t.ownerDocument;
    if (isText(t)) {
      const win = (d.defaultView ?? window) as typeof window;
      const proto = t.localName === 'input' ? win.HTMLInputElement.prototype : win.HTMLTextAreaElement.prototype;
      const setter = Object.getOwnPropertyDescriptor(proto, 'value')?.set;
      const before = new InputEvent('beforeinput', { bubbles: true, cancelable: true, composed: true, inputType: 'insertText', data: text });
      if (!t.dispatchEvent(before)) return true;
      const v = t.value;
      let s: number | null = null;
      let e: number | null = null;
      try {
        s = t.selectionStart;
        e = t.selectionEnd;
      } catch {
        /* inputs without a selection (email, number) */
      }
      if (s === null || e === null) s = e = v.length;
      const next = v.slice(0, s) + text + v.slice(e);
      // The prototype's setter: frameworks that track the value on the
      // element (React) then see a change and handle the input event.
      if (setter) setter.call(t, next);
      else t.value = next;
      try {
        t.setSelectionRange(s + text.length, s + text.length);
      } catch {
        /* see above */
      }
      t.dispatchEvent(new InputEvent('input', { bubbles: true, composed: true, inputType: 'insertText', data: text }));
      t.dispatchEvent(new Event('change', { bubbles: true }));
      return true;
    }
    if ((t as HTMLElement).isContentEditable) {
      if (d.execCommand('insertText', false, text)) return true;
      const sel = d.getSelection();
      if (!sel || !sel.rangeCount) return false;
      const range = sel.getRangeAt(0);
      range.deleteContents();
      const node = d.createTextNode(text);
      range.insertNode(node);
      range.setStartAfter(node);
      range.collapse(true);
      t.dispatchEvent(new InputEvent('input', { bubbles: true, composed: true, inputType: 'insertText', data: text }));
      return true;
    }
    return false;
  };
  const scrollable = (start: globalThis.Element | null, dx: number, dy: number): globalThis.Element | null => {
    for (let n: globalThis.Element | null = start; n; ) {
      const st = (n.ownerDocument.defaultView ?? window).getComputedStyle(n);
      const canY = dy !== 0 && n.scrollHeight > n.clientHeight && /(auto|scroll|overlay)/.test(st.overflowY) && (dy > 0 ? n.scrollTop + n.clientHeight < n.scrollHeight : n.scrollTop > 0);
      const canX = dx !== 0 && n.scrollWidth > n.clientWidth && /(auto|scroll|overlay)/.test(st.overflowX) && (dx > 0 ? n.scrollLeft + n.clientWidth < n.scrollWidth : n.scrollLeft > 0);
      if (canY || canX) return n;
      const up: Node | null = n.parentNode;
      n = up && up.nodeType === 1 ? (up as globalThis.Element) : ((up as ShadowRoot | null)?.host ?? (n.ownerDocument.defaultView?.frameElement as globalThis.Element | null) ?? null);
    }
    return null;
  };

  switch (op.kind) {
    case 'viewport':
      return { ok: true, w: window.innerWidth, h: window.innerHeight };

    case 'focus': {
      if (!el) return { ok: false, message: 'no element' };
      el.scrollIntoView({ block: 'center', inline: 'center' });
      const h = el as HTMLElement;
      h.focus({ preventScroll: true });
      if (h.isContentEditable) {
        // Put the caret at the end unless it already sits inside.
        const sel = el.ownerDocument.getSelection();
        if (sel && !(sel.anchorNode && within(el, sel.anchorNode))) {
          const range = el.ownerDocument.createRange();
          range.selectNodeContents(el);
          range.collapse(false);
          sel.removeAllRanges();
          sel.addRange(range);
        }
      }
      return { ok: true };
    }

    case 'click': {
      let target: globalThis.Element;
      let x: number;
      let y: number;
      if (el) {
        el.scrollIntoView({ block: 'center', inline: 'center' });
        const r = el.getBoundingClientRect();
        x = r.left + r.width / 2;
        y = r.top + r.height / 2;
        // Whatever of the element is at its center (a child), else itself.
        const doc0 = el.ownerDocument;
        let hit: globalThis.Element | null = doc0.elementFromPoint(x, y);
        while (hit?.shadowRoot) {
          const inner = hit.shadowRoot.elementFromPoint(x, y);
          if (!inner || inner === hit) break;
          hit = inner;
        }
        target = hit && within(el, hit) ? hit : el;
      } else {
        const found = atPoint(op.x ?? 0, op.y ?? 0);
        if (!found) return { ok: false, message: 'there is nothing at that point' };
        ({ el: target, x, y } = found);
      }
      const view = target.ownerDocument.defaultView ?? window;
      const buttons = op.button === 0 ? 1 : op.button === 1 ? 4 : 2;
      const fire = (type: string, detail: number, pressed: boolean): boolean => {
        const init = { bubbles: true, cancelable: true, composed: true, clientX: x, clientY: y, screenX: x, screenY: y, button: op.button, buttons: pressed ? buttons : 0, detail, view };
        const ev = type.startsWith('pointer')
          ? new PointerEvent(type, { ...init, pointerId: 1, pointerType: 'mouse', isPrimary: true })
          : new MouseEvent(type, init);
        return target.dispatchEvent(ev);
      };
      fire('pointerover', 0, false);
      fire('mouseover', 0, false);
      fire('pointermove', 0, false);
      fire('mousemove', 0, false);
      for (let i = 1; i <= op.count; i++) {
        fire('pointerdown', i, true);
        const down = fire('mousedown', i, true);
        if (down && i === 1) focusIn(target);
        fire('pointerup', i, false);
        fire('mouseup', i, false);
        if (op.button === 0) fire('click', i, false);
        else if (op.button === 1) fire('auxclick', i, false);
        else fire('contextmenu', i, false);
      }
      if (op.button === 0 && op.count >= 2) fire('dblclick', 2, false);
      return { ok: true };
    }

    case 'insert':
      return insert(deepActive(), op.text) ? { ok: true } : { ok: false, message: 'nothing editable has focus: pass "element", or click a text field first' };

    case 'keys': {
      for (const k of op.keys) {
        const t = deepActive() ?? document.body;
        const d = t.ownerDocument;
        const init = {
          key: k.key,
          code: k.code,
          keyCode: k.keyCode,
          which: k.keyCode,
          bubbles: true,
          cancelable: true,
          composed: true,
          altKey: k.alt,
          ctrlKey: k.ctrl,
          metaKey: k.meta,
          shiftKey: k.shift,
          view: d.defaultView ?? window,
        };
        let go = t.dispatchEvent(new KeyboardEvent('keydown', init));
        if (go && k.text) go = t.dispatchEvent(new KeyboardEvent('keypress', { ...init, charCode: k.text.charCodeAt(0) }));
        if (go) {
          // What the browser would do by default for that key.
          const command = k.ctrl || k.meta;
          if (command && k.key === 'a') {
            if (isText(t)) t.select();
            else d.execCommand('selectAll');
          } else if (command && k.key === 'z') d.execCommand(k.shift ? 'redo' : 'undo');
          else if (k.key === 'Enter') {
            if (t.localName === 'textarea') insert(t, '\n');
            else if ((t as HTMLElement).isContentEditable) d.execCommand(k.shift ? 'insertLineBreak' : 'insertParagraph');
            else if (isText(t)) (t as HTMLInputElement).form?.requestSubmit();
            else if (['a', 'button', 'summary'].includes(t.localName) || t.getAttribute('role') === 'button' || t.getAttribute('role') === 'link') (t as HTMLElement).click();
          } else if (k.key === ' ' && !editable(t) && (['button', 'summary'].includes(t.localName) || (t.localName === 'input' && !isText(t)))) (t as HTMLElement).click();
          else if (k.key === 'Backspace' || k.key === 'Delete') {
            if (editable(t)) d.execCommand(k.key === 'Backspace' ? 'delete' : 'forwardDelete');
          } else if (k.key === 'Tab') {
            const all = Array.from(d.querySelectorAll<HTMLElement>('a[href],button,input,select,textarea,summary,[tabindex],[contenteditable]')).filter(
              (e) => e.tabIndex >= 0 && !(e as HTMLButtonElement).disabled && e.getClientRects().length > 0,
            );
            const at = all.indexOf(t as HTMLElement);
            const next = all[(at + (k.shift ? -1 : 1) + all.length) % all.length];
            next?.focus();
          } else if (!editable(t) && ['PageDown', 'PageUp', 'ArrowDown', 'ArrowUp', 'Home', 'End', ' '].includes(k.key)) {
            const win = d.defaultView ?? window;
            const page = win.innerHeight * 0.9;
            const by: Record<string, number> = { PageDown: page, ' ': k.shift ? -page : page, PageUp: -page, ArrowDown: 40, ArrowUp: -40, Home: -1e9, End: 1e9 };
            win.scrollBy(0, by[k.key] ?? 0);
          } else if (k.text && !command && !k.alt && editable(t)) insert(t, k.text);
        }
        t.dispatchEvent(new KeyboardEvent('keyup', init));
      }
      return { ok: true };
    }

    case 'scroll': {
      let start = el;
      if (!start) start = atPoint(window.innerWidth / 2, window.innerHeight / 2)?.el ?? null;
      const box = scrollable(start, op.dx, op.dy);
      if (box) box.scrollBy({ left: op.dx, top: op.dy, behavior: 'instant' as ScrollBehavior });
      else window.scrollBy({ left: op.dx, top: op.dy, behavior: 'instant' as ScrollBehavior });
      return { ok: true };
    }

    case 'select': {
      // The logic of tools.ts SELECT_OPTION.
      if (!el || el.localName !== 'select') return { ok: false, message: 'not a select' };
      const s = el as HTMLSelectElement;
      const opt = Array.from(s.options).find((o) => o.value === op.value || o.text.trim() === op.value);
      if (!opt) return { ok: false, message: 'no such option' };
      s.value = opt.value;
      s.dispatchEvent(new Event('input', { bubbles: true }));
      s.dispatchEvent(new Event('change', { bubbles: true }));
      return { ok: true };
    }
  }
  return { ok: false, message: 'unknown action' };
}

/** Removes other extensions' frames (iframe, frame, embed, object whose
 *  address is `chrome-extension://<another id>/…`) from this frame,
 *  open shadow roots included. Returns how many went. */
export function removeForeignFrames(ownId: string): number {
  let removed = 0;
  const visit = (root: Document | ShadowRoot): void => {
    for (const el of Array.from(root.querySelectorAll('iframe,frame,embed,object'))) {
      const src = el.getAttribute('src') || el.getAttribute('data') || (el as HTMLIFrameElement).src || (el as HTMLObjectElement).data || '';
      const m = /^chrome-extension:\/\/([^/]+)/i.exec(src.trim());
      if (m && m[1] !== ownId) {
        el.remove();
        removed += 1;
      }
    }
    for (const el of Array.from(root.querySelectorAll('*'))) if (el.shadowRoot) visit(el.shadowRoot);
  };
  visit(document);
  return removed;
}

// ---- extension side ----

/** A page tree as the accessibility-tree nodes formatTree reads; the
 *  element reference rides in `backendDOMNodeId`. */
export function toAXNodes(tree: PageTree): AXNode[] {
  const ax: AXNode[] = tree.nodes.map((n) => ({
    nodeId: String(n.i),
    role: { value: n.r },
    name: { value: n.n },
    ...(n.v !== undefined ? { value: { value: n.v } } : {}),
    ...(n.f ? { properties: Object.entries(n.f).map(([name, value]) => ({ name, value: { value } })) } : {}),
    ...(n.p >= 0 ? { parentId: String(n.p) } : {}),
    childIds: [],
    ...(n.ref !== undefined ? { backendDOMNodeId: n.ref } : {}),
  }));
  for (const n of tree.nodes) if (n.p >= 0) ax[n.p]?.childIds!.push(String(n.i));
  return ax;
}

const MODS = { alt: 1, ctrl: 2, meta: 4, shift: 8 };

export function toPageKey(k: KeyPress): PageKey {
  const m = typeof k.event.modifiers === 'number' ? k.event.modifiers : 0;
  return {
    key: String(k.event.key),
    code: String(k.event.code),
    keyCode: typeof k.event.windowsVirtualKeyCode === 'number' ? k.event.windowsVirtualKeyCode : 0,
    ...(k.event.text ? { text: k.event.text } : {}),
    alt: (m & MODS.alt) !== 0,
    ctrl: (m & MODS.ctrl) !== 0,
    meta: (m & MODS.meta) !== 0,
    shift: (m & MODS.shift) !== 0,
  };
}

const BUTTONS = { left: 0, middle: 1, right: 2 } as const;

export class DomEngine implements Engine {
  readonly kind = 'dom' as const;

  constructor(private readonly d: DomDeps) {}

  private async top<A extends unknown[], R>(tabId: number, func: (...args: A) => R, args: A): Promise<R> {
    const [r] = await this.d.scripting.run(tabId, func, args);
    if (r === undefined || r === null) throw new Error('the page did not answer (it may still be loading)');
    return r;
  }

  private async act(tab: TabInfo, element: Element | null, op: PageOp): Promise<PageResult> {
    if (element && (element.ref === undefined || element.doc === undefined)) throw new Gone();
    const r = await this.top(tab.id, pageAct, [element?.doc ?? '', element?.ref ?? null, op]);
    if (!r.ok && r.gone) throw new Gone();
    return r;
  }

  private async must(tab: TabInfo, element: Element | null, op: PageOp): Promise<void> {
    const r = await this.act(tab, element, op);
    if (!r.ok) throw new ToolFailure({ code: 'failed', message: r.message ?? 'the page refused the action' });
  }

  async tree(tab: TabInfo, maxElements?: number): Promise<Formatted> {
    const page = await this.top(tab.id, pageTree, ['tree', MAX_NODES]);
    const formatted = formatTree(toAXNodes(page), { maxElements });
    return {
      tree: formatted.tree,
      truncated: formatted.truncated || page.truncated,
      elements: formatted.elements.map((e) => ({ n: e.n, role: e.role, name: e.name, ref: e.backendNodeId, doc: page.doc })),
    };
  }

  async markdown(tab: TabInfo): Promise<string> {
    const page = await this.top(tab.id, pageTree, ['read', MAX_NODES]);
    return toMarkdown(toAXNodes(page));
  }

  async screenshot(tab: TabInfo): Promise<Shot | { note: string }> {
    // Only the tab in front of its window can be captured without the
    // debugger; bringing it forward is the person's call, not ours.
    if (!tab.active) return { note: NO_SHOT_NOTE };
    const vp = await this.act(tab, null, { kind: 'viewport' });
    const shot = await this.d.capture(tab.windowId, MAX_SHOT_EDGE);
    const cssW = vp.ok && vp.w ? vp.w : shot.width;
    return { image: { mime_type: 'image/jpeg', data: shot.data }, width: shot.width, height: shot.height, cssPerPixel: cssW / shot.width };
  }

  async click(tab: TabInfo, target: Target, button: 'left' | 'right' | 'middle', count: number): Promise<void> {
    if ('element' in target) await this.must(tab, target.element, { kind: 'click', button: BUTTONS[button], count });
    else await this.must(tab, null, { kind: 'click', x: target.x, y: target.y, button: BUTTONS[button], count });
  }

  async focus(tab: TabInfo, element: Element): Promise<void> {
    await this.must(tab, element, { kind: 'focus' });
  }

  async insertText(tab: TabInfo, text: string): Promise<void> {
    await this.must(tab, null, { kind: 'insert', text });
  }

  async press(tab: TabInfo, keys: KeyPress[]): Promise<void> {
    await this.must(tab, null, { kind: 'keys', keys: keys.map(toPageKey) });
  }

  async scroll(tab: TabInfo, element: Element | null, dx: number, dy: number): Promise<void> {
    await this.must(tab, element, { kind: 'scroll', dx, dy });
  }

  async select(tab: TabInfo, element: Element, value: string): Promise<boolean> {
    return (await this.act(tab, element, { kind: 'select', value })).ok;
  }

  /** Takes other extensions' frames out of every frame of the page. */
  async removeForeignFrames(tabId: number): Promise<number> {
    let counts: number[];
    try {
      counts = await this.d.scripting.run(tabId, removeForeignFrames, [this.d.extensionId], { allFrames: true });
    } catch {
      counts = await this.d.scripting.run(tabId, removeForeignFrames, [this.d.extensionId]);
    }
    return counts.reduce((a, b) => a + (typeof b === 'number' ? b : 0), 0);
  }
}
