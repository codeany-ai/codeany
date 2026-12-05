import { describe, expect, it } from 'vitest';
import { formatTree } from '../src/axtree';
import { composePage, flatten, node } from './fixtures';

describe('the page as text', () => {
  it('numbers what a person can act on, keeps text, flattens bare containers, drops hidden nodes', () => {
    const { tree, elements, truncated } = formatTree(composePage());
    expect(tree).toBe(
      [
        'page "Home / X"',
        '  navigation "Primary"',
        '    link "Home" [1]',
        '    link "Explore" [2]',
        '  dialog',
        '    textbox "Post text" value="" [3] focused',
        '    button "Post" [4] disabled',
        '  heading2 "What\'s happening"',
        '  text "Trending in Tech"',
        '  link "Ignored child" [5]',
      ].join('\n'),
    );
    expect(truncated).toBe(false);
    expect(elements.map((e) => [e.n, e.role, e.name])).toEqual([
      [1, 'link', 'Home'],
      [2, 'link', 'Explore'],
      [3, 'textbox', 'Post text'],
      [4, 'button', 'Post'],
      [5, 'link', 'Ignored child'],
    ]);
    expect(elements.every((e) => typeof e.backendNodeId === 'number')).toBe(true);
  });

  it('stops numbering at max_elements and says so', () => {
    const many = flatten(node('RootWebArea', 'p', Array.from({ length: 10 }, (_, i) => node('button', `b${i}`))));
    const { elements, truncated } = formatTree(many, { maxElements: 3 });
    expect(elements).toHaveLength(3);
    expect(truncated).toBe(true);
  });

  it('cuts long text and escapes quotes', () => {
    const long = 'x'.repeat(300);
    const { tree } = formatTree(flatten(node('RootWebArea', '', [node('textbox', 'say "hi"', [], { value: { value: long } })])));
    expect(tree).toContain('textbox "say \\"hi\\"" value="');
    expect(tree).toContain('…"');
    expect(tree.length).toBeLessThan(260);
  });
});
