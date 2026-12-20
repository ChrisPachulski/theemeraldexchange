// @vitest-environment jsdom
import { expect, it } from 'vitest'
import { fireEvent, render } from '@testing-library/react'
import { PosterArtwork } from './PosterArtwork'

it('keeps one accessible title and retries when the poster source changes', () => {
  const card = (src: string) => (
    <button>
      <PosterArtwork image={{ src }} title="Harbor Lights" fallbackClass="fallback" />
      Harbor Lights
    </button>
  )
  const view = render(card('/bad.jpg'))
  fireEvent.error(view.container.querySelector('img')!)
  expect(view.container.querySelector('.fallback')?.textContent).toBe('Harbor Lights')
  expect(view.getByRole('button', { name: 'Harbor Lights' })).toBeTruthy()
  view.rerender(card('/corrected.jpg'))
  expect(view.container.querySelector('.fallback')).toBeNull()
  expect(view.container.querySelector('img')?.getAttribute('src')).toBe('/corrected.jpg')
  view.unmount()
})
