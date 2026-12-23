// @vitest-environment jsdom
//
// The admin's family-filter controls inside a member's Restrictions: one row
// per category (off / skip, plus mute for language) with a level threshold.
// Save sends the whole policy document, as the screen always has.

import '@testing-library/jest-dom/vitest'
import { cleanup, fireEvent, render, screen, waitFor, within } from '@testing-library/react'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'
import { InvitesPanel } from './InvitesPanel'
import { ConfirmProvider } from '../confirm/ConfirmProvider'
import type { Policy } from '../../lib/parentalGate'

const mocks = vi.hoisted(() => ({
  createInvite: vi.fn(),
  listInvites: vi.fn(),
  listMembers: vi.fn(),
  listPolicies: vi.fn(),
  revokeInvite: vi.fn(),
  revokeMember: vi.fn(),
  setPolicy: vi.fn(),
}))

vi.mock('../../lib/auth', () => ({ ...mocks }))
vi.mock('../../lib/hooks/useLimits', () => ({ useLimits: () => ({ data: undefined }) }))

const member = (sub: string, name: string, isAdmin: boolean) => ({
  sub,
  display_name: name,
  role: isAdmin ? 'admin' : 'user',
  auth_mode: 'local',
  invited_by: null,
  joined_at: '2026-05-30T00:00:00.000Z',
  revoked_at: null,
  is_admin: isAdmin,
})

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

async function openEditor(name: string, button: string) {
  const row = (await screen.findByText(name)).closest('li')!
  fireEvent.click(within(row).getByRole('button', { name: button }))
  await screen.findByRole('group', { name: 'Violence filter' })
}
const filterRow = (label: string) => screen.getByRole('group', { name: `${label} filter` })
const pick = (label: string, action: string) => fireEvent.click(within(filterRow(label)).getByRole('button', { name: action }))
const level = (label: string) => within(filterRow(label)).getByRole('combobox', { name: `${label} level` })

beforeEach(() => {
  mocks.listInvites.mockResolvedValue([])
  mocks.listMembers.mockResolvedValue([member('local:kid', 'Junior', false), member('local:owner', 'Owner', true)])
  mocks.listPolicies.mockResolvedValue({})
  mocks.setPolicy.mockImplementation((_sub: string, policy: Policy) => Promise.resolve(policy))
})

afterEach(() => {
  cleanup()
  vi.clearAllMocks()
})

