// @vitest-environment jsdom
//
// The remote controller against a laid-out page. jsdom has no layout, so
// every element takes its box from a data-box="left,top,width,height"
// attribute; an element without one has no box and is not on screen.
import { afterEach, beforeAll, beforeEach, describe, expect, it, vi } from 'vitest'

const answer: Array<(r: Response) => void> = []

function place(html: string) {
  document.body.innerHTML = html
}
const el = (id: string) => document.getElementById(id) as HTMLElement
const active = () => (document.activeElement as HTMLElement | null)?.id || document.activeElement?.tagName
function key(k: string, extra: KeyboardEventInit = {}) {
  const e = new KeyboardEvent('keydown', { key: k, bubbles: true, cancelable: true, ...extra })
  ;(document.activeElement ?? document.body).dispatchEvent(e)
  return e
}
const tick = (ms: number) => vi.advanceTimersByTimeAsync(ms)

// One controller for the file, as in the app (it is installed once and
// listens on document). Each test starts on a screen of its own.
let screen = 0
let clock = Date.now()

beforeAll(async () => {
  window.fetch = ((input: RequestInfo | URL) =>
    String(input).includes('/api/') ? new Promise<Response>((resolve) => answer.push(resolve)) : Promise.resolve(new Response(''))) as typeof fetch
  HTMLElement.prototype.getBoundingClientRect = function (this: HTMLElement) {
    // Our own keyboard and option list lay themselves out; give them a box.
    const fallback = this.closest('[data-tv-layer]') ? '10,10,100,40' : '0,0,0,0'
    const [left, top, width, height] = (this.getAttribute('data-box') ?? fallback).split(',').map(Number)
    return { left, top, width, height, right: left + width, bottom: top + height, x: left, y: top, toJSON: () => ({}) } as DOMRect
  }
  HTMLElement.prototype.scrollIntoView = () => undefined
  window.history.replaceState(null, '', '#/home')
  const remote = await import('./remote')
  remote.installRemote()
})

beforeEach(() => {
  vi.useFakeTimers({ toFake: ['setTimeout', 'clearTimeout', 'Date'] })
  // The clock only runs forward, well clear of the last test's answers.
  clock += 120_000
  vi.setSystemTime(clock)
})

afterEach(async () => {
  for (const done of answer.splice(0)) done(new Response('{}'))
  await vi.advanceTimersByTimeAsync(1000)
  clock = Date.now()
  vi.useRealTimers()
  document.body.innerHTML = ''
})

/** Show a screen: its markup, then the navigation that leads to it. */
async function open(html: string) {
  place(html)
  window.location.hash = `#/screen${++screen}`
  // Deliver the browser's queued navigation once, before early viewer input.
  await tick(0)
}
const HOME = `
  <nav><a id="brand" href="#/home" data-box="40,20,200,40">Brand</a><button id="search" data-box="250,20,120,40">Search</button></nav>
  <main>
    <section aria-label="Continue watching">
      <button id="a" data-box="40,200,200,120">Severance</button>
      <button id="b" data-box="260,200,200,120">Andor</button>
    </section>
    <section aria-label="Movies">
      <button id="c" data-box="40,400,200,120">Heat</button>
    </section>
  </main>`

