// @vitest-environment jsdom
//
// The TV's option list and on-screen keyboard, over the app's own fields: a
// choice must reach React state, and focus must come back to the field.
import { act, cleanup, fireEvent, render, screen } from '@testing-library/react'
import { useState } from 'react'
import { afterEach, describe, expect, it, vi } from 'vitest'
import { dropOrphanLayers, isTvLayer, openOsk, openPicker, type TvLayer } from './layers'

afterEach(() => {
  cleanup()
  document.body.innerHTML = ''
})

const layers = () => document.querySelectorAll('[data-tv-layer]')
const press = (layer: TvLayer, label: string) => {
  const key = Array.from(layer.querySelectorAll('button')).find((b) => b.textContent === label || b.getAttribute('aria-label') === label)
  if (!key) throw new Error(`no key ${label}`)
  act(() => key.click())
}
const type = (layer: TvLayer, text: string) => text.split('').forEach((ch) => press(layer, ch))
const readout = (layer: TvLayer) => layer.querySelector('[aria-live]')!.textContent

function Field({ onChange, ...props }: { onChange?: (v: string) => void } & Omit<React.ComponentProps<'input'>, 'onChange'>) {
  const [value, setValue] = useState('')
  return (
    <>
      <input
        {...props}
        value={value}
        onChange={(e) => {
          setValue(e.target.value)
          onChange?.(e.target.value)
        }}
      />
      <output>{value}</output>
    </>
  )
}

function Quality() {
  const [value, setValue] = useState('hd')
  return (
    <label>
      <span>Quality</span>
      <select value={value} onChange={(e) => setValue(e.target.value)}>
        <option value="sd">Standard</option>
        <option value="hd">High</option>
        <option value="uhd" disabled>Ultra</option>
      </select>
      <output>{value}</output>
    </label>
  )
}

describe('the option list', () => {
  it('lists what can be chosen, starting on the current one, and applies the choice', () => {
    render(<Quality />)
    const select = screen.getByRole<HTMLSelectElement>('combobox')
    const layer = openPicker(select)
    expect(layer.getAttribute('role')).toBe('dialog')
    expect(layer.getAttribute('aria-label')).toBe('Quality')
    const options = Array.from(layer.querySelectorAll('button'))
    expect(options.map((o) => o.textContent)).toEqual(['Standard', 'High'])
    expect(options.map((o) => o.hasAttribute('data-tv-autofocus'))).toEqual([false, true])
    expect(options[1].getAttribute('aria-current')).toBe('true')
    press(layer, 'Standard')
    expect(document.querySelector('output')!.textContent).toBe('sd')
    expect(layers()).toHaveLength(0)
    expect(document.activeElement).toBe(select)
  })

  it('opens inside an open native dialog, where it can be seen and focused', () => {
    document.body.innerHTML = '<dialog open><select><option>One</option></select></dialog>'
    const layer = openPicker(document.querySelector('select')!)
    expect(layer.parentElement!.tagName).toBe('DIALOG')
    // A field with no name still gives the list one.
    expect(layer.getAttribute('aria-label')).toBe('Choose')
  })
})

describe('the keyboard', () => {
  it('types into the field as a person would, with capitals, symbols and corrections', () => {
    const changed = vi.fn()
    render(<Field aria-label="Search" onChange={changed} />)
    const input = screen.getByRole<HTMLInputElement>('textbox')
    const layer = openOsk(input)
    expect(layer.getAttribute('aria-label')).toBe('Keyboard: Search')
    expect(readout(layer)).toBe('Search')
    type(layer, 'dr')
    press(layer, 'ABC')
    expect(layer.querySelector('[aria-pressed="true"]')).not.toBeNull()
    type(layer, 'w')
    press(layer, 'ABC')
    type(layer, 'x')
    press(layer, 'Delete')
    press(layer, 'Space')
    type(layer, '2&')
    expect(document.querySelector('output')!.textContent).toBe('drW 2&')
    expect(readout(layer)).toBe('drW 2&')
    expect(changed.mock.calls.map(([v]) => v).slice(0, 3)).toEqual(['d', 'dr', 'drW'])
    press(layer, 'Clear')
    expect(document.querySelector('output')!.textContent).toBe('')
    expect(readout(layer)).toBe('Search')
    press(layer, 'Done')
    expect(layers()).toHaveLength(0)
    expect(document.activeElement).toBe(input)
  })

  it('does not show a password across the room', () => {
    render(<Field type="password" placeholder="Password" />)
    const layer = openOsk(document.querySelector('input')!)
    type(layer, 'abc')
    expect(readout(layer)).toBe('•••')
    expect(document.querySelector('input')!.value).toBe('abc')
  })

  it('respects the field’s maximum length', () => {
    render(<Field aria-label="Code" maxLength={2} />)
    const layer = openOsk(screen.getByRole<HTMLInputElement>('textbox'))
    type(layer, '1234')
    expect(document.querySelector('output')!.textContent).toBe('12')
  })

  it('works on a multi-line field', () => {
    const seen: string[] = []
    render(<textarea aria-label="Note" defaultValue="" onChange={(e) => seen.push(e.target.value)} />)
    type(openOsk(screen.getByRole<HTMLTextAreaElement>('textbox')), 'hi')
    expect(seen).toEqual(['h', 'hi'])
  })
})

describe('layers whose screen went away', () => {
  it('are removed without touching the ones still in use', () => {
    render(<Field aria-label="Search" />)
    const gone = document.createElement('input')
    document.body.appendChild(gone)
    const orphan = openOsk(gone)
    const live = openOsk(screen.getByRole<HTMLInputElement>('textbox', { name: 'Search' }))
    gone.remove()
    dropOrphanLayers()
    expect(orphan.isConnected).toBe(false)
    expect(live.isConnected).toBe(true)
    dropOrphanLayers(true)
    expect(layers()).toHaveLength(0)
  })

  it('closing one does not focus a field that is gone', () => {
    const gone = document.createElement('input')
    document.body.appendChild(gone)
    const layer = openOsk(gone)
    const focus = vi.spyOn(gone, 'focus')
    gone.remove()
    layer.tvClose!()
    expect(focus).not.toHaveBeenCalled()
  })

  it('isTvLayer tells a layer from the page', () => {
    render(<Field aria-label="Search" />)
    expect(isTvLayer(openOsk(screen.getByRole<HTMLInputElement>('textbox')))).toBe(true)
    fireEvent.focus(document.body)
    expect(isTvLayer(document.body)).toBe(false)
    expect(isTvLayer(null)).toBe(false)
  })
})
