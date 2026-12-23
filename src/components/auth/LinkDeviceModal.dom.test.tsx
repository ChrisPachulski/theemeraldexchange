// @vitest-environment jsdom
import { cleanup, fireEvent, render, screen, waitFor } from '@testing-library/react'
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'

const claimDeviceLink = vi.fn()
const inspectDeviceLink = vi.fn()
vi.mock('../../lib/api/deviceLink', () => ({
  claimDeviceLink: (...args: unknown[]) => claimDeviceLink(...args),
  inspectDeviceLink: (...args: unknown[]) => inspectDeviceLink(...args),
}))

import { LinkDeviceModal } from './LinkDeviceModal'

const button = (name: string) => screen.getByRole('button', { name }) as HTMLButtonElement

describe('LinkDeviceModal', () => {
  afterEach(cleanup)
  beforeEach(() => {
    claimDeviceLink.mockReset()
    claimDeviceLink.mockResolvedValue({ ok: true, device_name: 'Apple TV', device_platform: 'tvos' })
    inspectDeviceLink.mockReset()
    inspectDeviceLink.mockResolvedValue({ device_name: 'Apple TV', device_platform: 'tvos', age_secs: 130, expires_in: 50, same_network: 'yes' })
  })

  it('shows what is asking and links an opened code only on a tap', async () => {
    render(<LinkDeviceModal initialCode="ABCD2345" onClose={() => {}} />)
    await waitFor(() => expect(screen.getByRole('heading', { name: 'Sign in this device as you?' })).toBeTruthy())
    expect(screen.getByText(/calls itself “Apple TV” \(tvos\) and asked 2 min ago/)).toBeTruthy()
    expect(claimDeviceLink).not.toHaveBeenCalled()

    fireEvent.click(button('Link device'))
    await waitFor(() => expect(screen.getByText(/Apple TV is signed in as you/)).toBeTruthy())
    expect(claimDeviceLink).toHaveBeenCalledTimes(1)
    expect(claimDeviceLink).toHaveBeenCalledWith('ABCD2345', false, false)
  })

  it('shows a typed code too before linking it', async () => {
    render(<LinkDeviceModal initialCode="" onClose={() => {}} />)
    expect(button('Continue').disabled).toBe(true)
    expect(inspectDeviceLink).not.toHaveBeenCalled()
    fireEvent.change(screen.getByRole('textbox', { name: 'Device code' }), { target: { value: 'wxyz2345' } })
    fireEvent.click(button('Continue'))
    await waitFor(() => expect(button('Link device')).toBeTruthy())
    expect(inspectDeviceLink).toHaveBeenCalledWith('WXYZ2345')
    expect(claimDeviceLink).not.toHaveBeenCalled()
    fireEvent.click(button('Link device'))
    await waitFor(() => expect(claimDeviceLink).toHaveBeenCalledWith('WXYZ2345', true, false))
  })

  it.each(['no', 'unknown'])('has an opened code typed when the network match is %s', async (same_network) => {
    inspectDeviceLink.mockResolvedValue({ device_name: 'TV', device_platform: 'tvos', age_secs: 5, expires_in: 170, same_network })
    render(<LinkDeviceModal initialCode="ABCD2345" onClose={() => {}} />)
    const field = await screen.findByRole('textbox', { name: 'Code on the device' })
    expect(document.body.textContent).not.toContain('ABCD2345')
    expect(button('Link device').disabled).toBe(true)
    fireEvent.change(field, { target: { value: 'wxyz2345' } })
    expect(button('Link device').disabled).toBe(true)
    fireEvent.change(field, { target: { value: 'abcd-2345' } })
    fireEvent.click(button('Link device'))
    await waitFor(() => expect(claimDeviceLink).toHaveBeenCalledWith('ABCD2345', true, false))
  })

  it('offers admin controls to an admin only, off until ticked', async () => {
    const { unmount } = render(<LinkDeviceModal initialCode="ABCD2345" onClose={() => {}} />)
    await waitFor(() => expect(button('Link device')).toBeTruthy())
    expect(screen.queryByRole('checkbox')).toBeNull()
    unmount()

    render(<LinkDeviceModal initialCode="ABCD2345" isAdmin onClose={() => {}} />)
    const box = (await screen.findByRole('checkbox', { name: /admin controls/ })) as HTMLInputElement
    expect(box.checked).toBe(false)
    fireEvent.click(box)
    fireEvent.click(button('Link device'))
    await waitFor(() => expect(claimDeviceLink).toHaveBeenCalledWith('ABCD2345', false, true))
  })

  it('still asks when the server cannot describe the device', async () => {
    inspectDeviceLink.mockResolvedValue(null)
    render(<LinkDeviceModal initialCode="ABCD2345" onClose={() => {}} />)
    await waitFor(() => expect(button('Link device')).toBeTruthy())
    expect(screen.getByText(/Only link it if code/)).toBeTruthy()
    expect(claimDeviceLink).not.toHaveBeenCalled()
  })

  it('returns to the code field with the reason when the lookup fails', async () => {
    inspectDeviceLink.mockRejectedValue(new Error('That code has expired. Ask the device for a new one.'))
    render(<LinkDeviceModal initialCode="ABCD2345" onClose={() => {}} />)
    await waitFor(() => expect(screen.getByRole('alert').textContent).toMatch(/expired/))
    expect(screen.getByRole('textbox', { name: 'Device code' })).toBeTruthy()
    expect(claimDeviceLink).not.toHaveBeenCalled()
  })
})
