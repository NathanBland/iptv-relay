import { screen, waitFor, within } from '@testing-library/react'
import userEvent from '@testing-library/user-event'
import { describe, expect, it, vi } from 'vitest'
import { FetchIptvApiClient, MockIptvApiClient } from '@/lib/api/client'
import type { ChannelLink } from '@/lib/api/types'
import { mockChannels } from '@/lib/api/mock-data'
import { ChannelsPage } from '@/pages/channels-page'
import { renderWithQuery } from './test-utils'

const link = (overrides: Partial<ChannelLink>): ChannelLink => ({
  linkedChannelId: 'channel-2',
  linkedChannelName: 'Network One B',
  linkedChannelEnabled: false,
  providerAccountId: 'provider-b',
  providerName: 'Provider B',
  streamHealth: 'alive',
  method: 'exact_name',
  confidence: 1,
  reviewStatus: 'applied',
  position: 0,
  ...overrides,
})

describe('channel links dialog', () => {
  it('lists, reorders, unlinks, and approves linked sources', async () => {
    const client = new MockIptvApiClient()
    const first = mockChannels[0]!
    vi.spyOn(client, 'getChannels').mockResolvedValue({ total: 1, limit: 50, offset: 0, items: [{ ...first, outputName: 'Network One' }] })
    vi.spyOn(client, 'getChannelLinks').mockResolvedValue([
      link({}),
      link({ linkedChannelId: 'channel-3', linkedChannelName: 'Network One C', providerName: 'Provider C', streamHealth: 'dead', position: 1 }),
      link({ linkedChannelId: 'channel-4', linkedChannelName: 'Network One D', providerName: null, streamHealth: null, reviewStatus: 'review', confidence: 0.82 }),
    ])
    const setLink = vi.spyOn(client, 'setChannelLink').mockResolvedValue([])
    renderWithQuery(<ChannelsPage client={client} />)
    await userEvent.click(await screen.findByRole('button', { name: 'Linked sources for Network One' }))
    const dialog = screen.getByRole('dialog', { name: 'Linked sources for Network One' })
    expect(await within(dialog).findByText('Network One B')).toBeInTheDocument()
    expect(within(dialog).getByText('dead')).toBeInTheDocument()
    expect(within(dialog).getByText('no streams')).toBeInTheDocument()
    expect(within(dialog).getByText(/suggested \(82%\)/)).toBeInTheDocument()
    expect(within(dialog).getByRole('button', { name: 'Move Network One B up' })).toBeDisabled()

    await userEvent.click(within(dialog).getByRole('button', { name: 'Move Network One B down' }))
    await waitFor(() => expect(setLink).toHaveBeenCalledWith(first.id, 'channel-3', { decision: 'link', position: 0 }))
    expect(setLink).toHaveBeenCalledWith(first.id, 'channel-2', { decision: 'link', position: 1 })
  })

  it('links, rejects, and searches with the mock client', async () => {
    const client = new MockIptvApiClient()
    const first = mockChannels[0]!
    const second = mockChannels[1]!
    renderWithQuery(<ChannelsPage client={client} />)
    await userEvent.click(await screen.findByRole('button', { name: `Linked sources for ${first.outputName}` }))
    const dialog = screen.getByRole('dialog')
    expect(await within(dialog).findByText('No linked sources.')).toBeInTheDocument()
    await userEvent.type(within(dialog).getByLabelText('Search channels to link'), second.outputName.slice(0, 4))
    await userEvent.click(await within(dialog).findByRole('button', { name: `Link ${second.outputName}` }))
    expect(await within(dialog).findByRole('button', { name: `Unlink ${second.outputName}` })).toBeInTheDocument()
    await userEvent.click(within(dialog).getByRole('button', { name: `Unlink ${second.outputName}` }))
    expect(await within(dialog).findByRole('heading', { name: 'Suggested and rejected' })).toBeInTheDocument()
    await userEvent.click(within(dialog).getByRole('button', { name: `Link ${second.outputName}` }))
    expect(await within(dialog).findByRole('button', { name: `Unlink ${second.outputName}` })).toBeInTheDocument()
    await userEvent.click(within(dialog).getByRole('button', { name: 'Close linked sources' }))
    expect(screen.queryByRole('dialog')).not.toBeInTheDocument()
  })

  it('shows an error when a link change fails', async () => {
    const client = new MockIptvApiClient()
    const first = mockChannels[0]!
    vi.spyOn(client, 'getChannelLinks').mockResolvedValue([link({ reviewStatus: 'review' })])
    vi.spyOn(client, 'setChannelLink').mockRejectedValue(new Error('The link did not save.'))
    renderWithQuery(<ChannelsPage client={client} />)
    await userEvent.click(await screen.findByRole('button', { name: `Linked sources for ${first.outputName}` }))
    const dialog = screen.getByRole('dialog')
    await userEvent.click(await within(dialog).findByRole('button', { name: 'Reject Network One B' }))
    expect(await within(dialog).findByRole('alert')).toHaveTextContent('The link did not save.')
  })

  it('rejects mock links to a missing channel or to itself', async () => {
    const client = new MockIptvApiClient()
    await expect(client.setChannelLink('channel-1', 'missing', { decision: 'link' })).rejects.toMatchObject({ problem: { status: 404 } })
    await expect(client.setChannelLink('channel-1', 'channel-1', { decision: 'link' })).rejects.toMatchObject({ problem: { status: 404 } })
    await client.updateSource('source-prime', { playbackPriority: 5 })
    expect((await client.getSources()).find((source) => source.id === 'source-prime')?.playbackPriority).toBe(5)
  })

  it('calls the channel link routes', async () => {
    const fetcher = vi.fn(async () => new Response(JSON.stringify([link({})]), { status: 200, headers: { 'content-type': 'application/json' } }))
    const client = new FetchIptvApiClient(fetcher, { readCsrfToken: () => 'csrf-token' })
    await expect(client.getChannelLinks('channel 1')).resolves.toHaveLength(1)
    await expect(client.setChannelLink('channel 1', 'channel-2', { decision: 'unlink' })).resolves.toHaveLength(1)
    const calls = fetcher.mock.calls as unknown as [string, RequestInit | undefined][]
    expect(calls[0]![0]).toContain('/channels/channel%201/links')
    expect(calls[1]![0]).toContain('/channels/channel%201/links/channel-2')
    expect(calls[1]![1]?.method).toBe('PUT')
    expect(calls[1]![1]?.body).toBe(JSON.stringify({ decision: 'unlink' }))
  })
})
