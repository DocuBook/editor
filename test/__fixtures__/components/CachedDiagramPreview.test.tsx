// @vitest-environment jsdom

import { act } from 'react'
import { createRoot, type Root } from 'react-dom/client'
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'

Object.assign(globalThis, { IS_REACT_ACT_ENVIRONMENT: true })

const diagram = vi.hoisted(() => ({
  render: vi.fn(),
  nextId: 0,
}))

vi.mock('@blocknote/core', () => ({
  plainContentToString: (content: unknown) => String(content),
}))

vi.mock('react-icons/si', () => ({ SiMermaid: () => null }))
vi.mock('@mantine/core', () => ({
  // Forwards the rest of its props to the `div` like the real one, so the
  // accessible role and label are observable.
  Skeleton: ({ height, radius: _radius, ...rest }: { height: number; radius?: string }) => (
    <div data-testid="skeleton" style={{ height }} {...rest} />
  ),
}))

vi.mock('@blocknote/react', () => ({
  // Renders its label like the real placeholder, so the error path is observable
  // in the DOM rather than only in the props.
  PreviewPlaceholder: ({ text }: { text?: string }) => (text ? <span>{text}</span> : null),
  SourceBlockWithPreview: ({
    preview,
    error,
    errorPreview,
  }: {
    preview?: unknown
    error?: unknown
    errorPreview?: unknown
  }) => (
    <>
      <div data-error={error == null ? '' : String(error)} />
      <div data-has-preview={preview == null ? '' : 'true'} />
      {/* Faithful to the real precedence: an error placeholder, once latched
       *  while the popup is closed, takes the preview's place. */}
      {error != null ? errorPreview ?? null : preview ?? null}
    </>
  ),
}))

vi.mock('@blocknote/diagram-block', () => ({
  getDiagramDictionary: () => ({
    block: {
      add_source_text: 'Add a Mermaid diagram',
      input_placeholder: 'Enter diagram code',
      preview_error_text: 'Invalid diagram',
      preview_label: 'Mermaid diagram',
    },
  }),
  renderDiagram: diagram.render,
}))

import { CachedDiagramPreviewWithPopup } from '../../../frontend/components/editor/CachedDiagramPreview'
import {
  cacheDiagramSVG,
  clearDiagramSVG,
  peekDiagramSVG,
} from '../../../frontend/utils/mermaidRenderCache'
import { readDiagramStyle } from '../../../frontend/utils/mermaidTheme'
import { useTheme } from '../../../frontend/stores/theme'

let container: HTMLDivElement
let root: Root
const domElement = document.createElement('div')

const documentStyle = () => readDiagramStyle(domElement).key

const renderDiagramNow = (content: string) => {
  act(() => {
    root.render(
      <CachedDiagramPreviewWithPopup
        {...({ block: { content }, editor: { domElement }, contentRef: () => {} } as any)}
      />,
    )
  })
}

const renderDiagramView = async (content: string) => {
  await act(async () => {
    renderDiagramNow(content)
  })
}

beforeEach(() => {
  clearDiagramSVG()
  diagram.nextId = 0
  diagram.render.mockReset()
  diagram.render.mockImplementation(async () => {
    const id = `bn-diagram-${diagram.nextId++}`
    return { svg: `<svg id="${id}"></svg>`, width: 100, height: 80 }
  })
  container = document.createElement('div')
  document.body.appendChild(container)
  root = createRoot(container)
})

afterEach(() => {
  act(() => root.unmount())
  container.remove()
  document.documentElement.style.removeProperty('--color-background')
})

