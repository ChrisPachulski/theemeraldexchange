// @vitest-environment jsdom
import { cleanup, fireEvent, render, screen, waitFor } from '@testing-library/react'
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'

const claimDeviceLink = vi.fn()
vi.mock('../../lib/api/deviceLink', () => ({ claimDeviceLink: (code: string) => claimDeviceLink(code) }))

import { LinkDeviceModal } from './LinkDeviceModal'

describe('LinkDeviceModal', () => {
  afterEach(cleanup)
  beforeEach(() => {
    claimDeviceLink.mockReset()
    claimDeviceLink.mockResolvedValue({ ok: true, device_name: 'Apple TV', device_platform: 'tvos' })
  })

  it('asks before it claims the code from an opened link', async () => {
    render(<LinkDeviceModal initialCode="ABCD2345" onClose={() => {}} />)
    expect(screen.getByRole('heading', { name: 'Sign in this device as you?' })).toBeTruthy()
    expect(screen.getByText(/Only link it if this code is on your own TV or phone/)).toBeTruthy()
    await Promise.resolve()
    expect(claimDeviceLink).not.toHaveBeenCalled()

    fireEvent.click(screen.getByRole('button', { name: 'Link device' }))
    await waitFor(() => expect(screen.getByText(/Apple TV is signed in as you/)).toBeTruthy())
    expect(claimDeviceLink).toHaveBeenCalledTimes(1)
    expect(claimDeviceLink).toHaveBeenCalledWith('ABCD2345')
  })

  it('cannot link an incomplete code', () => {
    render(<LinkDeviceModal initialCode="ABC" onClose={() => {}} />)
    expect((screen.getByRole('button', { name: 'Link device' }) as HTMLButtonElement).disabled).toBe(true)
  })
})
