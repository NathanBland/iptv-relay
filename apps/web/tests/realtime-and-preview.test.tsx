import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import { act, fireEvent, render, screen, waitFor } from '@testing-library/react'
import userEvent from '@testing-library/user-event'
import type { ReactNode } from 'react'
import { describe, expect, it, vi } from 'vitest'

const player = vi.hoisted(() => ({
  attachMediaElement: vi.fn(),
  load: vi.fn(),
  play: vi.fn(),
  pause: vi.fn(),
  unload: vi.fn(),
  detachMediaElement: vi.fn(),
  destroy: vi.fn(),
  on: vi.fn(),
  off: vi.fn(),
}))
const mpegts = vi.hoisted(() => ({
  supported: true,
  Events: { ERROR: 'error' },
  ErrorTypes: { NETWORK_ERROR: 'NetworkError', MEDIA_ERROR: 'MediaError', OTHER_ERROR: 'OtherError' },
  getFeatureList: vi.fn(() => ({ mseLivePlayback: mpegts.supported })),
  createPlayer: vi.fn(() => player),
}))

vi.mock('mpegts.js', () => ({ default: mpegts }))

import { StreamPreview } from '@/components/stream-preview'
import { MockIptvApiClient } from '@/lib/api/client'
import { useCatalogEvents } from '@/lib/api/use-catalog-events'

function EventSubscriber() {
  useCatalogEvents()
  return <p>subscribed</p>
}

function QueryWrapper({ client, children }: { client: QueryClient; children: ReactNode }) {
  return <QueryClientProvider client={client}>{children}</QueryClientProvider>
}

class EventSourceStub {
  static instances: EventSourceStub[] = []
  readonly listeners = new Map<string, (event: { data: string }) => void>()
  readonly close = vi.fn()

  constructor(readonly url: string) {
    EventSourceStub.instances.push(this)
  }

  addEventListener(type: string, listener: (event: { data: string }) => void) {
    this.listeners.set(type, listener)
  }

  emit(type: string, data = '') {
    this.listeners.get(type)?.({ data })
  }
}

