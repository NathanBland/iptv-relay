import { useEffect, useRef, useState, type Dispatch, type SetStateAction } from 'react'
import mpegts from 'mpegts.js'
import { AlertCircle, Loader2, Play, Square, X } from 'lucide-react'
import { Button } from '@/components/ui/button'
import { Card } from '@/components/ui/card'
import type { IptvApiClient } from '@/lib/api/types'

interface StreamPreviewProps {
  channelId: string
  channelName: string
  client: IptvApiClient
  onClose: () => void
}

type PreviewStatus = 'loading' | 'ready' | 'playing' | 'error' | 'stopped'

/** The number of times the preview starts a new player after a decode error. */
const MAX_DECODE_RESTARTS = 1
/** The `MediaError.MEDIA_ERR_DECODE` code. */
const MEDIA_ERR_DECODE = 3

/** Describes a media element error and includes the browser detail when it exists. */
function describeMediaError(error: MediaError | null): string {
  const detail = error?.message ? ` (${error.message})` : ''
  return `The browser could not decode the live stream${detail}.`
}

/**
 * Describes a rejected `HTMLMediaElement.play()` call.
 * Returns `null` when the browser blocked autoplay, because a tap on the native play control can still start playback.
 */
function describePlayRejection(reason: unknown): string | null {
  const name = reason instanceof DOMException || reason instanceof Error ? reason.name : ''
  if (name === 'NotAllowedError') return null
  const detail = reason instanceof Error || reason instanceof DOMException ? reason.message : ''
  if (name && detail) return `The browser could not start live playback (${name}: ${detail}).`
  if (name) return `The browser could not start live playback (${name}).`
  return 'The browser could not start live playback.'
}

function applyPlayRejection(
  reason: unknown,
  setStatus: Dispatch<SetStateAction<PreviewStatus>>,
  setError: Dispatch<SetStateAction<string>>,
) {
  const message = describePlayRejection(reason)
  if (message === null) {
    setStatus((current) => (current === 'playing' ? current : 'ready'))
    return
  }
  setStatus('error')
  setError(message)
}

