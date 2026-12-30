import { afterEach, describe, it, expect } from 'vitest'
import { BlockNoteEditor } from '@blocknote/core'
import { MathRenderExtension } from '@blocknote/math-block'
import { codeBlockShortcuts, getSchema, isCodeBlockHeaderField, setPreviewRenderingPaused } from '../../../frontend/components/editor/setup'

/** getSchema() is pure schema construction (no editor instance, no DOM
 *  mount), so it is safe to exercise headless. These tests pin the React
 *  codeBlock replacement to the vanilla contract it mirrors: same node type,
 *  plain text content, and language prop defaulting to "text". */
describe('editor schema — codeBlock', () => {
  it('registers codeBlock with plain text content', () => {
    const schema: any = getSchema()
    const codeBlock = schema.blockSchema.codeBlock

    expect(codeBlock).toBeDefined()
    expect(codeBlock.type).toBe('codeBlock')
    // Vanilla contract: codeBlock holds plain text (newlines preserved,
    // single text node), NOT inline content — markdown round-trip depends
    // on it, and the AI-writing freeze relies on it too.
    expect(codeBlock.content).toBe('plain')
  })

  it('keeps the language prop with default "text"', () => {
    const schema: any = getSchema()
    const language = schema.blockSchema.codeBlock.propSchema.language

    expect(language.default).toBe('text')
  })
})

/** The language Shiki is asked to parse. It comes straight from the fence, and
 *  is withheld entirely while the AI writes — a streaming fence (` ```pyth `)
 *  must not make Shiki load a grammar for a language that does not exist yet. */
describe('editor schema — codeBlock highlighting', () => {
  const highlight = () => (getSchema() as any).blockSpecs.codeBlock.implementation.meta.highlight

  afterEach(() => setPreviewRenderingPaused(false))

  it('hands Shiki the fence language, title and other tokens stripped', () => {
    expect(highlight()({ props: { language: 'ts title="file.ts"' } })).toBe('ts')
  })

  it('hands Shiki nothing while the AI writes', () => {
    setPreviewRenderingPaused(true)

    expect(highlight()({ props: { language: 'pyth' } })).toBe('')
  })
})

/** The header's own fields keep their keys: the guard lives in ProseMirror (the
 *  picker is driven by React handlers, so stopping the event in the DOM would
 *  starve its ArrowUp/Down, Enter and Escape controls) — see setup.ts. */
describe('editor schema — code block header keys', () => {
  const headerField = { closest: (selector: string) => (selector === '.code-block-header' ? {} : null) }
  const editorBody = { closest: () => null }

  it('tells a header field from the rest of the document', () => {
    expect(isCodeBlockHeaderField(headerField)).toBe(true)
    expect(isCodeBlockHeaderField(editorBody)).toBe(false)
    expect(isCodeBlockHeaderField(null)).toBe(false)
  })

  it('claims those keys in the code block extension, without stopping the event', () => {
    const extension: any = (codeBlockShortcuts as any)({ editor: {} })
    const keydown = extension.prosemirrorPlugins
      .map((plugin: any) => plugin.props?.handleDOMEvents?.keydown)
      .find(Boolean)

    expect(keydown).toBeTypeOf('function')
    // true => ProseMirror skips its own handling (no default prevented, so the
    // field still receives the character); false => the document keeps its keys.
    expect(keydown(null, { target: headerField })).toBe(true)
    expect(keydown(null, { target: editorBody })).toBe(false)
  })
})

/** @blocknote/math-block 0.59+ renders via the `math-render` extension
 *  (`MathRenderExtension`); without it, opening any note with block or inline
 *  math throws "Math renderer extension is not registered". */
describe('editor schema — math renderer extension', () => {
  it('registers math-render on both mathBlock and inline math specs', () => {
    const schema: any = getSchema()
    const hasMathRender = (spec: any) =>
      Array.isArray(spec?.extensions) && spec.extensions.includes(MathRenderExtension)

    expect(hasMathRender(schema.blockSpecs.mathBlock)).toBe(true)
    expect(hasMathRender(schema.inlineContentSpecs.math)).toBe(true)
  })

  it('exposes the math-render extension on an editor created with getSchema()', () => {
    const editor = BlockNoteEditor.create({ schema: getSchema() as any })
    try {
      const renderer: any = editor.getExtension('math-render')
      expect(renderer).toBeDefined()
      expect(renderer.render).toBeTypeOf('function')
    } finally {
      editor._tiptapEditor?.destroy()
    }
  })
})

describe('editor schema — mermaid diagram input rule and parsing', () => {
  it('turns ```mermaid / ```Mermaid input rules into diagram blocks while keeping other languages as codeBlock', () => {
    const extension: any = (codeBlockShortcuts as any)({ editor: {} })
    const rule = extension.inputRules[0]

    expect(rule.replace({ match: ['```mermaid ', 'mermaid'] })).toEqual({
      type: 'diagram',
      props: {},
      content: [],
    })
    expect(rule.replace({ match: ['```Mermaid\n', 'Mermaid'] })).toEqual({
      type: 'diagram',
      props: {},
      content: [],
    })
    expect(rule.replace({ match: ['```ts ', 'ts'] })).toEqual({
      type: 'codeBlock',
      props: { language: 'ts' },
      content: [],
    })
  })

  it('parses bare mermaid fences case-insensitively while preserving titled code blocks', () => {
    const parse = (getSchema() as any).blockSpecs.diagram.implementation.parse
    const makePre = (attr: string | null, cls = '') => ({
      tagName: 'PRE',
      childElementCount: 1,
      firstElementChild: {
        tagName: 'CODE',
        className: cls,
        getAttribute: (name: string) => (name === 'data-language' ? attr : null),
      },
    })

    expect(parse(makePre('mermaid'))).toEqual({})
    expect(parse(makePre('Mermaid'))).toEqual({})
    expect(parse(makePre(null, 'language-MERMAID'))).toEqual({})
    expect(parse(makePre('   ', 'foo\tlanguage-Mermaid\nbar'))).toEqual({})
    expect(parse(makePre('mermaid title="My diagram"'))).toBeUndefined()
    expect(parse(makePre('ts'))).toBeUndefined()
  })
})