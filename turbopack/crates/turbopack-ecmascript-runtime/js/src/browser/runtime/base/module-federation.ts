/// <reference path="./runtime-base.ts" />

// This source is only emitted in federation-enabled browser runtimes. Preserve
// ordinary chunk instrumentation and promise identity when loading by URL.
browserContextPrototype.L = function loadChunkOrExternalScript(
  this: TurbopackBrowserBaseContext<Module>,
  chunkEntry: ChunkUrlOrMerged,
  resolveOnLoad = false
) {
  if (!resolveOnLoad) return loadChunkByUrl.call(this, chunkEntry)
  if (typeof chunkEntry !== 'string') {
    return Promise.reject(
      new Error('External scripts cannot use merged chunk metadata')
    )
  }
  return BACKEND.loadChunkCached(
    SourceType.Parent,
    chunkEntry as ChunkUrl,
    true
  )
}
