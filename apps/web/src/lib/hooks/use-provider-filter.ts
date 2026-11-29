import { useCallback, useSyncExternalStore } from 'react'

const STORAGE_KEY = 'iptv-relay.provider-filter'
const listeners = new Set<() => void>()
let memoryValue = ''

function readValue(): string {
  try {
    return window.localStorage.getItem(STORAGE_KEY) ?? ''
  } catch {
    return memoryValue
  }
}

function writeValue(value: string) {
  memoryValue = value
  try {
    if (value) window.localStorage.setItem(STORAGE_KEY, value)
    else window.localStorage.removeItem(STORAGE_KEY)
  } catch {
    // Storage can be blocked. The in-memory value still works for this tab.
  }
  for (const listener of listeners) listener()
}

function subscribe(listener: () => void) {
  listeners.add(listener)
  return () => listeners.delete(listener)
}

/**
 * Returns the selected provider account ID, or an empty string for all providers.
 * The selection is shared by all pages and kept across reloads when storage is available.
 */
export function useProviderFilter(): [string, (value: string) => void] {
  const value = useSyncExternalStore(subscribe, readValue, () => '')
  const setValue = useCallback((next: string) => writeValue(next), [])
  return [value, setValue]
}
