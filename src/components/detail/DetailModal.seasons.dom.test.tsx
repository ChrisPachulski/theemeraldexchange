// @vitest-environment jsdom
import { cleanup, fireEvent, render, screen } from '@testing-library/react'
import { afterEach, beforeEach, expect, it, vi } from 'vitest'
import { DetailModal, type SeasonRow } from './DetailModal'

vi.mock('./PersonDialog', () => ({ PersonDialog: () => null }))

const seasons: SeasonRow[] = Array.from({ length: 14 }, (_, i) => ({
  seasonNumber: i + 1, monitored: true, episodeCount: 10, totalEpisodeCount: 10, episodeFileCount: 10,
  watchedCount: i < 7 ? 10 : i === 7 ? 2 : 0,
}))

beforeEach(() => {
  HTMLDialogElement.prototype.showModal = function () { this.open = true }
  HTMLDialogElement.prototype.close = function () { this.open = false }
  vi.stubGlobal('requestAnimationFrame', (run: FrameRequestCallback) => { run(0); return 0 })
  // jsdom has no layout: a 360px row of 144px tabs.
  vi.spyOn(Element.prototype, 'getBoundingClientRect').mockImplementation(function (this: Element) {
    const at = this.getAttribute('role') === 'tab' ? [...this.parentElement!.children].indexOf(this) : -1
    return (at < 0 ? { left: 0, width: 360 } : { left: at * 144, width: 136 }) as DOMRect
  })
})
afterEach(() => { cleanup(); vi.restoreAllMocks(); vi.unstubAllGlobals() })

const show = () => render(
  <DetailModal open onClose={() => {}} title="Long Show" kind="TV Show" metaStrip={[]} meta={[]}
    inLibrary canRemove={false} seasons={seasons} defaultSeason={8} />,
)

it('writes the open season’s unwatched count once', () => {
  show()
  expect(screen.getByText(/8 unwatched/)).toBeTruthy()
  expect(screen.queryByLabelText('8 unwatched')).toBeNull()
  fireEvent.click(screen.getByRole('tab', { name: /Season 9/ }))
  expect(screen.getByLabelText('8 unwatched')).toBeTruthy()
})

it('scrolls the row to the season it opens on, and leaves it alone after a pick', () => {
  show()
  const rail = screen.getByRole('tablist', { name: 'Seasons' })
  expect(screen.getByRole('tab', { name: /Season 8/ }).getAttribute('aria-selected')).toBe('true')
  expect(rail.scrollLeft).toBe(7 * 144 + 68 - 180)
  fireEvent.click(screen.getByRole('tab', { name: /Season 9/ }))
  expect(rail.scrollLeft).toBe(7 * 144 + 68 - 180)
})
