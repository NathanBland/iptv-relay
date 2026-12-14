import { useQuery } from '@tanstack/react-query'
import { useEffect } from 'react'
import { Combobox } from '@/components/ui/combobox'
import { apiClient } from '@/lib/api/client'
import { apiQueries } from '@/lib/api/queries'
import type { IptvApiClient } from '@/lib/api/types'
import { cn } from '@/lib/utils'

interface ProviderFilterProps {
  value: string
  onChange: (value: string) => void
  client?: IptvApiClient
  className?: string
}

/** Combobox that limits a page to channels with a stream from one provider account. */
export function ProviderFilter({ value, onChange, client = apiClient, className }: ProviderFilterProps) {
  const sourcesQuery = useQuery(apiQueries(client).sources)
  const providers = (sourcesQuery.data ?? []).filter((source) => source.kind !== 'XMLTV')

  // Clear a stored selection when that provider no longer exists.
  useEffect(() => {
    if (value && sourcesQuery.data && !sourcesQuery.data.some((source) => source.id === value)) onChange('')
  }, [value, sourcesQuery.data, onChange])

  return (
    <div className={cn('sm:w-56', className)}>
      <Combobox
        ariaLabel="Filter by provider"
        placeholder="All providers"
        searchPlaceholder="Search providers…"
        emptyText="No providers found."
        value={value}
        onChange={onChange}
        items={[
          { value: '', label: 'All providers' },
          ...providers.map((source) => ({
            value: source.id,
            label: source.name,
            hint: source.enabled ? source.kind : `${source.kind} · disabled`,
          })),
        ]}
      />
    </div>
  )
}