describe('InvitesPanel family filters', () => {
  it('offers off / skip per category, and mute only for language', async () => {
    mount()
    await openEditor('Junior', 'Restrictions')

    const names = (label: string) =>
      within(filterRow(label))
        .getAllByRole('button')
        .map((b) => b.textContent)
    expect(names('Violence')).toEqual(['Off', 'Skip'])
    expect(names('Sex and nudity')).toEqual(['Off', 'Skip'])
    expect(names('Language')).toEqual(['Off', 'Mute', 'Skip'])
    expect(names('Flashing lights')).toEqual(['Off', 'Skip'])
    // Everything starts off, with the level locked until a category is on.
    for (const label of ['Violence', 'Sex and nudity', 'Language', 'Flashing lights']) {
      expect(within(filterRow(label)).getByRole('button', { name: 'Off' })).toHaveAttribute('aria-pressed', 'true')
      expect(level(label)).toBeDisabled()
    }
    expect(screen.getByText(/A help, not a guarantee/)).toBeInTheDocument()
  })

  it('saves the whole policy document with the chosen filters', async () => {
    mocks.listPolicies.mockResolvedValue({
      'local:kid': { maxContentRating: 'PG', allowedSections: { live: false, downloads: true, arr: true }, kid: true },
    })
    mount()
    await openEditor('Junior', 'Restrictions')

    pick('Violence', 'Skip')
    fireEvent.change(level('Violence'), { target: { value: '3' } })
    pick('Language', 'Mute')
    pick('Flashing lights', 'Skip')
    fireEvent.click(screen.getByRole('button', { name: 'Save' }))

    await waitFor(() => expect(mocks.setPolicy).toHaveBeenCalledTimes(1))
    expect(mocks.setPolicy).toHaveBeenCalledWith('local:kid', {
      maxContentRating: 'PG',
      allowedSections: { live: false, downloads: true, arr: true },
      kid: true,
      filters: {
        violence: { action: 'skip', minLevel: 3 },
        language: { action: 'mute', minLevel: 2 },
        flashing: { action: 'skip', minLevel: 3 },
      },
    })
  })

  it('fills the rows from an age, editable, keeps flashing, and saves nothing by itself', async () => {
    mount()
    await openEditor('Junior', 'Restrictions')
    const age = (label: string) => fireEvent.click(screen.getByRole('button', { name: label }))

    pick('Flashing lights', 'Skip')
    age('Under 8')
    expect(screen.getByRole('button', { name: 'Under 8' })).toHaveAttribute('aria-pressed', 'true')
    expect(level('Violence')).toHaveValue('1')
    age('8 to 12')
    expect(level('Violence')).toHaveValue('3')
    expect(level('Sex and nudity')).toHaveValue('1')
    expect(level('Language')).toHaveValue('3')
    // An edit after the preset is what gets saved.
    fireEvent.change(level('Violence'), { target: { value: '2' } })
    expect(screen.getByRole('button', { name: '8 to 12' })).toHaveAttribute('aria-pressed', 'false')
    expect(mocks.setPolicy).not.toHaveBeenCalled()

    fireEvent.click(screen.getByRole('button', { name: 'Save' }))
    await waitFor(() => expect(mocks.setPolicy).toHaveBeenCalledTimes(1))
    expect(mocks.setPolicy.mock.calls[0][1].filters).toEqual({
      violence: { action: 'skip', minLevel: 2 },
      sex: { action: 'skip', minLevel: 1 },
      language: { action: 'mute', minLevel: 3 },
      flashing: { action: 'skip', minLevel: 3 },
    })
  })

  it('17 and over clears everything but flashing', async () => {
    mocks.listPolicies.mockResolvedValue({
      'local:kid': {
        maxContentRating: null,
        allowedSections: null,
        kid: false,
        filters: { violence: { action: 'skip', minLevel: 1 }, flashing: { action: 'skip', minLevel: 2 } },
      },
    })
    mount()
    await openEditor('Junior', 'Restrictions')
    fireEvent.click(screen.getByRole('button', { name: '17 and over' }))
    fireEvent.click(screen.getByRole('button', { name: 'Save' }))
    await waitFor(() => expect(mocks.setPolicy).toHaveBeenCalledTimes(1))
    expect(mocks.setPolicy.mock.calls[0][1].filters).toEqual({ flashing: { action: 'skip', minLevel: 2 } })
  })

  it('starts from the stored filters and can switch language from mute to skip', async () => {
    mocks.listPolicies.mockResolvedValue({
      'local:kid': {
        maxContentRating: null,
        allowedSections: null,
        kid: false,
        filters: { sex: { action: 'skip', minLevel: 1 }, language: { action: 'mute', minLevel: 3 } },
      },
    })
    mount()
    await openEditor('Junior', 'Restrictions')

    expect(within(filterRow('Sex and nudity')).getByRole('button', { name: 'Skip' })).toHaveAttribute('aria-pressed', 'true')
    expect(level('Sex and nudity')).toHaveValue('1')
    expect(within(filterRow('Language')).getByRole('button', { name: 'Mute' })).toHaveAttribute('aria-pressed', 'true')
    expect(level('Language')).toHaveValue('3')

    pick('Language', 'Skip')
    fireEvent.click(screen.getByRole('button', { name: 'Save' }))

    await waitFor(() => expect(mocks.setPolicy).toHaveBeenCalledTimes(1))
    expect(mocks.setPolicy.mock.calls[0][1].filters).toEqual({
      sex: { action: 'skip', minLevel: 1 },
      language: { action: 'skip', minLevel: 3 },
    })
  })

  it('clears the stored filters explicitly when every category is off', async () => {
    mocks.listPolicies.mockResolvedValue({
      'local:kid': {
        maxContentRating: 'R',
        allowedSections: null,
        kid: false,
        filters: { violence: { action: 'skip', minLevel: 2 } },
      },
    })
    mount()
    await openEditor('Junior', 'Restrictions')

    pick('Violence', 'Off')
    fireEvent.click(screen.getByRole('button', { name: 'Save' }))

    await waitFor(() => expect(mocks.setPolicy).toHaveBeenCalledTimes(1))
    expect(mocks.setPolicy).toHaveBeenCalledWith('local:kid', {
      maxContentRating: 'R',
      allowedSections: null,
      kid: false,
      filters: null,
    })
  })

  it('does not mention filters when there were none and none were set', async () => {
    mount()
    await openEditor('Junior', 'Restrictions')
    fireEvent.click(screen.getByRole('button', { name: 'Save' }))
    await waitFor(() => expect(mocks.setPolicy).toHaveBeenCalledTimes(1))
    expect(mocks.setPolicy.mock.calls[0][1]).not.toHaveProperty('filters')
  })

  it('gives an owner the family filters alone, and saves nothing else about them', async () => {
    mount()
    await openEditor('Owner', 'Family filters')

    // No cap, sections or kid switch for an owner.
    expect(screen.queryByRole('group', { name: 'Content rating cap' })).not.toBeInTheDocument()
    expect(screen.queryByRole('checkbox', { name: 'Kid profile' })).not.toBeInTheDocument()

    pick('Language', 'Mute')
    fireEvent.click(screen.getByRole('button', { name: 'Save' }))

    await waitFor(() => expect(mocks.setPolicy).toHaveBeenCalledTimes(1))
    expect(mocks.setPolicy).toHaveBeenCalledWith('local:owner', {
      maxContentRating: null,
      allowedSections: null,
      kid: false,
      filters: { language: { action: 'mute', minLevel: 2 } },
    })
  })
})
