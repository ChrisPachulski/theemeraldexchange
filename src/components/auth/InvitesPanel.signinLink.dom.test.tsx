// @vitest-environment jsdom
//
// The per-member TV sign-in link action in the admin members list: shown only
// when the server reports signinLinkEnabled, never on another admin's row,
// and it mints for that member and shows the address worded for them.

import '@testing-library/jest-dom/vitest'
import { cleanup, fireEvent, render, screen, within } from '@testing-library/react'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'
import { InvitesPanel } from './InvitesPanel'
import { ConfirmProvider } from '../confirm/ConfirmProvider'
import type { Limits } from '../../lib/hooks/useLimits'

const mocks = vi.hoisted(() => ({
  listInvites: vi.fn(),
  listMembers: vi.fn(),
  mintMemberSigninLink: vi.fn(),
  limits: { current: {} as Partial<Limits> },
}))

vi.mock('../../lib/auth', () => ({
  listInvites: mocks.listInvites,
  listMembers: mocks.listMembers,
  createInvite: vi.fn(),
  revokeInvite: vi.fn(),
  revokeMember: vi.fn(),
  listPolicies: vi.fn(),
  setPolicy: vi.fn(),
}))
vi.mock('../../lib/hooks/useLimits', () => ({ useLimits: () => ({ data: mocks.limits.current }) }))
vi.mock('../../lib/api/signinLink', async (importOriginal) => ({
  ...(await importOriginal<typeof import('../../lib/api/signinLink')>()),
  mintMemberSigninLink: mocks.mintMemberSigninLink,
}))

const MEMBERS = [
  {
    sub: 'google:1',
    display_name: 'Owner',
    role: 'admin',
    auth_mode: 'google',
    invited_by: null,
    joined_at: '2026-01-01T00:00:00.000Z',
    revoked_at: null,
    is_admin: true,
  },
  {
    sub: 'apple:2',
    display_name: 'Pat',
    role: 'user',
    auth_mode: 'apple',
    invited_by: 'google:1',
    joined_at: '2026-02-01T00:00:00.000Z',
    revoked_at: null,
    is_admin: false,
  },
]

function mount() {
  const queryClient = new QueryClient({ defaultOptions: { queries: { retry: false } } })
  return render(
    <QueryClientProvider client={queryClient}>
      <ConfirmProvider>
        <InvitesPanel />
      </ConfirmProvider>
    </QueryClientProvider>,
  )
}

beforeEach(() => {
  mocks.listInvites.mockResolvedValue([])
  mocks.listMembers.mockResolvedValue(MEMBERS)
  mocks.mintMemberSigninLink.mockResolvedValue({
    code: 'ABCDEFGHJK',
    url: 'https://theemeraldexchange.com/tv/ABCDE-FGHJK',
    expires_at: 1_800_000_000,
    sub: 'apple:2',
  })
  mocks.limits.current = { signinLinkEnabled: true }
  if (!HTMLDialogElement.prototype.showModal) {
    HTMLDialogElement.prototype.showModal = function () { this.open = true }
  }
})

afterEach(() => {
  cleanup()
  vi.clearAllMocks()
})

describe('InvitesPanel TV sign-in link', () => {
  it('offers the action on a member row but not on an admin row', async () => {
    mount()
    const pat = (await screen.findByText('Pat')).closest('li')!
    expect(within(pat).getByRole('button', { name: 'TV sign-in link for Pat' })).toBeInTheDocument()
    const owner = screen.getByText('Owner').closest('li')!
    expect(within(owner).queryByRole('button', { name: /TV sign-in link/ })).not.toBeInTheDocument()
  })

  it('mints for that member and shows the address worded for them', async () => {
    mount()
    fireEvent.click(await screen.findByRole('button', { name: 'TV sign-in link for Pat' }))
    expect(await screen.findByLabelText('Sign-in address')).toHaveTextContent(
      'theemeraldexchange.com/tv/ABCDE-FGHJK',
    )
    expect(mocks.mintMemberSigninLink).toHaveBeenCalledTimes(1)
    expect(mocks.mintMemberSigninLink).toHaveBeenCalledWith('apple:2')
    expect(screen.getByRole('dialog')).toHaveAccessibleName('Sign in as Pat')
    expect(
      screen.getByText('It works once, and anyone who has it can sign in as Pat until it is used.'),
    ).toBeInTheDocument()
    fireEvent.click(screen.getByRole('button', { name: 'Done' }))
    expect(screen.queryByRole('dialog')).not.toBeInTheDocument()
  })

  it('hides the action unless the server reports signinLinkEnabled exactly true', async () => {
    for (const current of [{}, { signinLinkEnabled: false }]) {
      mocks.limits.current = current
      mount()
      await screen.findByText('Pat')
      expect(screen.queryByRole('button', { name: /TV sign-in link/ })).not.toBeInTheDocument()
      cleanup()
    }
  })
})
