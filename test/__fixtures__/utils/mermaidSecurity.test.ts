import { describe, expect, it } from 'vitest'
import { renderDiagram } from '@blocknote/diagram-block'

/** `@blocknote/diagram-block` 0.59+ renders note-supplied diagram source via
 *  Pele into pure SVG that the preview injects with `dangerouslySetInnerHTML`.
 *  Verify that HTML tags, event handlers, and `javascript:` links can never
 *  survive into the emitted SVG, and that no `<foreignObject>` is produced. */
describe('diagram rendering security', () => {
  it('escapes HTML tags and event handlers in node labels without foreignObject', async () => {
    const result = await renderDiagram(
      'graph TD\n  A["<script>alert(1)</script>"] --> B["<img src=x onerror=alert(2)>"]',
    )

    expect(result.error).toBeUndefined()
    if (result.error !== undefined) return
    expect(result.svg).not.toMatch(/<script/i)
    expect(result.svg).not.toMatch(/<img/i)
    expect(result.svg).not.toMatch(/onerror=/i)
    expect(result.svg).not.toMatch(/<foreignObject/i)
  })

  it('does not emit javascript: links from click directives', async () => {
    const result = await renderDiagram(
      'graph TD\n  A[Hello] --> B[World]\n  click A "javascript:alert(3)"',
    )

    if (result.error !== undefined) return
    expect(result.svg).not.toMatch(/javascript:/i)
    expect(result.svg).not.toMatch(/\shref=/i)
  })

  it('rejects javascript: inside style directives instead of passing them through', async () => {
    const result = await renderDiagram(
      'graph TD\n  A[Hello] --> B[World]\n  style A fill:url(javascript:alert(4))',
    )

    expect(result.error).toBeDefined()
  })
})