describe('the opening highlight', () => {
  it('waits on a neutral place while an answer is outstanding; OK does nothing there', async () => {
    await open(`<main><button id="search" style="position:fixed" data-box="400,20,120,40">Search</button></main>`)
    const clicked = vi.fn()
    el('search').addEventListener('click', clicked)
    void window.fetch('/api/media/watch')
    await tick(1000)
    expect(active()).toBe('BODY')
    const e = key('Enter')
    expect(e.defaultPrevented).toBe(true)
    expect(clicked).not.toHaveBeenCalled()

    // The shelf arrives with its answer; the highlight is placed on it, once.
    el('search').insertAdjacentHTML('afterend', `<button id="card" data-box="40,200,200,120">Severance</button>`)
    answer.shift()?.(new Response('{}'))
    await tick(600)
    expect(active()).toBe('card')
  })

  it('OK in the very first moment, before the wait has begun, highlights nothing', async () => {
    await open(HOME)
    key('Enter')
    expect(active()).toBe('BODY')
  })

  it('is not shown on a field the new screen focuses itself before the wait has begun', async () => {
    await open(HOME)
    el('b').focus()
    expect(active()).toBe('BODY')
    await tick(600)
    expect(active()).toBe('a')
  })

  it('never moves once it is shown, whatever renders later', async () => {
    await open(HOME)
    
    await tick(600)
    expect(active()).toBe('a')
    document.querySelector('main')!.insertAdjacentHTML('afterbegin', `<button id="late" data-tv-autofocus data-box="40,100,200,60">Late</button>`)
    await tick(4000)
    expect(active()).toBe('a')
  })

  it('waits for a row that says it is loading, though nothing is in flight', async () => {
    await open(`<main><p id="wait" class="home-shelf__notice" role="status">Loading Continue watching…</p>
      <button id="guide" data-box="900,500,200,40">Channel guide</button></main>`)
    await tick(2200)
    expect(active()).toBe('BODY')
    el('wait').outerHTML = '<button id="card" data-box="40,200,200,120">Severance</button>'
    await tick(400)
    expect(active()).toBe('card')
  })

  it('gives a late lazy shelf time to fetch its first catalog before falling back', async () => {
    await open(`<main><p id="wait" class="home-shelf__notice" role="status">Loading library…</p>
      <button id="search" style="position:fixed" data-box="300,20,100,40">Search</button></main>`)
    await tick(2200)
    // A catalog without media-core has no Continue watching loading row.
    el('wait').remove()
    void window.fetch('/api/radarr/api/v3/movie')
    await tick(800)
    expect(active()).toBe('BODY')
    el('search').insertAdjacentHTML('beforebegin', '<button id="card" data-box="40,200,200,120">Arrival</button>')
    answer.shift()?.(new Response('[]'))
    await tick(600)
    expect(active()).toBe('card')
  })

  it('starts a new wait when pairing becomes Home without a route change', async () => {
    await open('<main class="tv-pair"><button id="pair" data-box="40,200,200,60">New code</button></main>')
    await tick(600)
    expect(active()).toBe('pair')
    place(`<main><p id="wait" class="home-shelf__notice" role="status">Loading library…</p>
      <button id="search" data-box="300,20,100,40">Search</button></main>`)
    await tick(600)
    expect(active()).toBe('BODY')
    expect(key('Enter').defaultPrevented).toBe(true)
    el('wait').outerHTML = '<button id="card" data-box="40,20,200,120">Severance</button>'
    await tick(400)
    expect(active()).toBe('card')
  })

  it('falls back to Retry on a failed shelf, and to navigation on an empty one', async () => {
    for (const failed of [true, false]) {
      await open(`<main><p id="wait" class="home-shelf__notice" role="status">Loading…</p>
        <button id="search" style="position:fixed" data-box="300,20,100,40">Search</button></main>`)
      await tick(600)
      el('wait').outerHTML = failed
        ? '<p class="home-shelf__notice" role="alert"><button id="retry" data-box="40,200,200,60">Retry</button></p>'
        : '<p>Nothing to jump back into yet</p>'
      await tick(1800)
      expect(active()).toBe(failed ? 'retry' : 'search')
    }
  })

  it.each(['arrow', 'pointer'])('a viewer’s early %s choice survives late shelves', async (input) => {
    await open(`<main><p id="wait" class="home-shelf__notice" role="status">Loading…</p>
      <button id="search" data-box="300,20,100,40">Search</button></main>`)
    if (input === 'arrow') key('ArrowDown')
    else {
      el('search').dispatchEvent(new MouseEvent('mousedown', { bubbles: true }))
      el('search').focus()
    }
    expect(active()).toBe('search')
    el('wait').outerHTML = '<button id="card" data-tv-autofocus data-box="40,20,200,120">Severance</button>'
    await tick(5500)
    expect(active()).toBe('search')
  })

  it('settles on what is there after the bounded wait, then stays', async () => {
    await open(`<main><button id="search" style="position:fixed" data-box="400,20,120,40">Search</button></main>`)
    
    void window.fetch('/api/media/watch') // never answers
    await tick(1200)
    expect(active()).toBe('BODY')
    await tick(1000)
    expect(active()).toBe('search')
    el('search').insertAdjacentHTML('afterend', `<button id="card" data-box="40,200,200,120">Severance</button>`)
    await tick(2000)
    expect(active()).toBe('search')
  })

  it('an arrow press takes over at once', async () => {
    await open(HOME)
    
    void window.fetch('/api/media/watch')
    await tick(300)
    expect(active()).toBe('BODY')
    key('ArrowDown')
    expect(active()).toBe('a')
    answer.shift()?.(new Response('{}'))
    await tick(1000)
    expect(active()).toBe('a')
  })

  it('takes over when the highlighted control goes away', async () => {
    await open(HOME)
    
    await tick(600)
    el('a').remove()
    await tick(600)
    expect(active()).toBe('b')
  })

  it('a new screen: the pressed button gives up the highlight, the new content gets it once ready', async () => {
    await open(HOME)
    
    await tick(600)
    key('ArrowUp')
    expect(active()).toBe('brand')
    window.location.hash = '#/search'
    window.dispatchEvent(new HashChangeEvent('hashchange'))
    await Promise.resolve()
    expect(active()).toBe('BODY')
    document.querySelector('main')!.innerHTML = `<input id="q" type="search" data-tv-autofocus data-box="40,200,600,60">`
    await tick(600)
    expect(active()).toBe('q')
    // A text field only holds the highlight: no platform keyboard yet.
    expect((el('q') as HTMLInputElement).readOnly).toBe(true)
  })
})

