import { screen, within } from '@testing-library/react'
import { describe, expect, it, vi } from 'vitest'
import { MockIptvApiClient } from '@/lib/api/client'
import { mockChannels } from '@/lib/api/mock-data'
import { ChannelsPage } from '@/pages/channels-page'
import { renderWithQuery } from './test-utils'

describe('channel provider column', () => {
  it('shows each provider of a channel and a placeholder when none exists', async () => {
    const client = new MockIptvApiClient()
    const first = mockChannels[0]!
    vi.spyOn(client, 'getChannels').mockResolvedValue({
      total: 2,
      limit: 50,
      offset: 0,
      items: [
        { ...first, id: 'a', outputName: 'Shared Channel', providers: ['Argon', 'Strong 8K'] },
        { ...first, id: 'b', number: '9.9', outputName: 'Orphan Channel', providers: [] },
      ],
    })
    renderWithQuery(<ChannelsPage client={client} />)
    expect(await screen.findByRole('columnheader', { name: /Provider/ })).toBeInTheDocument()
    const shared = screen.getByText('Shared Channel').closest('tr')!
    expect(within(shared).getByText('Argon')).toBeInTheDocument()
    expect(within(shared).getByText('Strong 8K')).toBeInTheDocument()
    const orphan = screen.getByText('Orphan Channel').closest('tr')!
    expect(within(orphan).getByText('None')).toBeInTheDocument()
  })
})
