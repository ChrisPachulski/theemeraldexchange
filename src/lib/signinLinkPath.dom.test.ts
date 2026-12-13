// @vitest-environment jsdom
import { afterEach, describe, expect, it } from 'vitest'
import { consumeSigninLinkPath } from './signinLinkPath'

afterEach(() => window.history.replaceState(null, '', '/'))

describe('consumeSigninLinkPath', () => {
  it('recognises a sign-in address and scrubs it from the URL', () => {
    for (const path of ['/tv/ABCDE-FGHJK', '/tv/abcdefghjk/', '/TV/ABCDE-FGHJK?x=1#y']) {
      window.history.replaceState(null, '', path)
      expect(consumeSigninLinkPath()).toBe(true)
      expect(window.location.pathname + window.location.search + window.location.hash).toBe('/')
    }
  })

  it('leaves every other path alone', () => {
    for (const path of ['/', '/tv', '/tv/', '/tv/a/b', '/#/tv', '/privacy']) {
      window.history.replaceState(null, '', path)
      expect(consumeSigninLinkPath()).toBe(false)
      expect(window.location.pathname + window.location.hash).toBe(path)
    }
  })
})
