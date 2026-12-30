import { installKatexRenderCache } from './mathRenderCache';

let installed = false;

/** Install renderer memoization once on the singleton library objects.
 *
 *  `@blocknote/diagram-block` 0.59+ renders via Pele (pure SVG, themed through
 *  CSS custom properties and cached directly in `CachedDiagramPreview`), so
 *  only KaTeX still needs global patching here. Idempotent — a second call is
 *  a no-op, so the wrap cannot stack. */
export function installRenderCaches(): void {
  if (installed) return;
  installed = true;
  installKatexRenderCache();
}