describe('CachedDiagramPreviewWithPopup', () => {
  it('paints a cached diagram without re-rendering it', async () => {
    cacheDiagramSVG('graph TD; A-->B', '<svg id="cached"></svg>', documentStyle())

    await renderDiagramView('graph TD; A-->B')

    expect(diagram.render).not.toHaveBeenCalled()
    expect(container.innerHTML).toContain('id="cached"')
  })

  it('rewrites cached bn-diagram IDs for each preview instance', async () => {
    cacheDiagramSVG(
      'same diagram',
      '<svg id="bn-diagram-0"><path marker-end="url(#bn-diagram-0-arrow)"/></svg>',
      documentStyle(),
      'bn-diagram-0',
    )

    await renderDiagramView('same diagram')

    const secondContainer = document.createElement('div')
    document.body.appendChild(secondContainer)
    const secondRoot = createRoot(secondContainer)
    await act(async () => {
      secondRoot.render(
        <CachedDiagramPreviewWithPopup
          {...({ block: { content: 'same diagram' }, editor: { domElement }, contentRef: () => {} } as any)}
        />,
      )
    })

    const firstSvg = container.querySelector('svg')
    const secondSvg = secondContainer.querySelector('svg')
    expect(firstSvg?.id).not.toBe(secondSvg?.id)
    expect(firstSvg?.querySelector('path')?.getAttribute('marker-end')).toContain(firstSvg?.id)
    expect(secondSvg?.querySelector('path')?.getAttribute('marker-end')).toContain(secondSvg?.id)
    expect(diagram.render).not.toHaveBeenCalled()
    act(() => secondRoot.unmount())
    secondContainer.remove()
  })

  it('ignores a render that became stale before it completed', async () => {
    let resolveOld!: (value: { svg: string }) => void
    diagram.render.mockReturnValueOnce(new Promise((resolve) => { resolveOld = resolve }))

    renderDiagramNow('old source')
    await renderDiagramView('new source')

    await act(async () => {
      resolveOld({ svg: '<svg id="old"></svg>' })
      await Promise.resolve()
    })

    expect(peekDiagramSVG('old source')).toBeNull()
    expect(container.innerHTML).not.toContain('id="old"')
  })

  it('renders on a miss, then caches the finished SVG for the next mount', async () => {
    await renderDiagramView('graph TD; A-->B')

    expect(diagram.render).toHaveBeenCalledOnce()
    expect(diagram.render.mock.calls[0][0]).toBe('graph TD; A-->B')
    expect(container.innerHTML).toContain('id="diagram-preview-')
    expect(container.innerHTML).not.toContain('id="bn-diagram-0"')
    expect(peekDiagramSVG('graph TD; A-->B')?.renderId).toBe('bn-diagram-0')
    expect(peekDiagramSVG('graph TD; A-->B')?.svg).toContain('id="bn-diagram-0"')
  })

  it('holds a skeleton while the first render is pending, then swaps in the diagram', async () => {
    let resolveRender!: (value: { svg: string }) => void
    diagram.render.mockReturnValueOnce(new Promise((resolve) => { resolveRender = resolve }))

    renderDiagramNow('graph TD; A-->B')
    const skeleton = container.querySelector('[data-testid="skeleton"]')
    expect(skeleton?.getAttribute('role')).toBe('img')
    expect(skeleton?.getAttribute('aria-label')).toBe('Mermaid diagram')

    await act(async () => {
      resolveRender({ svg: '<svg id="diagram"></svg>' })
      await Promise.resolve()
    })

    expect(container.querySelector('[data-testid="skeleton"]')).toBeNull()
    expect(container.querySelector('svg')).not.toBeNull()
  })

  it('paints a cached diagram straight away, with no skeleton frame', () => {
    cacheDiagramSVG('graph TD; A-->B', '<svg id="cached"></svg>', documentStyle())

    renderDiagramNow('graph TD; A-->B')

    expect(container.querySelector('[data-testid="skeleton"]')).toBeNull()
    expect(container.innerHTML).toContain('id="cached"')
  })

  it('replaces the skeleton with the error state when the first render returns an error', async () => {
    diagram.render.mockResolvedValue({ error: 'invalid' })

    await renderDiagramView('broken')

    expect(container.querySelector('[data-testid="skeleton"]')).toBeNull()
    expect(container.innerHTML).toContain('data-has-preview=""')
    expect(container.innerHTML).toContain('Invalid diagram')
  })

  it('does not cache a diagram that failed to render, and keeps the last good one up', async () => {
    cacheDiagramSVG('good', '<svg id="good"></svg>', documentStyle())
    await renderDiagramView('good')

    diagram.render.mockResolvedValue({ error: 'invalid' })
    await renderDiagramView('broken')

    expect(peekDiagramSVG('broken')).toBeNull()
    expect(container.innerHTML).toContain('Invalid diagram')
    expect(container.innerHTML).toContain('data-has-preview="true"')
  })

  it('handles unexpected renderer rejections without losing the last good diagram', async () => {
    cacheDiagramSVG('good', '<svg id="good"></svg>', documentStyle())
    await renderDiagramView('good')

    diagram.render.mockRejectedValue(new Error('boom'))
    await renderDiagramView('broken')

    expect(peekDiagramSVG('broken')).toBeNull()
    expect(container.innerHTML).toContain('data-error="boom"')
    expect(container.innerHTML).toContain('data-has-preview="true"')
  })

  it('serves the cache again when the source changes back', async () => {
    cacheDiagramSVG('a', '<svg id="a"></svg>', documentStyle())
    cacheDiagramSVG('b', '<svg id="b"></svg>', documentStyle())

    await renderDiagramView('a')
    expect(container.innerHTML).toContain('id="a"')

    await renderDiagramView('b')
    expect(container.innerHTML).toContain('id="b"')
    expect(container.innerHTML).not.toContain('id="a"')

    expect(diagram.render).not.toHaveBeenCalled()
  })

  it('renders again under the new style key when the theme changes', async () => {
    const rootEl = document.documentElement
    rootEl.style.setProperty('--color-background', '#000000')
    cacheDiagramSVG('graph TD; A-->B', '<svg id="old-theme"></svg>', documentStyle())
    await renderDiagramView('graph TD; A-->B')
    expect(diagram.render).not.toHaveBeenCalled()

    let resolveRender!: (value: { svg: string }) => void
    diagram.render.mockReturnValueOnce(new Promise((resolve) => { resolveRender = resolve }))
    const next = useTheme.getState().name === 'dark' ? 'light' : 'dark'
    act(() => {
      rootEl.style.setProperty('--color-background', '#ffffff')
      useTheme.getState().setTheme(next)
    })

    expect(diagram.render).toHaveBeenCalledOnce()
    expect(container.innerHTML).toContain('id="old-theme"')

    await act(async () => {
      resolveRender({ svg: '<svg id="new-theme"></svg>' })
      await Promise.resolve()
    })
    expect(container.innerHTML).not.toContain('id="old-theme"')
    expect(peekDiagramSVG('graph TD; A-->B')?.styleKey).toBe(documentStyle())
  })

  it('does not paint a diagram cached under another theme on mount', async () => {
    document.documentElement.style.setProperty('--color-background', '#000000')
    cacheDiagramSVG('graph TD; A-->B', '<svg id="old-theme"></svg>', documentStyle())
    document.documentElement.style.setProperty('--color-background', '#ffffff')
    diagram.render.mockReturnValueOnce(new Promise(() => {}))

    renderDiagramNow('graph TD; A-->B')

    expect(container.innerHTML).not.toContain('id="old-theme"')
    expect(container.querySelector('[data-testid="skeleton"]')).not.toBeNull()
    expect(diagram.render).toHaveBeenCalledOnce()
  })
})
