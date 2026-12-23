// @vitest-environment jsdom
//
// Covers and photos on a paired TV: an <img> cannot send the device token, so
// protected artwork is fetched and shown from a blob URL, which has to be
// shared and given back.
import '@testing-library/jest-dom/vitest'
import { act, cleanup, render, screen } from '@testing-library/react'
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'
import { installAuthedImages, needsAuthedFetch, useAuthedImage } from './authedImage'

const page = vi.hoisted(() => ({ tv: true, token: 'T1' as string | null }))
vi.mock('./mode', () => ({ isTvMode: () => page.tv }))
vi.mock('./deviceAuth', () => ({ deviceToken: () => page.token }))

const COVER = 'https://api.example.test/api/media/images/album/7?w=300'
const POSTER = 'https://api.example.test/api/media/images/tmdb/a.jpg?w=300'

let network: ReturnType<typeof vi.fn<typeof fetch>>
let answer: (res: Response) => void
const live = new Set<string>()
let made = 0

function Cover({ src, alt = 'cover' }: { src: string | null; alt?: string }) {
  const url = useAuthedImage(src)
  return url ? <img src={url} alt={alt} /> : <span>no art</span>
}
const settle = async (res: Response) => {
  await act(async () => {
    answer(res)
    await new Promise((r) => setTimeout(r, 0))
  })
}

beforeEach(() => {
  page.tv = true
  page.token = 'T1'
  live.clear()
  network = vi.fn<typeof fetch>(() => new Promise((resolve) => (answer = resolve)))
  vi.stubGlobal('fetch', network)
  URL.createObjectURL = () => {
    const url = `blob:cover-${++made}`
    live.add(url)
    return url
  }
  URL.revokeObjectURL = (url) => void live.delete(url)
})
afterEach(() => {
  cleanup()
  vi.unstubAllGlobals()
})

it('only protected artwork on a paired TV needs the token', () => {
  expect(needsAuthedFetch(COVER)).toBe(true)
  expect(needsAuthedFetch('/api/media/images/photo/1')).toBe(true)
  expect(needsAuthedFetch(POSTER)).toBe(false)
  expect(needsAuthedFetch(null)).toBe(false)
  page.token = null
  expect(needsAuthedFetch(COVER)).toBe(false)
  page.token = 'T1'
  page.tv = false
  expect(needsAuthedFetch(COVER)).toBe(false)
})

describe('useAuthedImage', () => {
  it('uses the address as it is for everything else, with no request', () => {
    const { rerender } = render(<Cover src={POSTER} />)
    expect(screen.getByRole('img')).toHaveAttribute('src', POSTER)
    rerender(<Cover src={null} />)
    expect(screen.getByText('no art')).toBeInTheDocument()
    page.tv = false
    rerender(<Cover src={COVER} />)
    expect(screen.getByRole('img')).toHaveAttribute('src', COVER)
    expect(network).not.toHaveBeenCalled()
  })

  it('shows the cover once loaded, fetches it once for two places, and frees it after the last', async () => {
    const both = (a: boolean, b: boolean) => (
      <>
        {a && <Cover src={COVER} alt="shelf" />}
        {b && <Cover src={COVER} alt="player" />}
      </>
    )
    const { rerender } = render(both(true, true))
    expect(screen.getAllByText('no art')).toHaveLength(2)
    await settle(new Response('img'))
    expect(network).toHaveBeenCalledTimes(1)
    expect(screen.getByAltText('shelf')).toHaveAttribute('src', screen.getByAltText('player').getAttribute('src')!)
    rerender(both(false, true))
    expect(live.size).toBe(1)
    rerender(both(false, false))
    expect(live.size).toBe(0)
  })

  it('a cover that left the screen while loading is not kept', async () => {
    const { unmount } = render(<Cover src={COVER} />)
    unmount()
    await settle(new Response('img'))
    expect(live.size).toBe(0)
  })

  it('a refused cover shows none, and is asked for again next time', async () => {
    const first = render(<Cover src={COVER} />)
    await settle(new Response('', { status: 404 }))
    expect(screen.getByText('no art')).toBeInTheDocument()
    first.unmount()
    render(<Cover src={COVER} />)
    expect(network).toHaveBeenCalledTimes(2)
    await settle(new Response('img'))
    expect(screen.getByRole('img')).toBeInTheDocument()
  })

  it('never shows the last title’s cover for the next one', async () => {
    const { rerender } = render(<Cover src={COVER} />)
    await settle(new Response('img'))
    rerender(<Cover src={COVER.replace('/7', '/8')} />)
    expect(screen.queryByRole('img')).toBeNull()
    await settle(new Response('img'))
    expect(screen.getByRole('img')).toBeInTheDocument()
    expect(live.size).toBe(1)
  })
})

