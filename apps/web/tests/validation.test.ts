import { describe, expect, it } from 'vitest'
import { eventTemplateDefaults, eventTemplateSchema, loginSchema, sourceSchema, sourceUpdateSchema } from '@/lib/validation'

describe('management form schemas', () => {
  it('accepts the login values used by the authentication API', () => {
    expect(loginSchema.safeParse({ username: 'operator', password: 'secret' }).success).toBe(true)
  })

  it('reports a useful error for each missing login value', () => {
    const result = loginSchema.safeParse({ username: ' ', password: '' })
    expect(result.success).toBe(false)
    if (result.success) return
    expect(result.error.issues.map((issue) => issue.message)).toEqual([
      'Enter your username.',
      'Enter your password.',
    ])
  })

  it('accepts standard Xtream credentials', () => {
    expect(sourceSchema.safeParse({
      name: 'Prime IPTV',
      kind: 'Xtream',
      endpoint: '',
      serverUrl: 'https://provider.example:8080',
      username: 'operator',
      password: 'secret',
      timezone: 'UTC',
      alternativeBaseUrls: '',
      maxConnections: 1,
    }).success).toBe(true)
  })

  it('accepts a complete advanced Xtream endpoint', () => {
    expect(sourceSchema.safeParse({
      name: 'Prime IPTV',
      kind: 'Xtream',
      endpoint: 'https://provider.example/player_api.php?username=operator&password=secret',
      serverUrl: '',
      username: '',
      password: '',
      timezone: 'UTC',
      alternativeBaseUrls: '',
      maxConnections: 1,
    }).success).toBe(true)
  })

  it('requires all standard Xtream credential fields', () => {
    const result = sourceSchema.safeParse({
      name: 'Prime IPTV',
      kind: 'Xtream',
      endpoint: '',
      serverUrl: 'https://provider.example',
      username: 'operator',
      timezone: 'UTC',
    })
    expect(result.success).toBe(false)
    if (result.success) return
    expect(result.error.issues.some((issue) => issue.path[0] === 'password')).toBe(true)
  })

  it('rejects source values that could not reach a provider', () => {
    const result = sourceSchema.safeParse({ name: 'X', kind: 'M3U', endpoint: 'file:///playlist.m3u', serverUrl: '', username: '', password: '', timezone: 'UTC', alternativeBaseUrls: '', maxConnections: 1 })
    expect(result.success).toBe(false)
    if (result.success) return
    expect(result.error.issues.map((issue) => issue.message)).toEqual([
      'Enter at least two characters.',
      'Use an absolute http(s) URL.',
    ])
  })

  it('rejects whitespace in provider URLs', () => {
    expect(sourceSchema.safeParse({ name: 'Prime IPTV', kind: 'M3U', endpoint: 'https://provider.example/list name.m3u', serverUrl: '', username: '', password: '', timezone: 'UTC' }).success).toBe(false)
  })

  it('covers alternate source connection validation branches', () => {
    const noConnection = sourceSchema.safeParse({ name: 'Prime IPTV', kind: 'Xtream', endpoint: '', serverUrl: '', username: '', password: '', timezone: 'UTC' })
    expect(noConnection.success).toBe(false)
    const invalidCredentialsUrl = sourceSchema.safeParse({ name: 'Prime IPTV', kind: 'Xtream', endpoint: '', serverUrl: 'not-a-url', username: 'operator', password: 'secret', timezone: 'UTC' })
    expect(invalidCredentialsUrl.success).toBe(false)
    const nonXtreamCredentials = sourceSchema.safeParse({ name: 'Prime IPTV', kind: 'M3U', endpoint: '', serverUrl: 'https://provider.example', username: 'operator', password: 'secret', timezone: 'UTC' })
    expect(nonXtreamCredentials.success).toBe(false)
    const nonXtreamInvalidEndpoint = sourceSchema.safeParse({ name: 'Prime IPTV', kind: 'M3U', endpoint: 'relative/path', serverUrl: '', username: '', password: '', timezone: 'UTC' })
    expect(nonXtreamInvalidEndpoint.success).toBe(false)
  })

  it('requires safe provider settings when a source is edited', () => {
    expect(sourceUpdateSchema.safeParse({ maxConnections: 3, playbackPriority: 100, timezone: 'America/Denver', enabled: true, alternativeBaseUrls: '' }).success).toBe(true)
    expect(sourceUpdateSchema.safeParse({ maxConnections: 3, playbackPriority: 1001, timezone: 'UTC', enabled: true, alternativeBaseUrls: '' }).success).toBe(false)
    expect(sourceUpdateSchema.safeParse({ maxConnections: 3, playbackPriority: -1, timezone: 'UTC', enabled: true, alternativeBaseUrls: '' }).success).toBe(false)
    expect(sourceUpdateSchema.safeParse({ maxConnections: 0, timezone: ' ', enabled: true }).success).toBe(false)
  })

  it('validates event template guide settings and exposes API defaults', () => {
    expect(eventTemplateDefaults).toEqual({
      eventDurationHours: 3,
      pastDateGraceHours: 4,
      futureDateDays: 2,
      timezone: 'UTC',
      fillerTitle: 'No programs available',
    })
    expect(eventTemplateSchema.safeParse({
      name: 'nfl', displayName: 'NFL', matchRegex: 'NFL.*', channelNameFormat: '{event}', groupName: 'Sports',
      eventDurationHours: 3, pastDateGraceHours: 4, futureDateDays: 2, timezone: 'America/Denver', fillerTitle: 'Off air',
    }).success).toBe(true)
    expect(eventTemplateSchema.safeParse({
      name: 'nfl', displayName: 'NFL', matchRegex: 'NFL.*', channelNameFormat: '{event}', groupName: 'Sports',
      eventDurationHours: 0, pastDateGraceHours: 4, futureDateDays: 2, timezone: ' ', fillerTitle: '',
    }).success).toBe(false)
  })
})

