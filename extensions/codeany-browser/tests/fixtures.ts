import type { AXNode } from '../src/axtree';

let next = 0;
/** A small AX tree builder: node(role, name, children, extra). */
export function node(role: string, name = '', children: AXNode[] = [], extra: Partial<AXNode> = {}): AXNode & { kids: AXNode[] } {
  next += 1;
  return { nodeId: `n${next}`, role: { value: role }, name: { value: name }, backendDOMNodeId: 1000 + next, ...extra, kids: children };
}

/** Flattens a built tree into CDP's list form, with parent and child ids. */
export function flatten(root: AXNode & { kids: AXNode[] }): AXNode[] {
  const out: AXNode[] = [];
  const visit = (n: AXNode & { kids?: AXNode[] }, parentId?: string) => {
    const { kids = [], ...rest } = n as AXNode & { kids?: AXNode[] };
    out.push({ ...rest, ...(parentId ? { parentId } : {}), childIds: kids.map((k) => k.nodeId) });
    for (const k of kids) visit(k as AXNode & { kids?: AXNode[] }, n.nodeId);
  };
  visit(root);
  return out;
}

/** X's compose dialog, as Chrome's accessibility tree roughly has it. */
export function composePage(): AXNode[] {
  return flatten(
    node('RootWebArea', 'Home / X', [
      node('generic', '', [
        node('navigation', 'Primary', [node('link', 'Home', [node('StaticText', 'Home')]), node('link', 'Explore')]),
        node('dialog', '', [
          node('generic', '', [
            node('generic', 'Post text', [], {
              properties: [{ name: 'editable', value: { value: 'richtext' } }, { name: 'focused', value: { value: true } }],
            }),
            node('button', 'Post', [], { properties: [{ name: 'disabled', value: { value: true } }] }),
          ]),
        ]),
        node('heading', "What's happening", [], { properties: [{ name: 'level', value: { value: 2 } }] }),
        node('StaticText', 'Trending'),
        node('StaticText', 'in Tech'),
        node('generic', '', [node('button', 'Hidden', [], { properties: [{ name: 'hidden', value: { value: true } }] })]),
        node('generic', '', [node('link', 'Ignored child')], { ignored: true }),
      ]),
    ]),
  );
}
