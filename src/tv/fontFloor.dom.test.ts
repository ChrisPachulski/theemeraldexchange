// @vitest-environment jsdom
import { afterEach, expect, it, vi } from 'vitest'
import { installFontFloor } from './fontFloor'

afterEach(() => vi.restoreAllMocks())

it('floors a stylesheet that arrives long after its <link> was added', () => {
  vi.useFakeTimers()
  const sheets: CSSStyleSheet[] = []
  vi.spyOn(document, 'styleSheets', 'get').mockImplementation(() => sheets as unknown as StyleSheetList)
  installFontFloor()
  const link = document.createElement('link')
  document.head.append(link)
  vi.advanceTimersByTime(3_000)

  const style = document.createElement('style')
  style.textContent = '.year { font-size: 0.625rem }'
  document.body.append(style)
  sheets.push(style.sheet!)
  link.dispatchEvent(new Event('load')) // does not bubble
  expect((style.sheet!.cssRules[0] as CSSStyleRule).style.fontSize).toBe('1rem')
  vi.useRealTimers()
})
