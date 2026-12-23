// TV layers: the two overlays the remote needs that a pointer UI does not —
// an on-screen keyboard for text fields and an option list for <select>.
// Plain DOM (no React) so they work over any field in any screen, inside a
// native <dialog>'s top layer or a fullscreen player alike.

export type TvLayer = HTMLElement & { tvClose?: () => void; tvAnchor?: HTMLElement; tvType?: (key: string) => void }

const LAYER_ATTR = 'data-tv-layer'

function setValue(el: HTMLInputElement | HTMLTextAreaElement | HTMLSelectElement, value: string) {
  const proto =
    el instanceof HTMLSelectElement
      ? HTMLSelectElement.prototype
      : el instanceof HTMLTextAreaElement
        ? HTMLTextAreaElement.prototype
        : HTMLInputElement.prototype
  // React tracks the value through the prototype setter; going through it and
  // dispatching the event the field's onChange listens to keeps a controlled
  // field in step.
  const setter = Object.getOwnPropertyDescriptor(proto, 'value')?.set
  if (setter) setter.call(el, value)
  else el.value = value
  el.dispatchEvent(new Event(el instanceof HTMLSelectElement ? 'change' : 'input', { bubbles: true }))
  if (!(el instanceof HTMLSelectElement)) el.dispatchEvent(new Event('change', { bubbles: true }))
}

/** Where a layer must live to be visible and focusable above `anchor`. */
function hostFor(anchor: Element): Element {
  return anchor.closest('dialog[open]') ?? document.fullscreenElement ?? document.body
}

function make(tag: string, className: string, text?: string): HTMLElement {
  const el = document.createElement(tag)
  el.className = className
  if (text !== undefined) el.textContent = text
  return el
}

function mount(anchor: HTMLElement, label: string, className: string): TvLayer {
  const layer = make('div', `tv-layer ${className}`) as TvLayer
  layer.setAttribute(LAYER_ATTR, '')
  layer.setAttribute('role', 'dialog')
  layer.setAttribute('aria-modal', 'true')
  layer.setAttribute('aria-label', label)
  layer.tabIndex = -1
  layer.tvAnchor = anchor
  layer.tvClose = () => {
    layer.remove()
    if (anchor.isConnected) anchor.focus()
  }
  hostFor(anchor).appendChild(layer)
  return layer
}

function fieldLabel(el: HTMLElement): string {
  const own = el.getAttribute('aria-label') || (el as HTMLInputElement).placeholder
  if (own) return own
  const wrap = el.closest('label')
  const first = wrap?.querySelector('span')?.textContent ?? wrap?.firstChild?.textContent
  return (first ?? '').trim() || 'Choose'
}

export function openPicker(select: HTMLSelectElement): TvLayer {
  const layer = mount(select, fieldLabel(select), 'tv-picker')
  const panel = make('div', 'tv-picker__panel')
  panel.appendChild(make('p', 'tv-picker__title', fieldLabel(select)))
  const list = make('div', 'tv-picker__list')
  Array.from(select.options).forEach((option) => {
    if (option.disabled) return
    const button = make('button', 'tv-picker__option', option.textContent ?? option.value) as HTMLButtonElement
    button.type = 'button'
    if (option.selected) {
      button.setAttribute('aria-current', 'true')
      button.setAttribute('data-tv-autofocus', '')
    }
    button.addEventListener('click', () => {
      setValue(select, option.value)
      layer.tvClose?.()
    })
    list.appendChild(button)
  })
  panel.appendChild(list)
  layer.appendChild(panel)
  return layer
}

const ROWS = ['1234567890', 'qwertyuiop', 'asdfghjkl', 'zxcvbnm']
const SYMBOLS = ['-', '_', '.', '@', "'", ':', '/', '!', '?', '&']

export function openOsk(field: HTMLInputElement | HTMLTextAreaElement): TvLayer {
  const layer = mount(field, `Keyboard: ${fieldLabel(field)}`, 'tv-osk')
  const panel = make('div', 'tv-osk__panel')
  const readout = make('p', 'tv-osk__value')
  readout.setAttribute('aria-live', 'polite')
  let upper = false
  const secret = field instanceof HTMLInputElement && field.type === 'password'
  const show = () => {
    const v = field.value
    readout.textContent = (secret ? v.replace(/./g, '•') : v) || fieldLabel(field)
    readout.classList.toggle('tv-osk__value--empty', v === '')
  }
  const type = (next: string) => {
    const max = field.maxLength > 0 ? field.maxLength : Infinity
    setValue(field, next.slice(0, max))
    show()
  }
  const key = (label: string, onPress: () => void, extra = ''): HTMLButtonElement => {
    const button = make('button', `tv-osk__key ${extra}`.trim(), label) as HTMLButtonElement
    button.type = 'button'
    button.addEventListener('click', onPress)
    return button
  }
  const letters: HTMLButtonElement[] = []
  ROWS.forEach((chars) => {
    const row = make('div', 'tv-osk__row')
    chars.split('').forEach((ch) => {
      const button = key(ch, () => type(field.value + (upper ? ch.toUpperCase() : ch)))
      button.setAttribute('aria-label', ch)
      if (ch === 'q') button.setAttribute('data-tv-autofocus', '')
      if (/[a-z]/.test(ch)) letters.push(button)
      row.appendChild(button)
    })
    panel.appendChild(row)
  })
  const symbols = make('div', 'tv-osk__row')
  SYMBOLS.forEach((ch) => symbols.appendChild(key(ch, () => type(field.value + ch))))
  panel.appendChild(symbols)
  const actions = make('div', 'tv-osk__row')
  const shift = key('ABC', () => {
    upper = !upper
    shift.setAttribute('aria-pressed', String(upper))
    letters.forEach((b) => {
      const ch = b.getAttribute('aria-label') ?? ''
      b.textContent = upper ? ch.toUpperCase() : ch
    })
  }, 'tv-osk__key--wide')
  shift.setAttribute('aria-pressed', 'false')
  actions.appendChild(shift)
  actions.appendChild(key('Space', () => type(field.value + ' '), 'tv-osk__key--space'))
  actions.appendChild(key('Delete', () => type(field.value.slice(0, -1)), 'tv-osk__key--wide'))
  actions.appendChild(key('Clear', () => type(''), 'tv-osk__key--wide'))
  actions.appendChild(key('Done', () => layer.tvClose?.(), 'tv-osk__key--wide tv-osk__key--done'))
  panel.appendChild(actions)
  // A real keyboard, or the one in a phone's remote app, types here too. The
  // highlight goes to Done, so its Enter finishes instead of adding a letter.
  layer.tvType = (typed) => {
    type(typed === 'Backspace' ? field.value.slice(0, -1) : field.value + typed)
    panel.querySelector<HTMLElement>('.tv-osk__key--done')?.focus()
  }
  layer.appendChild(readout)
  layer.appendChild(panel)
  show()
  return layer
}

export function isTvLayer(el: Element | null): el is TvLayer {
  return !!el && el.hasAttribute(LAYER_ATTR)
}

/** Remove layers whose field is gone (its screen or dialog closed under
 *  them), or every layer when `all` (the screen changed). */
export function dropOrphanLayers(all = false) {
  const layers = document.querySelectorAll<TvLayer>(`[${LAYER_ATTR}]`)
  for (let i = 0; i < layers.length; i++) {
    const layer = layers[i]
    if (all || !layer.tvAnchor || !layer.tvAnchor.isConnected) layer.remove()
  }
}