describe('stream preview', () => {
  it('plays, stops, resumes, closes, and destroys an MPEG-TS preview', async () => {
    mpegts.supported = true
    player.load.mockImplementation(() => undefined)
    player.play.mockImplementation(() => undefined)
    const client = new MockIptvApiClient()
    const onClose = vi.fn()
    const view = render(<StreamPreview channelId="channel / one" channelName="LOCAL9" client={client} onClose={onClose} />)
    await waitFor(() => expect(player.load).toHaveBeenCalled())
    fireEvent.playing(view.container.querySelector('video')!)
    expect(await screen.findByText('Live')).toBeInTheDocument()
    expect(mpegts.createPlayer).toHaveBeenCalledWith(expect.objectContaining({ url: '/api/v1/channels/channel%20%2F%20one/stream' }), expect.any(Object))
    await userEvent.click(screen.getByRole('button', { name: 'Stop' }))
    expect(screen.getByText('Stopped')).toBeInTheDocument()
    await userEvent.click(screen.getByRole('button', { name: 'Resume' }))
    fireEvent.playing(view.container.querySelector('video')!)
    expect(await screen.findByText('Live')).toBeInTheDocument()
    await userEvent.click(screen.getByRole('button', { name: 'Close' }))
    expect(onClose).toHaveBeenCalledOnce()
    view.unmount()
    expect(player.pause).toHaveBeenCalled()
    expect(player.detachMediaElement).toHaveBeenCalled()
    expect(player.destroy).toHaveBeenCalled()
  })

  it('reports missing browser support and client failures', async () => {
    mpegts.supported = false
    const client = new MockIptvApiClient()
    const first = render(<StreamPreview channelId="one" channelName="One" client={client} onClose={vi.fn()} />)
    expect(await screen.findByRole('alert')).toHaveTextContent('does not support MPEG-TS')
    first.unmount()

    mpegts.supported = true
    vi.spyOn(client, 'getChannelPreview').mockRejectedValue(new Error('Preview denied.'))
    const second = render(<StreamPreview channelId="two" channelName="Two" client={client} onClose={vi.fn()} />)
    expect(await screen.findByRole('alert')).toHaveTextContent('Preview denied.')
    second.unmount()
  })

  it('reports resume failures', async () => {
    mpegts.supported = true
    player.load.mockImplementation(() => undefined)
    const client = new MockIptvApiClient()
    const view = render(<StreamPreview channelId="three" channelName="Three" client={client} onClose={vi.fn()} />)
    await waitFor(() => expect(player.load).toHaveBeenCalled())
    fireEvent.playing(view.container.querySelector('video')!)
    expect(await screen.findByText('Live')).toBeInTheDocument()
    await userEvent.click(screen.getByRole('button', { name: 'Stop' }))
    player.load.mockImplementationOnce(() => { throw new Error('resume') })
    await userEvent.click(screen.getByRole('button', { name: 'Resume' }))
    expect(await screen.findByRole('alert')).toHaveTextContent('Failed to resume playback.')
  })

  it('asks for a tap when the browser blocks autoplay', async () => {
    mpegts.supported = true
    player.load.mockImplementation(() => undefined)
    player.play.mockImplementationOnce(() => Promise.reject(new DOMException('play() needs a user gesture', 'NotAllowedError')))
    const client = new MockIptvApiClient()
    const view = render(<StreamPreview channelId="five" channelName="Five" client={client} onClose={vi.fn()} />)
    expect(await screen.findByText(/Tap play on the video/)).toBeInTheDocument()
    expect(screen.queryByRole('alert')).not.toBeInTheDocument()
    const video = view.container.querySelector('video')!
    expect(video.muted).toBe(true)
    fireEvent.playing(video)
    expect(await screen.findByText('Live')).toBeInTheDocument()
    expect(screen.queryByText(/Tap play on the video/)).not.toBeInTheDocument()
  })

  it('names the browser error when playback cannot start', async () => {
    mpegts.supported = true
    player.load.mockImplementation(() => undefined)
    player.play.mockImplementationOnce(() => Promise.reject(new DOMException('No supported source', 'NotSupportedError')))
    const client = new MockIptvApiClient()
    render(<StreamPreview channelId="six" channelName="Six" client={client} onClose={vi.fn()} />)
    expect(await screen.findByRole('alert')).toHaveTextContent('NotSupportedError: No supported source')
  })

  it('starts a new player one time after a decode error and then shows the browser detail', async () => {
    mpegts.supported = true
    player.load.mockImplementation(() => undefined)
    player.play.mockImplementation(() => undefined)
    mpegts.createPlayer.mockClear()
    player.destroy.mockClear()
    const client = new MockIptvApiClient()
    const view = render(<StreamPreview channelId="seven" channelName="Seven" client={client} onClose={vi.fn()} />)
    await waitFor(() => expect(mpegts.createPlayer).toHaveBeenCalledTimes(1))
    const video = view.container.querySelector('video')!
    Object.defineProperty(video, 'error', {
      configurable: true,
      value: { code: 3, message: 'PipelineStatus::PIPELINE_ERROR_DECODE: video decode error!' },
    })

    fireEvent.error(video)
    await waitFor(() => expect(mpegts.createPlayer).toHaveBeenCalledTimes(2))
    expect(player.destroy).toHaveBeenCalledTimes(1)
    expect(screen.queryByRole('alert')).not.toBeInTheDocument()

    fireEvent.error(video)
    expect(await screen.findByRole('alert')).toHaveTextContent(
      'The browser could not decode the live stream (PipelineStatus::PIPELINE_ERROR_DECODE: video decode error!).',
    )
    expect(mpegts.createPlayer).toHaveBeenCalledTimes(2)
  })

  it('uses the media element detail for a player media error and does not restart for network errors', async () => {
    mpegts.supported = true
    player.load.mockImplementation(() => undefined)
    player.play.mockImplementation(() => undefined)
    mpegts.createPlayer.mockClear()
    player.on.mockClear()
    const client = new MockIptvApiClient()
    const first = render(<StreamPreview channelId="eight" channelName="Eight" client={client} onClose={vi.fn()} />)
    await waitFor(() => expect(player.on).toHaveBeenCalledTimes(1))
    const video = first.container.querySelector('video')!
    Object.defineProperty(video, 'error', { configurable: true, value: { code: 4, message: 'MEDIA_ELEMENT_ERROR: Format error' } })
    const emitError = player.on.mock.calls[0]![1] as (type: string, detail: string) => void
    act(() => emitError('MediaError', 'MediaMSEError'))
    expect(await screen.findByRole('alert')).toHaveTextContent('could not decode the live stream (MEDIA_ELEMENT_ERROR: Format error)')
    expect(mpegts.createPlayer).toHaveBeenCalledTimes(1)
    first.unmount()

    player.on.mockClear()
    mpegts.createPlayer.mockClear()
    render(<StreamPreview channelId="nine" channelName="Nine" client={client} onClose={vi.fn()} />)
    await waitFor(() => expect(player.on).toHaveBeenCalledTimes(1))
    const emitNetworkError = player.on.mock.calls[0]![1] as (type: string, detail: string) => void
    act(() => emitNetworkError('NetworkError', 'HttpStatusCodeInvalid'))
    expect(await screen.findByRole('alert')).toHaveTextContent('Live stream playback failed: HttpStatusCodeInvalid')
    expect(mpegts.createPlayer).toHaveBeenCalledTimes(1)
  })

  it('reports a generic message for non-Error preview failures', async () => {
    mpegts.supported = true
    const client = new MockIptvApiClient()
    vi.spyOn(client, 'getChannelPreview').mockRejectedValue('unexpected failure')
    render(<StreamPreview channelId="four" channelName="Four" client={client} onClose={vi.fn()} />)
    expect(await screen.findByRole('alert')).toHaveTextContent('Failed to load stream preview.')
  })
})

