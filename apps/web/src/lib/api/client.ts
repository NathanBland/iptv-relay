import {
  mockChannels,
  mockEffectiveSettings,
  mockJobs,
  mockOperatorApiTokens,
  mockOperatorOverrides,
  mockOperatorRevisions,
  mockOperatorScope,
  mockOverview,
  mockProgrammes,
  mockRegionPrefixes,
  mockRegionSettings,
  mockSessions,
  mockSources,
  mockSettingSchema,
} from './mock-data'
import type {
  Channel,
  ChannelLink,
  ChannelLinkInput,
  ChannelPage,
  ChannelPreview,
  ChannelQuery,
  AuthStatus,
  CreateEventTemplateInput,
  CreateLineupTemplateInput,
  EffectiveSettingsResponse,
  DynamicEvent,
  EventChannel,
  EventScanResult,
  EventTemplate,
  EventTemplateSuggestion,
  Group,
  IptvApiClient,
  IssuedOperatorApiToken,
  JellyfinSetup,
  Job,
  LineupTemplate,
  OperatorApiToken,
  CreateOperatorApiTokenInput,
  RotateOperatorApiTokenInput,
  OperatorOverridesResponse,
  OperatorOverrideMap,
  OperatorRevisionResponse,
  OperatorScopeResponse,
  OperatorSettingScope,
  Overview,
  LoginInput,
  Page,
  Programme,
  ProgrammePage,
  ProgrammeQuery,
  EpgMapping,
  EpgMappingPage,
  EpgReconcileResult,
  ReconciliationRevision,
  ReconciliationRollbackInput,
  ReconciliationRollbackResult,
  EpgChannelSearchResult,
  ReviewCandidate,
  UnmappedChannel,
  UnmappedChannelPage,
  RotateJellyfinTokenInput,
  SaveResult,
  Session,
  SupportBundle,
  SupportLogEntry,
  SettingDefinition,
  Source,
  SourceInput,
  SourceSyncStatus,
  SourceUpdateInput,
  ProblemDetails,
  StreamHealthItem,
  StreamHealthPage,
  StreamHealthStats,
  BestStream,
  UpdateEventTemplateInput,
  User,
  CreateUserInput,
  UpdateUserInput,
  ChannelAlias,
  ChannelAliasPage,
  CreateChannelAliasInput,
  ResolveAliasResult,
  RecordingRule,
  CreateRecordingRuleInput,
  Recording,
  RecordingPage,
  CreateRecordingInput,
  RecordingStats,
  RegionSettings,
  RegionSettingsResponse,
  ReplaceOperatorScopeInput,
  RollbackOperatorScopeInput,
  StreamProfile,
  CreateStreamProfileInput,
} from './types'

type Fetcher = (input: RequestInfo | URL, init?: RequestInit) => Promise<Response>
type UnauthorizedHandler = (apiPath: string) => void
type CsrfTokenReader = () => string | undefined
type JsonRecord = Record<string, unknown>

const API_PATHS = {
  authStatus: '/api/v1/auth/status',
  login: '/api/v1/auth/login',
  logout: '/api/v1/auth/logout',
  operatorApiTokens: '/api/v1/auth/tokens',
  system: '/api/v1/system',
  settingsSchema: '/api/v1/settings/schema',
  settingsEffective: '/api/v1/settings/effective',
  settingsOverrides: '/api/v1/settings/overrides',
  sources: '/api/v1/sources',
  channels: '/api/v1/channels',
  programmes: '/api/v1/programmes',
  events: '/api/v1/events',
  eventTemplates: '/api/v1/event-templates',
  eventChannels: '/api/v1/event-channels',
  lineupTemplates: '/api/v1/lineup-templates',
  sessions: '/api/v1/sessions',
  jobs: '/api/v1/jobs',
  supportBundle: '/api/v1/support/bundle',
  supportLogs: '/api/v1/support/logs',
  jellyfinSetup: '/api/v1/jellyfin/setup',
  groups: '/api/v1/groups',
  regionSettings: '/api/v1/region-settings',
  streamsHealth: '/api/v1/streams/health',
  streamsHealthStats: '/api/v1/streams/health/stats',
  streamsHealthCheck: '/api/v1/streams/health/check',
  streamsRank: '/api/v1/streams/rank',
  users: '/api/v1/users',
  channelAliases: '/api/v1/channel-aliases',
  recordings: '/api/v1/recordings',
  recordingRules: '/api/v1/recordings/rules',
  recordingStats: '/api/v1/recordings/stats',
  streamProfiles: '/api/v1/stream-profiles',
} as const

const MUTATION_METHODS = new Set(['POST', 'PUT', 'PATCH', 'DELETE'])

function hasControlCharacter(value: string) {
  return [...value].some((character) => {
    const codePoint = character.codePointAt(0) ?? 0
    return codePoint <= 0x1f || codePoint === 0x7f
  })
}

