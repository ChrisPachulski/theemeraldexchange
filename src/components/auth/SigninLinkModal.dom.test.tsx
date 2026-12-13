// @vitest-environment jsdom
import '@testing-library/jest-dom/vitest'
import { cleanup, fireEvent, render, screen, waitFor } from '@testing-library/react'
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'
import { SigninLinkModal } from './SigninLinkModal'

const LINK = {
  code: 'ABCDEFGHJK',
  url: 'https://theemeraldexchange.com/tv/ABCDE-FGHJK',
  expires_at: 1_800_000_000,
  sub: 'apple:1',
}

describe('SigninLinkModal', () => {
  const writeText = vi.fn()
  beforeEach(() => {
    writeText.mockReset().mockResolvedValue(undefined)
    Object.defineProperty(navigator, 'clipboard', { configurable: true, value: { writeText } })
  })
  afterEach(cleanup)

  it('mints once on open and shows the address large, without a scheme', async () => {
    const mint = vi.fn().mockResolvedValue(LINK)
    render(<SigninLinkModal mint={mint} onClose={() => {}} />)
    const address = await screen.findByLabelText('Sign-in address')
    expect(address).toHaveTextContent('theemeraldexchange.com/tv/ABCDE-FGHJK')
    expect(address.textContent).not.toMatch(/https?:/)
    expect(mint).toHaveBeenCalledTimes(1)
    expect(screen.getByRole('dialog')).toHaveAccessibleName('Sign in on your TV')
    const expires = new Date(LINK.expires_at * 1000).toLocaleString(undefined, {
      dateStyle: 'medium',
      timeStyle: 'short',
    })
    expect(screen.getByText(`Expires ${expires}`)).toBeInTheDocument()
    expect(
      screen.getByText('It works once, and anyone who has it can sign in as you until it is used.'),
    ).toBeInTheDocument()
  })

  it('copies exactly the address it shows', async () => {
    render(<SigninLinkModal mint={vi.fn().mockResolvedValue(LINK)} onClose={() => {}} />)
    fireEvent.click(await screen.findByRole('button', { name: 'Copy address' }))
    await waitFor(() => expect(screen.getByRole('button', { name: 'Copied' })).toBeInTheDocument())
    expect(writeText).toHaveBeenCalledWith('theemeraldexchange.com/tv/ABCDE-FGHJK')
  })

  it('is worded for the member when an admin mints on their behalf', async () => {
    render(<SigninLinkModal mint={vi.fn().mockResolvedValue(LINK)} memberName="Pat" onClose={() => {}} />)
    expect(
      await screen.findByText('It works once, and anyone who has it can sign in as Pat until it is used.'),
    ).toBeInTheDocument()
    expect(screen.getByRole('dialog')).toHaveAccessibleName('Sign in as Pat')
  })

  it('keeps the port and takes this page host for a relative url', async () => {
    const mint = vi.fn().mockResolvedValue({ ...LINK, url: '/tv/ABCDE-FGHJK' })
    render(<SigninLinkModal mint={mint} onClose={() => {}} />)
    expect(await screen.findByLabelText('Sign-in address')).toHaveTextContent(
      `${window.location.host}/tv/ABCDE-FGHJK`,
    )
  })

  it('shows a failure with a retry, and Escape closes', async () => {
    const mint = vi.fn().mockRejectedValueOnce(new Error('Nope.')).mockResolvedValueOnce(LINK)
    const onClose = vi.fn()
    render(<SigninLinkModal mint={mint} onClose={onClose} />)
    expect(await screen.findByRole('alert')).toHaveTextContent('Nope.')
    fireEvent.click(screen.getByRole('button', { name: 'Try again' }))
    expect(await screen.findByLabelText('Sign-in address')).toBeInTheDocument()
    expect(mint).toHaveBeenCalledTimes(2)
    fireEvent.keyDown(screen.getByRole('dialog'), { key: 'Escape' })
    expect(onClose).toHaveBeenCalled()
  })
})