describe('arrows', () => {
  beforeEach(async () => {
    await open(HOME)
    
    await tick(600)
  })

  it('move along a row and between rows', () => {
    key('ArrowRight')
    expect(active()).toBe('b')
    key('ArrowRight') // nothing further right
    expect(active()).toBe('b')
    key('ArrowLeft')
    expect(active()).toBe('a')
    key('ArrowDown')
    expect(active()).toBe('c')
    key('ArrowUp')
    expect(active()).toBe('a')
    key('ArrowUp')
    expect(active()).toBe('brand')
    key('ArrowRight')
    expect(active()).toBe('search')
  })

  it('stop at the end of a short shelf, except for its own button', async () => {
    await open(`<main>
      <section aria-label="Continue watching"><div class="trending__row">
        <button id="a" data-box="40,200,200,120">Severance</button><button id="b" data-box="260,200,200,120">Dune</button></div></section>
      <section aria-label="On now"><button id="guide" data-box="900,350,200,40">Channel guide</button><div class="trending__row">
        <button id="c" data-box="40,400,200,120">News</button><button id="d" data-box="260,400,200,120">Sport</button><button id="e" data-box="480,400,200,120">Film</button></div></section>
    </main>`)
    await tick(600)
    key('ArrowRight')
    expect(active()).toBe('b')
    key('ArrowRight')
    await tick(200)
    expect(active()).toBe('b')
    key('ArrowDown')
    key('ArrowRight')
    expect(active()).toBe('e')
    key('ArrowRight')
    expect(active()).toBe('guide')
  })

  it('ignore keys with modifiers and keys a remote does not have', () => {
    key('ArrowRight', { ctrlKey: true })
    expect(active()).toBe('a')
    expect(key('q').defaultPrevented).toBe(false)
  })

  it('reach a control drawn inside another control, and come back', () => {
    document.querySelector('main')!.innerHTML = `
      <button id="card" data-box="40,200,300,200">Watch</button>
      <button id="star" data-box="290,210,40,40">Favorite</button>
      <button id="guide" data-box="60,340,100,40">Guide</button>
      <button id="next" data-box="360,200,300,200">Watch next</button>`
    el('card').focus()
    key('ArrowRight')
    expect(active()).toBe('next')
    key('ArrowLeft')
    expect(active()).toBe('card')
    key('ArrowUp')
    expect(active()).toBe('star')
    key('ArrowDown')
    expect(active()).toBe('card')
    key('ArrowDown')
    expect(active()).toBe('guide')
    key('ArrowUp')
    expect(active()).toBe('card')
  })
})

describe('OK', () => {
  beforeEach(async () => {
    await open(`<main>
      <input id="box" type="checkbox" data-box="40,200,40,40">
      <input id="name" type="text" data-box="40,300,400,60">
      <select id="pick" data-box="40,400,400,60"><option>One</option><option>Two</option></select>
      <button id="go" data-box="40,500,200,60">Go</button>
    </main>`)
    
    await tick(600)
  })

  it('ticks a checkbox, which does not click on Enter by itself', () => {
    expect(active()).toBe('box')
    key('Enter')
    expect((el('box') as HTMLInputElement).checked).toBe(true)
  })

  it('opens our keyboard on a text field and our list on a select', async () => {
    key('ArrowDown')
    expect(active()).toBe('name')
    expect(key('Enter').defaultPrevented).toBe(true)
    expect(document.querySelectorAll('[data-tv-layer]').length).toBe(1)
    // Back closes the keyboard and nothing else.
    expect(key('Escape').defaultPrevented).toBe(true)
    await tick(300)
    expect(document.querySelectorAll('[data-tv-layer]').length).toBe(0)
    el('pick').focus()
    key('Enter')
    expect(document.querySelectorAll('[data-tv-layer]').length).toBe(1)
  })

  it('leaves a button to the browser', () => {
    el('go').focus()
    expect(key('Enter').defaultPrevented).toBe(false)
  })
})

