// @vitest-environment jsdom
import { cleanup, fireEvent, render, screen } from '@testing-library/react'
import { afterEach, beforeEach, expect, it, vi } from 'vitest'
import { DetailModal } from './DetailModal'

vi.mock('./PersonDialog', () => ({ PersonDialog: () => null }))

beforeEach(() => {
  HTMLDialogElement.prototype.showModal = function () { this.open = true }
  HTMLDialogElement.prototype.close = function () { this.open = false }
})
afterEach(cleanup)

it('ignores a late close event once the sheet is open again', () => {
  const onClose = vi.fn()
  render(<DetailModal open onClose={onClose} title="Heat" kind="Movie" metaStrip={[]} meta={[]} inLibrary canRemove={false} />)
  const sheet = screen.getByRole<HTMLDialogElement>('dialog')
  fireEvent(sheet, new Event('close'))
  expect(onClose).not.toHaveBeenCalled()
  sheet.close()
  fireEvent(sheet, new Event('close'))
  expect(onClose).toHaveBeenCalledTimes(1)
})
