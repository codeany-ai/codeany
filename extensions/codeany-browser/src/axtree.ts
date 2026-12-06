// A page's accessibility tree (CDP Accessibility.getFullAXTree) as compact
// text, in the style computer-use uses for app windows:
//
//   page "Home / X"
//     dialog
//       textbox "Post text" value="" focused [1]
//       button "Post" disabled [2]
//     link "Explore" [3]
//
// Only what a person could act on gets a number `[n]`; text is kept so the
// model can read the page, containers with no name of their own are
// flattened away, and hidden or ignored nodes are dropped. The numbers map to
// DOM nodes (`backendDOMNodeId`) for the actions; they are valid for one
// state_id (state.ts). The DOM engine (dom.ts) builds the same node shape
// from the page itself, so both engines print the same tree.

export interface AXValue {
  type?: string;
  value?: unknown;
}

export interface AXProperty {
  name: string;
  value: AXValue;
}

export interface AXNode {
  nodeId: string;
  ignored?: boolean;
  role?: AXValue;
  name?: AXValue;
  value?: AXValue;
  description?: AXValue;
  properties?: AXProperty[];
  parentId?: string;
  childIds?: string[];
  backendDOMNodeId?: number;
}

export interface Element {
  /** The `[n]` the text shows. */
  n: number;
  role: string;
  name: string;
  /** CDP engine: the DOM node (`backendDOMNodeId`). */
  backendNodeId?: number;
  /** DOM engine: the element's reference in the page's isolated world, and
   *  the document it belongs to (dom.ts). */
  ref?: number;
  doc?: string;
}

export interface Formatted {
  tree: string;
  elements: Element[];
  truncated: boolean;
}

const INTERACTIVE = new Set([
  'button',
  'link',
  'textbox',
  'searchbox',
  'combobox',
  'checkbox',
  'radio',
  'switch',
  'menuitem',
  'menuitemcheckbox',
  'menuitemradio',
  'tab',
  'option',
  'slider',
  'spinbutton',
  'listbox',
  'treeitem',
  'textarea',
  'PopUpButton',
  'ToggleButton',
]);

/** Named structure worth a line even when nothing in it is numbered. */
const STRUCTURE = new Set(['dialog', 'alertdialog', 'alert', 'heading', 'navigation', 'main', 'form', 'region', 'article', 'banner', 'contentinfo', 'complementary', 'search', 'list', 'table', 'row', 'cell', 'columnheader', 'rowheader', 'img', 'image', 'figure', 'status', 'tabpanel', 'menu', 'menubar', 'toolbar', 'tablist', 'tree', 'grid']);

/** Containers shown only when they carry a name. */
const NAMED_ONLY = new Set(['list', 'table', 'row', 'cell', 'img', 'image', 'figure', 'region', 'form', 'navigation', 'toolbar', 'tablist', 'menu', 'menubar', 'tree', 'grid', 'tabpanel', 'banner', 'contentinfo', 'complementary', 'search', 'article', 'main']);

const TEXT_ROLES = new Set(['StaticText', 'text', 'InlineTextBox']);
const FLAG_PROPS: Record<string, (v: unknown) => string | null> = {
  focused: (v) => (v === true ? 'focused' : null),
  disabled: (v) => (v === true ? 'disabled' : null),
  checked: (v) => (v === 'true' || v === true ? 'checked' : v === 'mixed' ? 'mixed' : null),
  pressed: (v) => (v === 'true' || v === true ? 'pressed' : null),
  selected: (v) => (v === true ? 'selected' : null),
  expanded: (v) => (v === true ? 'expanded' : v === false ? 'collapsed' : null),
  required: (v) => (v === true ? 'required' : null),
  readonly: (v) => (v === true ? 'readonly' : null),
  invalid: (v) => (v === 'true' || v === true ? 'invalid' : null),
};

const MAX_TEXT = 200;

function str(v: AXValue | undefined): string {
  const x = v?.value;
  return typeof x === 'string' ? x : typeof x === 'number' || typeof x === 'boolean' ? String(x) : '';
}

function clip(s: string): string {
  const one = s.replace(/\s+/g, ' ').trim();
  return one.length > MAX_TEXT ? `${one.slice(0, MAX_TEXT)}…` : one;
}