describe('every <img> in the document', () => {
  const THUMB = '/api/media/youtube/videos/9/thumb'
  const flush = () => act(async () => void (await new Promise((r) => setTimeout(r, 0))))
  const png = () => ({ ok: true, blob: () => Promise.resolve({}) }) as unknown as Response

  it('covers each protected route in the contract and nothing public', () => {
    for (const url of [THUMB, '/api/media/youtube/channel-art?channel=PBS', '/api/media/photos/4/file', '/api/media/images/audiobook/2?w=200'])
      expect(needsAuthedFetch(url), url).toBe(true)
    expect(needsAuthedFetch('/api/media/youtube/videos')).toBe(false)
  })

  it('gives a protected <img> its picture by authenticated fetch, whoever rendered it', async () => {
    network.mockImplementation(() => Promise.resolve(png()))
    installAuthedImages()
    installAuthedImages() // once
    document.body.insertAdjacentHTML('beforeend', `<div id="yt"><img id="t" src="${THUMB}" alt=""><img id="p" src="${POSTER}" alt=""></div>`)
    await flush()
    await flush()
    const thumb = document.getElementById('t') as HTMLImageElement
    expect(thumb.getAttribute('src')).toMatch(/^blob:/)
    expect(document.getElementById('p')!.getAttribute('src')).toBe(POSTER)
    expect(network).toHaveBeenCalledTimes(1)
    expect(String(network.mock.calls[0][0])).toBe(THUMB)

    // A second <img> for the same picture reuses it.
    document.getElementById('yt')!.insertAdjacentHTML('beforeend', `<img id="t2" src="${THUMB}" alt="">`)
    await flush()
    await flush()
    expect(document.getElementById('t2')!.getAttribute('src')).toBe(thumb.getAttribute('src'))
    expect(network).toHaveBeenCalledTimes(1)

    // The element is given another picture later (React re-rendering it).
    thumb.setAttribute('src', '/api/media/youtube/videos/10/thumb')
    await flush()
    await flush()
    expect(thumb.getAttribute('src')).toMatch(/^blob:/)
    expect(network).toHaveBeenCalledTimes(2)
    document.getElementById('yt')!.remove()
  })

  it('falls back to the plain URL when the picture cannot be fetched, without asking in a loop', async () => {
    network.mockImplementation(() => Promise.resolve({ ok: false, status: 404 } as Response))
    installAuthedImages()
    document.body.insertAdjacentHTML('beforeend', `<img id="gone" src="/api/media/photos/5/file" alt="">`)
    await flush()
    await flush()
    await flush()
    expect(document.getElementById('gone')!.getAttribute('src')).toBe('/api/media/photos/5/file')
    expect(network).toHaveBeenCalledTimes(1)
    document.getElementById('gone')!.remove()
  })

  it('leaves images alone without a device token', async () => {
    page.token = null
    installAuthedImages()
    document.body.insertAdjacentHTML('beforeend', `<img id="plain" src="${THUMB}" alt="">`)
    await flush()
    expect(document.getElementById('plain')!.getAttribute('src')).toBe(THUMB)
    expect(network).not.toHaveBeenCalled()
    document.getElementById('plain')!.remove()
  })
})