describe('catalog event subscription', () => {
  it('invalidates caches, writes bounded progress, and closes both sources', async () => {
    EventSourceStub.instances = []
    Object.defineProperty(window, 'EventSource', { configurable: true, value: EventSourceStub })
    const queryClient = new QueryClient()
    const invalidate = vi.spyOn(queryClient, 'invalidateQueries')
    const setData = vi.spyOn(queryClient, 'setQueryData')
    const view = render(<EventSubscriber />, { wrapper: ({ children }) => <QueryWrapper client={queryClient}>{children}</QueryWrapper> })
    expect(screen.getByText('subscribed')).toBeInTheDocument()
    expect(EventSourceStub.instances.map((source) => source.url)).toEqual(['/api/v1/catalog-events', '/api/v1/session-events'])
    const catalog = EventSourceStub.instances[0]!
    const sessions = EventSourceStub.instances[1]!
    catalog.emit('overview')
    catalog.emit('heartbeat')
    sessions.emit('sessions')
    catalog.emit('source-sync-progress', JSON.stringify({
      sourceId: 'source-1',
      jobId: 'job-1',
      status: 'running',
      stage: 'parsing',
      percent: 55,
      message: 'Parse data',
      bytesDownloaded: 123,
      recordsProcessed: 44,
      updatedAt: '2026-08-20T12:00:00Z',
    }))
    catalog.emit('source-sync-progress', '{')
    catalog.emit('source-sync-progress', JSON.stringify({ sourceId: 'source-1' }))
    await waitFor(() => expect(invalidate).toHaveBeenCalledTimes(3))
    expect(setData).toHaveBeenCalledWith(['source-sync-status', 'source-1'], expect.objectContaining({ percent: 55, bytesDownloaded: 123 }))
    view.unmount()
    expect(catalog.close).toHaveBeenCalledOnce()
    expect(sessions.close).toHaveBeenCalledOnce()
  })

  it('does not subscribe when EventSource is unavailable', () => {
    Object.defineProperty(window, 'EventSource', { configurable: true, value: undefined })
    const queryClient = new QueryClient()
    render(<EventSubscriber />, { wrapper: ({ children }) => <QueryWrapper client={queryClient}>{children}</QueryWrapper> })
    expect(screen.getByText('subscribed')).toBeInTheDocument()
  })

  it('writes terminal sync status and defaults missing optional progress fields', async () => {
    EventSourceStub.instances = []
    Object.defineProperty(window, 'EventSource', { configurable: true, value: EventSourceStub })
    const queryClient = new QueryClient()
    const setData = vi.spyOn(queryClient, 'setQueryData')
    const removeQueries = vi.spyOn(queryClient, 'removeQueries')
    render(<EventSubscriber />, { wrapper: ({ children }) => <QueryWrapper client={queryClient}>{children}</QueryWrapper> })
    const catalog = EventSourceStub.instances[0]!

    // A terminal status writes the final state and schedules cache removal.
    catalog.emit('source-sync-progress', JSON.stringify({
      sourceId: 'source-2', jobId: 'job-2', status: 'succeeded', stage: 'completed', percent: 100,
      message: 'Done.', bytesDownloaded: 500, recordsProcessed: 10, updatedAt: '2026-08-20T12:00:00Z',
    }))
    await waitFor(() => expect(setData).toHaveBeenCalledWith(['source-sync-status', 'source-2'], expect.objectContaining({ status: 'succeeded' })))

    // An active status with only required fields defaults the optional fields.
    catalog.emit('source-sync-progress', JSON.stringify({
      sourceId: 'source-3', jobId: 'job-3', status: 'running', stage: 'downloading',
    }))
    await waitFor(() => expect(setData).toHaveBeenCalledWith(['source-sync-status', 'source-3'], expect.objectContaining({
      percent: 0, message: '', bytesDownloaded: 0, recordsProcessed: 0,
    })))
    expect(removeQueries).not.toHaveBeenCalled()
  })
})
