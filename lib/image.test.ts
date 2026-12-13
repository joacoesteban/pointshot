import { afterEach, describe, expect, it, vi } from 'vitest'
import { CaptureError } from './errors'
import { Img } from './image'

const PNG =
  'data:image/png;base64,iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNkYAAAAAYAAjCB0C8AAAAASUVORK5CYII='

afterEach(() => {
  vi.unstubAllGlobals()
})

describe('Img.urlToBlob', () => {
  it('decodes data URLs directly without fetching', async () => {
    const fetched = vi.fn()
    vi.stubGlobal('fetch', fetched)
    const blob = await Img.urlToBlob(PNG)
    expect(blob.isOk()).toBe(true)
    expect(blob._unsafeUnwrap().type).toBe('image/png')
    expect(fetched).not.toHaveBeenCalled()
  })

  it('fetches non-data URLs such as custom protocol shots', async () => {
    const body = new Blob([new Uint8Array([1, 2, 3])], { type: 'image/webp' })
    const fetched = vi.fn().mockResolvedValue(new Response(body, { status: 200 }))
    vi.stubGlobal('fetch', fetched)
    const blob = await Img.urlToBlob('shot://localhost/thumb/abc')
    expect(fetched).toHaveBeenCalledWith('shot://localhost/thumb/abc')
    expect(blob.isOk()).toBe(true)
    expect(blob._unsafeUnwrap().size).toBe(3)
  })

  it('returns CaptureError when fetching a shot URL fails', async () => {
    vi.stubGlobal(
      'fetch',
      vi.fn().mockResolvedValue(new Response(null, { status: 404 })),
    )
    const blob = await Img.urlToBlob('shot://localhost/full/missing')
    expect(blob.isErr()).toBe(true)
    expect(blob._unsafeUnwrapErr()).toBeInstanceOf(CaptureError)
  })
})
