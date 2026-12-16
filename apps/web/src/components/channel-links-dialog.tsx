import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query'
import { ArrowDown, ArrowUp, Link2, Unlink, X } from 'lucide-react'
import { useState } from 'react'
import { Badge } from '@/components/ui/badge'
import { Button } from '@/components/ui/button'
import { Card, CardContent, CardHeader } from '@/components/ui/card'
import { Input } from '@/components/ui/input'
import type { ChannelLink, ChannelLinkInput, IptvApiClient } from '@/lib/api/types'
import { useDebouncedValue } from '@/lib/hooks/use-debounced-value'

const healthTones = {
  alive: 'success',
  checking: 'info',
  unknown: 'warning',
} as const

export function isActiveLink(link: ChannelLink) {
  return link.reviewStatus === 'applied' || link.reviewStatus === 'manual'
}

function StreamHealth({ health }: { health: string | null }) {
  if (health === null) return <Badge>no streams</Badge>
  const tone = health in healthTones ? healthTones[health as keyof typeof healthTones] : 'danger'
  return <Badge tone={tone}>{health}</Badge>
}

/** Lists, links, unlinks, and reorders the fallback channels of one channel. */
export function ChannelLinksDialog({
  client,
  channelId,
  channelName,
  onClose,
}: {
  client: IptvApiClient
  channelId: string
  channelName: string
  onClose: () => void
}) {
  const queryClient = useQueryClient()
  const queryKey = ['channel-links', channelId]
  const linksQuery = useQuery({ queryKey, queryFn: () => client.getChannelLinks(channelId) })
  const [search, setSearch] = useState('')
  const debouncedSearch = useDebouncedValue(search.trim(), 300)
  const candidatesQuery = useQuery({
    queryKey: ['channels', { search: debouncedSearch, limit: 10 }],
    queryFn: () => client.getChannels({ search: debouncedSearch, limit: 10 }),
    enabled: debouncedSearch.length >= 2,
  })
  const save = useMutation({
    mutationFn: async (changes: { linkedChannelId: string; input: ChannelLinkInput }[]) => {
      let links: ChannelLink[] = []
      for (const change of changes) {
        links = await client.setChannelLink(channelId, change.linkedChannelId, change.input)
      }
      return links
    },
    onSuccess: (links) => queryClient.setQueryData(queryKey, links),
  })

  const links = linksQuery.data ?? []
  const active = links.filter(isActiveLink)
  const inactive = links.filter((link) => !isActiveLink(link))
  const linkedIds = new Set([channelId, ...links.map((link) => link.linkedChannelId)])
  const candidates = (candidatesQuery.data?.items ?? []).filter((channel) => !linkedIds.has(channel.id))

  const move = (index: number, offset: number) => {
    const order = [...active]
    const [item] = order.splice(index, 1)
    if (!item) return
    order.splice(index + offset, 0, item)
    save.mutate(order.map((link, position) => ({ linkedChannelId: link.linkedChannelId, input: { decision: 'link', position } })))
  }
  const link = (linkedChannelId: string) => save.mutate([{ linkedChannelId, input: { decision: 'link', position: active.length } }])
  const unlink = (linkedChannelId: string) => save.mutate([{ linkedChannelId, input: { decision: 'unlink' } }])

  return (
    <div className="fixed inset-0 z-50 flex items-center justify-center bg-black/60 p-4" role="dialog" aria-modal="true" aria-label={`Linked sources for ${channelName}`}>
      <Card className="max-h-[90vh] w-full max-w-2xl overflow-y-auto">
        <CardHeader className="flex flex-row items-start justify-between gap-4">
          <div>
            <h2 className="font-semibold text-white">Linked sources for {channelName}</h2>
            <p className="mt-1 text-xs text-slate-400">
              The relay uses the streams of linked channels when this channel fails. The guide and lineup stay on this channel.
            </p>
          </div>
          <Button variant="ghost" size="icon" aria-label="Close linked sources" onClick={onClose}>
            <X aria-hidden="true" className="size-4" />
          </Button>
        </CardHeader>
        <CardContent className="space-y-5">
          {save.isError ? (
            <p role="alert" className="rounded-lg border border-red-400/20 bg-red-400/8 p-3 text-sm text-red-200">
              {save.error instanceof Error ? save.error.message : 'The link did not change.'}
            </p>
          ) : null}
          <section aria-label="Active links">
            <h3 className="mb-2 text-xs font-semibold uppercase tracking-wide text-slate-400">Fallback order</h3>
            {linksQuery.isLoading ? <p className="text-sm text-slate-500">Loading links…</p> : null}
            {!linksQuery.isLoading && active.length === 0 ? <p className="text-sm text-slate-500">No linked sources.</p> : null}
            <ol className="space-y-2">
              {active.map((item, index) => (
                <li key={item.linkedChannelId} className="flex flex-wrap items-center gap-2 rounded-lg border border-white/8 p-2">
                  <span className="w-6 font-mono text-xs text-slate-500">{index + 1}</span>
                  <div className="min-w-0 flex-1">
                    <p className="truncate text-sm text-white">{item.linkedChannelName}</p>
                    <p className="text-xs text-slate-500">
                      {item.providerName ?? 'No provider'} · {item.method}
                    </p>
                  </div>
                  <StreamHealth health={item.streamHealth} />
                  <Button variant="ghost" size="sm" disabled={index === 0 || save.isPending} aria-label={`Move ${item.linkedChannelName} up`} onClick={() => move(index, -1)}>
                    <ArrowUp aria-hidden="true" className="size-4" />
                  </Button>
                  <Button variant="ghost" size="sm" disabled={index === active.length - 1 || save.isPending} aria-label={`Move ${item.linkedChannelName} down`} onClick={() => move(index, 1)}>
                    <ArrowDown aria-hidden="true" className="size-4" />
                  </Button>
                  <Button variant="danger" size="sm" disabled={save.isPending} aria-label={`Unlink ${item.linkedChannelName}`} onClick={() => unlink(item.linkedChannelId)}>
                    <Unlink aria-hidden="true" className="size-4" />
                  </Button>
                </li>
              ))}
            </ol>
          </section>
          {inactive.length > 0 ? (
            <section aria-label="Suggested and rejected links">
              <h3 className="mb-2 text-xs font-semibold uppercase tracking-wide text-slate-400">Suggested and rejected</h3>
              <ul className="space-y-2">
                {inactive.map((item) => (
                  <li key={item.linkedChannelId} className="flex flex-wrap items-center gap-2 rounded-lg border border-white/8 p-2">
                    <div className="min-w-0 flex-1">
                      <p className="truncate text-sm text-white">{item.linkedChannelName}</p>
                      <p className="text-xs text-slate-500">
                        {item.providerName ?? 'No provider'} · {item.reviewStatus === 'review' ? `suggested (${Math.round(item.confidence * 100)}%)` : 'rejected'}
                      </p>
                    </div>
                    <StreamHealth health={item.streamHealth} />
                    <Button variant="secondary" size="sm" disabled={save.isPending} aria-label={`Link ${item.linkedChannelName}`} onClick={() => link(item.linkedChannelId)}>
                      <Link2 aria-hidden="true" className="size-4" /> Link
                    </Button>
                    {item.reviewStatus === 'review' ? (
                      <Button variant="ghost" size="sm" disabled={save.isPending} aria-label={`Reject ${item.linkedChannelName}`} onClick={() => unlink(item.linkedChannelId)}>
                        Reject
                      </Button>
                    ) : null}
                  </li>
                ))}
              </ul>
            </section>
          ) : null}
          <section aria-label="Add a linked source">
            <h3 className="mb-2 text-xs font-semibold uppercase tracking-wide text-slate-400">Add a source</h3>
            <Input
              aria-label="Search channels to link"
              placeholder="Search channels"
              value={search}
              onChange={(event) => setSearch(event.target.value)}
            />
            <ul className="mt-2 space-y-1">
              {candidates.map((channel) => (
                <li key={channel.id} className="flex items-center gap-2">
                  <span className="min-w-0 flex-1 truncate text-sm text-slate-200">
                    {channel.outputName}
                    <span className="ml-2 text-xs text-slate-500">{channel.providers.join(', ')}</span>
                  </span>
                  <Button variant="secondary" size="sm" disabled={save.isPending} aria-label={`Link ${channel.outputName}`} onClick={() => { link(channel.id); setSearch('') }}>
                    <Link2 aria-hidden="true" className="size-4" /> Link
                  </Button>
                </li>
              ))}
            </ul>
          </section>
        </CardContent>
      </Card>
    </div>
  )
}