export function safeNextPath(value: unknown) {
  if (
    typeof value !== 'string'
    || !value.startsWith('/')
    || value.startsWith('//')
    || value.includes('\\')
    || hasControlCharacter(value)
  ) return '/'

  const pathname = value.split(/[?#]/, 1)[0]?.replace(/\/+$/, '') || '/'
  return pathname === '/login' ? '/' : value
}

export function readCsrfCookie(cookie = typeof document === 'undefined' ? '' : document.cookie) {
  const encoded = cookie
    .split(';')
    .map((part) => part.trim())
    .find((part) => part.startsWith('iptv_csrf='))
    ?.slice('iptv_csrf='.length)
  if (!encoded) return undefined
  try {
    const token = decodeURIComponent(encoded)
    return token && token.length <= 1_024 && !/[\r\n]/.test(token) ? token : undefined
  } catch {
    return undefined
  }
}

function redirectToLogin(apiPath: string) {
  if (typeof window === 'undefined' || apiPath.startsWith('/api/v1/auth/') || window.location.pathname === '/login') return
  const next = safeNextPath(`${window.location.pathname}${window.location.search}${window.location.hash}`)
  window.location.assign(`/login?next=${encodeURIComponent(next)}`)
}

function isRecord(value: unknown): value is JsonRecord {
  return typeof value === 'object' && value !== null && !Array.isArray(value)
}

function boundedString(value: unknown, fallback: string, maxLength: number) {
  return typeof value === 'string' && value.trim() ? value.trim().slice(0, maxLength) : fallback
}

function optionalBoundedString(value: unknown, maxLength: number) {
  return typeof value === 'string' && value.trim() ? value.trim().slice(0, maxLength) : undefined
}

export class IptvApiError extends Error {
  readonly problem: ProblemDetails

  constructor(problem: ProblemDetails) {
    super(problem.detail ?? problem.title)
    this.name = 'IptvApiError'
    this.problem = problem
  }
}

function invalidResponse(detail: string) {
  return new IptvApiError({
    type: 'urn:iptv:error:invalid-response',
    title: 'Invalid API response',
    status: 502,
    detail,
  })
}

function asObject<T>(value: unknown, resource: string): T {
  if (!isRecord(value)) throw invalidResponse(`${resource} must be a JSON object.`)
  return value as T
}

function asObjectArray<T>(value: unknown, resource: string): T[] {
  if (!Array.isArray(value) || !value.every(isRecord)) {
    throw invalidResponse(`${resource} must be a JSON array of objects.`)
  }
  return value as T[]
}

function asPage<T>(value: unknown, resource: string): Page<T> {
  if (!isRecord(value)) throw invalidResponse(`${resource} must be a JSON object.`)
  const total = typeof value.total === 'number' ? value.total : 0
  const limit = typeof value.limit === 'number' ? value.limit : 0
  const offset = typeof value.offset === 'number' ? value.offset : 0
  const items = asObjectArray<T>(value.items, `${resource} items`)
  return { total, limit, offset, items }
}

function operatorScopePath(scope: OperatorSettingScope, scopeId: string): string {
  if (scope === 'global') return `${API_PATHS.settingsOverrides}/global`
  const encoded = encodeURIComponent(scopeId)
  return scope === 'provider'
    ? `${API_PATHS.settingsOverrides}/providers/${encoded}`
    : `${API_PATHS.settingsOverrides}/groups/${encoded}`
}

function decodeJellyfinSetup(value: unknown): JellyfinSetup {
  const record = asObject<JellyfinSetup>(value, 'Jellyfin setup response')
  if (typeof record.status !== 'string' || (record.status !== 'available' && record.status !== 'regeneration-required')) {
    throw invalidResponse('Jellyfin setup response must include a valid status.')
  }
  if (typeof record.guideDaysMax !== 'number') {
    throw invalidResponse('Jellyfin setup response must include guideDaysMax.')
  }
  const optionalUrl = (key: string): string | undefined => (typeof record[key as keyof JellyfinSetup] === 'string' ? record[key as keyof JellyfinSetup] as string : undefined)
  return {
    status: record.status,
    playlistUrl: optionalUrl('playlistUrl'),
    xmltvUrl: optionalUrl('xmltvUrl'),
    hdhrDeviceUrl: optionalUrl('hdhrDeviceUrl'),
    guideDaysMax: record.guideDaysMax,
  }
}

function buildQueryString(params: Record<string, unknown>): string {
  const entries = Object.entries(params).filter(([, value]) => value !== undefined && value !== null && value !== '')
  if (entries.length === 0) return ''
  const search = new URLSearchParams()
  for (const [key, value] of entries) search.set(key, String(value))
  return `?${search.toString()}`
}

async function problemFromResponse(response: Response): Promise<IptvApiError> {
  const fallbackTitle = boundedString(response.statusText, 'Request failed', 160)
  const contentType = response.headers.get('content-type')?.toLowerCase() ?? ''
  let payload: unknown

  if (contentType.includes('json')) {
    try {
      payload = await response.json()
    } catch {
      payload = undefined
    }
  }

  const problem = isRecord(payload) ? payload : {}
  const detail = optionalBoundedString(problem.detail, 500)
  const instance = optionalBoundedString(problem.instance, 500)
  return new IptvApiError({
    type: boundedString(problem.type, 'about:blank', 500),
    title: boundedString(problem.title, fallbackTitle, 160),
    status: response.status,
    ...(detail ? { detail } : {}),
    ...(instance ? { instance } : {}),
  })
}

export class FetchIptvApiClient implements IptvApiClient {
  private readonly fetcher: Fetcher
  private readonly onUnauthorized: UnauthorizedHandler
  private readonly readCsrfToken: CsrfTokenReader
  private redirectingToLogin = false

  constructor(fetcher: Fetcher = globalThis.fetch.bind(globalThis), options: {
    onUnauthorized?: UnauthorizedHandler
    readCsrfToken?: CsrfTokenReader
  } = {}) {
    this.fetcher = fetcher
    this.onUnauthorized = options.onUnauthorized ?? redirectToLogin
    this.readCsrfToken = options.readCsrfToken ?? readCsrfCookie
  }

  private async request<T>(path: string, decode: (value: unknown) => T, init: RequestInit = {}, allowMissingCsrf = false): Promise<T> {
    const headers = new Headers(init.headers)
    headers.set('Accept', 'application/json, application/problem+json')
    const method = init.method?.toUpperCase() ?? 'GET'
    if (init.body !== undefined) headers.set('Content-Type', 'application/json')
    if (MUTATION_METHODS.has(method)) {
      const csrfToken = this.readCsrfToken()
      if (!csrfToken && !allowMissingCsrf) {
        throw new IptvApiError({
          type: 'urn:iptv:error:missing-csrf-token',
          title: 'CSRF token unavailable',
          status: 403,
          detail: 'Refresh the page before retrying this request.',
        })
      }
      if (csrfToken) headers.set('X-CSRF-Token', csrfToken)
    }

    let response: Response
    try {
      response = await this.fetcher(path, {
        ...init,
        headers,
        credentials: 'same-origin',
      })
    } catch {
      throw new IptvApiError({
        type: 'urn:iptv:error:network',
        title: 'Unable to reach the IPTV API',
        status: 0,
        detail: 'The same-origin API request failed before a response was received.',
      })
    }

    if (!response.ok) {
      if (response.status === 401 && !path.startsWith('/api/v1/auth/') && !this.redirectingToLogin) {
        this.redirectingToLogin = true
        this.onUnauthorized(path)
      }
      throw await problemFromResponse(response)
    }

    let payload: unknown
    try {
      payload = response.status === 204 ? undefined : await response.json()
    } catch {
      throw invalidResponse('The server did not return valid JSON.')
    }
    return decode(payload)
  }

  async getAuthStatus(): Promise<AuthStatus> {
    return this.request(API_PATHS.authStatus, (value) => asObject<AuthStatus>(value, 'Auth status response'))
  }

  async login(input: LoginInput): Promise<AuthStatus> {
    return this.request(API_PATHS.login, (value) => asObject<AuthStatus>(value, 'Login response'), {
      method: 'POST',
      body: JSON.stringify(input),
    })
  }

  async logout(): Promise<SaveResult> {
    return this.request(API_PATHS.logout, (value) => asObject<SaveResult>(value, 'Logout response'), {
      method: 'POST',
      body: JSON.stringify({}),
    })
  }

  async getOperatorApiTokens(): Promise<OperatorApiToken[]> {
    return this.request(API_PATHS.operatorApiTokens, (value) => asObjectArray<OperatorApiToken>(value, 'Operator API tokens response'))
  }

  async createOperatorApiToken(input: CreateOperatorApiTokenInput): Promise<IssuedOperatorApiToken> {
    return this.request(API_PATHS.operatorApiTokens, (value) => asObject<IssuedOperatorApiToken>(value, 'Operator API token create response'), {
      method: 'POST',
      body: JSON.stringify(input),
    })
  }

  async rotateOperatorApiToken(id: string, input?: RotateOperatorApiTokenInput): Promise<IssuedOperatorApiToken> {
    return this.request(`${API_PATHS.operatorApiTokens}/${encodeURIComponent(id)}/rotate`, (value) => asObject<IssuedOperatorApiToken>(value, 'Operator API token rotate response'), {
      method: 'POST',
      body: JSON.stringify(input ?? {}),
    })
  }

  async revokeOperatorApiToken(id: string): Promise<void> {
    return this.request(`${API_PATHS.operatorApiTokens}/${encodeURIComponent(id)}/revoke`, () => undefined, {
      method: 'POST',
    })
  }

  async getOverview(): Promise<Overview> {
    return this.request(API_PATHS.system, (value) => asObject<Overview>(value, 'System response'))
  }

  async getSources(): Promise<Source[]> {
    return this.request(API_PATHS.sources, (value) => asObjectArray<Source>(value, 'Sources response'))
  }

  async createSource(input: SourceInput): Promise<Source> {
    return this.request(API_PATHS.sources, (value) => asObject<Source>(value, 'Source response'), {
      method: 'POST',
      body: JSON.stringify(input),
    })
  }

  async deleteSource(id: string): Promise<void> {
    await this.deleteResource(`${API_PATHS.sources}/${encodeURIComponent(id)}`, 'Source')
  }

  async setSourceRefreshInterval(id: string, refreshIntervalSeconds: number): Promise<void> {
    const csrfToken = this.readCsrfToken()
    if (!csrfToken) {
      throw new IptvApiError({
        type: 'urn:iptv:error:missing-csrf-token',
        title: 'CSRF token unavailable',
        status: 400,
        detail: 'Sign in before you change source settings.',
      })
    }
    const headers = new Headers()
    headers.set('Content-Type', 'application/json')
    headers.set('Accept', 'application/json, application/problem+json')
    headers.set('X-CSRF-Token', csrfToken)
    let response: Response
    try {
      response = await this.fetcher(
        `${API_PATHS.sources}/${encodeURIComponent(id)}/refresh-interval`,
        {
          method: 'PATCH',
          headers,
          body: JSON.stringify({ refreshIntervalSeconds }),
          credentials: 'same-origin',
        },
      )
    } catch {
      throw new IptvApiError({
        type: 'urn:iptv:error:network',
        title: 'Unable to reach the IPTV API',
        status: 0,
        detail: 'The same-origin API request failed before a response was received.',
      })
    }
    if (!response.ok) {
      throw await problemFromResponse(response)
    }
  }

  async triggerSourceSync(id: string): Promise<{ jobId: string; message: string }> {
    const csrfToken = this.readCsrfToken()
    if (!csrfToken) {
      throw new IptvApiError({
        type: 'urn:iptv:error:missing-csrf-token',
        title: 'CSRF token unavailable',
        status: 400,
        detail: 'Sign in before you sync a source.',
      })
    }
    const headers = new Headers()
    headers.set('Accept', 'application/json, application/problem+json')
    headers.set('X-CSRF-Token', csrfToken)
    let response: Response
    try {
      response = await this.fetcher(
        `${API_PATHS.sources}/${encodeURIComponent(id)}/sync`,
        {
          method: 'POST',
          headers,
          credentials: 'same-origin',
        },
      )
    } catch {
      throw new IptvApiError({
        type: 'urn:iptv:error:network',
        title: 'Unable to reach the IPTV API',
        status: 0,
        detail: 'The same-origin API request failed before a response was received.',
      })
    }
    if (!response.ok) {
      throw await problemFromResponse(response)
    }
    return await response.json() as { jobId: string; message: string }
  }

  async cancelSourceSync(id: string): Promise<{ ok: boolean; message: string }> {
    const csrfToken = this.readCsrfToken()
    if (!csrfToken) {
      throw new IptvApiError({
        type: 'urn:iptv:error:missing-csrf-token',
        title: 'CSRF token unavailable',
        status: 400,
        detail: 'Sign in before you cancel a sync.',
      })
    }
    const headers = new Headers()
    headers.set('Accept', 'application/json, application/problem+json')
    headers.set('X-CSRF-Token', csrfToken)
    let response: Response
    try {
      response = await this.fetcher(
        `${API_PATHS.sources}/${encodeURIComponent(id)}/sync/cancel`,
        {
          method: 'POST',
          headers,
          credentials: 'same-origin',
        },
      )
    } catch {
      throw new IptvApiError({
        type: 'urn:iptv:error:network',
        title: 'Unable to reach the IPTV API',
        status: 0,
        detail: 'The same-origin API request failed before a response was received.',
      })
    }
    if (!response.ok) {
      throw await problemFromResponse(response)
    }
    return await response.json() as { ok: boolean; message: string }
  }

  async getSourceSyncStatus(sourceId: string): Promise<SourceSyncStatus> {
    return this.request(`${API_PATHS.sources}/${encodeURIComponent(sourceId)}/sync-status`, (value) => asObject<SourceSyncStatus>(value, 'Source sync status response'))
  }

  async updateSource(id: string, input: SourceUpdateInput): Promise<void> {
    await this.request(`${API_PATHS.sources}/${encodeURIComponent(id)}`, () => undefined, {
      method: 'PATCH',
      body: JSON.stringify(input),
    }, true)
  }

  private async deleteResource(path: string, _resource: string): Promise<void> {
    const csrfToken = this.readCsrfToken()
    if (!csrfToken) {
      throw new IptvApiError({
        type: 'urn:iptv:error:missing-csrf-token',
        title: 'CSRF token unavailable',
        status: 403,
        detail: 'Refresh the page before retrying this request.',
      })
    }
    const headers = new Headers()
    headers.set('Accept', 'application/json, application/problem+json')
    headers.set('X-CSRF-Token', csrfToken)
    let response: Response
    try {
      response = await this.fetcher(path, {
        method: 'DELETE',
        headers,
        credentials: 'same-origin',
      })
    } catch {
      throw new IptvApiError({
        type: 'urn:iptv:error:network',
        title: 'Unable to reach the IPTV API',
        status: 0,
        detail: 'The same-origin API request failed before a response was received.',
      })
    }
    if (!response.ok) {
      if (response.status === 401 && !path.startsWith('/api/v1/auth/') && !this.redirectingToLogin) {
        this.redirectingToLogin = true
        this.onUnauthorized(path)
      }
      throw await problemFromResponse(response)
    }
  }

  async getGroups(providerId?: string): Promise<Group[]> {
    return this.request(`${API_PATHS.groups}${buildQueryString({ providerId })}`, (value) => asObjectArray<Group>(value, 'Groups response'))
  }

  async getRegionSettings(): Promise<RegionSettingsResponse> {
    return this.request(API_PATHS.regionSettings, (value) => asObject<RegionSettingsResponse>(value, 'Region settings response'))
  }

  async updateRegionSettings(input: { timezone: string; enabledPrefixes: string[] }): Promise<RegionSettings> {
    return this.request(API_PATHS.regionSettings, (value) => asObject<RegionSettings>(value, 'Region settings update response'), {
      method: 'PUT',
      body: JSON.stringify(input),
    })
  }

  async applyRegionFilter(input: { enabledPrefixes: string[] }): Promise<{ enabled: number; disabled: number }> {
    return this.request(`${API_PATHS.regionSettings}/apply`, (value) => asObject<{ enabled: number; disabled: number }>(value, 'Region filter apply response'), {
      method: 'POST',
      body: JSON.stringify(input),
    })
  }

  async getChannels(query?: ChannelQuery): Promise<ChannelPage> {
    const qs = buildQueryString({ search: query?.search, group: query?.group, enabled: query?.enabled, providerId: query?.providerId, limit: query?.limit, offset: query?.offset })
    return this.request(`${API_PATHS.channels}${qs}`, (value) => asPage<Channel>(value, 'Channels response'))
  }

  async getChannelPreview(channelId: string): Promise<ChannelPreview> {
    return this.request(`${API_PATHS.channels}/${encodeURIComponent(channelId)}/preview`, (value) => asObject<ChannelPreview>(value, 'Channel preview response'))
  }

  async setChannelEnabled(channelId: string, enabled: boolean): Promise<SaveResult> {
    return this.request(`${API_PATHS.channels}/${encodeURIComponent(channelId)}/enabled`, (value) => asObject<SaveResult>(value, 'Channel enabled response'), {
      method: 'PATCH',
      body: JSON.stringify({ enabled }),
    })
  }

  async getChannelLinks(channelId: string): Promise<ChannelLink[]> {
    return this.request(`${API_PATHS.channels}/${encodeURIComponent(channelId)}/links`, (value) => asObjectArray<ChannelLink>(value, 'Channel links response'))
  }

  async setChannelLink(channelId: string, linkedChannelId: string, input: ChannelLinkInput): Promise<ChannelLink[]> {
    return this.request(`${API_PATHS.channels}/${encodeURIComponent(channelId)}/links/${encodeURIComponent(linkedChannelId)}`, (value) => asObjectArray<ChannelLink>(value, 'Channel links response'), {
      method: 'PUT',
      body: JSON.stringify(input),
    })
  }

  async setChannelName(channelId: string, nameOverride: string | null): Promise<Channel> {
    return this.request(`${API_PATHS.channels}/${encodeURIComponent(channelId)}/name`, (value) => asObject<Channel>(value, 'Channel name response'), {
      method: 'PATCH',
      body: JSON.stringify({ nameOverride }),
    })
  }

  async setGroupEnabled(groupName: string, enabled: boolean, providerId?: string): Promise<SaveResult> {
    return this.request(`${API_PATHS.groups}/${encodeURIComponent(groupName)}/enabled`, (value) => asObject<SaveResult>(value, 'Group enabled response'), {
      method: 'PATCH',
      body: JSON.stringify({ enabled, providerId }),
    })
  }

  async setAllGroupsEnabled(enabled: boolean, providerId?: string): Promise<SaveResult> {
    return this.request(`${API_PATHS.groups}/enabled`, (value) => asObject<SaveResult>(value, 'Bulk group enabled response'), {
      method: 'PATCH',
      body: JSON.stringify({ enabled, providerId }),
    })
  }

  async getProgrammes(query?: ProgrammeQuery): Promise<ProgrammePage> {
    const qs = buildQueryString({ channelId: query?.channelId, search: query?.search, providerId: query?.providerId, limit: query?.limit, offset: query?.offset })
    return this.request(`${API_PATHS.programmes}${qs}`, (value) => asPage<Programme>(value, 'Programmes response'))
  }

  async reconcileEpg(): Promise<EpgReconcileResult> {
    return this.request('/api/v1/epg/reconcile', (value) => asObject<EpgReconcileResult>(value, 'EPG reconcile response'), {
      method: 'POST',
    })
  }

  async listReconciliationRevisions(sourceId: string): Promise<ReconciliationRevision[]> {
    return this.request(`/api/v1/sources/${encodeURIComponent(sourceId)}/reconcile/revisions`, (value) => asObjectArray<ReconciliationRevision>(value, 'Reconciliation revisions response'))
  }

  async rollbackReconciliation(sourceId: string, input: ReconciliationRollbackInput): Promise<ReconciliationRollbackResult> {
    return this.request(`/api/v1/sources/${encodeURIComponent(sourceId)}/reconcile/rollback`, (value) => asObject<ReconciliationRollbackResult>(value, 'Reconciliation rollback response'), {
      method: 'POST',
      body: JSON.stringify(input),
    })
  }

  async getEpgMappings(reviewStatus?: string, limit?: number, offset?: number, providerId?: string): Promise<EpgMappingPage> {
    const qs = buildQueryString({ reviewStatus, limit, offset, providerId })
    return this.request(`/api/v1/epg/mappings${qs}`, (value) => asPage<EpgMapping>(value, 'EPG mappings response'))
  }

  async getUnmappedChannels(search?: string, limit?: number, offset?: number, providerId?: string): Promise<UnmappedChannelPage> {
    const qs = buildQueryString({ search, limit, offset, providerId })
    return this.request(`/api/v1/epg/unmapped${qs}`, (value) => asPage<UnmappedChannel>(value, 'Unmapped channels response'))
  }

  async getReviewCandidates(channelId: string): Promise<ReviewCandidate[]> {
    return this.request(`/api/v1/epg/review/${encodeURIComponent(channelId)}/candidates`, (value) => asObjectArray<ReviewCandidate>(value, 'Review candidates response'))
  }

  async searchEpgChannels(query: string, limit?: number): Promise<EpgChannelSearchResult[]> {
    const qs = buildQueryString({ q: query, limit })
    return this.request(`/api/v1/epg/channels/search${qs}`, (value) => asObjectArray<EpgChannelSearchResult>(value, 'EPG channel search response'))
  }

  async setChannelEpgMapping(channelId: string, epgChannelId: string): Promise<void> {
    const csrfToken = this.readCsrfToken()
    if (!csrfToken) {
      throw new IptvApiError({
        type: 'urn:iptv:error:missing-csrf-token',
        title: 'CSRF token unavailable',
        status: 400,
        detail: 'Sign in before you change EPG mappings.',
      })
    }
    const headers = new Headers()
    headers.set('Content-Type', 'application/json')
    headers.set('Accept', 'application/json, application/problem+json')
    headers.set('X-CSRF-Token', csrfToken)
    let response: Response
    try {
      response = await this.fetcher(
        `/api/v1/channels/${encodeURIComponent(channelId)}/epg-mapping`,
        {
          method: 'PATCH',
          headers,
          body: JSON.stringify({ epgChannelId }),
          credentials: 'same-origin',
        },
      )
    } catch {
      throw new IptvApiError({
        type: 'urn:iptv:error:network',
        title: 'Unable to reach the IPTV API',
        status: 0,
        detail: 'The same-origin API request failed before a response was received.',
      })
    }
    if (!response.ok) {
      throw await problemFromResponse(response)
    }
  }

  async removeChannelEpgMapping(channelId: string): Promise<void> {
    await this.deleteResource(`/api/v1/channels/${encodeURIComponent(channelId)}/epg-mapping`, 'EPG mapping')
  }

  async resolveReview(channelId: string, accept: boolean, epgChannelId?: string): Promise<void> {
    const csrfToken = this.readCsrfToken()
    if (!csrfToken) {
      throw new IptvApiError({
        type: 'urn:iptv:error:missing-csrf-token',
        title: 'CSRF token unavailable',
        status: 400,
        detail: 'Sign in before you resolve reviews.',
      })
    }
    const headers = new Headers()
    headers.set('Content-Type', 'application/json')
    headers.set('Accept', 'application/json, application/problem+json')
    headers.set('X-CSRF-Token', csrfToken)
    let response: Response
    try {
      response = await this.fetcher(
        `/api/v1/epg/review/${encodeURIComponent(channelId)}/resolve`,
        {
          method: 'POST',
          headers,
          body: JSON.stringify({ accept, epgChannelId }),
          credentials: 'same-origin',
        },
      )
    } catch {
      throw new IptvApiError({
        type: 'urn:iptv:error:network',
        title: 'Unable to reach the IPTV API',
        status: 0,
        detail: 'The same-origin API request failed before a response was received.',
      })
    }
    if (!response.ok) {
      throw await problemFromResponse(response)
    }
  }

  async getEvents(): Promise<DynamicEvent[]> {
    return this.request(API_PATHS.events, (value) => asObjectArray<DynamicEvent>(value, 'Events response'))
  }

  async getEventTemplates(): Promise<EventTemplate[]> {
    return this.request(API_PATHS.eventTemplates, (value) => asObjectArray<EventTemplate>(value, 'Event templates response'))
  }

  async createEventTemplate(input: CreateEventTemplateInput): Promise<EventTemplate> {
    return this.request(API_PATHS.eventTemplates, (value) => asObject<EventTemplate>(value, 'Event template response'), {
      method: 'POST',
      body: JSON.stringify(input),
    })
  }

  async updateEventTemplate(id: string, input: UpdateEventTemplateInput): Promise<EventTemplate> {
    return this.request(
      `${API_PATHS.eventTemplates}/${encodeURIComponent(id)}`,
      (value) => asObject<EventTemplate>(value, 'Event template response'),
      {
        method: 'PATCH',
        body: JSON.stringify(input),
      },
    )
  }

  async deleteEventTemplate(id: string): Promise<void> {
    await this.deleteResource(`${API_PATHS.eventTemplates}/${encodeURIComponent(id)}`, 'Event template')
  }

  async getEventChannels(templateId?: string): Promise<EventChannel[]> {
    const qs = buildQueryString({ templateId })
    return this.request(`${API_PATHS.eventChannels}${qs}`, (value) => asObjectArray<EventChannel>(value, 'Event channels response'))
  }

  async scanEventTemplate(id: string): Promise<EventScanResult> {
    return this.request(`${API_PATHS.eventTemplates}/${encodeURIComponent(id)}/scan`, (value) => asObject<EventScanResult>(value, 'Scan response'), {
      method: 'POST',
      body: JSON.stringify({}),
    })
  }

  async suggestEventTemplates(): Promise<EventTemplateSuggestion[]> {
    return this.request(`${API_PATHS.eventTemplates}/suggestions`, (value) => asObjectArray<EventTemplateSuggestion>(value, 'Event template suggestions'))
  }

  async getLineupTemplates(): Promise<LineupTemplate[]> {
    return this.request(API_PATHS.lineupTemplates, (value) => asObjectArray<LineupTemplate>(value, 'Lineup templates response'))
  }

  async createLineupTemplate(input: CreateLineupTemplateInput): Promise<LineupTemplate> {
    return this.request(API_PATHS.lineupTemplates, (value) => asObject<LineupTemplate>(value, 'Lineup template response'), {
      method: 'POST',
      body: JSON.stringify(input),
    })
  }

  async deleteLineupTemplate(id: string): Promise<void> {
    await this.deleteResource(`${API_PATHS.lineupTemplates}/${encodeURIComponent(id)}`, 'Lineup template')
  }

  async applyLineupTemplate(id: string): Promise<SaveResult> {
    return this.request(`${API_PATHS.lineupTemplates}/${encodeURIComponent(id)}/apply`, (value) => asObject<SaveResult>(value, 'Apply lineup response'), {
      method: 'POST',
      body: JSON.stringify({}),
    })
  }

  async getSessions(): Promise<Session[]> {
    return this.request(API_PATHS.sessions, (value) => asObjectArray<Session>(value, 'Sessions response'))
  }

  async terminateSession(session: Pick<Session, 'providerPoolId' | 'sourceId' | 'configuredGeneration'>): Promise<void> {
    const path = `${API_PATHS.sessions}/${encodeURIComponent(session.providerPoolId)}/${encodeURIComponent(session.sourceId)}/${session.configuredGeneration}/terminate`
    await this.request(path, () => undefined, { method: 'POST', body: '{}' })
  }

  async getJobs(): Promise<Job[]> {
    return this.request(API_PATHS.jobs, (value) => asObjectArray<Job>(value, 'Jobs response'))
  }

  async getSupportBundle(): Promise<SupportBundle> {
    return this.request(API_PATHS.supportBundle, (value) => asObject<SupportBundle>(value, 'Support bundle response'))
  }

  async getSupportLogs(): Promise<SupportLogEntry[]> {
    return this.request(API_PATHS.supportLogs, (value) => asObjectArray<SupportLogEntry>(value, 'Support logs response'))
  }

  async getJellyfinSetup(): Promise<JellyfinSetup> {
    return this.request(API_PATHS.jellyfinSetup, (value) => decodeJellyfinSetup(value))
  }

  async rotateJellyfinToken(input?: RotateJellyfinTokenInput): Promise<JellyfinSetup> {
    const body = input?.overlapSeconds !== undefined ? JSON.stringify({ overlapSeconds: input.overlapSeconds }) : '{}'
    return this.request(`${API_PATHS.jellyfinSetup}/rotate`, (value) => decodeJellyfinSetup(value), {
      method: 'POST',
      body,
    })
  }

  async getStreamHealth(status?: string, group?: string, limit?: number, offset?: number): Promise<StreamHealthPage> {
    const params = new URLSearchParams()
    if (status) params.set('status', status)
    if (group) params.set('group', group)
    if (limit !== undefined) params.set('limit', String(limit))
    if (offset !== undefined) params.set('offset', String(offset))
    const qs = params.toString() ? `?${params}` : ''
    return this.request(`${API_PATHS.streamsHealth}${qs}`, (value) => {
      if (!isRecord(value)) throw invalidResponse('Stream health response must be a JSON object.')
      const total = typeof value.total === 'number' ? value.total : 0
      const items = asObjectArray<StreamHealthItem>(value.items, 'Stream health response items')
      const estimated = typeof value.estimated === 'boolean' ? value.estimated : false
      return { total, items, estimated }
    })
  }

  async getStreamHealthStats(): Promise<StreamHealthStats> {
    return this.request(API_PATHS.streamsHealthStats, (value) => asObject<StreamHealthStats>(value, 'Stream health stats response'))
  }

  async triggerHealthCheck(limit?: number): Promise<{ queued: number }> {
    const body = limit !== undefined ? JSON.stringify({ limit }) : '{}'
    return this.request(API_PATHS.streamsHealthCheck, (value) => asObject<{ queued: number }>(value, 'Health check trigger response'), {
      method: 'POST',
      body,
    })
  }

  async rankAllStreams(): Promise<{ ranked: number }> {
    return this.request(API_PATHS.streamsRank, (value) => asObject<{ ranked: number }>(value, 'Stream rank response'), {
      method: 'POST',
    })
  }

  async getBestStream(channelId: string): Promise<BestStream> {
    return this.request(`${API_PATHS.channels}/${encodeURIComponent(channelId)}/best-stream`, (value) => asObject<BestStream>(value, 'Best stream response'))
  }

  async getUsers(): Promise<User[]> {
    return this.request(API_PATHS.users, (value) => asObjectArray<User>(value, 'Users response'))
  }

  async createUser(input: CreateUserInput): Promise<User> {
    return this.request(API_PATHS.users, (value) => asObject<User>(value, 'Create user response'), {
      method: 'POST',
      body: JSON.stringify(input),
    })
  }

  async updateUser(id: string, input: UpdateUserInput): Promise<User> {
    return this.request(`${API_PATHS.users}/${encodeURIComponent(id)}`, (value) => asObject<User>(value, 'Update user response'), {
      method: 'PATCH',
      body: JSON.stringify(input),
    })
  }

  async deleteUser(id: string): Promise<void> {
    await this.deleteResource(`${API_PATHS.users}/${encodeURIComponent(id)}`, 'User')
  }

  async getChannelAliases(country?: string, limit?: number, offset?: number): Promise<ChannelAliasPage> {
    const params = new URLSearchParams()
    if (country) params.set('country', country)
    if (limit !== undefined) params.set('limit', String(limit))
    if (offset !== undefined) params.set('offset', String(offset))
    const qs = params.toString() ? `?${params}` : ''
    return this.request(`${API_PATHS.channelAliases}${qs}`, (value) => asPage<ChannelAlias>(value, 'Channel aliases response'))
  }

  async createChannelAlias(input: CreateChannelAliasInput): Promise<ChannelAlias> {
    return this.request(API_PATHS.channelAliases, (value) => asObject<ChannelAlias>(value, 'Create alias response'), {
      method: 'POST',
      body: JSON.stringify(input),
    })
  }

  async deleteChannelAlias(id: string): Promise<void> {
    await this.deleteResource(`${API_PATHS.channelAliases}/${encodeURIComponent(id)}`, 'Channel alias')
  }

  async resolveChannelAlias(name: string): Promise<ResolveAliasResult> {
    const qs = `?name=${encodeURIComponent(name)}`
    return this.request(`${API_PATHS.channelAliases}/resolve${qs}`, (value) => asObject<ResolveAliasResult>(value, 'Resolve alias response'))
  }

  async getRecordingRules(): Promise<RecordingRule[]> {
    return this.request(API_PATHS.recordingRules, (value) => asObjectArray<RecordingRule>(value, 'Recording rules response'))
  }

  async createRecordingRule(input: CreateRecordingRuleInput): Promise<RecordingRule> {
    return this.request(API_PATHS.recordingRules, (value) => asObject<RecordingRule>(value, 'Create recording rule response'), {
      method: 'POST',
      body: JSON.stringify(input),
    })
  }

  async deleteRecordingRule(id: string): Promise<void> {
    await this.deleteResource(`${API_PATHS.recordingRules}/${encodeURIComponent(id)}`, 'Recording rule')
  }

  async getRecordings(status?: string, limit?: number, offset?: number): Promise<RecordingPage> {
    const params = new URLSearchParams()
    if (status) params.set('status', status)
    if (limit !== undefined) params.set('limit', String(limit))
    if (offset !== undefined) params.set('offset', String(offset))
    const qs = params.toString() ? `?${params}` : ''
    return this.request(`${API_PATHS.recordings}${qs}`, (value) => asPage<Recording>(value, 'Recordings response'))
  }

  async createRecording(input: CreateRecordingInput): Promise<Recording> {
    return this.request(API_PATHS.recordings, (value) => asObject<Recording>(value, 'Create recording response'), {
      method: 'POST',
      body: JSON.stringify(input),
    })
  }

  async deleteRecording(id: string): Promise<void> {
    await this.deleteResource(`${API_PATHS.recordings}/${encodeURIComponent(id)}`, 'Recording')
  }

  async getRecordingStats(): Promise<RecordingStats> {
    return this.request(API_PATHS.recordingStats, (value) => asObject<RecordingStats>(value, 'Recording stats response'))
  }

  async getStreamProfiles(): Promise<StreamProfile[]> {
    return this.request(API_PATHS.streamProfiles, (value) => asObjectArray<StreamProfile>(value, 'Stream profiles response'))
  }

  async createStreamProfile(input: CreateStreamProfileInput): Promise<StreamProfile> {
    return this.request(API_PATHS.streamProfiles, (value) => asObject<StreamProfile>(value, 'Create stream profile response'), {
      method: 'POST',
      body: JSON.stringify(input),
    })
  }

  async deleteStreamProfile(id: string): Promise<void> {
    await this.deleteResource(`${API_PATHS.streamProfiles}/${encodeURIComponent(id)}`, 'Stream profile')
  }

  async assignStreamProfile(channelId: string, profileId: string): Promise<void> {
    return this.request(`${API_PATHS.channels}/${encodeURIComponent(channelId)}/stream-profile`, () => undefined, {
      method: 'POST',
      body: JSON.stringify({ streamProfileId: profileId }),
    })
  }

  async removeStreamProfile(channelId: string): Promise<void> {
    await this.deleteResource(`${API_PATHS.channels}/${encodeURIComponent(channelId)}/stream-profile`, 'Stream profile assignment')
  }

  async getSettingSchema(): Promise<SettingDefinition[]> {
    return this.request(API_PATHS.settingsSchema, (value) => asObjectArray<SettingDefinition>(value, 'Setting schema response'))
  }

  async getEffectiveSettings(providerId?: string, groupId?: string): Promise<EffectiveSettingsResponse> {
    const qs = buildQueryString({ providerId, groupId })
    return this.request(`${API_PATHS.settingsEffective}${qs}`, (value) => asObject<EffectiveSettingsResponse>(value, 'Effective settings response'))
  }

  async getOperatorOverrides(): Promise<OperatorOverridesResponse> {
    return this.request(API_PATHS.settingsOverrides, (value) => asObject<OperatorOverridesResponse>(value, 'Operator overrides response'))
  }

  async getOperatorScope(scope: OperatorSettingScope, scopeId: string): Promise<OperatorScopeResponse> {
    return this.request(operatorScopePath(scope, scopeId), (value) => asObject<OperatorScopeResponse>(value, 'Operator scope response'))
  }

  async replaceOperatorScope(scope: OperatorSettingScope, scopeId: string, input: ReplaceOperatorScopeInput): Promise<OperatorScopeResponse> {
    const headers = new Headers()
    if (input.ifMatch) headers.set('If-Match', input.ifMatch)
    return this.request(operatorScopePath(scope, scopeId), (value) => asObject<OperatorScopeResponse>(value, 'Operator scope replace response'), {
      method: 'PUT',
      body: JSON.stringify({ overrides: input.overrides }),
      headers,
    })
  }

  async listOperatorRevisions(scope: OperatorSettingScope, scopeId: string): Promise<OperatorRevisionResponse[]> {
    return this.request(`${operatorScopePath(scope, scopeId)}/revisions`, (value) => asObjectArray<OperatorRevisionResponse>(value, 'Operator revisions response'))
  }

  async rollbackOperatorScope(scope: OperatorSettingScope, scopeId: string, input: RollbackOperatorScopeInput): Promise<OperatorScopeResponse> {
    return this.request(`${operatorScopePath(scope, scopeId)}/rollback`, (value) => asObject<OperatorScopeResponse>(value, 'Operator rollback response'), {
      method: 'POST',
      body: JSON.stringify(input),
    })
  }
}

export class MockIptvApiClient implements IptvApiClient {
  private readonly sources: Source[] = mockSources.map((source) => ({ ...source }))
  private readonly syncJobs = new Map<string, SourceSyncStatus>()
  private readonly channelLinks = new Map<string, ChannelLink[]>()
  private readonly operatorScopes = new Map<string, OperatorScopeResponse>()
  private readonly operatorRevisions = new Map<string, OperatorRevisionResponse[]>()
  private readonly reconciliationRevisions = new Map<string, ReconciliationRevision[]>()
  private readonly operatorTokens: OperatorApiToken[] = mockOperatorApiTokens.map((token) => ({ ...token, scopes: [...token.scopes] }))
  private authenticated = false

  async getAuthStatus(): Promise<AuthStatus> {
    return this.authenticated
      ? { authenticated: true, user: { id: 'user-demo', username: 'demo', displayName: 'Demo operator' } }
      : { authenticated: false }
  }

  async login(input: LoginInput): Promise<AuthStatus> {
    if (!input.username.trim() || !input.password) throw new Error('Username and password are required.')
    this.authenticated = true
    return { authenticated: true, user: { id: 'user-demo', username: input.username.trim(), displayName: input.username.trim() } }
  }

  async logout(): Promise<SaveResult> {
    this.authenticated = false
    return { ok: true, message: 'Signed out.' }
  }

  async getOperatorApiTokens(): Promise<OperatorApiToken[]> {
    return this.operatorTokens.map((token) => ({ ...token, scopes: [...token.scopes] }))
  }

  async createOperatorApiToken(input: CreateOperatorApiTokenInput): Promise<IssuedOperatorApiToken> {
    const name = input.name.trim()
    if (!name || input.scopes.length === 0) {
      throw new IptvApiError({
        type: 'urn:iptv:error:invalid-operator-api-token',
        title: 'Invalid operator API token',
        status: 400,
        detail: 'A name and at least one scope are required.',
      })
    }
    const token: OperatorApiToken = {
      id: `token-${this.operatorTokens.length + 1}`,
      name,
      scopes: [...input.scopes],
      expiresAt: input.expiresAt ?? null,
      revokedAt: null,
      createdBy: 'demo',
      createdAt: new Date().toISOString(),
      lastUsedAt: null,
    }
    this.operatorTokens.push(token)
    return { ...token, scopes: [...token.scopes], token: `iptv-mock-${token.id}` }
  }

  async rotateOperatorApiToken(id: string, input?: RotateOperatorApiTokenInput): Promise<IssuedOperatorApiToken> {
    const index = this.operatorTokens.findIndex((token) => token.id === id && !token.revokedAt)
    if (index < 0) {
      throw new IptvApiError({
        type: 'urn:iptv:error:operator-api-token-not-found',
        title: 'Operator API token not found',
        status: 404,
        detail: 'No active operator API token with that ID exists.',
      })
    }
    const existing = this.operatorTokens[index]!
    const rotated: OperatorApiToken = {
      ...existing,
      id: `token-${this.operatorTokens.length + 1}`,
      name: input?.name ?? existing.name,
      scopes: input?.scopes ? [...input.scopes] : [...existing.scopes],
      expiresAt: input && input.expiresAt !== undefined ? input.expiresAt : existing.expiresAt,
      createdAt: new Date().toISOString(),
      lastUsedAt: null,
    }
    this.operatorTokens[index] = { ...existing, revokedAt: new Date().toISOString() }
    this.operatorTokens.push(rotated)
    return { ...rotated, scopes: [...rotated.scopes], token: `iptv-mock-${rotated.id}` }
  }

  async revokeOperatorApiToken(id: string): Promise<void> {
    const token = this.operatorTokens.find((token) => token.id === id && !token.revokedAt)
    if (!token) {
      throw new IptvApiError({
        type: 'urn:iptv:error:operator-api-token-not-found',
        title: 'Operator API token not found',
        status: 404,
        detail: 'No active operator API token with that ID exists.',
      })
    }
    token.revokedAt = new Date().toISOString()
  }

  async getOverview(): Promise<Overview> {
    return { ...mockOverview }
  }

  async getSources(): Promise<Source[]> {
    return this.sources.map((source) => ({ ...source }))
  }

  async createSource(input: SourceInput): Promise<Source> {
    const hasXtreamCredentials = Boolean(input.serverUrl?.trim() || input.username?.trim() || input.password?.trim())
    const hasEndpoint = Boolean(input.endpoint?.trim())
    if (!input.name.trim() || (!hasEndpoint && !hasXtreamCredentials)) {
      throw new Error('Name and source connection details are required.')
    }
    if (input.kind === 'Xtream' && hasXtreamCredentials
      && (!input.serverUrl?.trim() || !input.username?.trim() || !input.password?.trim())) {
      throw new Error('Xtream server URL, username, and password are required together.')
    }
    if (input.kind === 'Xtream' && hasXtreamCredentials && hasEndpoint) {
      throw new Error('Use either Xtream credentials or an advanced endpoint.')
    }
    if (input.kind !== 'Xtream' && hasXtreamCredentials) {
      throw new Error('Xtream credentials require an Xtream source.')
    }

    const source: Source = {
      id: `source-${this.sources.length + 1}`,
      name: input.name.trim(),
      kind: input.kind,
      endpoint: input.endpoint?.trim() || input.serverUrl?.trim() || 'https://provider.invalid/player_api.php',
      state: 'syncing',
      channels: 0,
      lastSync: '2026-08-19T18:00:00Z',
      refreshIntervalSeconds: 0,
      lastRefreshedAt: null,
      maxConnections: 1,
      playbackPriority: 100,
      timezone: input.timezone?.trim() || 'UTC',
      enabled: true,
      alternativeBaseUrls: input.alternativeBaseUrls ?? [],
    }
    this.sources.push(source)
    return { ...source }
  }

  async deleteSource(id: string): Promise<void> {
    const index = this.sources.findIndex((source) => source.id === id)
    if (index >= 0) this.sources.splice(index, 1)
  }

  async setSourceRefreshInterval(id: string, refreshIntervalSeconds: number): Promise<void> {
    const source = this.sources.find((source) => source.id === id)
    if (source) {
      source.refreshIntervalSeconds = refreshIntervalSeconds
    }
  }

  async triggerSourceSync(id: string): Promise<{ jobId: string; message: string }> {
    const now = new Date().toISOString()
    const jobId = `mock-${id}`
    this.syncJobs.set(id, {
      jobId,
      status: 'running',
      stage: 'downloading',
      percent: 0,
      message: 'Download source data',
      bytesDownloaded: 0,
      recordsProcessed: 0,
      startedAt: now,
      updatedAt: now,
    })
    return { jobId, message: 'Source sync started.' }
  }

  async getSourceSyncStatus(sourceId: string): Promise<SourceSyncStatus> {
    const job = this.syncJobs.get(sourceId)
    if (!job) {
      throw new IptvApiError({
        type: 'urn:iptv:error:not-found',
        title: 'Sync status not found',
        status: 404,
        detail: 'No sync is currently running for this source.',
      })
    }
    const nextPercent = Math.min(100, job.percent + 25)
    const stage: SourceSyncStatus['stage'] = nextPercent === 100 ? 'completed' : nextPercent < 25 ? 'downloading' : nextPercent < 50 ? 'parsing' : nextPercent < 75 ? 'activating' : 'reconciling'
    const status: SourceSyncStatus['status'] = nextPercent === 100 ? 'succeeded' : 'running'
    const message = nextPercent === 100 ? 'Source sync complete' : nextPercent < 25 ? 'Download source data' : nextPercent < 50 ? 'Parse source data' : nextPercent < 75 ? 'Activate source data' : 'Reconcile source data'
    const recordsProcessed = (job.recordsProcessed ?? 0) + (nextPercent === 100 ? 0 : 12_000)
    const bytesDownloaded = (job.bytesDownloaded ?? 0) + (nextPercent === 100 ? 0 : 500_000)
    const updated: SourceSyncStatus = {
      ...job,
      percent: nextPercent,
      stage,
      status,
      message,
      recordsProcessed,
      bytesDownloaded,
      updatedAt: new Date().toISOString(),
    }
    this.syncJobs.set(sourceId, updated)
    return { ...updated }
  }

  async cancelSourceSync(id: string): Promise<{ ok: boolean; message: string }> {
    const job = this.syncJobs.get(id)
    if (!job) {
      throw new IptvApiError({
        type: 'urn:iptv:error:not-found',
        title: 'Sync not found',
        status: 404,
        detail: 'No active sync is running for this source.',
      })
    }
    this.syncJobs.delete(id)
    return { ok: true, message: 'Sync cancelled.' }
  }

  async updateSource(id: string, input: SourceUpdateInput): Promise<void> {
    const source = this.sources.find((source) => source.id === id)
    if (source) {
      if (input.maxConnections !== undefined) source.maxConnections = input.maxConnections
      if (input.playbackPriority !== undefined) source.playbackPriority = input.playbackPriority
      if (input.timezone !== undefined) source.timezone = input.timezone
      if (input.enabled !== undefined) source.enabled = input.enabled
    }
  }

  async getGroups(): Promise<Group[]> {
    const groups = new Map<string, { channelCount: number; enabledCount: number }>()
    for (const channel of mockChannels) {
      const entry = groups.get(channel.group) ?? { channelCount: 0, enabledCount: 0 }
      entry.channelCount += 1
      if (channel.enabled) entry.enabledCount += 1
      groups.set(channel.group, entry)
    }
    return Array.from(groups.entries())
      .map(([name, { channelCount, enabledCount }]) => ({ name, channelCount, enabledCount }))
      .sort((a, b) => b.channelCount - a.channelCount)
  }

  async getRegionSettings(): Promise<RegionSettingsResponse> {
    return {
      settings: { ...mockRegionSettings },
      prefixes: mockRegionPrefixes.map((prefix) => ({ ...prefix })),
    }
  }

  async updateRegionSettings(input: { timezone: string; enabledPrefixes: string[] }): Promise<RegionSettings> {
    return { ...mockRegionSettings, ...input, autoDetected: false }
  }

  async applyRegionFilter(input: { enabledPrefixes: string[] }): Promise<{ enabled: number; disabled: number }> {
    const enabledSet = new Set(input.enabledPrefixes)
    let enabled = 0
    let disabled = 0
    for (const channel of mockChannels) {
      const prefix = channel.name.split(' ')[0] ?? ''
      if (enabledSet.has(prefix) || enabledSet.has(channel.group)) {
        channel.enabled = true
        enabled += 1
      } else {
        channel.enabled = false
        disabled += 1
      }
    }
    return { enabled, disabled }
  }

  async getChannels(query?: ChannelQuery): Promise<ChannelPage> {
    const limit = query?.limit ?? 100
    const offset = query?.offset ?? 0
    let items = mockChannels.map((channel) => ({ ...channel }))
    if (query?.search) {
      const term = query.search.toLowerCase()
      items = items.filter((channel) => `${channel.name} ${channel.group} ${channel.tvgId}`.toLowerCase().includes(term))
    }
    if (query?.group) {
      items = items.filter((channel) => channel.group === query.group)
    }
    if (query?.enabled !== undefined) {
      items = items.filter((channel) => channel.enabled === query.enabled)
    }
    const total = items.length
    items = items.slice(offset, offset + limit)
    return { total, limit, offset, items }
  }

  async getChannelPreview(channelId: string): Promise<ChannelPreview> {
    return { streamUrl: `/api/v1/channels/${encodeURIComponent(channelId)}/stream`, contentType: 'video/mp2t' }
  }

  async setChannelEnabled(_channelId: string, _enabled: boolean): Promise<SaveResult> {
    return { ok: true, message: 'Channel updated.' }
  }

  async getChannelLinks(channelId: string): Promise<ChannelLink[]> {
    return (this.channelLinks.get(channelId) ?? []).map((link) => ({ ...link }))
  }

  async setChannelLink(channelId: string, linkedChannelId: string, input: ChannelLinkInput): Promise<ChannelLink[]> {
    const linked = mockChannels.find((item) => item.id === linkedChannelId)
    if (!linked || channelId === linkedChannelId) throw new IptvApiError({ type: 'not-found', title: 'Not found', status: 404, detail: 'Channel not found' })
    const links = this.channelLinks.get(channelId) ?? []
    const reviewStatus = input.decision === 'link' ? 'manual' : 'rejected'
    const existing = links.find((link) => link.linkedChannelId === linkedChannelId)
    if (existing) {
      existing.reviewStatus = reviewStatus
      existing.method = 'manual'
      existing.confidence = 1
      existing.position = input.position ?? 0
    } else {
      links.push({
        linkedChannelId,
        linkedChannelName: linked.outputName,
        linkedChannelEnabled: linked.enabled,
        providerAccountId: null,
        providerName: linked.providers[0] ?? null,
        streamHealth: 'alive',
        method: 'manual',
        confidence: 1,
        reviewStatus,
        position: input.position ?? 0,
      })
    }
    links.sort((left, right) => Number(['review', 'rejected'].includes(left.reviewStatus)) - Number(['review', 'rejected'].includes(right.reviewStatus)) || left.position - right.position)
    this.channelLinks.set(channelId, links)
    return this.getChannelLinks(channelId)
  }

  async setChannelName(channelId: string, nameOverride: string | null): Promise<Channel> {
    const channel = mockChannels.find((item) => item.id === channelId)
    if (!channel) throw new IptvApiError({ type: 'not-found', title: 'Not found', status: 404, detail: 'Channel not found' })
    const trimmed = nameOverride?.trim() || null
    channel.nameOverride = trimmed
    channel.outputName = trimmed ?? channel.providerName
    return { ...channel }
  }

  async setGroupEnabled(_groupName: string, _enabled: boolean): Promise<SaveResult> {
    return { ok: true, message: 'Group updated.' }
  }

  async setAllGroupsEnabled(_enabled: boolean): Promise<SaveResult> {
    return { ok: true, message: 'All groups updated.' }
  }

  async getProgrammes(query?: ProgrammeQuery): Promise<ProgrammePage> {
    const limit = query?.limit ?? 100
    const offset = query?.offset ?? 0
    let items = mockProgrammes.map((programme) => ({ ...programme }))
    if (query?.channelId) {
      items = items.filter((programme) => programme.id.startsWith(query.channelId!))
    }
    if (query?.search) {
      const term = query.search.toLowerCase()
      items = items.filter((programme) => `${programme.channel} ${programme.title}`.toLowerCase().includes(term))
    }
    const total = items.length
    items = items.slice(offset, offset + limit)
    return { total, limit, offset, items }
  }

  async reconcileEpg(): Promise<EpgReconcileResult> {
    return { mappingsApplied: 0, mappingsRemoved: 0, reviewQueued: 0 }
  }

  async listReconciliationRevisions(sourceId: string): Promise<ReconciliationRevision[]> {
    return (this.reconciliationRevisions.get(sourceId) ?? []).map((row) => ({ ...row }))
  }

  async rollbackReconciliation(sourceId: string, input: ReconciliationRollbackInput): Promise<ReconciliationRollbackResult> {
    const history = this.reconciliationRevisions.get(sourceId) ?? []
    const target = history.find((row) => row.revision === input.revision)
    if (!target) {
      throw new IptvApiError({
        type: 'urn:iptv:error:reconciliation-revision-not-found',
        title: 'Reconciliation revision not found',
        status: 404,
        detail: 'The target revision does not exist for this source.',
      })
    }
    const nextRevision = (history[0]?.revision ?? 0) + 1
    history.unshift({
      revision: nextRevision,
      actor: 'operator',
      createdAt: new Date().toISOString(),
      beforeValue: target.beforeValue,
      afterValue: target.afterValue,
    })
    this.reconciliationRevisions.set(sourceId, history)
    return {
      targetRevision: input.revision,
      channelsRemoved: 0,
      channelsRestored: 0,
      streamLinksRestored: 0,
      epgMappingsRestored: 0,
    }
  }

  async getEpgMappings(reviewStatus?: string, limit?: number, offset?: number): Promise<EpgMappingPage> {
    return { total: 0, limit: limit ?? 100, offset: offset ?? 0, items: [] }
  }

  async getUnmappedChannels(search?: string, limit?: number, offset?: number): Promise<UnmappedChannelPage> {
    return { total: 0, limit: limit ?? 100, offset: offset ?? 0, items: [] }
  }

  async getReviewCandidates(_channelId: string): Promise<ReviewCandidate[]> {
    return []
  }

  async searchEpgChannels(_query: string, _limit?: number): Promise<EpgChannelSearchResult[]> {
    return []
  }

  async setChannelEpgMapping(_channelId: string, _epgChannelId: string): Promise<void> {}

  async removeChannelEpgMapping(_channelId: string): Promise<void> {}

  async resolveReview(_channelId: string, _accept: boolean, _epgChannelId?: string): Promise<void> {}

  async getEvents(): Promise<DynamicEvent[]> {
    return []
  }

  async getEventTemplates(): Promise<EventTemplate[]> {
    return []
  }

  async createEventTemplate(input: CreateEventTemplateInput): Promise<EventTemplate> {
    return {
      id: `event-template-${Date.now()}`,
      name: input.name,
      displayName: input.displayName,
      matchRegex: input.matchRegex,
      channelNameFormat: input.channelNameFormat,
      groupName: input.groupName,
      eventDurationHours: input.eventDurationHours ?? 3,
      pastDateGraceHours: input.pastDateGraceHours ?? 4,
      futureDateDays: input.futureDateDays ?? 2,
      timezone: input.timezone ?? 'UTC',
      fillerTitle: input.fillerTitle ?? 'No programs available',
      enabled: true,
    }
  }

  async updateEventTemplate(id: string, input: UpdateEventTemplateInput): Promise<EventTemplate> {
    return {
      id,
      name: input.name ?? 'mock-template',
      displayName: input.displayName ?? 'Mock template',
      matchRegex: input.matchRegex ?? '.*',
      channelNameFormat: input.channelNameFormat ?? '{event}',
      groupName: input.groupName ?? 'Sports',
      eventDurationHours: input.eventDurationHours ?? 3,
      pastDateGraceHours: input.pastDateGraceHours ?? 4,
      futureDateDays: input.futureDateDays ?? 2,
      timezone: input.timezone ?? 'UTC',
      fillerTitle: input.fillerTitle ?? 'No programs available',
      enabled: input.enabled ?? true,
    }
  }

  async deleteEventTemplate(_id: string): Promise<void> {}

  async getEventChannels(_templateId?: string): Promise<EventChannel[]> {
    return []
  }

  async scanEventTemplate(_id: string): Promise<EventScanResult> {
    return { ok: true, message: 'Scan complete.', channelsScanned: 0, matched: 0, scheduled: 0, skipped: 0, pruned: 0, skips: [] }
  }

  async suggestEventTemplates(): Promise<EventTemplateSuggestion[]> {
    return []
  }

  async getLineupTemplates(): Promise<LineupTemplate[]> {
    return []
  }

  async createLineupTemplate(input: CreateLineupTemplateInput): Promise<LineupTemplate> {
    return {
      id: `lineup-template-${Date.now()}`,
      name: input.name,
      packageName: input.packageName,
      country: input.country,
      description: input.description ?? null,
      enabled: true,
    }
  }

  async deleteLineupTemplate(_id: string): Promise<void> {}

  async applyLineupTemplate(_id: string): Promise<SaveResult> {
    return { ok: true, message: 'Lineup applied.' }
  }

  async getSessions(): Promise<Session[]> {
    return mockSessions.map((session) => ({ ...session }))
  }

  async terminateSession(_session: Pick<Session, 'providerPoolId' | 'sourceId' | 'configuredGeneration'>): Promise<void> {}

  async getJobs(): Promise<Job[]> {
    return mockJobs.map((job) => ({ ...job, progress: { ...job.progress } }))
  }

  async getSupportBundle(): Promise<SupportBundle> {
    return {
      schemaVersion: '1',
      generatedAt: '2026-08-20T12:00:00Z',
      redaction: 'Secrets, tokens, credentials, URLs, and sensitive diagnostic fields are redacted.',
      system: {
        ...mockOverview,
        uptimeSeconds: 3600,
        versions: { gateway: 'mock' },
      },
      jobs: [],
      sessions: mockSessions.map((session) => ({ ...session })),
      streamHealth: { alive: 1, dead: 0, unknown: 0, checking: 0 },
      logs: [{
        timestamp: '2026-08-20T11:59:00Z',
        level: 'info',
        message: 'support bundle is ready',
        context: { source: 'mock' },
      }],
    }
  }

  async getSupportLogs(): Promise<SupportLogEntry[]> {
    return (await this.getSupportBundle()).logs
  }

  async getJellyfinSetup(): Promise<JellyfinSetup> {
    return {
      status: 'available',
      playlistUrl: 'http://iptv-web:3000/out/mock-token/playlist.m3u',
      xmltvUrl: 'http://iptv-web:3000/out/mock-token/xmltv.xml',
      hdhrDeviceUrl: 'http://iptv-web:3000/out/mock-token/hdhr/device.xml',
      guideDaysMax: 30,
    }
  }

  async rotateJellyfinToken(_input?: RotateJellyfinTokenInput): Promise<JellyfinSetup> {
    return {
      status: 'available',
      playlistUrl: 'http://iptv-web:3000/out/rotated-token/playlist.m3u',
      xmltvUrl: 'http://iptv-web:3000/out/rotated-token/xmltv.xml',
      hdhrDeviceUrl: 'http://iptv-web:3000/out/rotated-token/hdhr/device.xml',
      guideDaysMax: 30,
    }
  }

  async getStreamHealth(): Promise<StreamHealthPage> {
    return { total: 0, items: [], estimated: false }
  }

  async getStreamHealthStats(): Promise<StreamHealthStats> {
    return { alive: 0, dead: 0, unknown: 0, checking: 0 }
  }

  async triggerHealthCheck(): Promise<{ queued: number }> {
    return { queued: 0 }
  }

  async rankAllStreams(): Promise<{ ranked: number }> {
    return { ranked: 0 }
  }

  async getBestStream(): Promise<BestStream> {
    throw new Error('Not implemented in mock client')
  }

  async getUsers(): Promise<User[]> {
    return []
  }

  async createUser(): Promise<User> {
    throw new Error('Not implemented in mock client')
  }

  async updateUser(): Promise<User> {
    throw new Error('Not implemented in mock client')
  }

  async deleteUser(): Promise<void> {
    return
  }

  async getChannelAliases(): Promise<ChannelAliasPage> {
    return { total: 0, items: [] }
  }

  async createChannelAlias(): Promise<ChannelAlias> {
    throw new Error('Not implemented in mock client')
  }

  async deleteChannelAlias(): Promise<void> {
    return
  }

  async resolveChannelAlias(name: string): Promise<ResolveAliasResult> {
    return { canonicalName: null, input: name }
  }

  async getRecordingRules(): Promise<RecordingRule[]> {
    return []
  }

  async createRecordingRule(): Promise<RecordingRule> {
    throw new Error('Not implemented in mock client')
  }

  async deleteRecordingRule(): Promise<void> {
    return
  }

  async getRecordings(): Promise<RecordingPage> {
    return { total: 0, items: [] }
  }

  async createRecording(): Promise<Recording> {
    throw new Error('Not implemented in mock client')
  }

  async deleteRecording(): Promise<void> {
    return
  }

  async getRecordingStats(): Promise<RecordingStats> {
    return { scheduled: 0, recording: 0, completed: 0, failed: 0, totalBytes: 0 }
  }

  async getStreamProfiles(): Promise<StreamProfile[]> {
    return []
  }

  async createStreamProfile(): Promise<StreamProfile> {
    throw new Error('Not implemented in mock client')
  }

  async deleteStreamProfile(): Promise<void> {
    return
  }

  async assignStreamProfile(): Promise<void> {
    return
  }

  async removeStreamProfile(): Promise<void> {
    return
  }

  async getSettingSchema(): Promise<SettingDefinition[]> {
    return mockSettingSchema.map((definition) => ({ ...definition }))
  }

  async getEffectiveSettings(providerId?: string, groupId?: string): Promise<EffectiveSettingsResponse> {
    return {
      providerId: providerId ?? '',
      groupId: groupId ?? '',
      settings: mockEffectiveSettings,
      applyRequirements: ['immediate', 'reimport'],
      etag: 'mock-effective-etag',
    }
  }

  async getOperatorOverrides(): Promise<OperatorOverridesResponse> {
    return {
      global: { ...mockOperatorOverrides.global },
      providers: Object.fromEntries(Object.entries(mockOperatorOverrides.providers).map(([key, value]) => [key, { ...value }])),
      groups: Object.fromEntries(Object.entries(mockOperatorOverrides.groups).map(([key, value]) => [key, { ...value }])),
    }
  }

  async getOperatorScope(scope: OperatorSettingScope, scopeId: string): Promise<OperatorScopeResponse> {
    const key = operatorScopeKey(scope, scopeId)
    const existing = this.operatorScopes.get(key)
    if (existing) return { ...existing, overrides: { ...existing.overrides } }
    return { ...mockOperatorScope(scope, scopeId) }
  }

  async replaceOperatorScope(scope: OperatorSettingScope, scopeId: string, input: ReplaceOperatorScopeInput): Promise<OperatorScopeResponse> {
    const key = operatorScopeKey(scope, scopeId)
    const current = this.operatorScopes.get(key) ?? mockOperatorScope(scope, scopeId)
    if (input.ifMatch && input.ifMatch !== `"${current.revision}"`) {
      throw new IptvApiError({
        type: 'urn:iptv:error:setting-revision-conflict',
        title: 'Setting revision conflict',
        status: 412,
        detail: 'The stored revision does not match the supplied If-Match.',
      })
    }
    const nextRevision = current.revision + 1
    const updated: OperatorScopeResponse = {
      scope,
      scopeId,
      overrides: { ...input.overrides },
      revision: nextRevision,
    }
    this.operatorScopes.set(key, updated)
    const history = this.operatorRevisions.get(key) ?? []
    history.unshift({
      revision: nextRevision,
      actor: 'operator',
      createdAt: new Date().toISOString(),
      beforeValue: current.overrides,
      afterValue: { ...input.overrides },
    })
    this.operatorRevisions.set(key, history)
    return { ...updated, overrides: { ...updated.overrides } }
  }

  async listOperatorRevisions(scope: OperatorSettingScope, scopeId: string): Promise<OperatorRevisionResponse[]> {
    const key = operatorScopeKey(scope, scopeId)
    return (this.operatorRevisions.get(key) ?? mockOperatorRevisions).map((row) => ({ ...row }))
  }

  async rollbackOperatorScope(scope: OperatorSettingScope, scopeId: string, input: RollbackOperatorScopeInput): Promise<OperatorScopeResponse> {
    const key = operatorScopeKey(scope, scopeId)
    const history = this.operatorRevisions.get(key) ?? mockOperatorRevisions
    const target = history.find((row) => row.revision === input.revision)
    if (!target) {
      throw new IptvApiError({
        type: 'urn:iptv:error:setting-revision-not-found',
        title: 'Setting revision not found',
        status: 404,
        detail: 'The target revision does not exist for this scope.',
      })
    }
    const current = this.operatorScopes.get(key) ?? mockOperatorScope(scope, scopeId)
    const restored = (target.afterValue ?? {}) as OperatorOverrideMap
    const nextRevision = current.revision + 1
    const updated: OperatorScopeResponse = {
      scope,
      scopeId,
      overrides: { ...restored },
      revision: nextRevision,
    }
    this.operatorScopes.set(key, updated)
    history.unshift({
      revision: nextRevision,
      actor: 'operator',
      createdAt: new Date().toISOString(),
      beforeValue: current.overrides,
      afterValue: { ...restored },
    })
    this.operatorRevisions.set(key, history)
    return { ...updated, overrides: { ...updated.overrides } }
  }
}

function operatorScopeKey(scope: OperatorSettingScope, scopeId: string): string {
  return `${scope}:${scopeId}`
}

export function createIptvApiClient({ useMock = import.meta.env.VITE_USE_MOCK_API === 'true', fetcher, onUnauthorized, readCsrfToken }: {
  useMock?: boolean
  fetcher?: Fetcher
  onUnauthorized?: UnauthorizedHandler
  readCsrfToken?: CsrfTokenReader
} = {}): IptvApiClient {
  if (useMock) return new MockIptvApiClient()
  const options = {
    ...(onUnauthorized ? { onUnauthorized } : {}),
    ...(readCsrfToken ? { readCsrfToken } : {}),
  }
  return fetcher ? new FetchIptvApiClient(fetcher, options) : new FetchIptvApiClient(undefined, options)
}

export function mockInitialData<T>(client: IptvApiClient, data: T) {
  return client instanceof MockIptvApiClient ? { initialData: data } : {}
}

export const apiClient: IptvApiClient = createIptvApiClient()
