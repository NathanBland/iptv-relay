import { describe, expect, it } from 'vitest'
import { IptvApiError, MockIptvApiClient } from '@/lib/api/client'

describe('mock API client flows', () => {
  it('moves a source sync through each stage to completion', async () => {
    const client = new MockIptvApiClient()
    const [source] = await client.getSources()
    expect(source).toBeDefined()
    if (!source) return

    await client.triggerSourceSync(source.id)
    const stages: string[] = []
    for (let step = 0; step < 4; step += 1) {
      const status = await client.getSourceSyncStatus(source.id)
      stages.push(`${status.stage}:${status.status}:${status.percent}`)
    }
    expect(stages).toEqual([
      'parsing:running:25',
      'activating:running:50',
      'reconciling:running:75',
      'completed:succeeded:100',
    ])
    const final = await client.getSourceSyncStatus(source.id)
    expect(final.recordsProcessed).toBe(36_000)
    expect(final.bytesDownloaded).toBe(1_500_000)
  })

  it('reports a missing sync job as not found', async () => {
    const client = new MockIptvApiClient()
    await expect(client.getSourceSyncStatus('missing-source')).rejects.toBeInstanceOf(IptvApiError)
    await expect(client.cancelSourceSync('missing-source')).rejects.toBeInstanceOf(IptvApiError)
  })

  it('clears a blank channel name override and rejects an unknown channel', async () => {
    const client = new MockIptvApiClient()
    const [channel] = (await client.getChannels()).items
    expect(channel).toBeDefined()
    if (!channel) return

    const renamed = await client.setChannelName(channel.id, '  Custom name  ')
    expect(renamed.outputName).toBe('Custom name')
    const cleared = await client.setChannelName(channel.id, '   ')
    expect(cleared.nameOverride).toBeNull()
    expect(cleared.outputName).toBe(channel.providerName)
    await expect(client.setChannelName('missing-channel', 'Name')).rejects.toBeInstanceOf(IptvApiError)
  })

  it('rejects a rollback to an unknown reconciliation revision', async () => {
    const client = new MockIptvApiClient()
    await expect(client.rollbackReconciliation('missing-source', { revision: 99 } as never))
      .rejects.toBeInstanceOf(IptvApiError)
  })
})