describe('sheets', () => {
  it('hold focus on the sheet itself until its content is in, then on its primary action', async () => {
    await open(HOME)
    
    await tick(600)
    const played = vi.fn()
    document.body.insertAdjacentHTML(
      'beforeend',
      `<div id="sheet" role="dialog" aria-label="Heat" data-box="100,100,800,600">
         <button id="close" aria-label="Close" data-box="820,110,40,40">x</button>
         <a id="link" href="#x" data-box="140,300,200,40">Trailer</a>
       </div>`,
    )
    void window.fetch('/api/media/movies')
    el('close').focus() // what the dialog's own focus management does
    await tick(400)
    expect(active()).toBe('sheet')
    // OK on the sheet's own box does nothing (no backdrop click, no link).
    const clicked = vi.fn()
    el('sheet').addEventListener('click', clicked)
    expect(key('Enter').defaultPrevented).toBe(true)
    expect(clicked).not.toHaveBeenCalled()

    el('link').insertAdjacentHTML('beforebegin', `<button id="play" class="detail__btn--primary" data-box="140,240,200,40">Play</button>`)
    el('play').addEventListener('click', played)
    answer.shift()?.(new Response('{}'))
    await tick(700)
    expect(active()).toBe('play')
    expect(played).not.toHaveBeenCalled()
    // Arrows stay inside the sheet.
    key('ArrowDown')
    expect(active()).toBe('link')
    key('ArrowDown')
    expect(active()).toBe('link')
  })

  it('keep what the sheet chose to focus when there is no primary action (Cancel in a confirm)', async () => {
    await open(HOME)
    
    await tick(600)
    document.body.insertAdjacentHTML(
      'beforeend',
      `<div id="confirm" role="dialog" aria-label="Delete?" data-box="300,300,600,200">
         <button id="yes" data-box="320,420,120,40">Delete</button>
         <button id="no" data-box="460,420,120,40">Cancel</button>
       </div>`,
    )
    el('no').focus()
    await tick(700)
    expect(active()).toBe('no')
  })

  it('Back closes the top sheet with Escape and is handled', async () => {
    await open(HOME)
    
    await tick(600)
    document.body.insertAdjacentHTML('beforeend', `<div id="sheet" role="dialog" aria-label="Heat" data-box="100,100,800,600"><button id="ok" data-box="140,240,200,40">OK</button></div>`)
    await tick(700)
    const escaped = vi.fn()
    el('sheet').addEventListener('keydown', (e) => e.key === 'Escape' && escaped())
    const e = key('GoBack', { keyCode: 10009 } as KeyboardEventInit)
    expect(e.defaultPrevented).toBe(true)
    expect(escaped).toHaveBeenCalledTimes(1)
  })

  it('closing one of two steps the history back once, however often the page changes before it lands', async () => {
    await open('<main><button id="x" data-box="40,200,200,120">Film</button></main>')
    await tick(600)
    const sheet = (id: string) => `<div role="dialog" id="${id}" aria-label="${id}" data-box="0,0,900,700"><button data-box="40,40,100,40">${id}</button></div>`
    document.body.insertAdjacentHTML('beforeend', sheet('film'))
    await tick(600)
    document.body.insertAdjacentHTML('beforeend', sheet('loading'))
    await tick(600)
    const under = { ...(window.history.state as object), tvOverlay: 1 }
    const go = vi.spyOn(window.history, 'go').mockImplementation(() => undefined)
    el('loading').remove()
    await tick(200)
    document.body.insertAdjacentHTML('beforeend', '<p>something else renders</p>')
    await tick(200)
    expect(go.mock.calls).toEqual([[-1]])
    window.history.replaceState(under, '')
    window.dispatchEvent(new PopStateEvent('popstate', { state: under }))
    await tick(200)
    expect(go).toHaveBeenCalledTimes(1)
    expect(el('film')).not.toBeNull()
    go.mockRestore()
  })

  it('Back first offers anything in flight the chance to cancel, then a drill-down its parent', async () => {
    await open(HOME + `<button id="up" data-tv-back data-box="40,150,100,40">Artists</button>`)
    
    await tick(600)
    const up = vi.fn()
    el('up').addEventListener('click', up)
    const cancel = (ev: Event) => ev.preventDefault()
    window.addEventListener('eex:tv-cancel', cancel)
    expect(key('Escape').defaultPrevented).toBe(true)
    expect(up).not.toHaveBeenCalled()
    window.removeEventListener('eex:tv-cancel', cancel)
    expect(key('Escape').defaultPrevented).toBe(true)
    expect(up).toHaveBeenCalledTimes(1)
  })
})