export function StreamPreview({ channelId, channelName, client, onClose }: StreamPreviewProps) {
  const videoRef = useRef<HTMLVideoElement>(null)
  const playerRef = useRef<ReturnType<typeof mpegts.createPlayer> | null>(null)
  const [status, setStatus] = useState<PreviewStatus>('loading')
  const [error, setError] = useState('')
  const [attempt, setAttempt] = useState(0)

  useEffect(() => {
    let cancelled = false
    let failed = false
    let removeVideoListeners = () => {}
    let removePlayerListener = () => {}

    async function startPlayback() {
      try {
        const preview = await client.getChannelPreview(channelId)
        if (cancelled) return

        if (!mpegts.getFeatureList().mseLivePlayback) {
          setStatus('error')
          setError('Your browser does not support MPEG-TS live playback via Media Source Extensions.')
          return
        }

        const video = videoRef.current
        if (!video) return

        // Mobile browsers allow autoplay only for muted media. Set the property directly so that the policy check sees it.
        video.muted = true
        video.defaultMuted = true

        // A decode error can come from one damaged part of a live stream. Start a new player one time before the preview shows the error.
        const fail = (message: string, canRestart: boolean) => {
          if (cancelled || failed) return
          failed = true
          if (canRestart && attempt < MAX_DECODE_RESTARTS) {
            setStatus('loading')
            setError('')
            setAttempt(attempt + 1)
            return
          }
          setStatus('error')
          setError(message)
        }

        const handlePlaying = () => setStatus('playing')
        const handleMediaError = () => fail(describeMediaError(video.error), video.error?.code === MEDIA_ERR_DECODE)
        video.addEventListener('playing', handlePlaying)
        video.addEventListener('error', handleMediaError)
        removeVideoListeners = () => {
          video.removeEventListener('playing', handlePlaying)
          video.removeEventListener('error', handleMediaError)
        }

        const player = mpegts.createPlayer({
          type: 'mpegts',
          isLive: true,
          url: preview.streamUrl,
          cors: true,
        }, {
          liveBufferLatencyChasing: true,
          liveBufferLatencyMaxLatency: 1.5,
          liveBufferLatencyMinRemain: 0.3,
        })

        const handlePlayerError = (type: string, detail: string) => {
          const isMediaError = type === mpegts.ErrorTypes.MEDIA_ERROR
          // The media element error has the browser detail. The player error only names the player module.
          if (isMediaError && video.error) {
            handleMediaError()
            return
          }
          fail(`Live stream playback failed: ${detail}`, isMediaError)
        }
        player.on(mpegts.Events.ERROR, handlePlayerError)
        removePlayerListener = () => player.off(mpegts.Events.ERROR, handlePlayerError)

        player.attachMediaElement(video)
        player.load()
        void Promise.resolve(player.play()).catch((reason: unknown) => {
          if (!cancelled) applyPlayRejection(reason, setStatus, setError)
        })
        playerRef.current = player
      } catch (err) {
        if (cancelled) return
        setStatus('error')
        setError(err instanceof Error ? err.message : 'Failed to load stream preview.')
      }
    }

    startPlayback()

    return () => {
      cancelled = true
      const player = playerRef.current
      removeVideoListeners()
      removePlayerListener()
      if (player) {
        try {
          player.pause()
          player.unload()
          player.detachMediaElement()
          player.destroy()
        } catch { /* player already destroyed */ }
        playerRef.current = null
      }
    }
  }, [attempt, channelId, client])

  function handleStop() {
    const player = playerRef.current
    if (player) {
      try {
        player.pause()
        player.unload()
      } catch { /* ignore */ }
    }
    setStatus('stopped')
  }

  function handleResume() {
    const player = playerRef.current
    const video = videoRef.current
    if (player && video) {
      try {
        player.load()
        setStatus('loading')
        void Promise.resolve(player.play()).catch((reason: unknown) => applyPlayRejection(reason, setStatus, setError))
      } catch {
        setStatus('error')
        setError('Failed to resume playback.')
      }
    }
  }

  return (
    <Card className="mb-4 overflow-hidden">
      <div className="flex items-center justify-between border-b border-white/8 p-3">
        <div className="flex items-center gap-2">
          <p className="text-sm font-semibold text-white">Preview: {channelName}</p>
          {status === 'loading' && <Loader2 aria-hidden="true" className="size-4 animate-spin text-ocean-400" />}
          {status === 'playing' && <span className="text-xs text-emerald-400">Live</span>}
          {status === 'ready' && <span className="text-xs text-slate-400">Ready</span>}
          {status === 'error' && <AlertCircle aria-hidden="true" className="size-4 text-rose-400" />}
          {status === 'stopped' && <span className="text-xs text-slate-500">Stopped</span>}
        </div>
        <div className="flex gap-2">
          {(status === 'playing' || status === 'ready') && (
            <Button variant="ghost" size="sm" onClick={handleStop}>
              <Square aria-hidden="true" className="size-4" /> Stop
            </Button>
          )}
          {status === 'stopped' && (
            <Button variant="ghost" size="sm" onClick={handleResume}>
              <Play aria-hidden="true" className="size-4" /> Resume
            </Button>
          )}
          <Button variant="ghost" size="sm" onClick={onClose}>
            <X aria-hidden="true" className="size-4" /> Close
          </Button>
        </div>
      </div>
      <div className="relative bg-black">
        <video ref={videoRef} className="mx-auto max-h-64 w-full" controls muted playsInline />
        {status === 'error' && (
          <div role="alert" className="p-4 text-sm text-rose-300">
            {error}
          </div>
        )}
        {status === 'ready' && (
          <p className="p-4 text-sm text-slate-300">
            Your browser blocked autoplay. Tap play on the video to start the preview.
          </p>
        )}
        {status === 'loading' && (
          <div className="flex items-center justify-center p-8 text-sm text-slate-500">
            <Loader2 aria-hidden="true" className="mr-2 size-4 animate-spin" /> Connecting to stream…
          </div>
        )}
      </div>
    </Card>
  )
}