function quote(s: string): string {
  return `"${clip(s).replace(/\\/g, '\\\\').replace(/"/g, '\\"')}"`;
}

function prop(node: AXNode, name: string): unknown {
  return node.properties?.find((p) => p.name === name)?.value?.value;
}

function isHidden(node: AXNode): boolean {
  return prop(node, 'hidden') === true;
}

/** Roles the page made editable (contenteditable) count as text boxes. */
function roleOf(node: AXNode): string {
  const role = str(node.role) || 'generic';
  if (!INTERACTIVE.has(role) && prop(node, 'editable') !== undefined && prop(node, 'editable') !== 'inherited') {
    const editable = prop(node, 'editable');
    if (editable === 'richtext' || editable === 'plaintext') return 'textbox';
  }
  return role;
}

export function formatTree(nodes: AXNode[], opts: { maxElements?: number } = {}): Formatted {
  const maxElements = opts.maxElements ?? 1500;
  const byId = new Map(nodes.map((n) => [n.nodeId, n]));
  const root = nodes.find((n) => str(n.role) === 'RootWebArea') ?? nodes.find((n) => !n.parentId);
  const lines: string[] = [];
  const elements: Element[] = [];
  let truncated = false;
  if (!root) return { tree: '', elements, truncated };

  const walk = (id: string, depth: number, parentName: string): void => {
    const node = byId.get(id);
    if (!node || isHidden(node)) return;
    const children = node.childIds ?? [];
    if (node.ignored) {
      for (const c of children) walk(c, depth, parentName);
      return;
    }
    const role = roleOf(node);
    const name = str(node.name);
    const indent = '  '.repeat(depth);

    if (TEXT_ROLES.has(role)) {
      // Text that only repeats its parent's name (a link's or button's own
      // label) says nothing new.
      const text = clip(name);
      if (text && text !== clip(parentName)) lines.push(`${indent}text ${quote(text)}`);
      return;
    }

    if (node === root) {
      lines.push(`page ${quote(name)}`);
      for (const c of children) walk(c, depth + 1, name);
      return;
    }

    if (INTERACTIVE.has(role) && node.backendDOMNodeId !== undefined) {
      if (elements.length >= maxElements) {
        truncated = true;
        return;
      }
      const n = elements.length + 1;
      elements.push({ n, role, name: clip(name), backendNodeId: node.backendDOMNodeId });
      const parts = [role];
      if (name) parts.push(quote(name));
      const value = str(node.value);
      if (role === 'textbox' || role === 'searchbox' || role === 'combobox' || role === 'textarea' || role === 'slider' || role === 'spinbutton' || value) {
        parts.push(`value=${quote(value)}`);
      }
      parts.push(`[${n}]`);
      for (const [p, f] of Object.entries(FLAG_PROPS)) {
        const flag = f(prop(node, p));
        if (flag) parts.push(flag);
      }
      lines.push(indent + parts.join(' '));
      // A control's own text is its name; deeper controls (a menu button's
      // items) still show.
      for (const c of children) walk(c, depth + 1, name);
      return;
    }

    if (STRUCTURE.has(role) && (!NAMED_ONLY.has(role) || name)) {
      const level = role === 'heading' ? prop(node, 'level') : undefined;
      lines.push(`${indent}${role}${typeof level === 'number' ? level : ''}${name ? ` ${quote(name)}` : ''}`);
      for (const c of children) walk(c, depth + 1, name);
      return;
    }

    // A container with nothing of its own: its children take its place.
    for (const c of children) walk(c, depth, parentName);
  };

  walk(root.nodeId, 0, '');
  // Text runs split into many nodes read as one paragraph.
  const merged: string[] = [];
  for (const line of lines) {
    const prev = merged[merged.length - 1];
    const m = /^(\s*)text "(.*)"$/.exec(line);
    const p = prev ? /^(\s*)text "(.*)"$/.exec(prev) : null;
    if (m && p && m[1] === p[1] && (p[2]!.length + m[2]!.length) < MAX_TEXT * 2) {
      merged[merged.length - 1] = `${p[1]}text "${p[2]} ${m[2]}"`;
    } else {
      merged.push(line);
    }
  }
  return { tree: merged.join('\n'), elements, truncated };
}