describe('player', () => {
  it('opens on the picture: OK is play/pause, media keys work, channel keys surf', async () => {
    await open(HOME)
    
    await tick(600)
    document.body.insertAdjacentHTML(
      'beforeend',
      `<div id="player" class="iptv-player-modal" role="dialog" aria-label="Heat" data-box="0,0,1920,1080">
         <button id="x" class="iptv-player-modal__close" aria-label="Close" data-box="1800,20,60,60">x</button>
         <video id="v" data-box="0,0,1920,1080"></video>
         <div class="media-controls"><button id="pp" class="media-controls__button--primary" data-box="900,980,80,80">Play</button></div>
       </div>`,
    )
    const toggled = vi.fn()
    el('pp').addEventListener('click', toggled)
    await tick(400)
    expect(active()).toBe('player')
    expect(document.documentElement.classList.contains('tv-playing')).toBe(true)
    expect(key('Enter').defaultPrevented).toBe(true)
    expect(toggled).toHaveBeenCalledTimes(1)
    key('MediaPlayPause')
    expect(toggled).toHaveBeenCalledTimes(2)
    const surfed: number[] = []
    window.addEventListener('eex:tv-channel', (e) => surfed.push((e as CustomEvent<number>).detail))
    key('PageUp')
    key('PageDown')
    expect(surfed).toEqual([1, -1])
    // Down from the picture goes to the controls.
    key('ArrowDown')
    expect(active()).toBe('pp')
  })
})

describe('pinned chrome and the page under it', () => {
  const pinned = 'style="position:fixed"'
  const PAGE = `<main>
    <button id="film" data-box="1268,575,568,238">Glass Meridian</button>
    <button id="under" data-box="1560,30,90,60">Scrolled under the top band</button>
    <button id="letter" ${pinned} data-box="1864,634,28,22">T</button>
    <button id="account" ${pinned} data-box="1665,27,206,32">Account</button>
    <button id="users" ${pinned} data-box="1434,27,114,62">Users</button></main>`

  it('Left from the letter index is the film beside it, not chrome in another band', async () => {
    await open(PAGE)
    await tick(600)
    el('letter').focus()
    key('ArrowLeft')
    expect(active()).toBe('film')
  })

  it('Left from the account control is the next section button, whatever scrolled underneath', async () => {
    await open(PAGE)
    await tick(600)
    el('account').focus()
    key('ArrowLeft')
    expect(active()).toBe('users')
  })
})

describe('a real keyboard, or the one in a phone remote app', () => {
  const FIELD = `<main><input id="q" type="text" aria-label="Search" data-box="84,204,1752,92"></main>`

  it('makes the highlighted field editable, so the letter lands in it', async () => {
    await open(FIELD)
    await tick(600)
    expect(active()).toBe('q')
    expect((el('q') as HTMLInputElement).readOnly).toBe(true)
    const e = key('h')
    expect((el('q') as HTMLInputElement).readOnly).toBe(false)
    expect(e.defaultPrevented).toBe(false)
  })

  it('types into the on-screen keyboard; Backspace deletes and Enter is Done', async () => {
    await open(FIELD)
    await tick(600)
    key('Enter')
    for (const ch of ['h', 'a', 'x']) key(ch)
    key('Backspace')
    expect((el('q') as HTMLInputElement).value).toBe('ha')
    expect(document.querySelector('[data-tv-layer]')).not.toBeNull()
    expect(document.activeElement?.textContent).toBe('Done')
  })
})