describe('source schema cross-field rules', () => {
  type SourceKind = 'M3U' | 'Xtream' | 'XMLTV' | 'Network tuner'
  const base: {
    name: string
    kind: SourceKind
    endpoint: string
    serverUrl: string
    username: string
    password: string
    timezone: string
    alternativeBaseUrls: string
    maxConnections: number
  } = {
    name: 'Prime IPTV',
    kind: 'M3U',
    endpoint: '',
    serverUrl: '',
    username: '',
    password: '',
    timezone: 'UTC',
    alternativeBaseUrls: '',
    maxConnections: 1,
  }

  function issues(values: Partial<typeof base>) {
    const result = sourceSchema.safeParse({ ...base, ...values })
    return result.success ? [] : result.error.issues.map((issue) => `${issue.path.join('.')}: ${issue.message}`)
  }

  it.each([
    [
      'a missing Xtream server URL',
      { kind: 'Xtream' as const, username: 'operator', password: 'secret' },
      ['serverUrl: Enter the Xtream server URL.'],
    ],
    [
      'a relative Xtream server URL',
      { kind: 'Xtream' as const, serverUrl: 'provider.example', username: 'operator', password: 'secret' },
      ['serverUrl: Use an absolute http(s) URL.'],
    ],
    [
      'an Xtream server URL with a space',
      { kind: 'Xtream' as const, serverUrl: 'https://provider .example', username: 'operator', password: 'secret' },
      ['serverUrl: Use an absolute http(s) URL.'],
    ],
    [
      'a non-HTTP Xtream server URL',
      { kind: 'Xtream' as const, serverUrl: 'ftp://provider.example', username: 'operator', password: 'secret' },
      ['serverUrl: Use an absolute http(s) URL.'],
    ],
    [
      'missing Xtream username and password',
      { kind: 'Xtream' as const, serverUrl: 'https://provider.example' },
      ['username: Enter the Xtream username.', 'password: Enter the Xtream password.'],
    ],
    [
      'Xtream credentials together with an endpoint',
      {
        kind: 'Xtream' as const,
        serverUrl: 'https://provider.example',
        username: 'operator',
        password: 'secret',
        endpoint: 'https://provider.example/player_api.php',
      },
      ['endpoint: Use credentials or the advanced endpoint.'],
    ],
    [
      'an Xtream source with no credentials or endpoint',
      { kind: 'Xtream' as const },
      ['serverUrl: Enter Xtream credentials or an advanced endpoint.'],
    ],
    [
      'a relative advanced Xtream endpoint',
      { kind: 'Xtream' as const, endpoint: 'player_api.php' },
      ['endpoint: Use an absolute http(s) URL.'],
    ],
    [
      'Xtream credentials on an M3U source',
      { username: 'operator', endpoint: 'https://provider.example/list.m3u' },
      ['serverUrl: Xtream credentials require an Xtream source.'],
    ],
    [
      'an M3U source with no endpoint',
      {},
      ['endpoint: Enter an endpoint URL.'],
    ],
    [
      'a relative XMLTV endpoint',
      { kind: 'XMLTV' as const, endpoint: 'guide.xml' },
      ['endpoint: Use an absolute http(s) URL.'],
    ],
  ])('rejects %s', (_label, values, expected) => {
    expect(issues(values)).toEqual(expected)
  })

  it('accepts an absolute endpoint for a network tuner', () => {
    expect(issues({ kind: 'Network tuner', endpoint: 'http://192.0.2.10/lineup.json' })).toEqual([])
  })
})
