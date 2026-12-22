//! Native HTTP MPEG-TS session sharing.

use std::{
    fmt,
    num::NonZeroUsize,
    pin::Pin,
    sync::{
        Arc, Weak,
        atomic::{AtomicU32, Ordering},
    },
    task::{Context, Poll},
    time::Duration,
};

use bytes::{Buf, Bytes, BytesMut};
use dashmap::{DashMap, mapref::entry::Entry};
use futures_util::{Stream, StreamExt};
use reqwest::{Client, Response, header::HeaderMap};
use thiserror::Error;
use tokio::{
    sync::oneshot,
    task::AbortHandle,
    time::{Instant, MissedTickBehavior},
};
use tracing::{debug, info, warn};

use crate::{
    AcquireError, BrokeredInputFormat, BrokeredProcessInputSession, CredentialBrokerEndpoint,
    HttpTsSessionSnapshot, MPEG_TS_PACKET_SIZE, MpegTsRing, MpegTsRingConfig, PoolSnapshot,
    ProcessAdapterKind, ProcessExit, ProviderSlotBroker, RecoveryPolicy, RingCloseReason, RingRead,
    RingReadError, RingWriteError, SessionFailureKind, SessionState, SharedSessionRegistry,
    SlotLease,
    psi::PatPmtTracker,
    recovery::{SessionDiagnostics, ViewerRegistration},
};

const DEFAULT_STARTUP_TIMEOUT: Duration = Duration::from_secs(15);
/// The longest wait for one provider URL when another URL can still be tried.
///
/// A provider that drops packets does not refuse a connection. Without this
/// limit, one URL can use all of the startup time, and no alternate gets a try.
pub const DEFAULT_URL_ATTEMPT_TIMEOUT: Duration = Duration::from_secs(5);
const DEFAULT_READ_TIMEOUT: Duration = Duration::from_secs(5);
const DEFAULT_VIEWER_BATCH_PACKETS: NonZeroUsize = NonZeroUsize::new(32).unwrap();
const MAX_PRIMING_PACKETS: usize = 16_384;

/// The input-adapter policy for one HTTP MPEG-TS source.
///
/// `Auto` selects the `FFmpeg` remuxer for direct MPEG-TS input.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum InputAdapterPolicy {
    #[default]
    Auto,
    NativeTs,
    Ffmpeg,
    Vlc,
}

/// The active adapter for a shared media session.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SessionInputAdapter {
    NativeTs,
    Ffmpeg,
    Vlc,
}

/// Redacted adapter diagnostics for one shared media session.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SessionAdapterDiagnostics {
    pub key: HttpTsSessionKey,
    pub adapter: SessionInputAdapter,
    pub process_id: Option<u32>,
}

impl InputAdapterPolicy {
    #[must_use]
    pub const fn selected_adapter(self) -> SessionInputAdapter {
        match self {
            Self::Auto | Self::Ffmpeg => SessionInputAdapter::Ffmpeg,
            Self::Vlc => SessionInputAdapter::Vlc,
            Self::NativeTs => SessionInputAdapter::NativeTs,
        }
    }
}

/// A provider account or explicit connection-sharing pool.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ProviderSpec {
    pub pool_id: Arc<str>,
    pub max_connections: usize,
}

impl ProviderSpec {
    pub fn new(pool_id: impl Into<Arc<str>>, max_connections: usize) -> Self {
        Self {
            pool_id: pool_id.into(),
            max_connections,
        }
    }
}

/// Stable identity for one source configuration generation.
#[derive(Clone, Debug, Eq, PartialEq, Hash)]
pub struct HttpTsSessionKey {
    pub provider_pool_id: Arc<str>,
    pub source_id: Arc<str>,
    pub generation: u64,
}

impl HttpTsSessionKey {
    pub fn new(
        provider_pool_id: impl Into<Arc<str>>,
        source_id: impl Into<Arc<str>>,
        generation: u64,
    ) -> Self {
        Self {
            provider_pool_id: provider_pool_id.into(),
            source_id: source_id.into(),
            generation,
        }
    }

    fn allocation_key(&self) -> Arc<str> {
        format!(
            "{}\u{1f}{}\u{1f}{}",
            self.provider_pool_id, self.source_id, self.generation
        )
        .into()
    }
}

/// One credential-bearing HTTP endpoint. Debug output is always redacted.
#[derive(Clone, Eq, PartialEq)]
pub struct HttpTsEndpoint {
    provider_pool_id: Option<Arc<str>>,
    stream_id: Option<Arc<str>>,
    url: Arc<str>,
    headers: HeaderMap,
    input_format: Option<BrokeredInputFormat>,
}

impl fmt::Debug for HttpTsEndpoint {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("HttpTsEndpoint")
            .field("provider_pool_id", &self.provider_pool_id)
            .field("stream_id", &self.stream_id)
            .field("url", &"<redacted>")
            .field(
                "header_names",
                &self
                    .headers
                    .keys()
                    .map(reqwest::header::HeaderName::as_str)
                    .collect::<Vec<_>>(),
            )
            .field("input_format", &self.input_format)
            .finish()
    }
}

impl HttpTsEndpoint {
    pub fn new(url: impl Into<Arc<str>>) -> Self {
        Self {
            provider_pool_id: None,
            stream_id: None,
            url: url.into(),
            headers: HeaderMap::new(),
            input_format: None,
        }
    }

    /// Creates an endpoint that consumes capacity from a specific pool.
    pub fn for_provider(provider_pool_id: impl Into<Arc<str>>, url: impl Into<Arc<str>>) -> Self {
        Self {
            provider_pool_id: Some(provider_pool_id.into()),
            stream_id: None,
            url: url.into(),
            headers: HeaderMap::new(),
            input_format: None,
        }
    }

    /// Headers may contain credentials; they are never included in debug or
    /// session diagnostic output.
    pub fn headers_mut(&mut self) -> &mut HeaderMap {
        &mut self.headers
    }

    /// Sets the media format of this endpoint. An endpoint without a format
    /// uses the process input format of its source.
    pub fn set_input_format(&mut self, input_format: BrokeredInputFormat) {
        self.input_format = Some(input_format);
    }

    /// Sets the ID of the source stream that this endpoint serves. Alternate
    /// URLs of one stream have the same ID.
    pub fn set_stream_id(&mut self, stream_id: impl Into<Arc<str>>) {
        self.stream_id = Some(stream_id.into());
    }

    fn effective_input_format(&self, default: BrokeredInputFormat) -> BrokeredInputFormat {
        self.input_format.unwrap_or(default)
    }

    fn effective_pool_id<'a>(&'a self, default: &'a Arc<str>) -> &'a Arc<str> {
        self.provider_pool_id.as_ref().unwrap_or(default)
    }
}

/// Request, buffering, and bounded recovery policy for an HTTP MPEG-TS source.
///
/// `generation` must change when the effective URL or headers change; active
/// viewers of an older generation are then isolated from the new session.
#[derive(Clone)]
pub struct HttpTsSourceSpec {
    key: HttpTsSessionKey,
    channel_name: Option<Arc<str>>,
    endpoints: Vec<HttpTsEndpoint>,
    adapter_policy: InputAdapterPolicy,
    process_input_format: BrokeredInputFormat,
    ring: MpegTsRingConfig,
    startup_timeout: Duration,
    url_attempt_timeout: Duration,
    read_timeout: Duration,
    viewer_batch_packets: NonZeroUsize,
    viewer_delay: Duration,
    recovery: RecoveryPolicy,
}

impl fmt::Debug for HttpTsSourceSpec {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("HttpTsSourceSpec")
            .field("key", &self.key)
            .field("channel_name", &self.channel_name)
            .field("primary", &self.endpoints[0])
            .field("alternate_count", &self.endpoints.len().saturating_sub(1))
            .field("adapter_policy", &self.adapter_policy)
            .field("process_input_format", &self.process_input_format)
            .field("ring", &self.ring)
            .field("startup_timeout", &self.startup_timeout)
            .field("url_attempt_timeout", &self.url_attempt_timeout)
            .field("read_timeout", &self.read_timeout)
            .field("viewer_batch_packets", &self.viewer_batch_packets)
            .field("viewer_delay", &self.viewer_delay)
            .field("recovery", &self.recovery)
            .finish()
    }
}

impl HttpTsSourceSpec {
    pub fn new(key: HttpTsSessionKey, url: impl Into<Arc<str>>, ring: MpegTsRingConfig) -> Self {
        Self {
            key,
            channel_name: None,
            endpoints: vec![HttpTsEndpoint::new(url)],
            adapter_policy: InputAdapterPolicy::Auto,
            process_input_format: BrokeredInputFormat::DirectMpegTs,
            ring,
            startup_timeout: DEFAULT_STARTUP_TIMEOUT,
            url_attempt_timeout: DEFAULT_URL_ATTEMPT_TIMEOUT,
            read_timeout: DEFAULT_READ_TIMEOUT,
            viewer_batch_packets: DEFAULT_VIEWER_BATCH_PACKETS,
            viewer_delay: Duration::ZERO,
            recovery: RecoveryPolicy::default(),
        }
    }

    pub fn key(&self) -> &HttpTsSessionKey {
        &self.key
    }

    /// Adds a redacted display label for diagnostics and operator views.
    pub fn set_channel_name(&mut self, name: impl Into<Arc<str>>) {
        self.channel_name = Some(name.into());
    }

    pub fn adapter_policy(&self) -> InputAdapterPolicy {
        self.adapter_policy
    }

    /// Select the adapter for this source generation.
    ///
    /// Change the generation before you change this value.
    pub fn set_adapter_policy(&mut self, policy: InputAdapterPolicy) {
        self.adapter_policy = policy;
    }

    /// Select the explicit format for a fixed process adapter.
    ///
    /// Change the generation before you change this value.
    pub fn set_process_input_format(&mut self, input_format: BrokeredInputFormat) {
        self.process_input_format = input_format;
    }

    /// Headers may contain credentials; debug output and errors never include
    /// their values.
    pub fn headers_mut(&mut self) -> &mut HeaderMap {
        self.endpoints[0].headers_mut()
    }

    /// Sets the ID of the source stream that the primary endpoint serves.
    pub fn set_stream_id(&mut self, stream_id: impl Into<Arc<str>>) {
        self.endpoints[0].set_stream_id(stream_id);
    }

    pub fn add_alternate(&mut self, endpoint: HttpTsEndpoint) {
        self.endpoints.push(endpoint);
    }

    pub fn set_startup_timeout(&mut self, timeout: Duration) {
        self.startup_timeout = timeout;
    }

    /// Sets the longest wait for one provider URL when another URL remains.
    ///
    /// The last URL can use the remainder of the startup time.
    pub fn set_url_attempt_timeout(&mut self, timeout: Duration) {
        self.url_attempt_timeout = timeout;
    }

    pub fn set_read_timeout(&mut self, timeout: Duration) {
        self.read_timeout = timeout;
    }

    pub fn set_viewer_batch_packets(&mut self, packets: NonZeroUsize) {
        self.viewer_batch_packets = packets;
    }

    /// Sets how far each viewer stays behind the newest data. Each viewer is
    /// paced at real time from the PCR. Zero turns pacing off: viewers start
    /// at the ring pre-roll and read as fast as data arrives.
    pub fn set_viewer_delay(&mut self, delay: Duration) {
        self.viewer_delay = delay;
    }

    /// Returns how far each viewer stays behind the newest data.
    pub fn viewer_delay(&self) -> Duration {
        self.viewer_delay
    }

    pub fn set_recovery_policy(&mut self, recovery: RecoveryPolicy) {
        self.recovery = recovery;
    }

    /// Returns the recovery policy of this source.
    pub fn recovery_policy(&self) -> RecoveryPolicy {
        self.recovery
    }

    /// Returns the media format of each endpoint, primary first.
    pub fn endpoint_input_formats(&self) -> Vec<BrokeredInputFormat> {
        self.endpoints
            .iter()
            .map(|endpoint| endpoint.effective_input_format(self.process_input_format))
            .collect()
    }
}

impl PartialEq for HttpTsSourceSpec {
    fn eq(&self, other: &Self) -> bool {
        self.key == other.key
            && self.channel_name == other.channel_name
            && self.endpoints == other.endpoints
            && self.adapter_policy == other.adapter_policy
            && self.process_input_format == other.process_input_format
            && self.ring == other.ring
            && self.startup_timeout == other.startup_timeout
            && self.url_attempt_timeout == other.url_attempt_timeout
            && self.read_timeout == other.read_timeout
            && self.viewer_batch_packets == other.viewer_batch_packets
            && self.viewer_delay == other.viewer_delay
            && self.recovery == other.recovery
    }
}

impl Eq for HttpTsSourceSpec {}

/// Buffers arbitrary HTTP body chunks and emits whole 188-byte packets.
#[derive(Debug, Default)]
pub struct MpegTsPacketizer {
    pending: BytesMut,
}

#[derive(Clone, Debug, Error, Eq, PartialEq)]
pub enum PacketizerError {
    #[error("MPEG-TS packet {packet_index} has sync byte {actual:#04x}, expected 0x47")]
    InvalidSyncByte { packet_index: usize, actual: u8 },
    #[error("HTTP stream ended with {bytes} bytes of an incomplete MPEG-TS packet")]
    IncompleteTail { bytes: usize },
}

impl MpegTsPacketizer {
    pub fn new() -> Self {
        Self::default()
    }

    /// Adds one arbitrary body chunk and returns all newly completed packets.
    ///
    /// # Errors
    ///
    /// Returns [`PacketizerError::InvalidSyncByte`] if a completed packet does
    /// not begin with the MPEG-TS sync byte.
    pub fn push(&mut self, chunk: &[u8]) -> Result<Bytes, PacketizerError> {
        self.pending.extend_from_slice(chunk);
        let aligned_len = self.pending.len() / MPEG_TS_PACKET_SIZE * MPEG_TS_PACKET_SIZE;
        if aligned_len == 0 {
            return Ok(Bytes::new());
        }

        for (packet_index, packet) in self.pending[..aligned_len]
            .chunks_exact(MPEG_TS_PACKET_SIZE)
            .enumerate()
        {
            if packet[0] != 0x47 {
                return Err(PacketizerError::InvalidSyncByte {
                    packet_index,
                    actual: packet[0],
                });
            }
        }
        Ok(self.pending.split_to(aligned_len).freeze())
    }

    /// # Errors
    ///
    /// Returns [`PacketizerError::IncompleteTail`] if the HTTP body ends in the
    /// middle of a transport packet.
    pub fn finish(self) -> Result<(), PacketizerError> {
        if self.pending.is_empty() {
            Ok(())
        } else {
            Err(PacketizerError::IncompleteTail {
                bytes: self.pending.len(),
            })
        }
    }

    pub fn pending_bytes(&self) -> usize {
        self.pending.len()
    }
}

/// Starts and shares native HTTP MPEG-TS sessions.
#[derive(Clone)]
pub struct HttpTsSessionManager {
    inner: Arc<ManagerInner>,
}

impl fmt::Debug for HttpTsSessionManager {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("HttpTsSessionManager")
            .field("provider_count", &self.inner.providers.len())
            .field("registry_entries", &self.inner.sessions.entry_count())
            .finish_non_exhaustive()
    }
}

struct ManagerInner {
    client: Client,
    providers: Arc<DashMap<Arc<str>, ProviderSlotBroker>>,
    sessions: SharedSessionRegistry<HttpTsSessionKey, HttpTsSession, SessionStartError>,
    session_index: DashMap<HttpTsSessionKey, Weak<HttpTsSession>>,
}

impl HttpTsSessionManager {
    pub fn new(client: Client) -> Self {
        Self {
            inner: Arc::new(ManagerInner {
                client,
                providers: Arc::new(DashMap::new()),
                sessions: SharedSessionRegistry::new(),
                session_index: DashMap::new(),
            }),
        }
    }

    /// Adds a provider pool or changes its cap without revoking live sessions.
    pub fn configure_provider(&self, provider: ProviderSpec) {
        match self.inner.providers.entry(Arc::clone(&provider.pool_id)) {
            Entry::Occupied(existing) => existing.get().set_capacity(provider.max_connections),
            Entry::Vacant(vacant) => {
                vacant.insert(ProviderSlotBroker::new(
                    provider.pool_id,
                    provider.max_connections,
                ));
            }
        }
    }

    pub fn provider_snapshot(&self, pool_id: &str) -> Option<PoolSnapshot> {
        self.inner
            .providers
            .get(pool_id)
            .map(|broker| broker.snapshot())
    }

    /// Reserve a provider slot for a caller outside this process.
    ///
    /// The returned lease stays active until the caller drops it. This method
    /// lets a worker coordinate probe capacity with core playback sessions.
    ///
    /// # Errors
    ///
    /// Returns [`AcquireError::AtCapacity`] when no provider slot is available
    /// or [`AcquireError::LeaseIdExhausted`] when the broker cannot issue an id.
    ///
    /// # Panics
    ///
    /// Panics only if the provider disappears between configuration and lookup.
    pub fn reserve_provider_slot(
        &self,
        pool_id: impl Into<Arc<str>>,
        capacity: usize,
        reservation_key: impl Into<Arc<str>>,
    ) -> Result<crate::SlotLease, AcquireError> {
        let pool_id = pool_id.into();
        self.configure_provider(ProviderSpec::new(Arc::clone(&pool_id), capacity));
        let broker = self
            .inner
            .providers
            .get(&pool_id)
            .expect("provider configured before reservation");
        broker.try_acquire(reservation_key)
    }

    /// Lists live shared sessions without disclosing endpoint URLs or headers.
    pub fn list_snapshots(&self) -> Vec<HttpTsSessionSnapshot> {
        self.inner
            .session_index
            .retain(|_, session| session.strong_count() > 0);
        let mut snapshots: Vec<_> = self
            .inner
            .session_index
            .iter()
            .filter_map(|session| session.value().upgrade())
            .map(|session| session.snapshot())
            .collect();
        snapshots.sort_by(|left, right| {
            left.key
                .provider_pool_id
                .cmp(&right.key.provider_pool_id)
                .then_with(|| left.key.source_id.cmp(&right.key.source_id))
                .then_with(|| left.key.generation.cmp(&right.key.generation))
        });
        snapshots
    }

    /// List active adapter diagnostics without endpoint or credential data.
    pub fn list_adapter_diagnostics(&self) -> Vec<SessionAdapterDiagnostics> {
        self.inner
            .session_index
            .retain(|_, session| session.strong_count() > 0);
        let mut diagnostics: Vec<_> = self
            .inner
            .session_index
            .iter()
            .filter_map(|session| session.value().upgrade())
            .map(|session| session.adapter_diagnostics())
            .collect();
        diagnostics.sort_by(|left, right| {
            left.key
                .provider_pool_id
                .cmp(&right.key.provider_pool_id)
                .then_with(|| left.key.source_id.cmp(&right.key.source_id))
                .then_with(|| left.key.generation.cmp(&right.key.generation))
        });
        diagnostics
    }

    /// Closes a live session and wakes all viewers so their handles release.
    pub fn terminate(&self, key: &HttpTsSessionKey) -> bool {
        let Some(session) = self
            .inner
            .session_index
            .get(key)
            .and_then(|entry| entry.value().upgrade())
        else {
            return false;
        };
        session.terminate();
        self.inner.session_index.remove(key);
        true
    }

    /// Opens an independent viewer cursor on a single-flight shared session.
    ///
    /// # Errors
    ///
    /// Returns an error when the provider is unknown/full, response headers do
    /// not arrive before the startup timeout, or the HTTP request/status fails.
    pub async fn open(&self, source: HttpTsSourceSpec) -> Result<ViewerHandle, SessionStartError> {
        self.open_with_capacity_wait(source, true).await
    }

    /// Opens a viewer without waiting when a new provider slot is unavailable.
    ///
    /// Existing shared sessions still attach successfully at full capacity.
    ///
    /// # Errors
    ///
    /// Returns [`AcquireError::AtCapacity`] immediately for a new full-pool session.
    pub async fn try_open(
        &self,
        source: HttpTsSourceSpec,
    ) -> Result<ViewerHandle, SessionStartError> {
        self.open_with_capacity_wait(source, false).await
    }

    async fn open_with_capacity_wait(
        &self,
        source: HttpTsSourceSpec,
        wait_for_capacity: bool,
    ) -> Result<ViewerHandle, SessionStartError> {
        for endpoint in &source.endpoints {
            let pool_id = endpoint.effective_pool_id(&source.key.provider_pool_id);
            if !self.inner.providers.contains_key(pool_id) {
                return Err(SessionStartError::UnknownProvider {
                    pool_id: Arc::clone(pool_id),
                });
            }
        }
        let key = source.key.clone();
        let index_key = key.clone();
        let client = self.inner.client.clone();
        let providers = Arc::clone(&self.inner.providers);
        let session = self
            .inner
            .sessions
            .get_or_try_init(key, || async move {
                start_http_ts_session(client, providers, source, wait_for_capacity).await
            })
            .await?;
        self.inner
            .session_index
            .insert(index_key, Arc::downgrade(&session));

        Ok(ViewerHandle::new(session))
    }
}

#[derive(Clone, Debug, Error, Eq, PartialEq)]
pub enum SessionStartError {
    #[error("provider pool {pool_id:?} is not configured")]
    UnknownProvider { pool_id: Arc<str> },
    #[error(transparent)]
    Provider(#[from] AcquireError),
    #[error("upstream did not return response headers before the startup timeout")]
    StartupTimeout,
    #[error("upstream HTTP request failed: {message}")]
    Http { message: Arc<str> },
    #[error("the selected {adapter:?} adapter could not start")]
    Process { adapter: SessionInputAdapter },
    #[error("an HLS broker input requires FFmpeg or VLC")]
    ProcessInputRequiresProcessAdapter,
}

struct HttpTsSession {
    key: HttpTsSessionKey,
    ring: MpegTsRing,
    lease_id: u64,
    input: SessionInput,
    viewer_batch_packets: NonZeroUsize,
    viewer_delay: Duration,
    diagnostics: Arc<SessionDiagnostics>,
}

impl fmt::Debug for HttpTsSession {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("HttpTsSession")
            .field("key", &self.key)
            .field("lease_id", &self.lease_id)
            .field("snapshot", &self.snapshot())
            .finish_non_exhaustive()
    }
}

impl HttpTsSession {
    fn snapshot(&self) -> HttpTsSessionSnapshot {
        let mut snapshot = self.diagnostics.snapshot(self.ring.snapshot());
        snapshot.viewer_lead_millis = self
            .diagnostics
            .viewer_positions()
            .into_iter()
            .filter_map(|(generation, sequence)| self.ring.lead_millis(generation, sequence))
            .collect();
        snapshot.rates = self.ring.rates();
        snapshot
    }

    fn adapter_diagnostics(&self) -> SessionAdapterDiagnostics {
        SessionAdapterDiagnostics {
            key: self.key.clone(),
            adapter: self.input.adapter(),
            process_id: self.input.process_id(),
        }
    }

    fn terminate(&self) {
        self.diagnostics.set_state(SessionState::Stopping);
        self.ring.close(RingCloseReason::Shutdown);
        info!(
            provider_pool_id = %self.key.provider_pool_id,
            source_id = %self.key.source_id,
            generation = self.key.generation,
            "media session terminated by operator"
        );
    }
}

impl Drop for HttpTsSession {
    fn drop(&mut self) {
        let snapshot = self.ring.snapshot();
        info!(
            provider_pool_id = %self.key.provider_pool_id,
            source_id = %self.key.source_id,
            generation = self.key.generation,
            adapter = ?self.input.adapter(),
            process_id = self.input.process_id(),
            retained_packets = snapshot.retained_packets,
            next_sequence = snapshot.next_sequence,
            close_reason = ?snapshot.closed,
            "media session released after its final viewer disconnected"
        );
        self.diagnostics.set_state(SessionState::Stopping);
        self.ring.close(RingCloseReason::Shutdown);
        self.input.request_shutdown();
    }
}

enum SessionInput {
    Native { task: AbortHandle },
    Process(RestartingProcessInput),
}

impl SessionInput {
    fn adapter(&self) -> SessionInputAdapter {
        match self {
            Self::Native { .. } => SessionInputAdapter::NativeTs,
            Self::Process(session) => match session.adapter() {
                ProcessAdapterKind::Ffmpeg => SessionInputAdapter::Ffmpeg,
                ProcessAdapterKind::Vlc => SessionInputAdapter::Vlc,
            },
        }
    }

    fn process_id(&self) -> Option<u32> {
        match self {
            Self::Native { .. } => None,
            Self::Process(session) => session.process_id(),
        }
    }

    fn request_shutdown(&mut self) {
        match self {
            Self::Native { task } => task.abort(),
            Self::Process(session) => session.request_shutdown(),
        }
    }
}

type HttpBody = Pin<Box<dyn Stream<Item = Result<Bytes, reqwest::Error>> + Send + 'static>>;

struct PumpResources {
    // Rust drops struct fields in declaration order. The body—and therefore
    // response/socket adapter—is gone before provider accounting is released.
    body: Option<HttpBody>,
    lease: SlotLease,
}

struct PreparedHttpTsEndpoint {
    provider_pool_id: Arc<str>,
    stream_id: Option<Arc<str>>,
    url: Arc<str>,
    headers: HeaderMap,
}

#[allow(clippy::too_many_lines)]
async fn start_http_ts_session(
    client: Client,
    providers: Arc<DashMap<Arc<str>, ProviderSlotBroker>>,
    mut source: HttpTsSourceSpec,
    wait_for_capacity: bool,
) -> Result<HttpTsSession, SessionStartError> {
    // Select an unused ordered endpoint of the primary pool for each new
    // channel session. The session registry still makes same-channel viewers
    // share the existing session before this initializer runs.
    rotate_primary_pool_endpoints(&mut source, &providers);
    let diagnostics = SessionDiagnostics::new(source.key.clone(), source.channel_name.clone());
    set_active_endpoint(
        &diagnostics,
        source.endpoints[0].effective_pool_id(&source.key.provider_pool_id),
        &source.endpoints[0].url,
    );
    let selected_adapter = source.adapter_policy.selected_adapter();
    diagnostics.set_adapter(selected_adapter);
    info!(
        provider_pool_id = %source.key.provider_pool_id,
        source_id = %source.key.source_id,
        generation = source.key.generation,
        channel_name = source.channel_name.as_deref().unwrap_or(""),
        adapter = ?selected_adapter,
        "media session starting"
    );
    diagnostics.set_state(SessionState::Reserving);
    let input = source.adapter_policy.selected_adapter();
    let groups = endpoint_pool_groups(&source);
    if matches!(input, SessionInputAdapter::NativeTs)
        && groups
            .iter()
            .any(|group| !matches!(group.input_format, BrokeredInputFormat::DirectMpegTs))
    {
        return Err(SessionStartError::ProcessInputRequiresProcessAdapter);
    }
    let deadline = Instant::now() + source.startup_timeout;
    let ring = MpegTsRing::new(source.ring);
    let mut upstream_error: Option<SessionStartError> = None;
    let mut reserve_error: Option<SessionStartError> = None;
    for (number, group) in groups.iter().enumerate() {
        if number > 0 && Instant::now() >= deadline {
            break;
        }
        // A pool that is full or unknown does not stop the start. The next
        // pool can still serve the channel.
        let lease = match reserve_pool_group(&providers, group, &source.key) {
            Ok(lease) => lease,
            Err(error) => {
                if groups.len() > 1 {
                    info!(
                        provider_pool_id = %group.pool_id,
                        "media session cannot reserve this provider pool; it will try the next pool"
                    );
                }
                reserve_error.get_or_insert(error);
                continue;
            }
        };
        diagnostics.set_state(SessionState::Starting);
        let more_pools = number + 1 < groups.len();
        match open_pool_group_input(&client, &source, group, more_pools, deadline, input, &ring)
            .await
        {
            Ok(opened) => {
                if number > 0 {
                    set_active_endpoint(
                        &diagnostics,
                        &group.pool_id,
                        &source.endpoints[group.indexes[0]].url,
                    );
                    info!(
                        provider_pool_id = %group.pool_id,
                        "media session opened the stream on an alternate provider pool"
                    );
                }
                return Ok(finish_http_ts_session(
                    client,
                    providers,
                    source,
                    lease,
                    OpenedGroup {
                        input: opened,
                        index: number,
                    },
                    ring,
                    diagnostics,
                ));
            }
            Err(error) => {
                drop(lease);
                diagnostics.set_state(SessionState::Reserving);
                if number + 1 < groups.len() {
                    info!(
                        provider_pool_id = %group.pool_id,
                        "media session could not open this provider pool; it will try the next pool"
                    );
                }
                upstream_error = Some(error);
            }
        }
    }
    if let Some(error) = upstream_error {
        return Err(error);
    }
    // Every pool was full. When the caller can wait, wait for the first pool.
    let first = &groups[0];
    let remaining = deadline.saturating_duration_since(Instant::now());
    if !wait_for_capacity || remaining.is_zero() {
        return Err(reserve_error.unwrap_or(SessionStartError::StartupTimeout));
    }
    let broker = providers
        .get(&first.pool_id)
        .map(|broker| broker.clone())
        .ok_or_else(|| SessionStartError::UnknownProvider {
            pool_id: Arc::clone(&first.pool_id),
        })?;
    let lease = broker
        .acquire_wait(source.key.allocation_key(), remaining)
        .await?;
    diagnostics.set_state(SessionState::Starting);
    let opened =
        open_pool_group_input(&client, &source, first, false, deadline, input, &ring).await?;
    Ok(finish_http_ts_session(
        client,
        providers,
        source,
        lease,
        OpenedGroup {
            input: opened,
            index: 0,
        },
        ring,
        diagnostics,
    ))
}

/// Rotates the URLs of the primary pool by its active session count.
///
/// The rotation spreads new channel sessions across the alternate servers of
/// one provider. Endpoints of other pools keep their positions, so the plan
/// order of providers does not change.
fn rotate_primary_pool_endpoints(
    source: &mut HttpTsSourceSpec,
    providers: &DashMap<Arc<str>, ProviderSlotBroker>,
) {
    let Some(primary) = endpoint_pool_groups(source).into_iter().next() else {
        return;
    };
    let active = providers
        .get(&primary.pool_id)
        .map_or(0, |broker| broker.snapshot().active_sessions);
    let count = primary.indexes.len();
    if active == 0 || active >= count {
        return;
    }
    let mut rotated: Vec<HttpTsEndpoint> = primary
        .indexes
        .iter()
        .map(|&index| source.endpoints[index].clone())
        .collect();
    rotated.rotate_left(active);
    for (&index, endpoint) in primary.indexes.iter().zip(rotated) {
        source.endpoints[index] = endpoint;
    }
}

/// Records the provider pool and the base server of the active endpoint.
fn set_active_endpoint(diagnostics: &SessionDiagnostics, pool_id: &Arc<str>, url: &str) {
    diagnostics.set_active_provider_pool(pool_id);
    set_base_server(diagnostics, url);
}

/// Records the scheme, host and port of `url` as the session base server.
fn set_base_server(diagnostics: &SessionDiagnostics, url: &str) {
    if let Ok(parsed) = reqwest::Url::parse(url)
        && let Some(host) = parsed.host_str()
    {
        let server = format!(
            "{}://{}{}",
            parsed.scheme(),
            host,
            parsed.port().map_or(String::new(), |p| format!(":{p}"))
        );
        diagnostics.set_base_server(server);
    }
}

/// The endpoints of one provider pool, in plan order.
struct PoolGroup {
    pool_id: Arc<str>,
    input_format: BrokeredInputFormat,
    indexes: Vec<usize>,
}

/// Groups the endpoint indexes by provider pool and media format.
///
/// The groups keep the order in which each pool and format first appears.
/// The first group holds the primary endpoint.
fn endpoint_pool_groups(source: &HttpTsSourceSpec) -> Vec<PoolGroup> {
    let default = &source.key.provider_pool_id;
    let mut groups: Vec<PoolGroup> = Vec::new();
    for (index, endpoint) in source.endpoints.iter().enumerate() {
        let pool_id = endpoint.effective_pool_id(default);
        let input_format = endpoint.effective_input_format(source.process_input_format);
        if let Some(group) = groups
            .iter_mut()
            .find(|group| &group.pool_id == pool_id && group.input_format == input_format)
        {
            group.indexes.push(index);
        } else {
            groups.push(PoolGroup {
                pool_id: Arc::clone(pool_id),
                input_format,
                indexes: vec![index],
            });
        }
    }
    groups
}

fn reserve_pool_group(
    providers: &DashMap<Arc<str>, ProviderSlotBroker>,
    group: &PoolGroup,
    key: &HttpTsSessionKey,
) -> Result<SlotLease, SessionStartError> {
    let broker = providers
        .get(&group.pool_id)
        .map(|broker| broker.clone())
        .ok_or_else(|| SessionStartError::UnknownProvider {
            pool_id: Arc::clone(&group.pool_id),
        })?;
    Ok(broker.try_acquire(key.allocation_key())?)
}

/// The provider input that a pool group opened.
enum OpenedInput {
    Native {
        response: Response,
        opened: usize,
    },
    Process {
        adapter: ProcessAdapterKind,
        process: BrokeredProcessInputSession,
    },
}

async fn open_pool_group_input(
    client: &Client,
    source: &HttpTsSourceSpec,
    group: &PoolGroup,
    more_pools: bool,
    deadline: Instant,
    input: SessionInputAdapter,
    ring: &MpegTsRing,
) -> Result<OpenedInput, SessionStartError> {
    let process_adapter = match input {
        SessionInputAdapter::NativeTs => {
            let (response, opened) =
                open_native_startup_response(client, source, &group.indexes, deadline, more_pools)
                    .await?;
            return Ok(OpenedInput::Native { response, opened });
        }
        SessionInputAdapter::Ffmpeg => ProcessAdapterKind::Ffmpeg,
        SessionInputAdapter::Vlc => ProcessAdapterKind::Vlc,
    };
    let process = process_adapter
        .start_brokered_into(
            client.clone(),
            group_broker_endpoint(source, group),
            group.input_format,
            ring.clone(),
        )
        .await
        .map_err(|_| SessionStartError::Process { adapter: input })?;
    Ok(OpenedInput::Process {
        adapter: process_adapter,
        process,
    })
}

/// Builds the broker endpoint that holds the URLs of one pool group.
fn group_broker_endpoint(source: &HttpTsSourceSpec, group: &PoolGroup) -> CredentialBrokerEndpoint {
    let primary = &source.endpoints[group.indexes[0]];
    let mut endpoint = crate::CredentialBrokerEndpoint::new(Arc::clone(&primary.url));
    *endpoint.headers_mut() = primary.headers.clone();
    endpoint.set_attempt_timeout(source.url_attempt_timeout);
    for &index in group.indexes.iter().skip(1) {
        let alternate = &source.endpoints[index];
        endpoint.add_alternate(Arc::clone(&alternate.url), alternate.headers.clone());
    }
    endpoint
}

/// The input that startup opened, and the index of its pool group.
struct OpenedGroup {
    input: OpenedInput,
    index: usize,
}

fn finish_http_ts_session(
    client: Client,
    providers: Arc<DashMap<Arc<str>, ProviderSlotBroker>>,
    source: HttpTsSourceSpec,
    lease: SlotLease,
    opened: OpenedGroup,
    ring: MpegTsRing,
    diagnostics: Arc<SessionDiagnostics>,
) -> HttpTsSession {
    let lease_id = lease.lease_id();
    match opened.input {
        OpenedInput::Native { response, opened } => start_native_http_ts_session(
            client,
            providers,
            source,
            NativeStart {
                lease,
                lease_id,
                response,
                opened,
                ring,
            },
            diagnostics,
        ),
        OpenedInput::Process { adapter, process } => start_process_http_ts_session(
            client,
            providers,
            source,
            ProcessStart {
                lease,
                lease_id,
                adapter,
                process,
                group: opened.index,
                ring,
            },
            diagnostics,
        ),
    }
}

struct NativeStart {
    lease: SlotLease,
    lease_id: u64,
    response: Response,
    opened: usize,
    ring: MpegTsRing,
}

struct ProcessStart {
    lease: SlotLease,
    lease_id: u64,
    adapter: ProcessAdapterKind,
    process: BrokeredProcessInputSession,
    group: usize,
    ring: MpegTsRing,
}

fn start_native_http_ts_session(
    client: Client,
    providers: Arc<DashMap<Arc<str>, ProviderSlotBroker>>,
    mut source: HttpTsSourceSpec,
    start: NativeStart,
    diagnostics: Arc<SessionDiagnostics>,
) -> HttpTsSession {
    let NativeStart {
        lease,
        lease_id,
        response,
        opened,
        ring,
    } = start;
    if opened != 0 {
        let endpoint = source.endpoints.remove(opened);
        source.endpoints.insert(0, endpoint);
        set_active_endpoint(
            &diagnostics,
            source.endpoints[0].effective_pool_id(&source.key.provider_pool_id),
            &source.endpoints[0].url,
        );
    }
    diagnostics.set_active_stream(vec![source.endpoints[0].stream_id.clone()], Arc::default());
    let endpoints = source
        .endpoints
        .into_iter()
        .map(|endpoint| PreparedHttpTsEndpoint {
            provider_pool_id: endpoint
                .provider_pool_id
                .unwrap_or_else(|| Arc::clone(&source.key.provider_pool_id)),
            stream_id: endpoint.stream_id,
            url: endpoint.url,
            headers: endpoint.headers,
        })
        .collect();
    let pump_config = HttpPumpConfig {
        client,
        providers,
        allocation_source_id: Arc::clone(&source.key.source_id),
        allocation_generation: source.key.generation,
        endpoints,
        diagnostics: Arc::clone(&diagnostics),
        recovery: source.recovery,
        startup_timeout: source.startup_timeout,
        url_attempt_timeout: source.url_attempt_timeout,
        read_timeout: source.read_timeout,
    };
    let task = tokio::spawn(pump_http_ts(response, ring.clone(), lease, pump_config));
    let abort_handle = task.abort_handle();
    drop(task);

    HttpTsSession {
        key: source.key,
        ring,
        lease_id,
        input: SessionInput::Native { task: abort_handle },
        viewer_batch_packets: source.viewer_batch_packets,
        viewer_delay: source.viewer_delay,
        diagnostics,
    }
}

fn start_process_http_ts_session(
    client: Client,
    providers: Arc<DashMap<Arc<str>, ProviderSlotBroker>>,
    source: HttpTsSourceSpec,
    start: ProcessStart,
    diagnostics: Arc<SessionDiagnostics>,
) -> HttpTsSession {
    let ProcessStart {
        lease,
        lease_id,
        adapter: process_adapter,
        process,
        group,
        ring,
    } = start;
    let groups: Vec<ProcessGroup> = endpoint_pool_groups(&source)
        .iter()
        .map(|pool_group| ProcessGroup {
            pool_id: Arc::clone(&pool_group.pool_id),
            endpoint: group_broker_endpoint(&source, pool_group),
            input_format: pool_group.input_format,
            base_url: Arc::clone(&source.endpoints[pool_group.indexes[0]].url),
            stream_ids: pool_group
                .indexes
                .iter()
                .map(|&index| source.endpoints[index].stream_id.clone())
                .collect(),
        })
        .collect();
    diagnostics.set_active_stream(groups[group].stream_ids.clone(), process.active_url());
    diagnostics.set_state(SessionState::Priming);
    monitor_process_input(ring.clone(), Arc::clone(&diagnostics));
    let process_id = Arc::new(AtomicU32::new(process.process_id().unwrap_or(0)));
    let (shutdown_tx, shutdown_rx) = oneshot::channel();
    tokio::spawn(supervise_process_input(
        process,
        ProcessRestartContext {
            adapter: process_adapter,
            client,
            providers,
            allocation_key: source.key.allocation_key(),
            groups,
            active: std::sync::Mutex::new(ActiveProcessGroup {
                index: group,
                lease,
            }),
            move_on: std::sync::atomic::AtomicBool::new(false),
            ring: ring.clone(),
            diagnostics: Arc::clone(&diagnostics),
            recovery: source.recovery,
            process_id: Arc::clone(&process_id),
            stall_limit: process_stall_limit(source.read_timeout),
        },
        shutdown_rx,
    ));

    HttpTsSession {
        key: source.key,
        ring,
        lease_id,
        input: SessionInput::Process(RestartingProcessInput {
            adapter: process_adapter,
            process_id,
            shutdown: Some(shutdown_tx),
        }),
        viewer_batch_packets: source.viewer_batch_packets,
        viewer_delay: source.viewer_delay,
        diagnostics,
    }
}

/// Fraction of the ring, in quarters, that a paced viewer may fall behind
/// before it skips pacing to catch up.
const CATCH_UP_QUARTERS: u64 = 3;

/// True when the viewer at `sequence` is more than three quarters of the ring
/// behind the write head. A provider burst can then overwrite it before it
/// reads the data, so the viewer must catch up.
fn near_overrun(ring: &MpegTsRing, generation: u64, sequence: u64) -> bool {
    let snapshot = ring.snapshot();
    if snapshot.generation != generation {
        return false;
    }
    let behind = snapshot.next_sequence.saturating_sub(sequence);
    let capacity = u64::try_from(snapshot.capacity_packets).unwrap_or(u64::MAX);
    behind.saturating_mul(4) >= capacity.saturating_mul(CATCH_UP_QUARTERS)
}

/// The process input of a shared session.
///
/// A supervisor task owns the process and the provider slot. It restarts the
/// process when the process ends on its own while viewers remain.
struct RestartingProcessInput {
    adapter: ProcessAdapterKind,
    /// The current child process ID, or 0 when no child runs.
    process_id: Arc<AtomicU32>,
    shutdown: Option<oneshot::Sender<()>>,
}

impl RestartingProcessInput {
    fn adapter(&self) -> ProcessAdapterKind {
        self.adapter
    }

    fn process_id(&self) -> Option<u32> {
        match self.process_id.load(Ordering::Relaxed) {
            0 => None,
            id => Some(id),
        }
    }

    /// Idempotently asks the supervisor to stop the process and close the ring.
    fn request_shutdown(&mut self) {
        if let Some(shutdown) = self.shutdown.take() {
            let _ = shutdown.send(());
        }
    }
}

/// The values that a process restart needs.
struct ProcessRestartContext {
    adapter: ProcessAdapterKind,
    client: Client,
    providers: Arc<DashMap<Arc<str>, ProviderSlotBroker>>,
    allocation_key: Arc<str>,
    /// The pool groups of the source, in plan order.
    groups: Vec<ProcessGroup>,
    /// The group that the process reads now, and the slot of its pool.
    active: std::sync::Mutex<ActiveProcessGroup>,
    /// True when the last process of the active group ended quickly. The
    /// next restart then tries the other groups first.
    move_on: std::sync::atomic::AtomicBool,
    ring: MpegTsRing,
    diagnostics: Arc<SessionDiagnostics>,
    recovery: RecoveryPolicy,
    process_id: Arc<AtomicU32>,
    /// The longest time that a process can run without output. After this
    /// time, the supervisor stops the process and tries the next stream.
    stall_limit: Duration,
}

/// The URLs of one provider pool in one media format.
struct ProcessGroup {
    pool_id: Arc<str>,
    endpoint: CredentialBrokerEndpoint,
    input_format: BrokeredInputFormat,
    base_url: Arc<str>,
    /// The stream ID of each URL of `endpoint`, in the same order.
    stream_ids: Vec<Option<Arc<str>>>,
}

struct ActiveProcessGroup {
    index: usize,
    lease: SlotLease,
}

/// The longest wait between two process restart attempts.
const PROCESS_RESTART_DELAY_MAX: Duration = Duration::from_secs(2);

/// A process that ends before this run time counts as a quick exit.
const PROCESS_QUICK_EXIT_RUNTIME: Duration = Duration::from_secs(10);

/// The wait before the restart that follows the first quick exit.
const PROCESS_QUICK_EXIT_DELAY_BASE: Duration = Duration::from_secs(1);

/// The longest wait before a restart that follows a quick exit.
const PROCESS_QUICK_EXIT_DELAY_MAX: Duration = Duration::from_secs(8);

/// The number of read timeouts that a process input can run without output.
///
/// A process reads the provider through a loopback broker and can wait a long
/// time for a provider that sends no data. A process also needs more time
/// than the native adapter to probe the stream at startup.
const PROCESS_STALL_READ_TIMEOUTS: u32 = 3;

/// The interval between two checks of process output.
const PROCESS_STALL_CHECK_INTERVAL: Duration = Duration::from_millis(500);

/// Returns the longest time that a process input can run without output.
fn process_stall_limit(read_timeout: Duration) -> Duration {
    read_timeout.saturating_mul(PROCESS_STALL_READ_TIMEOUTS)
}

/// Tracks the output of one process input.
struct ProcessOutputWatch {
    next_sequence: u64,
    changed: Instant,
}

impl ProcessOutputWatch {
    fn new(next_sequence: u64) -> Self {
        Self {
            next_sequence,
            changed: Instant::now(),
        }
    }

    /// Returns true when the output did not move for `limit`.
    fn stalled(&mut self, next_sequence: u64, limit: Duration) -> bool {
        if next_sequence != self.next_sequence {
            self.next_sequence = next_sequence;
            self.changed = Instant::now();
            return false;
        }
        self.changed.elapsed() >= limit
    }
}

/// Returns the wait before a restart after `quick_exits` quick exits in sequence.
///
/// A provider that refuses each request (for example with 401) makes the
/// process end in seconds. The wait doubles after each quick exit, so the
/// session does not send the provider a fast series of requests.
fn quick_exit_restart_delay(quick_exits: u32) -> Duration {
    if quick_exits == 0 {
        return Duration::ZERO;
    }
    let factor = 1_u32 << (quick_exits - 1).min(16);
    PROCESS_QUICK_EXIT_DELAY_BASE
        .saturating_mul(factor)
        .min(PROCESS_QUICK_EXIT_DELAY_MAX)
}

/// Runs the process input of a shared session until shutdown.
///
/// The adapter process reconnects inside itself for short upstream faults.
/// When the process ends on its own (the provider closed the stream, or the
/// process gave up), the session keeps its viewers: the supervisor starts a
/// new process into a new ring generation. The restart attempts stop at the
/// end of the recovery window. A process that ran longer than the window
/// starts a new window when it ends.
///
/// A restart does not wait for the viewers. The new process starts at once
/// and writes into a staging ring while the viewers play the media that the
/// session ring still holds. The staged media then follows the old media
/// without a gap.
async fn supervise_process_input(
    mut process: BrokeredProcessInputSession,
    context: ProcessRestartContext,
    mut shutdown: oneshot::Receiver<()>,
) {
    let mut window_deadline: Option<Instant> = None;
    let mut started = Instant::now();
    let mut quick_exits = 0_u32;
    let mut forwarder: Option<StagedForwarder> = None;
    let mut output = ProcessOutputWatch::new(process.snapshot().next_sequence);
    let mut stalled = false;
    // The number of groups that ended before the session had media, with no
    // recorded failure.
    let mut silent_moves = 0_usize;
    let mut output_check = tokio::time::interval(PROCESS_STALL_CHECK_INTERVAL);
    output_check.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        let exit = tokio::select! {
            biased;
            _ = &mut shutdown => {
                context.ring.close(RingCloseReason::Shutdown);
                if let Some(forwarder) = forwarder.take() {
                    forwarder.abort();
                }
                let _ = process.shutdown().await;
                break;
            }
            exit = process.wait() => exit,
            _ = output_check.tick(), if !stalled => {
                // A provider can accept the request and then send no data.
                // The process then waits without end, so stop it here.
                if output.stalled(process.snapshot().next_sequence, context.stall_limit) {
                    warn!(
                        provider_pool_id = %context.diagnostics.key().provider_pool_id,
                        source_id = %context.diagnostics.key().source_id,
                        generation = context.diagnostics.key().generation,
                        stall_limit_ms = u64::try_from(context.stall_limit.as_millis()).unwrap_or(u64::MAX),
                        "media session process input sent no media in the stall limit; stopping the process"
                    );
                    stalled = true;
                    process.request_shutdown();
                }
                continue;
            }
        };
        context.process_id.store(0, Ordering::Relaxed);
        // The ended process can still have media in its staging ring. Copy
        // all of it into the session ring before the drain target is read.
        if let Some(forwarder) = forwarder.take() {
            forwarder.finish().await;
        }
        let failure = match exit {
            Ok(ProcessExit::Completed { success: true, .. }) => SessionFailureKind::UpstreamEnded,
            _ => SessionFailureKind::UpstreamRead,
        };
        let did_not_play = stalled || started.elapsed() < PROCESS_QUICK_EXIT_RUNTIME;
        // A viewer that waits for its first media stops at the first recorded
        // failure, and a new session starts again on the first group. Before
        // the session has media, try each other group before the failure.
        let silent_move = did_not_play
            && context.ring.snapshot().next_sequence == 0
            && silent_moves + 1 < context.groups.len();
        if silent_move {
            silent_moves += 1;
        } else {
            context.diagnostics.record_failure(failure);
        }
        warn!(
            provider_pool_id = %context.diagnostics.key().provider_pool_id,
            source_id = %context.diagnostics.key().source_id,
            generation = context.diagnostics.key().generation,
            channel_name = context.diagnostics.channel_name().unwrap_or(""),
            adapter = %context.adapter,
            failure = ?failure,
            viewers = context.diagnostics.has_viewers(),
            "media session process input ended"
        );
        if started.elapsed() >= context.recovery.max_window() {
            window_deadline = None;
        }
        if did_not_play {
            quick_exits = quick_exits.saturating_add(1);
            // A process starts before it connects to the provider, so a
            // quick exit or a stall is the sign of a stream that does not
            // play.
            context.move_on.store(true, Ordering::Relaxed);
        } else {
            quick_exits = 0;
        }
        let restart_delay = quick_exit_restart_delay(quick_exits);
        let Some(restarted) = restart_process_input(
            &context,
            &mut window_deadline,
            &mut shutdown,
            restart_delay,
            !silent_move,
        )
        .await
        else {
            break;
        };
        context.process_id.store(
            restarted.process.process_id().unwrap_or(0),
            Ordering::Relaxed,
        );
        process = restarted.process;
        forwarder = Some(restarted.forwarder);
        started = Instant::now();
        output = ProcessOutputWatch::new(process.snapshot().next_sequence);
        stalled = false;
    }
    context.process_id.store(0, Ordering::Relaxed);
    // The context holds the provider slot. Dropping it releases the slot.
    drop(context);
}

/// How the wait for viewers to read the old generation ended.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum DrainOutcome {
    /// Every viewer read the old generation.
    Drained,
    /// No viewer moved toward the drain target for the stall limit.
    Stalled,
}

/// Waits until every viewer reads the buffered media of a generation.
///
/// A viewer can be far behind the live edge when the input ends, so the
/// wait has no fixed limit. The wait stops when no viewer reads for
/// `stall_limit`.
async fn wait_for_viewer_drain(
    diagnostics: &SessionDiagnostics,
    generation: u64,
    target_sequence: u64,
    stall_limit: Duration,
) -> DrainOutcome {
    let mut progress = diagnostics.drain_progress(generation, target_sequence);
    let mut last_progress = Instant::now();
    while !diagnostics.viewers_drained(generation, target_sequence) {
        let current = diagnostics.drain_progress(generation, target_sequence);
        if current != progress {
            progress = current;
            last_progress = Instant::now();
        } else if last_progress.elapsed() >= stall_limit {
            return DrainOutcome::Stalled;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    DrainOutcome::Drained
}

/// A replacement process and the task that copies its media into the
/// session ring.
struct RestartedProcessInput {
    process: BrokeredProcessInputSession,
    forwarder: StagedForwarder,
}

/// Copies media from a staging ring into the session ring.
struct StagedForwarder {
    staging: MpegTsRing,
    task: tokio::task::JoinHandle<()>,
}

/// The longest wait for a forwarder to copy the tail of an ended process.
const STAGED_FLUSH_TIMEOUT: Duration = Duration::from_secs(2);

impl StagedForwarder {
    /// Starts to copy the staged media into the session ring.
    ///
    /// The cursor must exist before the process writes, so that the copy
    /// starts at the first staged packet.
    fn start(staging: MpegTsRing, cursor: crate::RingCursor, session: MpegTsRing) -> Self {
        let task = tokio::spawn(forward_staged_packets(cursor, session));
        Self { staging, task }
    }

    /// Closes the staging ring and waits until the remaining media is copied.
    async fn finish(self) {
        self.staging.close(RingCloseReason::EndOfStream);
        let mut task = self.task;
        if tokio::time::timeout(STAGED_FLUSH_TIMEOUT, &mut task)
            .await
            .is_err()
        {
            task.abort();
        }
    }

    fn abort(self) {
        self.staging.close(RingCloseReason::Shutdown);
        self.task.abort();
    }
}

/// Copies each staged packet into the session ring until the staging ring
/// closes.
async fn forward_staged_packets(mut cursor: crate::RingCursor, session: MpegTsRing) {
    loop {
        match cursor.next(STAGED_FORWARD_PACKETS).await {
            Ok(RingRead::Packets { bytes, .. }) => {
                if session.push(&bytes).is_err() {
                    return;
                }
            }
            Ok(RingRead::Lagged { .. } | RingRead::GenerationBoundary { .. }) => {}
            Ok(RingRead::Closed { .. }) | Err(_) => return,
        }
    }
}

/// The largest number of packets that one forwarder read copies.
const STAGED_FORWARD_PACKETS: usize = 256;

/// Starts a new process for the viewers of an ended process input.
///
/// The restart attempts and the viewer drain run at the same time. The new
/// process writes into a staging ring. When every viewer has read the old
/// generation, the session ring starts a new generation and a forwarder
/// copies the staged media into it.
///
/// Returns `None` after it closes the ring: at shutdown, when no viewer
/// remains, when the viewers stop reading, or when the recovery window ends.
#[allow(clippy::too_many_lines)]
async fn restart_process_input(
    context: &ProcessRestartContext,
    window_deadline: &mut Option<Instant>,
    shutdown: &mut oneshot::Receiver<()>,
    restart_delay: Duration,
    keepalive: bool,
) -> Option<RestartedProcessInput> {
    let ring = &context.ring;
    let diagnostics = &context.diagnostics;
    if diagnostics.is_stopping() || ring.snapshot().closed.is_some() {
        ring.close(RingCloseReason::Shutdown);
        return None;
    }
    if !diagnostics.has_viewers() {
        diagnostics.set_state(SessionState::Stopping);
        ring.close(RingCloseReason::Shutdown);
        info!(
            provider_pool_id = %diagnostics.key().provider_pool_id,
            source_id = %diagnostics.key().source_id,
            generation = diagnostics.key().generation,
            terminal = "viewer-drained",
            "media session reached terminal state"
        );
        return None;
    }
    if context.recovery.max_window().is_zero() {
        diagnostics.set_state(SessionState::Failed);
        ring.close(RingCloseReason::EndOfStream);
        return None;
    }
    let deadline =
        *window_deadline.get_or_insert_with(|| Instant::now() + context.recovery.max_window());

    // Viewers first play the media that the ring still holds. Null packets
    // keep their connections open after that. The new generation starts only
    // when every viewer has read the old one, so no buffered media is lost.
    // Before the first media, a viewer waits for media and not for null
    // packets. A move without a recorded failure therefore sends no keepalive.
    let drain = ring.snapshot();
    let mut keepalive = keepalive.then(|| {
        RecoveryKeepalive::start(
            ring.clone(),
            Arc::clone(diagnostics),
            drain.generation,
            drain.next_sequence,
            context.recovery.keepalive_interval(),
        )
    });
    diagnostics.set_state(SessionState::Recovering);
    let drain_started = Instant::now();

    let staging = MpegTsRing::new(ring.config());
    let staged_cursor = staging.subscribe_at_live_edge();
    let attempts = start_replacement_process(context, staging.clone(), deadline, restart_delay);
    let drain_wait = wait_for_viewer_drain(
        diagnostics,
        drain.generation,
        drain.next_sequence,
        context.recovery.max_window(),
    );
    tokio::pin!(attempts, drain_wait);
    let mut process: Option<BrokeredProcessInputSession> = None;
    let mut drained = false;
    while process.is_none() || !drained {
        tokio::select! {
            biased;
            _ = &mut *shutdown => {
                ring.close(RingCloseReason::Shutdown);
                staging.close(RingCloseReason::Shutdown);
                if let Some(process) = process {
                    let _ = process.shutdown().await;
                }
                return None;
            }
            started = &mut attempts, if process.is_none() => {
                let Some(started) = started else {
                    staging.close(RingCloseReason::Shutdown);
                    if diagnostics.has_viewers() {
                        expire_process_recovery(context);
                    } else {
                        diagnostics.set_state(SessionState::Stopping);
                        ring.close(RingCloseReason::Shutdown);
                    }
                    return None;
                };
                diagnostics.set_state(SessionState::Priming);
                process = Some(started);
            }
            outcome = &mut drain_wait, if !drained => {
                if outcome == DrainOutcome::Stalled {
                    warn!(
                        provider_pool_id = %diagnostics.key().provider_pool_id,
                        source_id = %diagnostics.key().source_id,
                        generation = diagnostics.key().generation,
                        drain_millis = drain_started.elapsed().as_millis(),
                        "media session viewers stopped reading buffered media during recovery"
                    );
                    staging.close(RingCloseReason::Shutdown);
                    if let Some(process) = process {
                        let _ = process.shutdown().await;
                    }
                    expire_process_recovery(context);
                    return None;
                }
                drained = true;
            }
        }
    }
    let process = process?;

    let drain_elapsed = drain_started.elapsed();
    if drain_elapsed >= Duration::from_secs(1) {
        info!(
            provider_pool_id = %diagnostics.key().provider_pool_id,
            source_id = %diagnostics.key().source_id,
            generation = diagnostics.key().generation,
            drain_millis = drain_elapsed.as_millis(),
            staged_packets = staging.snapshot().next_sequence,
            "media session viewers played buffered media while the new process started"
        );
    }
    if let Some(keepalive) = keepalive.as_mut() {
        push_final_keepalive_null(ring, diagnostics);
        keepalive.stop().await;
    }
    if diagnostics.is_stopping() || ring.snapshot().closed.is_some() || !diagnostics.has_viewers() {
        staging.close(RingCloseReason::Shutdown);
        let _ = process.shutdown().await;
        diagnostics.set_state(SessionState::Stopping);
        ring.close(RingCloseReason::Shutdown);
        return None;
    }
    let Ok(generation) = ring.start_new_generation() else {
        staging.close(RingCloseReason::Shutdown);
        let _ = process.shutdown().await;
        ring.close(RingCloseReason::Shutdown);
        return None;
    };
    diagnostics.set_generation(generation);
    let forwarder = StagedForwarder::start(staging, staged_cursor, ring.clone());
    Some(RestartedProcessInput { process, forwarder })
}

/// Starts a replacement process into `staging`, with retries.
///
/// The first attempt waits for `restart_delay`. Viewers receive null packets
/// during the wait. Returns `None` when the recovery window ends or no viewer
/// remains.
async fn start_replacement_process(
    context: &ProcessRestartContext,
    staging: MpegTsRing,
    deadline: Instant,
    restart_delay: Duration,
) -> Option<BrokeredProcessInputSession> {
    let diagnostics = &context.diagnostics;
    if !restart_delay.is_zero() {
        debug!(
            provider_pool_id = %diagnostics.key().provider_pool_id,
            source_id = %diagnostics.key().source_id,
            delay_millis = restart_delay.as_millis(),
            "media session waits before it restarts a process that ended quickly"
        );
        sleep_until_retry(deadline, restart_delay).await;
    }
    let mut delay = context.recovery.retry_delay();
    let mut first_attempt = true;
    loop {
        if !first_attempt {
            sleep_until_retry(deadline, delay).await;
            delay = delay.saturating_mul(2).min(PROCESS_RESTART_DELAY_MAX);
        }
        first_attempt = false;
        if Instant::now() >= deadline || !diagnostics.has_viewers() {
            return None;
        }
        diagnostics.record_reconnect(false);
        debug!(
            provider_pool_id = %diagnostics.key().provider_pool_id,
            source_id = %diagnostics.key().source_id,
            generation = diagnostics.key().generation,
            adapter = %context.adapter,
            attempts = diagnostics.reconnect_attempts(),
            "media session process restart attempt"
        );
        if let Some(process) = start_process_on_any_group(context, &staging).await {
            return Some(process);
        }
    }
}

/// Starts a process on the active pool group, then on the other groups in
/// plan order. After a quick exit, the other groups come first and the
/// active group comes last.
///
/// A group of another pool needs a free slot in that pool. A full pool is
/// skipped. When a process starts on another group, the session moves its
/// provider slot to the pool of that group.
async fn start_process_on_any_group(
    context: &ProcessRestartContext,
    staging: &MpegTsRing,
) -> Option<BrokeredProcessInputSession> {
    let diagnostics = &context.diagnostics;
    let (current, current_pool) = {
        let active = context.active.lock().expect("process group lock");
        (active.index, Arc::<str>::from(active.lease.pool_id()))
    };
    let count = context.groups.len();
    let order: Vec<usize> = if context.move_on.load(Ordering::Relaxed) {
        (1..=count)
            .map(|offset| (current + offset) % count)
            .collect()
    } else {
        std::iter::once(current)
            .chain((0..count).filter(|&index| index != current))
            .collect()
    };
    for index in order {
        let group = &context.groups[index];
        let new_lease = if group.pool_id == current_pool {
            None
        } else {
            let Some(broker) = context
                .providers
                .get(&group.pool_id)
                .map(|broker| broker.clone())
            else {
                continue;
            };
            let Ok(lease) = broker.try_acquire(Arc::clone(&context.allocation_key)) else {
                debug!(
                    provider_pool_id = %group.pool_id,
                    "media session skips a full provider pool during process recovery"
                );
                continue;
            };
            Some(lease)
        };
        match context
            .adapter
            .start_brokered_into(
                context.client.clone(),
                group.endpoint.clone(),
                group.input_format,
                staging.clone(),
            )
            .await
        {
            Ok(process) => {
                context.move_on.store(false, Ordering::Relaxed);
                diagnostics.set_active_stream(group.stream_ids.clone(), process.active_url());
                if index != current {
                    let mut active = context.active.lock().expect("process group lock");
                    active.index = index;
                    if let Some(lease) = new_lease {
                        active.lease = lease;
                    }
                    drop(active);
                    set_active_endpoint(diagnostics, &group.pool_id, &group.base_url);
                    info!(
                        provider_pool_id = %group.pool_id,
                        source_id = %diagnostics.key().source_id,
                        hls_input = matches!(group.input_format, BrokeredInputFormat::Hls(_)),
                        "media session moved the process input to an alternate provider stream"
                    );
                }
                return Some(process);
            }
            Err(_) => diagnostics.record_failure(SessionFailureKind::Http),
        }
    }
    None
}

/// Closes the ring of a process input whose recovery window ended.
fn expire_process_recovery(context: &ProcessRestartContext) {
    let diagnostics = &context.diagnostics;
    diagnostics.record_failure(SessionFailureKind::RecoveryExpired);
    diagnostics.set_state(SessionState::Failed);
    warn!(
        provider_pool_id = %diagnostics.key().provider_pool_id,
        source_id = %diagnostics.key().source_id,
        generation = diagnostics.key().generation,
        attempts = diagnostics.reconnect_attempts(),
        terminal = "recovery-expired",
        "media session reached terminal state"
    );
    context.ring.close(RingCloseReason::RecoveryExpired {
        attempts: diagnostics.reconnect_attempts(),
    });
}

fn monitor_process_input(ring: MpegTsRing, diagnostics: Arc<SessionDiagnostics>) {
    tokio::spawn(async move {
        let mut cursor = ring.subscribe_at_live_edge();
        let mut previous_first_sequence = 0_u64;
        loop {
            match cursor.next(1).await {
                Ok(RingRead::Packets { .. }) => {
                    let snapshot = ring.snapshot();
                    diagnostics.set_state(SessionState::Streaming);
                    let overwritten = snapshot
                        .first_sequence
                        .saturating_sub(previous_first_sequence);
                    diagnostics.record_write(overwritten);
                    previous_first_sequence = snapshot.first_sequence;
                }
                Ok(RingRead::Lagged { .. } | RingRead::GenerationBoundary { .. }) => {}
                Ok(RingRead::Closed {
                    reason: RingCloseReason::Shutdown,
                    ..
                })
                | Err(_) => return,
                Ok(RingRead::Closed {
                    reason: RingCloseReason::EndOfStream,
                    ..
                }) => {
                    diagnostics.record_failure(SessionFailureKind::UpstreamEnded);
                    diagnostics.set_state(SessionState::Failed);
                    return;
                }
                Ok(RingRead::Closed {
                    reason:
                        RingCloseReason::UpstreamError(_) | RingCloseReason::RecoveryExpired { .. },
                    ..
                }) => {
                    diagnostics.record_failure(SessionFailureKind::Http);
                    diagnostics.set_state(SessionState::Failed);
                    return;
                }
            }
        }
    });
}

/// Open the first provider response for a native session.
///
/// The session tries each URL in `indexes` in order. All of them belong to one
/// provider pool. It moves to the next URL only when the provider cannot be
/// reached, does not answer in time, or returns a server error. When
/// `more_pools` is true, another pool follows, so no URL here is the last URL.
async fn open_native_startup_response(
    client: &Client,
    source: &HttpTsSourceSpec,
    indexes: &[usize],
    deadline: Instant,
    more_pools: bool,
) -> Result<(Response, usize), SessionStartError> {
    let mut last_error = SessionStartError::StartupTimeout;
    for (attempt, &index) in indexes.iter().enumerate() {
        if Instant::now() >= deadline {
            break;
        }
        let endpoint = &source.endpoints[index];
        let is_last = attempt + 1 == indexes.len() && !more_pools;
        let result = tokio::time::timeout_at(
            url_attempt_deadline(deadline, source.url_attempt_timeout, is_last),
            client
                .get(endpoint.url.as_ref())
                .headers(endpoint.headers.clone())
                .send(),
        )
        .await;
        let error = match result {
            Err(_) => SessionStartError::StartupTimeout,
            Ok(Err(error)) => sanitize_reqwest_error(error),
            Ok(Ok(response)) => match response.error_for_status() {
                Ok(response) => {
                    if attempt != 0 {
                        info!(
                            url_index = index,
                            "media session opened the provider stream on an alternate URL"
                        );
                    }
                    return Ok((response, index));
                }
                Err(error) => {
                    let server_error = error.status().is_some_and(|s| s.is_server_error());
                    let error = sanitize_reqwest_error(error);
                    if !server_error {
                        return Err(error);
                    }
                    error
                }
            },
        };
        if attempt + 1 < indexes.len() {
            info!(
                failed_url_index = index,
                "media session will try an alternate provider URL"
            );
        }
        last_error = error;
    }
    Err(last_error)
}

/// Returns the deadline for one provider URL attempt.
///
/// The last URL can use all of the remaining time. Each other URL gets at most
/// `attempt_timeout`, so that a URL that does not answer cannot stop the
/// alternates.
fn url_attempt_deadline(deadline: Instant, attempt_timeout: Duration, is_last: bool) -> Instant {
    if is_last {
        deadline
    } else {
        deadline.min(Instant::now() + attempt_timeout)
    }
}

fn sanitize_reqwest_error(error: reqwest::Error) -> SessionStartError {
    SessionStartError::Http {
        message: error.without_url().to_string().into(),
    }
}

#[allow(clippy::too_many_lines)]
async fn pump_http_ts(
    response: Response,
    ring: MpegTsRing,
    lease: SlotLease,
    config: HttpPumpConfig,
) {
    let HttpPumpConfig {
        client,
        providers,
        allocation_source_id,
        allocation_generation,
        endpoints,
        diagnostics,
        recovery,
        startup_timeout,
        url_attempt_timeout,
        read_timeout,
    } = config;
    let mut resources = PumpResources {
        body: Some(Box::pin(response.bytes_stream())),
        lease,
    };
    let mut packetizer = MpegTsPacketizer::new();
    diagnostics.set_state(SessionState::Priming);
    let initial_deadline = Instant::now() + recovery.priming_timeout();
    let initial_prime = prime_body(
        resources
            .body
            .as_mut()
            .expect("initial response body exists"),
        &mut packetizer,
        initial_deadline,
    )
    .await;

    let mut current_endpoint = 0;
    let mut active_failure = match initial_prime {
        Ok(packets) => {
            if push_packets(&ring, &diagnostics, &packets).is_err() {
                SessionFailureKind::RingClosed
            } else {
                diagnostics.set_state(SessionState::Streaming);
                stream_until_failure(
                    resources
                        .body
                        .as_mut()
                        .expect("primed response body exists"),
                    &ring,
                    &diagnostics,
                    &mut packetizer,
                    read_timeout,
                )
                .await
            }
        }
        Err(failure) => failure,
    };

    loop {
        diagnostics.record_failure(active_failure);
        warn!(
            provider_pool_id = %diagnostics.key().provider_pool_id,
            source_id = %diagnostics.key().source_id,
            generation = diagnostics.key().generation,
            channel_name = diagnostics.channel_name().unwrap_or(""),
            adapter = ?diagnostics.adapter(),
            failure = ?active_failure,
            viewers = diagnostics.has_viewers(),
            "media session upstream failure"
        );
        if diagnostics.is_stopping() {
            info!(
                provider_pool_id = %diagnostics.key().provider_pool_id,
                source_id = %diagnostics.key().source_id,
                generation = diagnostics.key().generation,
                terminal = "operator-stop",
                "media session reached terminal state"
            );
            return;
        }
        if !diagnostics.has_viewers() {
            diagnostics.set_state(SessionState::Stopping);
            ring.close(RingCloseReason::Shutdown);
            info!(
                provider_pool_id = %diagnostics.key().provider_pool_id,
                source_id = %diagnostics.key().source_id,
                generation = diagnostics.key().generation,
                terminal = "viewer-drained",
                "media session reached terminal state"
            );
            return;
        }
        resources.body.take();
        let Some(recovered) = recover_session(
            RecoveryContext {
                client: &client,
                providers: &providers,
                allocation_source_id: &allocation_source_id,
                allocation_generation,
                endpoints: &endpoints,
                ring: &ring,
                diagnostics: &diagnostics,
                recovery,
                startup_timeout,
                url_attempt_timeout,
            },
            current_endpoint,
            resources.lease.pool_id(),
        )
        .await
        else {
            diagnostics.record_failure(SessionFailureKind::RecoveryExpired);
            diagnostics.set_state(SessionState::Failed);
            warn!(
                provider_pool_id = %diagnostics.key().provider_pool_id,
                source_id = %diagnostics.key().source_id,
                generation = diagnostics.key().generation,
                attempts = diagnostics.reconnect_attempts(),
                terminal = "recovery-expired",
                "media session reached terminal state"
            );
            ring.close(RingCloseReason::RecoveryExpired {
                attempts: diagnostics.reconnect_attempts(),
            });
            return;
        };

        current_endpoint = recovered.endpoint_index;
        packetizer = recovered.packetizer;
        if let Some(lease) = recovered.lease {
            resources.lease = lease;
        }
        resources.body = Some(recovered.body);
        active_failure = stream_until_failure(
            resources.body.as_mut().expect("recovered body exists"),
            &ring,
            &diagnostics,
            &mut packetizer,
            read_timeout,
        )
        .await;
    }
}

struct HttpPumpConfig {
    client: Client,
    providers: Arc<DashMap<Arc<str>, ProviderSlotBroker>>,
    allocation_source_id: Arc<str>,
    allocation_generation: u64,
    endpoints: Vec<PreparedHttpTsEndpoint>,
    diagnostics: Arc<SessionDiagnostics>,
    recovery: RecoveryPolicy,
    startup_timeout: Duration,
    url_attempt_timeout: Duration,
    read_timeout: Duration,
}

struct RecoveredStream {
    endpoint_index: usize,
    body: HttpBody,
    packetizer: MpegTsPacketizer,
    lease: Option<SlotLease>,
}

struct RecoveryContext<'a> {
    client: &'a Client,
    providers: &'a DashMap<Arc<str>, ProviderSlotBroker>,
    allocation_source_id: &'a Arc<str>,
    allocation_generation: u64,
    endpoints: &'a [PreparedHttpTsEndpoint],
    ring: &'a MpegTsRing,
    diagnostics: &'a Arc<SessionDiagnostics>,
    recovery: RecoveryPolicy,
    startup_timeout: Duration,
    url_attempt_timeout: Duration,
}

fn acquire_recovery_lease(
    providers: &DashMap<Arc<str>, ProviderSlotBroker>,
    allocation_source_id: &Arc<str>,
    allocation_generation: u64,
    endpoint: &PreparedHttpTsEndpoint,
    current_pool_id: &str,
) -> Result<Option<SlotLease>, ()> {
    if endpoint.provider_pool_id.as_ref() == current_pool_id {
        return Ok(None);
    }
    let broker = providers
        .get(&endpoint.provider_pool_id)
        .map(|broker| broker.clone())
        .ok_or(())?;
    let allocation_key: Arc<str> = format!(
        "{}\u{1f}{}\u{1f}{}",
        endpoint.provider_pool_id, allocation_source_id, allocation_generation
    )
    .into();
    broker.try_acquire(allocation_key).map(Some).map_err(|_| ())
}

#[allow(clippy::too_many_lines)]
async fn recover_session(
    context: RecoveryContext<'_>,
    previous_endpoint: usize,
    current_pool_id: &str,
) -> Option<RecoveredStream> {
    let RecoveryContext {
        client,
        providers,
        allocation_source_id,
        allocation_generation,
        endpoints,
        ring,
        diagnostics,
        recovery,
        startup_timeout,
        url_attempt_timeout,
    } = context;
    if recovery.max_window().is_zero() {
        return None;
    }

    let deadline = Instant::now() + recovery.max_window();
    let drain_snapshot = ring.snapshot();
    let mut keepalive = RecoveryKeepalive::start(
        ring.clone(),
        Arc::clone(diagnostics),
        drain_snapshot.generation,
        drain_snapshot.next_sequence,
        recovery.keepalive_interval(),
    );
    let mut attempt = 0_usize;

    while Instant::now() < deadline {
        if !diagnostics.has_viewers() {
            return None;
        }
        let failover_offset = usize::from(endpoints.len() > 1);
        let endpoint_index = (previous_endpoint + failover_offset + attempt) % endpoints.len();
        let is_failover = endpoint_index != previous_endpoint;
        debug!(
            provider_pool_id = %diagnostics.key().provider_pool_id,
            source_id = %diagnostics.key().source_id,
            generation = diagnostics.key().generation,
            channel_name = diagnostics.channel_name().unwrap_or(""),
            adapter = ?diagnostics.adapter(),
            attempt,
            endpoint_index,
            failover = is_failover,
            "media session recovery attempt"
        );
        diagnostics.set_state(if is_failover {
            SessionState::FailingOver
        } else {
            SessionState::Recovering
        });
        diagnostics.record_reconnect(is_failover);

        let endpoint = &endpoints[endpoint_index];
        let Ok(candidate_lease) = acquire_recovery_lease(
            providers,
            allocation_source_id,
            allocation_generation,
            endpoint,
            current_pool_id,
        ) else {
            debug!(
                provider_pool_id = %diagnostics.key().provider_pool_id,
                source_id = %diagnostics.key().source_id,
                generation = diagnostics.key().generation,
                adapter = ?diagnostics.adapter(),
                attempt,
                "media session recovery attempt could not acquire provider capacity"
            );
            attempt = attempt.saturating_add(1);
            sleep_until_retry(deadline, recovery.retry_delay()).await;
            continue;
        };

        let request_timeout = if endpoints.len() > 1 {
            startup_timeout.min(url_attempt_timeout)
        } else {
            startup_timeout
        };
        let request_deadline = deadline.min(Instant::now() + request_timeout);
        let response = tokio::time::timeout_at(
            request_deadline,
            client
                .get(endpoint.url.as_ref())
                .headers(endpoint.headers.clone())
                .send(),
        )
        .await;
        let Ok(response) = validate_recovery_response(response) else {
            diagnostics.record_failure(SessionFailureKind::Http);
            attempt = attempt.saturating_add(1);
            sleep_until_retry(deadline, recovery.retry_delay()).await;
            continue;
        };

        diagnostics.set_state(SessionState::Priming);
        let mut body: HttpBody = Box::pin(response.bytes_stream());
        let mut packetizer = MpegTsPacketizer::new();
        let prime_deadline = deadline.min(Instant::now() + recovery.priming_timeout());
        let primed = match prime_body(&mut body, &mut packetizer, prime_deadline).await {
            Ok(packets) => packets,
            Err(failure) => {
                diagnostics.record_failure(failure);
                attempt = attempt.saturating_add(1);
                sleep_until_retry(deadline, recovery.retry_delay()).await;
                continue;
            }
        };

        while !diagnostics.viewers_drained(drain_snapshot.generation, drain_snapshot.next_sequence)
        {
            if Instant::now() >= deadline {
                return None;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }

        // Push one null packet before the keepalive task stops. This guarantees
        // that at least one null packet reaches faulted viewers even when the
        // keepalive interval has not ticked before recovery completes.
        push_final_keepalive_null(ring, diagnostics);

        keepalive.stop().await;
        let generation = ring.start_new_generation().ok()?;
        diagnostics.set_generation(generation);
        diagnostics.set_active_stream(vec![endpoint.stream_id.clone()], Arc::default());
        if push_packets(ring, diagnostics, &primed).is_err() {
            diagnostics.record_failure(SessionFailureKind::RingClosed);
            return None;
        }
        diagnostics.set_state(SessionState::Streaming);
        return Some(RecoveredStream {
            endpoint_index,
            body,
            packetizer,
            lease: candidate_lease,
        });
    }

    None
}

fn validate_recovery_response(
    response: Result<Result<Response, reqwest::Error>, tokio::time::error::Elapsed>,
) -> Result<Response, ()> {
    response
        .map_err(|_| ())?
        .map_err(|_| ())?
        .error_for_status()
        .map_err(|_| ())
}

async fn sleep_until_retry(deadline: Instant, delay: Duration) {
    let until = deadline.min(Instant::now() + delay);
    tokio::time::sleep_until(until).await;
}

async fn prime_body(
    body: &mut HttpBody,
    packetizer: &mut MpegTsPacketizer,
    deadline: Instant,
) -> Result<Bytes, SessionFailureKind> {
    let mut tracker = PatPmtTracker::default();
    let mut retained = BytesMut::new();
    let mut first_sequence = 0_u64;
    let mut next_sequence = 0_u64;
    loop {
        let chunk = tokio::time::timeout_at(deadline, body.next())
            .await
            .map_err(|_| SessionFailureKind::ReadTimeout)?
            .ok_or(SessionFailureKind::UpstreamEnded)?
            .map_err(|_| SessionFailureKind::UpstreamRead)?;
        let packets = packetizer
            .push(&chunk)
            .map_err(|error| packetizer_failure(&error))?;
        for (packet_index, packet) in packets.chunks_exact(MPEG_TS_PACKET_SIZE).enumerate() {
            if retained.len() == MAX_PRIMING_PACKETS * MPEG_TS_PACKET_SIZE {
                retained.advance(MPEG_TS_PACKET_SIZE);
                first_sequence = first_sequence.saturating_add(1);
                if tracker
                    .candidate_start()
                    .is_some_and(|candidate| candidate < first_sequence)
                {
                    tracker.reset();
                }
            }
            retained.extend_from_slice(packet);
            if let Some(boundary) = tracker.observe(packet, next_sequence) {
                let offset_packets = boundary
                    .checked_sub(first_sequence)
                    .ok_or(SessionFailureKind::Priming)?;
                let offset = usize::try_from(offset_packets)
                    .ok()
                    .and_then(|packets| packets.checked_mul(MPEG_TS_PACKET_SIZE))
                    .filter(|offset| *offset < retained.len())
                    .ok_or(SessionFailureKind::Priming)?;
                let remaining_offset = (packet_index + 1) * MPEG_TS_PACKET_SIZE;
                retained.extend_from_slice(&packets[remaining_offset..]);
                return Ok(retained.freeze().slice(offset..));
            }
            next_sequence = next_sequence.saturating_add(1);
        }
    }
}

async fn stream_until_failure(
    body: &mut HttpBody,
    ring: &MpegTsRing,
    diagnostics: &SessionDiagnostics,
    packetizer: &mut MpegTsPacketizer,
    read_timeout: Duration,
) -> SessionFailureKind {
    loop {
        match tokio::time::timeout(read_timeout, body.next()).await {
            Ok(Some(Ok(chunk))) => match packetizer.push(&chunk) {
                Ok(packets) => {
                    if push_packets(ring, diagnostics, &packets).is_err() {
                        debug!(
                            provider_pool_id = %diagnostics.key().provider_pool_id,
                            source_id = %diagnostics.key().source_id,
                            generation = diagnostics.key().generation,
                            channel_name = diagnostics.channel_name().unwrap_or(""),
                            adapter = ?diagnostics.adapter(),
                            "media session ring closed while publishing packets"
                        );
                        return SessionFailureKind::RingClosed;
                    }
                }
                Err(error) => {
                    warn!(
                        provider_pool_id = %diagnostics.key().provider_pool_id,
                        source_id = %diagnostics.key().source_id,
                        generation = diagnostics.key().generation,
                        channel_name = diagnostics.channel_name().unwrap_or(""),
                        adapter = ?diagnostics.adapter(),
                        error = %error,
                        "media session rejected MPEG-TS input"
                    );
                    return packetizer_failure(&error);
                }
            },
            Ok(Some(Err(error))) => {
                warn!(
                    provider_pool_id = %diagnostics.key().provider_pool_id,
                    source_id = %diagnostics.key().source_id,
                    generation = diagnostics.key().generation,
                    channel_name = diagnostics.channel_name().unwrap_or(""),
                    adapter = ?diagnostics.adapter(),
                    error = %error.without_url(),
                    "media session upstream read failed"
                );
                return SessionFailureKind::UpstreamRead;
            }
            Err(_) => {
                warn!(
                    provider_pool_id = %diagnostics.key().provider_pool_id,
                    source_id = %diagnostics.key().source_id,
                    generation = diagnostics.key().generation,
                    channel_name = diagnostics.channel_name().unwrap_or(""),
                    adapter = ?diagnostics.adapter(),
                    timeout_ms = u64::try_from(read_timeout.as_millis()).unwrap_or(u64::MAX),
                    "media session upstream read timed out"
                );
                return SessionFailureKind::ReadTimeout;
            }
            Ok(None) => {
                return if packetizer.pending_bytes() == 0 {
                    SessionFailureKind::UpstreamEnded
                } else {
                    warn!(
                        provider_pool_id = %diagnostics.key().provider_pool_id,
                        source_id = %diagnostics.key().source_id,
                        generation = diagnostics.key().generation,
                        channel_name = diagnostics.channel_name().unwrap_or(""),
                        adapter = ?diagnostics.adapter(),
                        pending_bytes = packetizer.pending_bytes(),
                        "media session upstream ended with an incomplete MPEG-TS packet"
                    );
                    SessionFailureKind::IncompleteTail
                };
            }
        }
    }
}

fn push_packets(
    ring: &MpegTsRing,
    diagnostics: &SessionDiagnostics,
    packets: &[u8],
) -> Result<(), RingWriteError> {
    if packets.is_empty() {
        return Ok(());
    }
    let outcome = ring.push(packets)?;
    diagnostics.record_write(outcome.packets_overwritten);
    Ok(())
}

const fn packetizer_failure(error: &PacketizerError) -> SessionFailureKind {
    match error {
        PacketizerError::InvalidSyncByte { .. } => SessionFailureKind::InvalidSync,
        PacketizerError::IncompleteTail { .. } => SessionFailureKind::IncompleteTail,
    }
}

struct RecoveryKeepalive {
    task: Option<tokio::task::JoinHandle<()>>,
}

impl RecoveryKeepalive {
    fn start(
        ring: MpegTsRing,
        diagnostics: Arc<SessionDiagnostics>,
        generation: u64,
        drain_target: u64,
        interval: Duration,
    ) -> Self {
        let task = tokio::spawn(async move {
            let mut ticker = tokio::time::interval(interval);
            ticker.set_missed_tick_behavior(MissedTickBehavior::Skip);
            ticker.tick().await;
            let mut continuity = 0_u8;
            loop {
                ticker.tick().await;
                if diagnostics.viewers_drained(generation, drain_target) {
                    let packet = null_packet(continuity);
                    continuity = (continuity + 1) & 0x0f;
                    let Ok(outcome) = ring.push(&packet) else {
                        return;
                    };
                    diagnostics.record_write(outcome.packets_overwritten);
                }
            }
        });
        Self { task: Some(task) }
    }

    async fn stop(&mut self) {
        if let Some(task) = self.task.take() {
            task.abort();
            let _ = task.await;
        }
    }
}

impl Drop for RecoveryKeepalive {
    fn drop(&mut self) {
        if let Some(task) = &self.task {
            task.abort();
        }
    }
}

fn null_packet(continuity_counter: u8) -> [u8; MPEG_TS_PACKET_SIZE] {
    let mut packet = [0xff; MPEG_TS_PACKET_SIZE];
    packet[0] = 0x47;
    packet[1] = 0x1f;
    packet[2] = 0xff;
    packet[3] = 0x10 | (continuity_counter & 0x0f);
    packet
}

/// Pushes one null packet so faulted viewers receive a keepalive before the
/// recovery keepalive task stops.
fn push_final_keepalive_null(ring: &MpegTsRing, diagnostics: &SessionDiagnostics) {
    let packet = null_packet(0);
    if ring.push(&packet).is_ok() {
        diagnostics.record_write(0);
    }
}

/// One viewer's independent cursor and strong reference to a shared session.
pub struct ViewerHandle {
    session: Arc<HttpTsSession>,
    cursor: crate::RingCursor,
    registration: ViewerRegistration,
    /// The session failure count when this viewer attached.
    failures_at_attach: u64,
}

impl fmt::Debug for ViewerHandle {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ViewerHandle")
            .field("key", &self.session.key)
            .field("lease_id", &self.session.lease_id)
            .field("cursor", &self.cursor)
            .finish_non_exhaustive()
    }
}

impl ViewerHandle {
    fn new(session: Arc<HttpTsSession>) -> Self {
        let cursor = if session.viewer_delay.is_zero() {
            session.ring.subscribe()
        } else {
            session.ring.subscribe_with_delay(session.viewer_delay)
        };
        let registration = session
            .diagnostics
            .register_viewer(cursor.generation(), cursor.next_sequence());
        let failures_at_attach = session.diagnostics.failure_count();
        Self {
            session,
            cursor,
            registration,
            failures_at_attach,
        }
    }

    /// Adds another independently positioned viewer to this shared session.
    #[must_use]
    pub fn fork(&self) -> Self {
        Self::new(Arc::clone(&self.session))
    }

    /// Opens an independent read cursor on the shared ring without registering
    /// a viewer. The cursor does not keep the session alive. Passive sampling
    /// uses it and opens no provider connection.
    pub fn passive_cursor(&self) -> crate::RingCursor {
        self.session.ring.subscribe()
    }

    /// Reads the session's measured rates without keeping the session or its
    /// ring alive.
    pub fn rate_reader(&self) -> crate::RingRateReader {
        self.session.ring.rate_reader()
    }

    /// Reads the ID of the active source stream without keeping the session
    /// alive.
    pub fn active_stream(&self) -> crate::ActiveStreamReader {
        crate::ActiveStreamReader::new(Arc::clone(&self.session.diagnostics))
    }

    pub fn session_key(&self) -> &HttpTsSessionKey {
        &self.session.key
    }

    pub fn lease_id(&self) -> u64 {
        self.session.lease_id
    }

    pub fn input_adapter(&self) -> SessionInputAdapter {
        self.session.input.adapter()
    }

    pub fn ring_snapshot(&self) -> crate::RingSnapshot {
        self.session.ring.snapshot()
    }

    pub fn session_snapshot(&self) -> HttpTsSessionSnapshot {
        self.session.snapshot()
    }

    /// Returns the buffer state at the position of this viewer. The slate
    /// path uses it to decide when live output can start.
    pub fn startup_status(&self) -> crate::slate::ViewerStartupStatus {
        let snapshot = self.session.ring.snapshot();
        let generation = self.cursor.generation();
        let position = self.cursor.next_sequence();
        let buffered = snapshot.generation != generation || snapshot.next_sequence > position;
        let lead = self
            .session
            .ring
            .lead_millis(generation, position)
            .map(std::time::Duration::from_millis);
        // Read the failure count after the ring snapshot. After a provider
        // failure the session records the failure and then writes null
        // keepalive packets. A keepalive packet in the snapshot above therefore
        // always comes with a failure count that this read sees.
        let failed = self.session.diagnostics.failure_count() > self.failures_at_attach;
        crate::slate::ViewerStartupStatus {
            buffered,
            lead,
            closed: snapshot.closed.is_some(),
            failed,
        }
    }

    /// Converts this viewer into a `Send + 'static` byte stream accepted by
    /// `axum::body::Body::from_stream`.
    pub fn into_byte_stream(self) -> ViewerByteStream {
        let Self {
            session,
            mut cursor,
            registration,
            ..
        } = self;
        let max_packets = session.viewer_batch_packets.get();
        let mut pacer = (!session.viewer_delay.is_zero()).then(crate::pacing::Pacer::new);
        let inner = Box::pin(async_stream::try_stream! {
            // Holding the session here makes stream drop equivalent to viewer
            // drop. The final stream drop cancels the HTTP request.
            let session_guard = session;
            loop {
                let event = if let Some(pacer) = pacer.as_mut() {
                    if let Some(event) = cursor.try_next(max_packets)? {
                        event
                    } else {
                        // The viewer caught the write head. Restart the clock
                        // reference so a later burst plays at real time.
                        pacer.reset();
                        cursor.next(max_packets).await?
                    }
                } else {
                    cursor.next(max_packets).await?
                };
                match event {
                    RingRead::Packets {
                        generation, first_sequence, bytes
                    } => {
                        if let Some(pacer) = pacer.as_mut()
                            && near_overrun(&session_guard.ring, generation, first_sequence)
                        {
                            // The viewer is close to being overwritten. Send
                            // at once, faster than real time, until it is back
                            // inside the safe part of the ring. A short speed-up
                            // is invisible to a buffering player; a lag skip
                            // corrupts the stream.
                            pacer.reset();
                        } else if let Some(pacer) = pacer.as_mut() {
                            let hold = pacer.hold(
                                crate::pacing::BatchPosition {
                                    sequence: first_sequence,
                                    ticks: session_guard.ring.ticks_at(generation, first_sequence),
                                    byte_rate_bps: session_guard.ring.byte_rate_bps(),
                                },
                                tokio::time::Instant::now(),
                            );
                            if !hold.is_zero() {
                                tokio::time::sleep(hold).await;
                            }
                        }
                        registration.update(generation, cursor.next_sequence());
                        yield bytes;
                    }
                    RingRead::Lagged { .. } => {
                        // The cursor already moved forward to the next safe
                        // PAT/PMT boundary. Skip the lost media and keep the
                        // HTTP body open: a live viewer prefers a short gap
                        // to a disconnect, and a provider startup burst can
                        // briefly outrun any downstream reader.
                        session_guard.diagnostics.record_lag();
                        if let Some(pacer) = pacer.as_mut() {
                            pacer.reset();
                        }
                        registration.update(cursor.generation(), cursor.next_sequence());
                    }
                    RingRead::GenerationBoundary {
                        generation,
                        ..
                    } => {
                        // The supervisor primes each new generation to a PAT
                        // boundary before rotating the ring. Keep the HTTP body
                        // open and resume on the next packet event.
                        if let Some(pacer) = pacer.as_mut() {
                            pacer.reset();
                        }
                        registration.update(generation, cursor.next_sequence());
                    }
                    RingRead::Closed {
                        reason: RingCloseReason::EndOfStream | RingCloseReason::Shutdown,
                        ..
                    } => break,
                    RingRead::Closed {
                        reason: RingCloseReason::UpstreamError(message),
                        ..
                    } => Err(ViewerStreamError::Upstream { message })?,
                    RingRead::Closed {
                        reason: RingCloseReason::RecoveryExpired { attempts },
                        ..
                    } => Err(ViewerStreamError::RecoveryExpired { attempts })?,
                }
            }
        });
        ViewerByteStream { inner }
    }
}

#[derive(Clone, Debug, Error, Eq, PartialEq)]
pub enum ViewerStreamError {
    #[error(transparent)]
    Ring(#[from] RingReadError),
    #[error("viewer fell behind the live buffer by {skipped_packets} MPEG-TS packets")]
    Lagged { skipped_packets: u64 },
    #[error("stream generation changed from {previous_generation} to {generation}")]
    GenerationChanged {
        previous_generation: u64,
        generation: u64,
    },
    #[error("upstream stream failed: {message}")]
    Upstream { message: Arc<str> },
    #[error("upstream recovery expired after {attempts} coordinated attempts")]
    RecoveryExpired { attempts: u64 },
}

/// Type-erased MPEG-TS byte stream suitable for HTTP response bodies.
pub struct ViewerByteStream {
    inner: Pin<Box<dyn Stream<Item = Result<Bytes, ViewerStreamError>> + Send + 'static>>,
}

impl fmt::Debug for ViewerByteStream {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ViewerByteStream")
            .finish_non_exhaustive()
    }
}

impl Stream for ViewerByteStream {
    type Item = Result<Bytes, ViewerStreamError>;

    fn poll_next(mut self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        self.inner.as_mut().poll_next(context)
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use crate::psi::test_support::{TEST_PMT_PID, TEST_VIDEO_PID, pat_packet, pmt_packet};

    use super::*;

    /// Builds a source that uses the native HTTP adapter. The default
    /// `Auto` policy selects `FFmpeg`, so tests of the native path must set
    /// the policy explicitly.
    fn native_ts_source(
        key: HttpTsSessionKey,
        url: impl Into<Arc<str>>,
        ring: MpegTsRingConfig,
    ) -> HttpTsSourceSpec {
        let mut source = HttpTsSourceSpec::new(key, url, ring);
        source.set_adapter_policy(InputAdapterPolicy::NativeTs);
        source
    }

    fn packet(id: u32) -> [u8; MPEG_TS_PACKET_SIZE] {
        match id % 3 {
            0 => pat_packet(),
            1 => pmt_packet(),
            _ => labelled_packet(id, TEST_VIDEO_PID),
        }
    }

    fn labelled_packet(label: u32, pid: u16) -> [u8; MPEG_TS_PACKET_SIZE] {
        let mut packet = [0xff; MPEG_TS_PACKET_SIZE];
        packet[0] = 0x47;
        packet[1] = u8::try_from((pid >> 8) & 0x1f).unwrap();
        packet[2] = u8::try_from(pid & 0xff).unwrap();
        packet[3] = 0x10;
        packet[4..8].copy_from_slice(&label.to_be_bytes());
        packet
    }

    fn labelled_generation(base: u32) -> Bytes {
        Bytes::from(
            [
                pat_packet(),
                pmt_packet(),
                labelled_packet(base, TEST_VIDEO_PID),
            ]
            .into_iter()
            .flatten()
            .collect::<Vec<_>>(),
        )
    }

    fn packet_pid(packet: &[u8]) -> u16 {
        (u16::from(packet[1] & 0x1f) << 8) | u16::from(packet[2])
    }

    fn packet_label(packet: &[u8]) -> u32 {
        u32::from_be_bytes(packet[4..8].try_into().unwrap())
    }

    fn media_labels(bytes: &[u8]) -> Vec<u32> {
        bytes
            .chunks_exact(MPEG_TS_PACKET_SIZE)
            .filter(|packet| packet_pid(packet) == TEST_VIDEO_PID)
            .map(packet_label)
            .collect()
    }

    #[test]
    fn quick_exit_restart_delay_doubles_to_the_limit() {
        let delays: Vec<u64> = (0..7)
            .map(|exits| quick_exit_restart_delay(exits).as_secs())
            .collect();
        assert_eq!(delays, [0, 1, 2, 4, 8, 8, 8]);
        assert_eq!(
            quick_exit_restart_delay(u32::MAX),
            PROCESS_QUICK_EXIT_DELAY_MAX
        );
    }
    #[test]
    fn packetizer_aligns_arbitrary_http_chunks() {
        let expected: Vec<u8> = (0..8_u32).flat_map(packet).collect();
        let chunk_sizes = [1, 2, 184, 3, 377, 11, 509, 99, 1_000];
        let mut input = expected.as_slice();
        let mut packetizer = MpegTsPacketizer::new();
        let mut actual = Vec::new();

        for size in chunk_sizes.into_iter().cycle() {
            if input.is_empty() {
                break;
            }
            let size = size.min(input.len());
            let completed = packetizer.push(&input[..size]).unwrap();
            assert_eq!(completed.len() % MPEG_TS_PACKET_SIZE, 0);
            actual.extend_from_slice(&completed);
            input = &input[size..];
        }

        packetizer.finish().unwrap();
        assert_eq!(actual, expected);
    }

    #[test]
    fn packetizer_reports_incomplete_tail_and_bad_sync() {
        let mut incomplete = MpegTsPacketizer::new();
        incomplete.push(&packet(1)[..17]).unwrap();
        assert_eq!(
            incomplete.finish(),
            Err(PacketizerError::IncompleteTail { bytes: 17 })
        );

        let mut bad = packet(1);
        bad[0] = 0;
        assert_eq!(
            MpegTsPacketizer::new().push(&bad),
            Err(PacketizerError::InvalidSyncByte {
                packet_index: 0,
                actual: 0
            })
        );
    }

    #[test]
    fn source_debug_redacts_url_and_header_values() {
        let mut source = HttpTsSourceSpec::new(
            HttpTsSessionKey::new("provider", "source", 1),
            "http://user:password@example.test/live?token=secret",
            MpegTsRingConfig::new(8, 2).unwrap(),
        );
        source.headers_mut().insert(
            reqwest::header::AUTHORIZATION,
            reqwest::header::HeaderValue::from_static("Bearer secret"),
        );

        let debug = format!("{source:?}");
        assert!(!debug.contains("password"));
        assert!(!debug.contains("token"));
        assert!(!debug.contains("Bearer"));
        assert!(!debug.contains("secret"));
        assert!(debug.contains("authorization"));

        assert_eq!(source.key().source_id.as_ref(), "source");
        source.set_startup_timeout(Duration::from_millis(50));
        source.set_viewer_batch_packets(NonZeroUsize::new(7).unwrap());
        let mut alternate = HttpTsEndpoint::new("http://alternate.test/live?key=hidden");
        alternate.headers_mut().insert(
            reqwest::header::COOKIE,
            reqwest::header::HeaderValue::from_static("session=hidden"),
        );
        source.add_alternate(alternate);
        let cloned = source.clone();
        assert_eq!(source, cloned);
        assert_ne!(
            source,
            HttpTsSourceSpec::new(
                HttpTsSessionKey::new("provider", "different", 1),
                "http://example.test/live",
                MpegTsRingConfig::new(8, 2).unwrap(),
            )
        );
        let debug = format!("{source:?}");
        assert!(debug.contains("alternate_count"));
        assert!(!debug.contains("hidden"));
    }

    #[test]
    fn adapter_policy_selects_typed_direct_input_without_hls() {
        assert_eq!(
            InputAdapterPolicy::Auto.selected_adapter(),
            SessionInputAdapter::Ffmpeg
        );
        assert_eq!(
            InputAdapterPolicy::NativeTs.selected_adapter(),
            SessionInputAdapter::NativeTs
        );
        assert_eq!(
            InputAdapterPolicy::Ffmpeg.selected_adapter(),
            SessionInputAdapter::Ffmpeg
        );
        assert_eq!(
            InputAdapterPolicy::Vlc.selected_adapter(),
            SessionInputAdapter::Vlc
        );

        let mut source = HttpTsSourceSpec::new(
            HttpTsSessionKey::new("provider", "source", 1),
            "http://provider.test/live.ts",
            MpegTsRingConfig::new(8, 0).unwrap(),
        );
        assert_eq!(source.adapter_policy(), InputAdapterPolicy::Auto);
        source.set_adapter_policy(InputAdapterPolicy::Vlc);
        assert_eq!(source.adapter_policy(), InputAdapterPolicy::Vlc);
        assert!(format!("{source:?}").contains("adapter_policy"));
    }

    #[cfg(unix)]
    fn fixed_adapter_fixture() -> Vec<u8> {
        let output = std::process::Command::new("ffmpeg")
            .args([
                "-hide_banner",
                "-loglevel",
                "error",
                "-f",
                "lavfi",
                "-i",
                "testsrc2=size=32x32:rate=10",
                "-f",
                "lavfi",
                "-i",
                "sine=frequency=1000:sample_rate=48000",
                "-t",
                "1",
                "-c:v",
                "mpeg2video",
                "-c:a",
                "mp2",
                "-f",
                "mpegts",
                "pipe:1",
            ])
            .output()
            .expect("the fixed FFmpeg test fixture must start");
        assert!(output.status.success(), "the fixed fixture must be valid");
        output.stdout
    }

    #[cfg(unix)]
    #[allow(clippy::too_many_lines)]
    async fn fixed_adapter_shares_one_process_and_stops(
        policy: InputAdapterPolicy,
        expected_adapter: SessionInputAdapter,
        upstream_is_live: bool,
    ) {
        use std::{convert::Infallible, sync::Arc};

        use axum::{
            Router,
            body::Body,
            extract::State,
            http::{HeaderMap, HeaderValue, header},
            response::Response,
            routing::get,
        };
        use tokio::{net::TcpListener, time::timeout};

        #[derive(Clone)]
        struct UpstreamState {
            requests: Arc<AtomicUsize>,
            disconnects: Arc<AtomicUsize>,
            fixture: Arc<Vec<u8>>,
            live: bool,
        }

        struct DisconnectGuard(Arc<AtomicUsize>);

        impl Drop for DisconnectGuard {
            fn drop(&mut self) {
                self.0.fetch_add(1, Ordering::SeqCst);
            }
        }

        async fn upstream(State(state): State<UpstreamState>, headers: HeaderMap) -> Response {
            assert_eq!(
                headers.get(header::AUTHORIZATION),
                Some(&reqwest::header::HeaderValue::from_static(
                    "Bearer provider-secret"
                ))
            );
            state.requests.fetch_add(1, Ordering::SeqCst);
            let stream = async_stream::stream! {
                let _guard = DisconnectGuard(Arc::clone(&state.disconnects));
                loop {
                    yield Ok::<_, Infallible>(Bytes::copy_from_slice(&state.fixture));
                    if !state.live {
                        return;
                    }
                    tokio::time::sleep(Duration::from_millis(2)).await;
                }
            };
            let mut response = Response::new(Body::from_stream(stream));
            response
                .headers_mut()
                .insert(header::CONTENT_TYPE, HeaderValue::from_static("video/mp2t"));
            response
        }

        let state = UpstreamState {
            requests: Arc::new(AtomicUsize::new(0)),
            disconnects: Arc::new(AtomicUsize::new(0)),
            fixture: Arc::new(fixed_adapter_fixture()),
            live: upstream_is_live,
        };
        let listener = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
            .await
            .unwrap();
        let address = listener.local_addr().unwrap();
        let server_state = state.clone();
        let server = tokio::spawn(async move {
            axum::serve(
                listener,
                Router::new()
                    .route("/live.ts", get(upstream))
                    .with_state(server_state),
            )
            .await
            .unwrap();
        });

        let manager = HttpTsSessionManager::new(Client::new());
        manager.configure_provider(ProviderSpec::new("provider", 1));
        let mut source = HttpTsSourceSpec::new(
            HttpTsSessionKey::new("provider", "channel", 1),
            format!("http://{address}/live.ts?username=provider-user&password=provider-password"),
            MpegTsRingConfig::new(8, 0).unwrap(),
        );
        source.set_adapter_policy(policy);
        source.headers_mut().insert(
            header::AUTHORIZATION,
            reqwest::header::HeaderValue::from_static("Bearer provider-secret"),
        );
        let first = manager.open(source.clone()).await.unwrap();
        let second = manager.open(source).await.unwrap();

        assert_eq!(first.lease_id(), second.lease_id());
        assert_eq!(first.input_adapter(), expected_adapter);
        assert_eq!(second.input_adapter(), expected_adapter);
        let diagnostics = manager.list_adapter_diagnostics();
        assert_eq!(diagnostics.len(), 1);
        assert_eq!(diagnostics[0].adapter, expected_adapter);
        assert!(diagnostics[0].process_id.is_some());
        let diagnostic_debug = format!("{diagnostics:?}");
        for secret in ["provider-user", "provider-password", "provider-secret"] {
            assert!(!diagnostic_debug.contains(secret));
        }

        timeout(Duration::from_secs(5), async {
            loop {
                let ring = first.ring_snapshot();
                if ring.first_sequence > 0
                    && (!upstream_is_live
                        || (ring.closed.is_none()
                            && first.session_snapshot().state == SessionState::Streaming))
                {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap_or_else(|_| {
            panic!(
                "the fixed adapter must wrap its bounded ring without exit; requests={}, diagnostics={:?}, ring={:?}",
                state.requests.load(Ordering::SeqCst),
                manager.list_adapter_diagnostics(),
                first.ring_snapshot(),
            )
        });
        if upstream_is_live {
            assert_eq!(state.requests.load(Ordering::SeqCst), 1);
        } else {
            // VLC runs with `--repeat`, so it can open a finite upstream again
            // after the end of the first response. The process is still shared.
            assert!(state.requests.load(Ordering::SeqCst) >= 1);
        }
        if upstream_is_live {
            assert_eq!(
                manager
                    .provider_snapshot("provider")
                    .unwrap()
                    .active_sessions,
                1
            );
        }

        drop(first);
        if upstream_is_live {
            assert_eq!(
                manager
                    .provider_snapshot("provider")
                    .unwrap()
                    .active_sessions,
                1
            );
        }
        drop(second);
        timeout(Duration::from_secs(2), async {
            loop {
                let requests = state.requests.load(Ordering::SeqCst);
                if state.disconnects.load(Ordering::SeqCst) == requests
                    && manager
                        .provider_snapshot("provider")
                        .unwrap()
                        .active_sessions
                        == 0
                {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("the final viewer must stop the fixed adapter within two seconds");

        server.abort();
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn ffmpeg_policy_shares_one_process_wraps_and_stops() {
        fixed_adapter_shares_one_process_and_stops(
            InputAdapterPolicy::Ffmpeg,
            SessionInputAdapter::Ffmpeg,
            true,
        )
        .await;
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn vlc_policy_shares_one_process_and_remuxes() {
        fixed_adapter_shares_one_process_and_stops(
            InputAdapterPolicy::Vlc,
            SessionInputAdapter::Vlc,
            false,
        )
        .await;
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    #[allow(clippy::too_many_lines)]
    async fn explicit_hls_ffmpeg_policy_shares_one_process_and_nested_resources() {
        use std::{
            collections::HashMap,
            sync::{Arc, Mutex},
        };

        use axum::{
            Router,
            body::Body,
            extract::{Path, State},
            http::{HeaderMap, HeaderValue, header},
            response::Response,
            routing::get,
        };
        use tokio::time::timeout;

        #[derive(Clone)]
        struct UpstreamState {
            requests: Arc<Mutex<HashMap<String, usize>>>,
            fixture: Arc<Vec<u8>>,
        }

        async fn upstream(
            State(state): State<UpstreamState>,
            Path(path): Path<String>,
            headers: HeaderMap,
        ) -> Response {
            assert_eq!(
                headers.get(header::AUTHORIZATION),
                Some(&HeaderValue::from_static("Bearer provider-secret"))
            );
            *state
                .requests
                .lock()
                .unwrap()
                .entry(path.clone())
                .or_default() += 1;
            let body = match path.as_str() {
                "master.m3u8" => "#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-STREAM-INF:BANDWIDTH=1\nnested/child.m3u8\n".as_bytes().to_vec(),
                "nested/child.m3u8" => "#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-TARGETDURATION:1\n#EXT-X-MEDIA-SEQUENCE:0\n#EXTINF:1,Segment\nsegment.ts\n#EXT-X-ENDLIST\n".as_bytes().to_vec(),
                "nested/segment.ts" => state.fixture.as_ref().clone(),
                _ => Vec::new(),
            };
            let mut response = Response::new(Body::from(body));
            if std::path::Path::new(&path)
                .extension()
                .is_some_and(|extension| extension.eq_ignore_ascii_case("m3u8"))
            {
                response.headers_mut().insert(
                    header::CONTENT_TYPE,
                    HeaderValue::from_static("application/vnd.apple.mpegurl"),
                );
            }
            response
        }

        let state = UpstreamState {
            requests: Arc::new(Mutex::new(HashMap::new())),
            fixture: Arc::new(fixed_adapter_fixture()),
        };
        let listener = tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
            .await
            .unwrap();
        let address = listener.local_addr().unwrap();
        let server_state = state.clone();
        let server = tokio::spawn(async move {
            axum::serve(
                listener,
                Router::new()
                    .route("/{*path}", get(upstream))
                    .with_state(server_state),
            )
            .await
            .unwrap();
        });

        let manager = HttpTsSessionManager::new(Client::new());
        manager.configure_provider(ProviderSpec::new("provider", 1));
        let mut source = HttpTsSourceSpec::new(
            HttpTsSessionKey::new("provider", "hls-channel", 1),
            format!(
                "http://{address}/master.m3u8?username=provider-user&password=provider-password"
            ),
            MpegTsRingConfig::new(8, 0).unwrap(),
        );
        source.set_adapter_policy(InputAdapterPolicy::Ffmpeg);
        source
            .set_process_input_format(BrokeredInputFormat::Hls(crate::HlsBrokerConfig::default()));
        source.headers_mut().insert(
            header::AUTHORIZATION,
            HeaderValue::from_static("Bearer provider-secret"),
        );
        let source_debug = format!("{source:?}");
        let first = manager.open(source.clone()).await.unwrap();
        let second = manager.open(source).await.unwrap();
        assert_eq!(first.lease_id(), second.lease_id());
        assert_eq!(first.input_adapter(), SessionInputAdapter::Ffmpeg);
        assert_eq!(manager.list_adapter_diagnostics().len(), 1);
        timeout(Duration::from_secs(5), async {
            loop {
                if first.ring_snapshot().next_sequence > 0 {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap_or_else(|_| {
            panic!(
                "FFmpeg must read the explicit loopback HLS manifest; requests={:?}, ring={:?}",
                state.requests.lock().unwrap(),
                first.ring_snapshot(),
            )
        });
        let diagnostics = format!("{:?} {source_debug}", manager.list_adapter_diagnostics());
        for secret in ["provider-user", "provider-password", "provider-secret"] {
            assert!(!diagnostics.contains(secret));
        }
        {
            let requests = state.requests.lock().unwrap();
            assert_eq!(requests.get("master.m3u8"), Some(&1));
            assert_eq!(requests.get("nested/child.m3u8"), Some(&1));
            assert_eq!(requests.get("nested/segment.ts"), Some(&1));
        }
        drop(first);
        drop(second);
        timeout(Duration::from_secs(2), async {
            loop {
                if manager
                    .provider_snapshot("provider")
                    .unwrap()
                    .active_sessions
                    == 0
                {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("final HLS viewer cleanup must release the process slot");
        server.abort();
    }

    #[tokio::test]
    #[allow(clippy::too_many_lines)]
    async fn manager_value_api_and_private_pump_edges_are_covered() {
        use futures_util::stream;

        let manager = HttpTsSessionManager::new(Client::new());
        assert!(format!("{manager:?}").contains("provider_count"));
        assert!(manager.list_snapshots().is_empty());
        assert!(manager.provider_snapshot("missing").is_none());
        manager.configure_provider(ProviderSpec::new("provider", 1));
        manager.configure_provider(ProviderSpec::new("provider", 2));
        assert_eq!(manager.provider_snapshot("provider").unwrap().capacity, 2);
        let reservation = manager
            .reserve_provider_slot("reservation-pool", 1, "worker-probe")
            .expect("configured provider accepts a reservation");
        assert_eq!(
            manager
                .provider_snapshot("reservation-pool")
                .unwrap()
                .active_sessions,
            1
        );
        drop(reservation);

        let source = HttpTsSourceSpec::new(
            HttpTsSessionKey::new("unknown", "source", 1),
            "http://127.0.0.1:1/secret?token=never-requested",
            MpegTsRingConfig::new(2, 0).unwrap(),
        );
        assert!(matches!(
            manager.open(source).await,
            Err(SessionStartError::UnknownProvider { pool_id }) if pool_id.as_ref() == "unknown"
        ));

        let diagnostics =
            SessionDiagnostics::new(HttpTsSessionKey::new("provider", "unit", 1), None);
        let ring = MpegTsRing::new(MpegTsRingConfig::new(4, 0).unwrap());

        let mut empty: HttpBody = Box::pin(stream::empty());
        assert_eq!(
            prime_body(
                &mut empty,
                &mut MpegTsPacketizer::new(),
                Instant::now() + Duration::from_millis(20),
            )
            .await,
            Err(SessionFailureKind::UpstreamEnded)
        );

        let mut invalid: HttpBody = Box::pin(stream::iter([Ok::<_, reqwest::Error>(Bytes::from(
            vec![0_u8; MPEG_TS_PACKET_SIZE],
        ))]));
        assert_eq!(
            prime_body(
                &mut invalid,
                &mut MpegTsPacketizer::new(),
                Instant::now() + Duration::from_millis(20),
            )
            .await,
            Err(SessionFailureKind::InvalidSync)
        );

        let mut no_pat: HttpBody = Box::pin(stream::iter([Ok::<_, reqwest::Error>(Bytes::from(
            labelled_packet(1, 0x100).to_vec(),
        ))]));
        assert_eq!(
            prime_body(
                &mut no_pat,
                &mut MpegTsPacketizer::new(),
                Instant::now() + Duration::from_millis(20),
            )
            .await,
            Err(SessionFailureKind::UpstreamEnded)
        );

        let mut pat_without_pmt: HttpBody = Box::pin(
            stream::iter([Ok::<_, reqwest::Error>(Bytes::copy_from_slice(
                &pat_packet(),
            ))])
            .chain(stream::pending()),
        );
        assert_eq!(
            prime_body(
                &mut pat_without_pmt,
                &mut MpegTsPacketizer::new(),
                Instant::now() + Duration::from_millis(2),
            )
            .await,
            Err(SessionFailureKind::ReadTimeout)
        );

        let prefixed = [
            labelled_packet(99, TEST_VIDEO_PID).to_vec(),
            pat_packet().to_vec(),
            pmt_packet().to_vec(),
            labelled_packet(100, TEST_VIDEO_PID).to_vec(),
        ]
        .concat();
        let mut valid_psi: HttpBody = Box::pin(stream::iter([Ok::<_, reqwest::Error>(
            Bytes::from(prefixed),
        )]));
        let primed = prime_body(
            &mut valid_psi,
            &mut MpegTsPacketizer::new(),
            Instant::now() + Duration::from_millis(20),
        )
        .await
        .unwrap();
        assert_eq!(&primed[..MPEG_TS_PACKET_SIZE], &pat_packet());
        assert_eq!(media_labels(&primed), [100]);

        let mut pending: HttpBody = Box::pin(stream::pending());
        assert_eq!(
            prime_body(
                &mut pending,
                &mut MpegTsPacketizer::new(),
                Instant::now() + Duration::from_millis(1),
            )
            .await,
            Err(SessionFailureKind::ReadTimeout)
        );

        let mut incomplete: HttpBody = Box::pin(stream::iter([Ok::<_, reqwest::Error>(
            Bytes::from_static(&[0x47]),
        )]));
        assert_eq!(
            stream_until_failure(
                &mut incomplete,
                &ring,
                &diagnostics,
                &mut MpegTsPacketizer::new(),
                Duration::from_secs(1),
            )
            .await,
            SessionFailureKind::IncompleteTail
        );

        let closed = MpegTsRing::new(MpegTsRingConfig::new(2, 0).unwrap());
        closed.close(RingCloseReason::Shutdown);
        let mut valid: HttpBody = Box::pin(stream::iter([Ok::<_, reqwest::Error>(
            labelled_generation(1),
        )]));
        assert_eq!(
            stream_until_failure(
                &mut valid,
                &closed,
                &diagnostics,
                &mut MpegTsPacketizer::new(),
                Duration::from_secs(1),
            )
            .await,
            SessionFailureKind::RingClosed
        );
        assert_eq!(push_packets(&ring, &diagnostics, &[]), Ok(()));

        assert!(
            recover_session(
                RecoveryContext {
                    client: &Client::new(),
                    providers: &DashMap::new(),
                    allocation_source_id: &Arc::from("source"),
                    allocation_generation: 1,
                    endpoints: &[],
                    ring: &ring,
                    diagnostics: &diagnostics,
                    recovery: RecoveryPolicy::disabled(),
                    startup_timeout: Duration::from_millis(10),
                    url_attempt_timeout: Duration::from_millis(10),
                },
                0,
                "provider",
            )
            .await
            .is_none()
        );
    }

    #[tokio::test]
    async fn recovery_stops_before_endpoint_selection_when_all_viewers_leave() {
        let client = Client::new();
        let providers = DashMap::new();
        let source_id: Arc<str> = "source".into();
        let diagnostics =
            SessionDiagnostics::new(HttpTsSessionKey::new("provider", "source", 1), None);
        let ring = MpegTsRing::new(MpegTsRingConfig::new(2, 0).unwrap());
        let result = recover_session(
            RecoveryContext {
                client: &client,
                providers: &providers,
                allocation_source_id: &source_id,
                allocation_generation: 1,
                endpoints: &[],
                ring: &ring,
                diagnostics: &diagnostics,
                recovery: RecoveryPolicy::default(),
                startup_timeout: Duration::from_millis(10),
                url_attempt_timeout: Duration::from_millis(10),
            },
            0,
            "provider",
        )
        .await;
        assert!(result.is_none());
    }

    #[tokio::test]
    async fn pump_stops_and_closes_ring_when_initial_upstream_fails_without_viewers() {
        use tokio::net::TcpListener;

        let listener = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
            .await
            .unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut request = [0_u8; 256];
            let _ = tokio::io::AsyncReadExt::read(&mut socket, &mut request).await;
            tokio::io::AsyncWriteExt::write_all(
                &mut socket,
                b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n",
            )
            .await
            .unwrap();
        });

        let client = Client::new();
        let response = client
            .get(format!("http://{address}/empty.ts"))
            .send()
            .await
            .unwrap();
        let broker = ProviderSlotBroker::new("provider", 1);
        let lease = broker.try_acquire("source").unwrap();
        let ring = MpegTsRing::new(MpegTsRingConfig::new(2, 0).unwrap());
        let diagnostics =
            SessionDiagnostics::new(HttpTsSessionKey::new("provider", "source", 1), None);
        let config = HttpPumpConfig {
            client: client.clone(),
            providers: Arc::new(DashMap::new()),
            allocation_source_id: Arc::from("source"),
            allocation_generation: 1,
            endpoints: Vec::new(),
            diagnostics: Arc::clone(&diagnostics),
            recovery: RecoveryPolicy::disabled(),
            startup_timeout: Duration::from_millis(10),
            url_attempt_timeout: Duration::from_millis(10),
            read_timeout: Duration::from_millis(10),
        };

        pump_http_ts(response, ring.clone(), lease, config).await;
        assert_eq!(
            diagnostics.snapshot(ring.snapshot()).state,
            SessionState::Stopping
        );
        assert!(ring.snapshot().closed.is_some());
        server.await.unwrap();
    }

    fn local_viewer(
        capacity: usize,
        pre_roll: usize,
    ) -> (ViewerHandle, MpegTsRing, Arc<SessionDiagnostics>) {
        local_viewer_with_delay(capacity, pre_roll, Duration::ZERO)
    }

    fn local_viewer_with_delay(
        capacity: usize,
        pre_roll: usize,
        viewer_delay: Duration,
    ) -> (ViewerHandle, MpegTsRing, Arc<SessionDiagnostics>) {
        let ring = MpegTsRing::new(MpegTsRingConfig::new(capacity, pre_roll).unwrap());
        let diagnostics =
            SessionDiagnostics::new(HttpTsSessionKey::new("provider", "local", 1), None);
        diagnostics.set_state(SessionState::Streaming);
        let task = tokio::spawn(std::future::pending::<()>());
        let abort_handle = task.abort_handle();
        drop(task);
        let session = Arc::new(HttpTsSession {
            key: HttpTsSessionKey::new("provider", "local", 1),
            ring: ring.clone(),
            lease_id: 7,
            input: SessionInput::Native { task: abort_handle },
            viewer_batch_packets: NonZeroUsize::new(2).unwrap(),
            viewer_delay,
            diagnostics: Arc::clone(&diagnostics),
        });
        (ViewerHandle::new(session), ring, diagnostics)
    }

    #[tokio::test]
    async fn local_viewer_skips_lag_generation_close_and_redacted_debug() {
        let (viewer, ring, diagnostics) = local_viewer(3, 3);
        assert_eq!(viewer.session_key().source_id.as_ref(), "local");
        assert_eq!(viewer.lease_id(), 7);
        assert_eq!(viewer.session_snapshot().viewer_count, 1);
        assert!(format!("{viewer:?}").contains("lease_id"));
        let fork = viewer.fork();
        assert_eq!(fork.session_snapshot().viewer_count, 2);
        drop(fork);
        assert_eq!(viewer.session_snapshot().viewer_count, 1);

        // Packets 0..6 are PAT, PMT, media 2, PAT, PMT, media 5. The ring
        // keeps only the last three, so the viewer at sequence 0 lags.
        ring.push(&(0..6_u32).flat_map(packet).collect::<Vec<_>>())
            .unwrap();
        let mut stream = viewer.into_byte_stream();
        assert!(format!("{stream:?}").contains("ViewerByteStream"));
        let mut delivered = Vec::new();
        while !media_labels(&delivered).contains(&5) {
            let item = tokio::time::timeout(Duration::from_secs(1), stream.next())
                .await
                .expect("a lagged viewer resumes instead of stalling")
                .expect("a lagged viewer stays open")
                .expect("a lagged viewer is not an error");
            delivered.extend_from_slice(&item);
        }
        assert_eq!(packet_pid(&delivered[..MPEG_TS_PACKET_SIZE]), 0);
        assert!(!media_labels(&delivered).contains(&2));
        assert_eq!(diagnostics.snapshot(ring.snapshot()).ring_lag_events, 1);
        drop(stream);

        let (viewer, ring, _) = local_viewer(4, 4);
        assert_eq!(ring.start_new_generation().unwrap(), 1);
        ring.push(&labelled_generation(10)).unwrap();
        let mut stream = viewer.into_byte_stream();
        let bytes = stream.next().await.unwrap().unwrap();
        assert_eq!(packet_pid(&bytes[..MPEG_TS_PACKET_SIZE]), 0);
        ring.close(RingCloseReason::EndOfStream);
        assert!(stream.next().await.unwrap().is_ok());
        assert!(stream.next().await.is_none());

        let (viewer, ring, _) = local_viewer(2, 0);
        ring.close(RingCloseReason::UpstreamError(
            "credential-free failure".into(),
        ));
        let mut stream = viewer.into_byte_stream();
        assert_eq!(
            stream.next().await,
            Some(Err(ViewerStreamError::Upstream {
                message: "credential-free failure".into(),
            }))
        );

        let (viewer, ring, _) = local_viewer(2, 0);
        ring.close(RingCloseReason::Shutdown);
        assert!(viewer.into_byte_stream().next().await.is_none());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    #[allow(clippy::too_many_lines)]
    async fn two_viewers_share_one_axum_request_and_final_drop_releases_it() {
        use std::convert::Infallible;

        use axum::{Router, body::Body, extract::State, routing::get};
        use tokio::{net::TcpListener, time::timeout};

        #[derive(Clone)]
        struct UpstreamState {
            requests: Arc<AtomicUsize>,
            disconnects: Arc<AtomicUsize>,
        }

        struct DisconnectGuard(UpstreamState);

        impl Drop for DisconnectGuard {
            fn drop(&mut self) {
                self.0.disconnects.fetch_add(1, Ordering::SeqCst);
            }
        }

        async fn upstream(State(state): State<UpstreamState>) -> Body {
            state.requests.fetch_add(1, Ordering::SeqCst);
            let stream = async_stream::stream! {
                let _guard = DisconnectGuard(state);
                let mut id = 0_u32;
                loop {
                    let packet = packet(id);
                    // Deliberately split every TS packet across HTTP body frames.
                    yield Ok::<_, Infallible>(Bytes::copy_from_slice(&packet[..37]));
                    yield Ok::<_, Infallible>(Bytes::copy_from_slice(&packet[37..]));
                    id = id.wrapping_add(1);
                    tokio::time::sleep(Duration::from_millis(2)).await;
                }
            };
            Body::from_stream(stream)
        }

        let state = UpstreamState {
            requests: Arc::new(AtomicUsize::new(0)),
            disconnects: Arc::new(AtomicUsize::new(0)),
        };
        let app = Router::new()
            .route("/live.ts", get(upstream))
            .with_state(state.clone());
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        let manager = HttpTsSessionManager::new(Client::new());
        manager.configure_provider(ProviderSpec::new("provider", 1));
        let source = native_ts_source(
            HttpTsSessionKey::new("provider", "channel-1", 1),
            format!("http://{address}/live.ts"),
            MpegTsRingConfig::new(32, 0).unwrap(),
        );

        let first = manager.open(source.clone()).await.unwrap();
        let second = manager.open(source).await.unwrap();
        assert_eq!(first.lease_id(), second.lease_id());
        assert_eq!(state.requests.load(Ordering::SeqCst), 1);
        assert_eq!(
            manager
                .provider_snapshot("provider")
                .unwrap()
                .active_sessions,
            1
        );

        // Exercise the exact Axum integration surface, not just the underlying
        // `Stream` implementation.
        let mut first = Body::from_stream(first.into_byte_stream()).into_data_stream();
        let mut second = second.into_byte_stream();
        let first_bytes = timeout(Duration::from_secs(1), first.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        let second_bytes = timeout(Duration::from_secs(1), second.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert_eq!(first_bytes.len() % MPEG_TS_PACKET_SIZE, 0);
        assert_eq!(second_bytes.len() % MPEG_TS_PACKET_SIZE, 0);

        drop(first);
        assert_eq!(
            manager
                .provider_snapshot("provider")
                .unwrap()
                .active_sessions,
            1
        );
        drop(second);
        timeout(Duration::from_secs(2), async {
            loop {
                if state.disconnects.load(Ordering::SeqCst) == 1
                    && manager
                        .provider_snapshot("provider")
                        .unwrap()
                        .active_sessions
                        == 0
                {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("the final viewer must cancel HTTP and release its lease within two seconds");
        assert_eq!(state.disconnects.load(Ordering::SeqCst), 1);
        assert_eq!(
            manager
                .provider_snapshot("provider")
                .unwrap()
                .high_watermark,
            1
        );

        server.abort();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    #[allow(clippy::too_many_lines)]
    async fn three_channels_six_viewers_obey_cap_wrap_and_last_viewer_shutdown() {
        use std::{collections::HashMap, convert::Infallible, sync::Mutex};

        use axum::{
            Router,
            body::Body,
            extract::{Path, State},
            routing::get,
        };
        use tokio::{net::TcpListener, time::timeout};

        #[derive(Clone)]
        struct UpstreamState {
            requests: Arc<AtomicUsize>,
            requests_by_channel: Arc<Mutex<HashMap<String, usize>>>,
            disconnects: Arc<AtomicUsize>,
        }

        struct DisconnectGuard(UpstreamState);

        impl Drop for DisconnectGuard {
            fn drop(&mut self) {
                self.0.disconnects.fetch_add(1, Ordering::SeqCst);
            }
        }

        async fn upstream(Path(channel): Path<String>, State(state): State<UpstreamState>) -> Body {
            state.requests.fetch_add(1, Ordering::SeqCst);
            *state
                .requests_by_channel
                .lock()
                .unwrap()
                .entry(channel)
                .or_default() += 1;
            let stream = async_stream::stream! {
                let _guard = DisconnectGuard(state);
                let mut id = 0_u32;
                loop {
                    let packet = packet(id);
                    yield Ok::<_, Infallible>(Bytes::copy_from_slice(&packet[..71]));
                    yield Ok::<_, Infallible>(Bytes::copy_from_slice(&packet[71..]));
                    id = id.wrapping_add(1);
                    tokio::time::sleep(Duration::from_millis(1)).await;
                }
            };
            Body::from_stream(stream)
        }

        let state = UpstreamState {
            requests: Arc::new(AtomicUsize::new(0)),
            requests_by_channel: Arc::new(Mutex::new(HashMap::new())),
            disconnects: Arc::new(AtomicUsize::new(0)),
        };
        let app = Router::new()
            .route("/{channel}", get(upstream))
            .with_state(state.clone());
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        let manager = HttpTsSessionManager::new(Client::new());
        manager.configure_provider(ProviderSpec::new("provider", 3));
        let source = |channel: &str| {
            let mut source = HttpTsSourceSpec::new(
                HttpTsSessionKey::new("provider", channel.to_owned(), 1),
                format!("http://{address}/{channel}"),
                MpegTsRingConfig::new(3, 0).unwrap(),
            );
            source.set_adapter_policy(InputAdapterPolicy::NativeTs);
            source
        };

        let mut pairs = Vec::new();
        for channel in ["one", "two", "three"] {
            let first = manager.open(source(channel)).await.unwrap();
            let second = manager.open(source(channel)).await.unwrap();
            assert_eq!(first.lease_id(), second.lease_id());
            pairs.push((first, second));
        }

        let snapshot = manager.provider_snapshot("provider").unwrap();
        assert_eq!(snapshot.active_sessions, 3);
        assert_eq!(snapshot.high_watermark, 3);
        assert_eq!(state.requests.load(Ordering::SeqCst), 3);
        assert!(
            state
                .requests_by_channel
                .lock()
                .unwrap()
                .values()
                .all(|requests| *requests == 1)
        );

        assert!(matches!(
            manager.try_open(source("four")).await,
            Err(SessionStartError::Provider(AcquireError::AtCapacity {
                capacity: 3,
                active_sessions: 3,
                ..
            }))
        ));

        timeout(Duration::from_secs(2), async {
            loop {
                if pairs
                    .iter()
                    .all(|(viewer, _)| viewer.ring_snapshot().first_sequence > 0)
                {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(2)).await;
            }
        })
        .await
        .expect("all three tiny rings must wrap");
        assert_eq!(state.requests.load(Ordering::SeqCst), 3);
        assert!(pairs.iter().all(|(viewer, _)| {
            let ring = viewer.ring_snapshot();
            ring.closed.is_none() && ring.retained_packets == 3
        }));

        let survivors: Vec<_> = pairs
            .into_iter()
            .map(|(first, second)| {
                drop(first);
                second
            })
            .collect();
        assert_eq!(
            manager
                .provider_snapshot("provider")
                .unwrap()
                .active_sessions,
            3
        );
        assert_eq!(state.disconnects.load(Ordering::SeqCst), 0);

        drop(survivors);
        // Try the replacement immediately. The broker may reject it while old
        // HTTP tasks are cancelling, but must never grant a fourth slot.
        let replacement_source = source("four");
        let replacement = timeout(Duration::from_secs(2), async {
            loop {
                match manager.open(replacement_source.clone()).await {
                    Ok(viewer) => break viewer,
                    Err(SessionStartError::Provider(AcquireError::AtCapacity { .. })) => {
                        tokio::task::yield_now().await;
                    }
                    Err(error) => panic!("unexpected replacement error: {error}"),
                }
            }
        })
        .await
        .expect("cancelled sessions must release their provider slots within two seconds");
        assert_eq!(
            manager
                .provider_snapshot("provider")
                .unwrap()
                .high_watermark,
            3,
            "fast replacement must never oversubscribe the provider cap"
        );
        assert_eq!(state.requests.load(Ordering::SeqCst), 4);

        drop(replacement);
        timeout(Duration::from_secs(2), async {
            loop {
                if state.disconnects.load(Ordering::SeqCst) == 4
                    && manager
                        .provider_snapshot("provider")
                        .unwrap()
                        .active_sessions
                        == 0
                {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("all upstreams must close and release within two seconds");

        server.abort();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    #[allow(clippy::too_many_lines)]
    async fn coordinated_failover_is_single_flight_generation_safe_and_sibling_is_unaffected() {
        use std::{
            collections::HashMap,
            convert::Infallible,
            sync::{Arc, Mutex},
        };

        use axum::{
            Router,
            body::Body,
            extract::{Path, State},
            routing::get,
        };
        use tokio::{net::TcpListener, sync::Notify, time::timeout};

        #[derive(Clone)]
        struct RecoveryState {
            requests: Arc<Mutex<HashMap<String, usize>>>,
            end_primary: Arc<Notify>,
        }

        async fn upstream(Path(source): Path<String>, State(state): State<RecoveryState>) -> Body {
            *state
                .requests
                .lock()
                .unwrap()
                .entry(source.clone())
                .or_default() += 1;
            let base = match source.as_str() {
                "primary" => 1,
                "alternate" => 100,
                "sibling" => 1_000,
                _ => unreachable!(),
            };
            let stream = async_stream::stream! {
                yield Ok::<_, Infallible>(labelled_generation(base));
                if source == "primary" {
                    state.end_primary.notified().await;
                    return;
                }
                let mut next = base + 2;
                loop {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                    yield Ok::<_, Infallible>(labelled_generation(next));
                    next = next.saturating_add(2);
                }
            };
            Body::from_stream(stream)
        }

        async fn next_media(stream: &mut ViewerByteStream) -> Bytes {
            loop {
                let bytes = timeout(Duration::from_secs(2), stream.next())
                    .await
                    .expect("viewer must remain live during coordinated recovery")
                    .expect("viewer stream must remain open")
                    .expect("recovery must not surface an error");
                if !bytes
                    .chunks_exact(MPEG_TS_PACKET_SIZE)
                    .all(|packet| packet_pid(packet) == 0x1fff)
                {
                    return bytes;
                }
            }
        }

        let state = RecoveryState {
            requests: Arc::new(Mutex::new(HashMap::new())),
            end_primary: Arc::new(Notify::new()),
        };
        let app = Router::new()
            .route("/{source}", get(upstream))
            .with_state(state.clone());
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        let manager = HttpTsSessionManager::new(Client::new());
        manager.configure_provider(ProviderSpec::new("provider", 2));
        manager.configure_provider(ProviderSpec::new("alternate-provider", 1));
        let recovery = RecoveryPolicy::new(
            Duration::from_millis(500),
            Duration::from_millis(5),
            Duration::from_millis(5),
            Duration::from_millis(100),
        )
        .unwrap();
        let mut flaky = native_ts_source(
            HttpTsSessionKey::new("provider", "flaky", 1),
            format!("http://{address}/primary?token=primary-secret"),
            MpegTsRingConfig::new(32, 32).unwrap(),
        );
        flaky.add_alternate(HttpTsEndpoint::for_provider(
            "alternate-provider",
            format!("http://{address}/alternate?token=alternate-secret"),
        ));
        flaky.set_recovery_policy(recovery);
        let sibling = native_ts_source(
            HttpTsSessionKey::new("provider", "sibling", 1),
            format!("http://{address}/sibling"),
            MpegTsRingConfig::new(32, 32).unwrap(),
        );

        let flaky_first = manager.open(flaky.clone()).await.unwrap();
        let flaky_second = manager.open(flaky).await.unwrap();
        let sibling = manager.open(sibling).await.unwrap();
        assert_eq!(flaky_first.lease_id(), flaky_second.lease_id());
        let mut flaky_first = flaky_first.into_byte_stream();
        let mut flaky_second = flaky_second.into_byte_stream();
        let mut sibling = sibling.into_byte_stream();

        let initial_first = next_media(&mut flaky_first).await;
        let initial_second = next_media(&mut flaky_second).await;
        let sibling_initial = next_media(&mut sibling).await;
        assert!(
            media_labels(&initial_first)
                .iter()
                .all(|label| *label < 100)
        );
        assert_eq!(initial_first, initial_second);
        assert!(
            media_labels(&sibling_initial)
                .iter()
                .all(|label| *label >= 1_000)
        );

        state.end_primary.notify_waiters();
        let resumed_first = next_media(&mut flaky_first).await;
        let resumed_second = next_media(&mut flaky_second).await;
        assert_eq!(resumed_first, resumed_second);
        assert_eq!(packet_pid(&resumed_first[..MPEG_TS_PACKET_SIZE]), 0);
        assert!(
            media_labels(&resumed_first)
                .iter()
                .all(|label| *label >= 100),
            "one output chunk must never join old and new generations"
        );

        timeout(Duration::from_secs(2), async {
            loop {
                let snapshots = manager.list_snapshots();
                let flaky = snapshots
                    .iter()
                    .find(|snapshot| snapshot.key.source_id.as_ref() == "flaky");
                if flaky.is_some_and(|snapshot| {
                    snapshot.state == SessionState::Streaming && snapshot.upstream_generation == 1
                }) {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();

        let snapshots = manager.list_snapshots();
        let flaky_snapshot = snapshots
            .iter()
            .find(|snapshot| snapshot.key.source_id.as_ref() == "flaky")
            .unwrap();
        let sibling_snapshot = snapshots
            .iter()
            .find(|snapshot| snapshot.key.source_id.as_ref() == "sibling")
            .unwrap();
        assert_eq!(flaky_snapshot.viewer_count, 2);
        assert_eq!(flaky_snapshot.reconnect_attempts, 1);
        assert_eq!(flaky_snapshot.failover_attempts, 1);
        assert_eq!(flaky_snapshot.failure_count, 1);
        assert_eq!(sibling_snapshot.state, SessionState::Streaming);
        assert_eq!(sibling_snapshot.upstream_generation, 0);
        assert_eq!(sibling_snapshot.reconnect_attempts, 0);
        let diagnostics = format!("{snapshots:?}");
        assert!(!diagnostics.contains("primary-secret"));
        assert!(!diagnostics.contains("alternate-secret"));

        let requests = state.requests.lock().unwrap();
        assert_eq!(requests.get("primary"), Some(&1));
        assert_eq!(requests.get("alternate"), Some(&1));
        assert_eq!(requests.get("sibling"), Some(&1));
        drop(requests);
        let pool = manager.provider_snapshot("provider").unwrap();
        assert_eq!(pool.active_sessions, 1);
        assert_eq!(pool.high_watermark, 2);
        let alternate_pool = manager.provider_snapshot("alternate-provider").unwrap();
        assert_eq!(alternate_pool.active_sessions, 1);
        assert_eq!(alternate_pool.high_watermark, 1);

        drop(flaky_first);
        drop(flaky_second);
        drop(sibling);
        server.abort();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    #[allow(clippy::too_many_lines)]
    async fn recovery_expiry_emits_null_keepalive_then_closes_with_typed_error() {
        use std::{convert::Infallible, sync::Arc};

        use axum::{
            Router,
            body::Body,
            extract::State,
            http::StatusCode,
            response::{IntoResponse, Response},
            routing::get,
        };
        use tokio::{net::TcpListener, sync::Notify, time::timeout};

        #[derive(Clone)]
        struct ExpiryState {
            requests: Arc<AtomicUsize>,
            end_initial: Arc<Notify>,
        }

        async fn upstream(State(state): State<ExpiryState>) -> Response {
            let request = state.requests.fetch_add(1, Ordering::SeqCst);
            if request > 0 {
                return (StatusCode::SERVICE_UNAVAILABLE, Body::empty()).into_response();
            }
            let stream = async_stream::stream! {
                yield Ok::<_, Infallible>(labelled_generation(1));
                state.end_initial.notified().await;
            };
            Body::from_stream(stream).into_response()
        }

        let state = ExpiryState {
            requests: Arc::new(AtomicUsize::new(0)),
            end_initial: Arc::new(Notify::new()),
        };
        let app = Router::new()
            .route("/live", get(upstream))
            .with_state(state.clone());
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        let manager = HttpTsSessionManager::new(Client::new());
        manager.configure_provider(ProviderSpec::new("provider", 1));
        let mut source = native_ts_source(
            HttpTsSessionKey::new("provider", "expires", 1),
            format!("http://{address}/live?token=provider-secret"),
            MpegTsRingConfig::new(32, 32).unwrap(),
        );
        source.set_recovery_policy(
            RecoveryPolicy::new(
                Duration::from_millis(120),
                Duration::from_millis(10),
                Duration::from_millis(10),
                Duration::from_millis(30),
            )
            .unwrap(),
        );
        let viewer = manager.open(source).await.unwrap();
        let mut stream = viewer.into_byte_stream();
        let initial = timeout(Duration::from_secs(1), stream.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert_eq!(packet_pid(&initial[..MPEG_TS_PACKET_SIZE]), 0);
        state.end_initial.notify_waiters();

        let mut saw_null_keepalive = false;
        let attempts = timeout(Duration::from_secs(2), async {
            loop {
                match stream.next().await {
                    Some(Ok(bytes)) => {
                        assert_eq!(bytes.len() % MPEG_TS_PACKET_SIZE, 0);
                        assert!(
                            bytes
                                .chunks_exact(MPEG_TS_PACKET_SIZE)
                                .all(|packet| packet_pid(packet) == 0x1fff)
                        );
                        saw_null_keepalive = true;
                    }
                    Some(Err(ViewerStreamError::RecoveryExpired { attempts })) => break attempts,
                    event => panic!("unexpected recovery-expiry event: {event:?}"),
                }
            }
        })
        .await
        .expect("bounded recovery must expire");
        assert!(saw_null_keepalive);
        assert!(attempts > 0);

        let snapshot = manager.list_snapshots().pop().unwrap();
        assert_eq!(snapshot.state, SessionState::Failed);
        assert_eq!(
            snapshot.last_failure,
            Some(SessionFailureKind::RecoveryExpired)
        );
        assert_eq!(snapshot.reconnect_attempts, attempts);
        assert!(snapshot.failure_count >= 2);
        assert!(!format!("{snapshot:?}").contains("provider-secret"));
        assert!(state.requests.load(Ordering::SeqCst) > 1);

        drop(stream);
        server.abort();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn startup_status_reports_a_failure_when_keepalive_packets_buffer() {
        use std::{convert::Infallible, sync::Arc};

        use axum::{
            Router,
            body::Body,
            extract::State,
            http::StatusCode,
            response::{IntoResponse, Response},
            routing::get,
        };
        use tokio::{net::TcpListener, time::timeout};

        use crate::slate::{Readiness, viewer_readiness};

        #[derive(Clone)]
        struct FailingState {
            requests: Arc<AtomicUsize>,
        }

        // The first request gives headers and then no media. Later requests
        // fail, so the session stays in recovery and writes keepalive packets.
        async fn failing(State(state): State<FailingState>) -> Response {
            if state.requests.fetch_add(1, Ordering::SeqCst) > 0 {
                return (StatusCode::SERVICE_UNAVAILABLE, Body::empty()).into_response();
            }
            let stream = async_stream::stream! {
                std::future::pending::<()>().await;
                yield Ok::<_, Infallible>(Bytes::new());
            };
            Body::from_stream(stream).into_response()
        }

        async fn healthy() -> Response {
            let stream = async_stream::stream! {
                yield Ok::<_, Infallible>(labelled_generation(1));
                std::future::pending::<()>().await;
            };
            Body::from_stream(stream).into_response()
        }

        async fn wait_until_buffered(viewer: &ViewerHandle) -> crate::slate::ViewerStartupStatus {
            timeout(Duration::from_secs(5), async {
                loop {
                    let status = viewer.startup_status();
                    if status.buffered {
                        return status;
                    }
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .expect("the viewer buffers packets in time")
        }

        let state = FailingState {
            requests: Arc::new(AtomicUsize::new(0)),
        };
        let app = Router::new()
            .route("/failing", get(failing))
            .route("/healthy", get(healthy))
            .with_state(state.clone());
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        let manager = HttpTsSessionManager::new(Client::new());
        manager.configure_provider(ProviderSpec::new("provider", 2));
        let policy = RecoveryPolicy::new(
            Duration::from_secs(5),
            Duration::from_millis(50),
            Duration::from_millis(10),
            Duration::from_millis(100),
        )
        .unwrap();
        let mut failing_source = HttpTsSourceSpec::new(
            HttpTsSessionKey::new("provider", "failing", 1),
            format!("http://{address}/failing"),
            MpegTsRingConfig::new(32, 32).unwrap(),
        );
        failing_source.set_recovery_policy(policy);
        failing_source.set_adapter_policy(InputAdapterPolicy::NativeTs);
        let mut healthy_source = HttpTsSourceSpec::new(
            HttpTsSessionKey::new("provider", "healthy", 1),
            format!("http://{address}/healthy"),
            MpegTsRingConfig::new(32, 32).unwrap(),
        );
        healthy_source.set_recovery_policy(policy);
        healthy_source.set_adapter_policy(InputAdapterPolicy::NativeTs);

        // Only keepalive packets reach the failing viewer. The status must
        // report the failure, so the readiness check does not start output.
        let failing_viewer = manager.try_open(failing_source).await.unwrap();
        let status = wait_until_buffered(&failing_viewer).await;
        assert!(status.failed, "{status:?}");
        assert!(!status.closed, "{status:?}");
        assert_eq!(
            viewer_readiness(Duration::ZERO, status, Duration::ZERO),
            Readiness::Failed
        );

        // Live media without a failure is ready.
        let healthy_viewer = manager.try_open(healthy_source).await.unwrap();
        let status = wait_until_buffered(&healthy_viewer).await;
        assert!(!status.failed, "{status:?}");
        assert_eq!(
            viewer_readiness(Duration::ZERO, status, Duration::ZERO),
            Readiness::Ready
        );

        drop(failing_viewer);
        drop(healthy_viewer);
        server.abort();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    #[allow(clippy::too_many_lines)]
    async fn six_viewers_share_one_single_flight_reconnect_and_all_resume() {
        const VIEWER_COUNT: usize = 6;
        use std::{
            collections::HashMap,
            convert::Infallible,
            sync::{Arc, Mutex},
        };

        use axum::{
            Router,
            body::Body,
            extract::{Path, State},
            routing::get,
        };
        use tokio::{net::TcpListener, sync::Notify, time::timeout};

        #[derive(Clone)]
        struct RecoveryState {
            requests: Arc<Mutex<HashMap<String, usize>>>,
            end_primary: Arc<Notify>,
        }

        async fn upstream(Path(source): Path<String>, State(state): State<RecoveryState>) -> Body {
            *state
                .requests
                .lock()
                .unwrap()
                .entry(source.clone())
                .or_default() += 1;
            let base = match source.as_str() {
                "primary" => 1,
                "alternate" => 100,
                _ => unreachable!(),
            };
            let stream = async_stream::stream! {
                yield Ok::<_, Infallible>(labelled_generation(base));
                if source == "primary" {
                    state.end_primary.notified().await;
                    return;
                }
                let mut next = base + 2;
                loop {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                    yield Ok::<_, Infallible>(labelled_generation(next));
                    next = next.saturating_add(2);
                }
            };
            Body::from_stream(stream)
        }

        async fn next_media(stream: &mut ViewerByteStream) -> Bytes {
            loop {
                let bytes = timeout(Duration::from_secs(2), stream.next())
                    .await
                    .expect("viewer must remain live during coordinated recovery")
                    .expect("viewer stream must remain open")
                    .expect("recovery must not surface an error");
                if !bytes
                    .chunks_exact(MPEG_TS_PACKET_SIZE)
                    .all(|packet| packet_pid(packet) == 0x1fff)
                {
                    return bytes;
                }
            }
        }

        let state = RecoveryState {
            requests: Arc::new(Mutex::new(HashMap::new())),
            end_primary: Arc::new(Notify::new()),
        };
        let app = Router::new()
            .route("/{source}", get(upstream))
            .with_state(state.clone());
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        let manager = HttpTsSessionManager::new(Client::new());
        manager.configure_provider(ProviderSpec::new("provider", 2));
        manager.configure_provider(ProviderSpec::new("alternate-provider", 1));
        let recovery = RecoveryPolicy::new(
            Duration::from_millis(500),
            Duration::from_millis(5),
            Duration::from_millis(5),
            Duration::from_millis(100),
        )
        .unwrap();
        let mut flaky = native_ts_source(
            HttpTsSessionKey::new("provider", "flaky-six", 1),
            format!("http://{address}/primary?token=primary-secret"),
            MpegTsRingConfig::new(32, 32).unwrap(),
        );
        flaky.add_alternate(HttpTsEndpoint::for_provider(
            "alternate-provider",
            format!("http://{address}/alternate?token=alternate-secret"),
        ));
        flaky.set_recovery_policy(recovery);

        let anchor = manager.open(flaky.clone()).await.unwrap();
        let anchor_lease = anchor.lease_id();
        let mut viewers: Vec<ViewerByteStream> = Vec::with_capacity(VIEWER_COUNT);
        viewers.push(anchor.into_byte_stream());
        for _ in 1..VIEWER_COUNT {
            let extra = manager.open(flaky.clone()).await.unwrap();
            assert_eq!(extra.lease_id(), anchor_lease);
            viewers.push(extra.into_byte_stream());
        }

        for viewer in &mut viewers {
            let initial = next_media(viewer).await;
            assert!(
                media_labels(&initial).iter().all(|label| *label < 100),
                "all viewers must start on the primary generation"
            );
        }
        assert_eq!(
            manager
                .list_snapshots()
                .into_iter()
                .next()
                .unwrap()
                .viewer_count,
            VIEWER_COUNT
        );

        state.end_primary.notify_waiters();
        for viewer in &mut viewers {
            let resumed = next_media(viewer).await;
            assert_eq!(packet_pid(&resumed[..MPEG_TS_PACKET_SIZE]), 0);
            assert!(
                media_labels(&resumed).iter().all(|label| *label >= 100),
                "all viewers must resume on the alternate generation"
            );
        }

        timeout(Duration::from_secs(2), async {
            loop {
                let snapshot = manager
                    .list_snapshots()
                    .into_iter()
                    .next()
                    .expect("the shared session must remain live");
                if snapshot.state == SessionState::Streaming && snapshot.upstream_generation == 1 {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("the single pump must recover for all six viewers");

        let snapshot = manager
            .list_snapshots()
            .into_iter()
            .next()
            .expect("the shared session must remain live");
        assert_eq!(snapshot.viewer_count, VIEWER_COUNT);
        assert_eq!(
            snapshot.reconnect_attempts, 1,
            "one pump serves all viewers as a single flight"
        );
        assert_eq!(snapshot.failover_attempts, 1);
        assert_eq!(snapshot.failure_count, 1);

        let requests = state.requests.lock().unwrap();
        assert_eq!(requests.get("primary"), Some(&1));
        assert_eq!(requests.get("alternate"), Some(&1));
        drop(requests);

        drop(viewers);
        server.abort();
    }

    async fn startup_status_upstream(
        status: reqwest::StatusCode,
        hits: Arc<std::sync::atomic::AtomicUsize>,
    ) -> String {
        use axum::{Router, routing::get};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let app = Router::new().route(
            "/live",
            get(move || {
                let hits = Arc::clone(&hits);
                async move {
                    hits.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    (status, "media")
                }
            }),
        );
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        format!("http://{address}/live")
    }

    #[tokio::test]
    async fn native_startup_opens_a_same_pool_alternate_when_the_primary_refuses() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let hits = Arc::new(AtomicUsize::new(0));
        let other_pool_hits = Arc::new(AtomicUsize::new(0));
        let other_pool =
            startup_status_upstream(reqwest::StatusCode::OK, Arc::clone(&other_pool_hits)).await;
        let alternate = startup_status_upstream(reqwest::StatusCode::OK, Arc::clone(&hits)).await;
        let mut source = native_ts_source(
            HttpTsSessionKey::new("pool-a", "startup-alternate", 1),
            "http://127.0.0.1:1/live",
            MpegTsRingConfig::new(32, 32).unwrap(),
        );
        source.add_alternate(HttpTsEndpoint::for_provider("pool-b", other_pool));
        source.add_alternate(HttpTsEndpoint::new(alternate));

        let (response, index) = open_primary_pool(&Client::new(), &source).await.unwrap();
        assert_eq!(index, 2);
        assert_eq!(response.status(), reqwest::StatusCode::OK);
        assert_eq!(hits.load(Ordering::SeqCst), 1);
        assert_eq!(other_pool_hits.load(Ordering::SeqCst), 0);
    }

    /// Starts a server that accepts each connection but never answers.
    async fn open_primary_pool(
        client: &Client,
        source: &HttpTsSourceSpec,
    ) -> Result<(Response, usize), SessionStartError> {
        let group = endpoint_pool_groups(source).remove(0);
        open_native_startup_response(
            client,
            source,
            &group.indexes,
            Instant::now() + source.startup_timeout,
            false,
        )
        .await
    }

    async fn black_hole_upstream() -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let mut held = Vec::new();
            while let Ok((socket, _)) = listener.accept().await {
                held.push(socket);
            }
        });
        format!("http://{address}/live")
    }

    #[tokio::test]
    async fn native_startup_reaches_an_alternate_when_the_primary_never_answers() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let hits = Arc::new(AtomicUsize::new(0));
        let alternate = startup_status_upstream(reqwest::StatusCode::OK, Arc::clone(&hits)).await;
        let mut source = native_ts_source(
            HttpTsSessionKey::new("pool-a", "startup-black-hole", 1),
            black_hole_upstream().await,
            MpegTsRingConfig::new(32, 32).unwrap(),
        );
        source.add_alternate(HttpTsEndpoint::new(alternate));
        source.set_startup_timeout(Duration::from_secs(10));
        source.set_url_attempt_timeout(Duration::from_millis(100));

        let started = Instant::now();
        let (response, index) = open_primary_pool(&Client::new(), &source).await.unwrap();
        assert_eq!(index, 1);
        assert_eq!(response.status(), reqwest::StatusCode::OK);
        assert_eq!(hits.load(Ordering::SeqCst), 1);
        assert!(started.elapsed() < Duration::from_secs(2));
    }

    #[tokio::test]
    async fn native_startup_stops_at_the_startup_limit_when_every_url_never_answers() {
        let mut source = native_ts_source(
            HttpTsSessionKey::new("pool-a", "startup-all-black-hole", 1),
            black_hole_upstream().await,
            MpegTsRingConfig::new(32, 32).unwrap(),
        );
        for _ in 0..3 {
            source.add_alternate(HttpTsEndpoint::new(black_hole_upstream().await));
        }
        source.set_startup_timeout(Duration::from_millis(250));
        source.set_url_attempt_timeout(Duration::from_millis(100));

        let started = Instant::now();
        let error = open_primary_pool(&Client::new(), &source)
            .await
            .unwrap_err();
        assert!(matches!(error, SessionStartError::StartupTimeout));
        let elapsed = started.elapsed();
        assert!(elapsed >= Duration::from_millis(240), "{elapsed:?}");
        assert!(elapsed < Duration::from_secs(2), "{elapsed:?}");
    }

    /// Serves a live MPEG-TS stream at `/live` with labels from `base`.
    async fn live_ts_upstream(base: u32, hits: Arc<std::sync::atomic::AtomicUsize>) -> String {
        use std::convert::Infallible;

        use axum::{Router, body::Body, routing::get};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let app = Router::new().route(
            "/live",
            get(move || {
                let hits = Arc::clone(&hits);
                async move {
                    hits.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    let stream = async_stream::stream! {
                        let mut next = base;
                        loop {
                            yield Ok::<_, Infallible>(labelled_generation(next));
                            next = next.saturating_add(2);
                            tokio::time::sleep(Duration::from_millis(10)).await;
                        }
                    };
                    Body::from_stream(stream)
                }
            }),
        );
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        format!("http://{address}/live")
    }

    #[test]
    fn endpoint_pool_groups_keep_the_first_appearance_order() {
        let mut source = native_ts_source(
            HttpTsSessionKey::new("pool-a", "groups", 1),
            "http://a1.test/live",
            MpegTsRingConfig::new(32, 32).unwrap(),
        );
        source.add_alternate(HttpTsEndpoint::for_provider(
            "pool-b",
            "http://b1.test/live",
        ));
        source.add_alternate(HttpTsEndpoint::new("http://a2.test/live"));
        source.add_alternate(HttpTsEndpoint::for_provider(
            "pool-b",
            "http://b2.test/live",
        ));
        source.add_alternate(HttpTsEndpoint::for_provider(
            "pool-c",
            "http://c1.test/live",
        ));
        let groups = endpoint_pool_groups(&source);
        let summary: Vec<_> = groups
            .iter()
            .map(|group| (group.pool_id.as_ref(), group.indexes.clone()))
            .collect();
        assert_eq!(
            summary,
            vec![
                ("pool-a", vec![0, 2]),
                ("pool-b", vec![1, 3]),
                ("pool-c", vec![4]),
            ]
        );
    }

    #[test]
    fn rotation_moves_only_the_urls_of_the_primary_pool() {
        let mut source = native_ts_source(
            HttpTsSessionKey::new("pool-a", "rotation", 1),
            "http://a1.test/live",
            MpegTsRingConfig::new(32, 32).unwrap(),
        );
        source.add_alternate(HttpTsEndpoint::for_provider(
            "pool-b",
            "http://b1.test/live",
        ));
        source.add_alternate(HttpTsEndpoint::new("http://a2.test/live"));
        let providers = DashMap::new();
        let broker = ProviderSlotBroker::new("pool-a", 4);
        let held = broker.try_acquire("another-channel").unwrap();
        providers.insert(Arc::<str>::from("pool-a"), broker);

        rotate_primary_pool_endpoints(&mut source, &providers);
        let urls: Vec<_> = source
            .endpoints
            .iter()
            .map(|endpoint| endpoint.url.as_ref())
            .collect();
        assert_eq!(
            urls,
            vec![
                "http://a2.test/live",
                "http://b1.test/live",
                "http://a1.test/live"
            ]
        );
        drop(held);
    }

    #[tokio::test]
    async fn cross_pool_startup_leases_the_alternate_pool_when_the_primary_never_answers() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let hits = Arc::new(AtomicUsize::new(0));
        let alternate = live_ts_upstream(100, Arc::clone(&hits)).await;
        let manager = HttpTsSessionManager::new(Client::new());
        manager.configure_provider(ProviderSpec::new("pool-a", 1));
        manager.configure_provider(ProviderSpec::new("pool-b", 1));
        let mut source = native_ts_source(
            HttpTsSessionKey::new("pool-a", "cross-pool-black-hole", 1),
            black_hole_upstream().await,
            MpegTsRingConfig::new(32, 32).unwrap(),
        );
        let mut endpoint = HttpTsEndpoint::for_provider("pool-b", alternate);
        endpoint.set_stream_id("stream-b");
        source.add_alternate(endpoint);
        source.set_stream_id("stream-a");
        source.set_startup_timeout(Duration::from_secs(10));
        source.set_url_attempt_timeout(Duration::from_millis(100));

        let started = Instant::now();
        let viewer = manager.open(source).await.unwrap();
        assert!(started.elapsed() < Duration::from_secs(2));
        assert_eq!(hits.load(Ordering::SeqCst), 1);
        assert_eq!(
            viewer.active_stream().stream_id().as_deref(),
            Some("stream-b")
        );
        assert_eq!(
            manager.provider_snapshot("pool-a").unwrap().active_sessions,
            0,
            "a failed pool must release its lease"
        );
        assert_eq!(
            manager.provider_snapshot("pool-b").unwrap().active_sessions,
            1
        );
        let mut stream = viewer.into_byte_stream();
        let bytes = tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                let bytes = stream.next().await.unwrap().unwrap();
                if !media_labels(&bytes).is_empty() {
                    break bytes;
                }
            }
        })
        .await
        .expect("the alternate pool must feed the viewer");
        assert!(media_labels(&bytes).iter().all(|label| *label >= 100));
        drop(stream);
    }

    #[tokio::test]
    async fn cross_pool_startup_skips_a_full_pool_and_respects_each_cap() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let primary_hits = Arc::new(AtomicUsize::new(0));
        let alternate_hits = Arc::new(AtomicUsize::new(0));
        let primary = live_ts_upstream(1, Arc::clone(&primary_hits)).await;
        let alternate = live_ts_upstream(100, Arc::clone(&alternate_hits)).await;
        let manager = HttpTsSessionManager::new(Client::new());
        manager.configure_provider(ProviderSpec::new("pool-a", 1));
        manager.configure_provider(ProviderSpec::new("pool-b", 1));

        let occupier = manager
            .open(native_ts_source(
                HttpTsSessionKey::new("pool-a", "occupier", 1),
                primary.clone(),
                MpegTsRingConfig::new(32, 32).unwrap(),
            ))
            .await
            .unwrap();
        assert_eq!(primary_hits.load(Ordering::SeqCst), 1);

        let linked_source = |channel: &str| {
            let mut source = native_ts_source(
                HttpTsSessionKey::new("pool-a", channel, 1),
                primary.clone(),
                MpegTsRingConfig::new(32, 32).unwrap(),
            );
            source.add_alternate(HttpTsEndpoint::for_provider("pool-b", alternate.clone()));
            source
        };
        let viewer = manager.open(linked_source("network-one")).await.unwrap();
        assert_eq!(
            primary_hits.load(Ordering::SeqCst),
            1,
            "a full pool must not receive a request"
        );
        assert_eq!(alternate_hits.load(Ordering::SeqCst), 1);
        assert_eq!(
            manager.provider_snapshot("pool-b").unwrap().active_sessions,
            1
        );

        // Both pools are now full. A third channel cannot start.
        let error = manager
            .try_open(linked_source("network-two"))
            .await
            .unwrap_err();
        assert!(
            matches!(
                error,
                SessionStartError::Provider(AcquireError::AtCapacity { .. })
            ),
            "{error:?}"
        );
        assert_eq!(alternate_hits.load(Ordering::SeqCst), 1);

        // A caller that can wait gets the first pool when it frees a slot.
        let mut waiting = linked_source("network-three");
        waiting.set_startup_timeout(Duration::from_secs(5));
        let waiter = tokio::spawn({
            let manager = manager.clone();
            async move { manager.open(waiting).await }
        });
        tokio::time::sleep(Duration::from_millis(50)).await;
        drop(occupier);
        let late_viewer = tokio::time::timeout(Duration::from_secs(2), waiter)
            .await
            .expect("the waiting start must finish after a slot frees")
            .unwrap()
            .unwrap();
        assert_eq!(primary_hits.load(Ordering::SeqCst), 2);
        drop(late_viewer);
        drop(viewer);
    }

    #[tokio::test]
    async fn cross_pool_startup_moves_to_the_next_pool_after_a_client_error() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let refused_hits = Arc::new(AtomicUsize::new(0));
        let alternate_hits = Arc::new(AtomicUsize::new(0));
        let refused =
            startup_status_upstream(reqwest::StatusCode::NOT_FOUND, Arc::clone(&refused_hits))
                .await;
        let alternate = live_ts_upstream(100, Arc::clone(&alternate_hits)).await;
        let manager = HttpTsSessionManager::new(Client::new());
        manager.configure_provider(ProviderSpec::new("pool-a", 1));
        manager.configure_provider(ProviderSpec::new("pool-b", 1));
        let mut source = native_ts_source(
            HttpTsSessionKey::new("pool-a", "cross-pool-not-found", 1),
            refused,
            MpegTsRingConfig::new(32, 32).unwrap(),
        );
        source.add_alternate(HttpTsEndpoint::for_provider("pool-b", alternate));

        let viewer = manager.open(source).await.unwrap();
        assert_eq!(refused_hits.load(Ordering::SeqCst), 1);
        assert_eq!(alternate_hits.load(Ordering::SeqCst), 1);
        assert_eq!(
            manager.provider_snapshot("pool-a").unwrap().active_sessions,
            0
        );
        drop(viewer);
    }

    #[test]
    fn the_last_url_attempt_uses_the_remaining_startup_time() {
        let deadline = Instant::now() + Duration::from_secs(10);
        assert_eq!(
            url_attempt_deadline(deadline, Duration::from_secs(1), true),
            deadline
        );
        assert!(url_attempt_deadline(deadline, Duration::from_secs(1), false) < deadline);
        let near = Instant::now() + Duration::from_millis(10);
        assert_eq!(
            url_attempt_deadline(near, Duration::from_secs(5), false),
            near
        );
    }

    #[tokio::test]
    async fn native_startup_does_not_use_another_pool_or_retry_a_client_error() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let other_pool_hits = Arc::new(AtomicUsize::new(0));
        let other_pool =
            startup_status_upstream(reqwest::StatusCode::OK, Arc::clone(&other_pool_hits)).await;
        let mut refused = native_ts_source(
            HttpTsSessionKey::new("pool-a", "startup-other-pool", 1),
            "http://127.0.0.1:1/live",
            MpegTsRingConfig::new(32, 32).unwrap(),
        );
        refused.add_alternate(HttpTsEndpoint::for_provider("pool-b", other_pool));
        assert!(open_primary_pool(&Client::new(), &refused).await.is_err());
        assert_eq!(other_pool_hits.load(Ordering::SeqCst), 0);

        let primary_hits = Arc::new(AtomicUsize::new(0));
        let alternate_hits = Arc::new(AtomicUsize::new(0));
        let primary =
            startup_status_upstream(reqwest::StatusCode::FORBIDDEN, Arc::clone(&primary_hits))
                .await;
        let alternate =
            startup_status_upstream(reqwest::StatusCode::OK, Arc::clone(&alternate_hits)).await;
        let mut forbidden = native_ts_source(
            HttpTsSessionKey::new("pool-a", "startup-forbidden", 1),
            primary,
            MpegTsRingConfig::new(32, 32).unwrap(),
        );
        forbidden.add_alternate(HttpTsEndpoint::new(alternate));
        assert!(open_primary_pool(&Client::new(), &forbidden).await.is_err());
        assert_eq!(primary_hits.load(Ordering::SeqCst), 1);
        assert_eq!(alternate_hits.load(Ordering::SeqCst), 0);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    #[allow(clippy::too_many_lines)]
    async fn same_pool_failover_retains_one_lease_and_recovers() {
        use std::{
            collections::HashMap,
            convert::Infallible,
            sync::{Arc, Mutex},
        };

        use axum::{
            Router,
            body::Body,
            extract::{Path, State},
            routing::get,
        };
        use tokio::{net::TcpListener, sync::Notify, time::timeout};

        #[derive(Clone)]
        struct RecoveryState {
            requests: Arc<Mutex<HashMap<String, usize>>>,
            end_primary: Arc<Notify>,
        }

        async fn upstream(Path(source): Path<String>, State(state): State<RecoveryState>) -> Body {
            *state
                .requests
                .lock()
                .unwrap()
                .entry(source.clone())
                .or_default() += 1;
            let base = match source.as_str() {
                "primary" => 1,
                "alternate" => 100,
                _ => unreachable!(),
            };
            let stream = async_stream::stream! {
                yield Ok::<_, Infallible>(labelled_generation(base));
                if source == "primary" {
                    state.end_primary.notified().await;
                    return;
                }
                let mut next = base + 2;
                loop {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                    yield Ok::<_, Infallible>(labelled_generation(next));
                    next = next.saturating_add(2);
                }
            };
            Body::from_stream(stream)
        }

        async fn next_media(stream: &mut ViewerByteStream) -> Bytes {
            loop {
                let bytes = timeout(Duration::from_secs(2), stream.next())
                    .await
                    .expect("viewer must remain live during same-pool recovery")
                    .expect("viewer stream must remain open")
                    .expect("same-pool recovery must not surface an error");
                if !bytes
                    .chunks_exact(MPEG_TS_PACKET_SIZE)
                    .all(|packet| packet_pid(packet) == 0x1fff)
                {
                    return bytes;
                }
            }
        }

        let state = RecoveryState {
            requests: Arc::new(Mutex::new(HashMap::new())),
            end_primary: Arc::new(Notify::new()),
        };
        let app = Router::new()
            .route("/{source}", get(upstream))
            .with_state(state.clone());
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        let manager = HttpTsSessionManager::new(Client::new());
        manager.configure_provider(ProviderSpec::new("shared-pool", 2));
        let recovery = RecoveryPolicy::new(
            Duration::from_millis(500),
            Duration::from_millis(5),
            Duration::from_millis(5),
            Duration::from_millis(100),
        )
        .unwrap();
        let mut source = native_ts_source(
            HttpTsSessionKey::new("shared-pool", "same-pool-flaky", 1),
            format!("http://{address}/primary?token=primary-secret"),
            MpegTsRingConfig::new(32, 32).unwrap(),
        );
        // The alternate endpoint omits an explicit pool, so it inherits the
        // source key pool. Both endpoints share one provider lease.
        let mut alternate =
            HttpTsEndpoint::new(format!("http://{address}/alternate?token=alternate-secret"));
        alternate.set_stream_id("stream-b");
        source.add_alternate(alternate);
        source.set_stream_id("stream-a");
        source.set_recovery_policy(recovery);

        let first = manager.open(source.clone()).await.unwrap();
        let active = first.active_stream();
        assert_eq!(active.stream_id().as_deref(), Some("stream-a"));
        let second = manager.open(source).await.unwrap();
        assert_eq!(first.lease_id(), second.lease_id());
        assert_eq!(
            manager
                .provider_snapshot("shared-pool")
                .unwrap()
                .active_sessions,
            1
        );

        let mut first = first.into_byte_stream();
        let mut second = second.into_byte_stream();
        let initial = next_media(&mut first).await;
        let _ = next_media(&mut second).await;
        assert!(media_labels(&initial).iter().all(|label| *label < 100));

        state.end_primary.notify_waiters();
        let resumed = next_media(&mut first).await;
        let _ = next_media(&mut second).await;
        assert!(
            media_labels(&resumed).iter().all(|label| *label >= 100),
            "same-pool failover must resume from the alternate endpoint"
        );
        assert_eq!(active.stream_id().as_deref(), Some("stream-b"));

        timeout(Duration::from_secs(2), async {
            loop {
                let snapshot = manager
                    .list_snapshots()
                    .into_iter()
                    .next()
                    .expect("the shared session must remain live");
                if snapshot.state == SessionState::Streaming && snapshot.upstream_generation == 1 {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("same-pool failover must recover");

        let snapshot = manager
            .list_snapshots()
            .into_iter()
            .next()
            .expect("the shared session must remain live");
        assert_eq!(snapshot.failover_attempts, 1);
        assert_eq!(snapshot.reconnect_attempts, 1);
        let pool = manager.provider_snapshot("shared-pool").unwrap();
        assert_eq!(
            pool.active_sessions, 1,
            "same-pool failover must not acquire a second lease"
        );
        assert_eq!(pool.high_watermark, 1);

        let requests = state.requests.lock().unwrap();
        assert_eq!(requests.get("primary"), Some(&1));
        assert_eq!(requests.get("alternate"), Some(&1));
        drop(requests);

        drop(first);
        drop(second);
        server.abort();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    #[allow(clippy::too_many_lines)]
    async fn provider_capacity_during_recovery_retries_and_recovers_via_primary() {
        use std::{
            collections::HashMap,
            convert::Infallible,
            sync::{Arc, Mutex},
        };

        use axum::{
            Router,
            body::Body,
            extract::{Path, State},
            routing::get,
        };
        use tokio::{net::TcpListener, sync::Notify, time::timeout};

        #[derive(Clone)]
        struct RecoveryState {
            requests: Arc<Mutex<HashMap<String, usize>>>,
            end_primary: Arc<Notify>,
        }

        async fn upstream(Path(source): Path<String>, State(state): State<RecoveryState>) -> Body {
            let request_number = {
                let mut requests = state.requests.lock().unwrap();
                let count = requests.entry(source.clone()).or_default();
                *count += 1;
                *count
            };
            let base = match source.as_str() {
                "primary" if request_number == 1 => 1,
                "primary" => 5,
                "alternate" => 100,
                "occupier" => 200,
                _ => unreachable!(),
            };
            let stream = async_stream::stream! {
                yield Ok::<_, Infallible>(labelled_generation(base));
                if source == "primary" && request_number == 1 {
                    state.end_primary.notified().await;
                    return;
                }
                let mut next = base + 2;
                loop {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                    yield Ok::<_, Infallible>(labelled_generation(next));
                    next = next.saturating_add(2);
                }
            };
            Body::from_stream(stream)
        }

        async fn next_media(stream: &mut ViewerByteStream) -> Bytes {
            loop {
                let bytes = timeout(Duration::from_secs(2), stream.next())
                    .await
                    .expect("viewer must remain live during capacity-constrained recovery")
                    .expect("viewer stream must remain open")
                    .expect("recovery must not surface an error");
                if !bytes
                    .chunks_exact(MPEG_TS_PACKET_SIZE)
                    .all(|packet| packet_pid(packet) == 0x1fff)
                {
                    return bytes;
                }
            }
        }

        let state = RecoveryState {
            requests: Arc::new(Mutex::new(HashMap::new())),
            end_primary: Arc::new(Notify::new()),
        };
        let app = Router::new()
            .route("/{source}", get(upstream))
            .with_state(state.clone());
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        let manager = HttpTsSessionManager::new(Client::new());
        manager.configure_provider(ProviderSpec::new("primary-pool", 1));
        manager.configure_provider(ProviderSpec::new("alternate-pool", 1));

        // Occupy the alternate pool so recovery cannot acquire a second lease.
        let occupier = native_ts_source(
            HttpTsSessionKey::new("alternate-pool", "occupier", 1),
            format!("http://{address}/occupier"),
            MpegTsRingConfig::new(32, 32).unwrap(),
        );
        let occupier_viewer = manager.open(occupier).await.unwrap();
        assert_eq!(
            manager
                .provider_snapshot("alternate-pool")
                .unwrap()
                .active_sessions,
            1
        );

        let recovery = RecoveryPolicy::new(
            Duration::from_millis(800),
            Duration::from_millis(5),
            Duration::from_millis(5),
            Duration::from_millis(100),
        )
        .unwrap();
        let mut flaky = native_ts_source(
            HttpTsSessionKey::new("primary-pool", "capacity-flaky", 1),
            format!("http://{address}/primary?token=primary-secret"),
            MpegTsRingConfig::new(32, 32).unwrap(),
        );
        flaky.add_alternate(HttpTsEndpoint::for_provider(
            "alternate-pool",
            format!("http://{address}/alternate?token=alternate-secret"),
        ));
        flaky.set_recovery_policy(recovery);

        let first = manager.open(flaky.clone()).await.unwrap();
        let second = manager.open(flaky).await.unwrap();
        let mut first = first.into_byte_stream();
        let mut second = second.into_byte_stream();
        let initial = next_media(&mut first).await;
        let _ = next_media(&mut second).await;
        assert!(media_labels(&initial).iter().all(|label| *label < 5));

        state.end_primary.notify_waiters();
        let resumed = next_media(&mut first).await;
        let _ = next_media(&mut second).await;
        assert!(
            media_labels(&resumed)
                .iter()
                .all(|label| *label >= 5 && *label < 100),
            "recovery must resume from the primary after the alternate pool rejected capacity"
        );

        timeout(Duration::from_secs(2), async {
            loop {
                let snapshot = manager
                    .list_snapshots()
                    .into_iter()
                    .find(|snapshot| snapshot.key.source_id.as_ref() == "capacity-flaky")
                    .expect("the flaky session must remain live");
                if snapshot.state == SessionState::Streaming {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("recovery must succeed after capacity rejection");

        let snapshot = manager
            .list_snapshots()
            .into_iter()
            .find(|snapshot| snapshot.key.source_id.as_ref() == "capacity-flaky")
            .expect("the flaky session must remain live");
        assert!(
            snapshot.reconnect_attempts >= 2,
            "recovery must retry after the alternate pool rejects capacity"
        );
        let alternate_pool = manager.provider_snapshot("alternate-pool").unwrap();
        assert_eq!(alternate_pool.active_sessions, 1);
        assert_eq!(alternate_pool.high_watermark, 1);

        let requests = state.requests.lock().unwrap();
        assert_eq!(
            requests.get("primary"),
            Some(&2),
            "the primary must serve the initial and recovery requests"
        );
        assert_eq!(
            requests.get("alternate"),
            None,
            "capacity rejection must prevent any alternate HTTP request"
        );
        drop(requests);

        drop(first);
        drop(second);
        drop(occupier_viewer);
        server.abort();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    #[allow(clippy::too_many_lines)]
    async fn recovery_response_timeout_expires_with_typed_http_failures() {
        use std::convert::Infallible;

        use axum::{
            Router,
            body::Body,
            extract::State,
            response::{IntoResponse, Response},
            routing::get,
        };
        use tokio::{net::TcpListener, sync::Notify, time::timeout};

        #[derive(Clone)]
        struct TimeoutState {
            requests: Arc<AtomicUsize>,
            end_initial: Arc<Notify>,
        }

        async fn upstream(State(state): State<TimeoutState>) -> Response {
            let request = state.requests.fetch_add(1, Ordering::SeqCst);
            if request == 0 {
                let stream = async_stream::stream! {
                    yield Ok::<_, Infallible>(labelled_generation(1));
                    state.end_initial.notified().await;
                };
                return Body::from_stream(stream).into_response();
            }
            // Recovery requests never respond; they exceed the startup timeout.
            std::future::pending::<Response>().await
        }

        let state = TimeoutState {
            requests: Arc::new(AtomicUsize::new(0)),
            end_initial: Arc::new(Notify::new()),
        };
        let app = Router::new()
            .route("/live", get(upstream))
            .with_state(state.clone());
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        let manager = HttpTsSessionManager::new(Client::new());
        manager.configure_provider(ProviderSpec::new("provider", 1));
        let mut source = native_ts_source(
            HttpTsSessionKey::new("provider", "hangs", 1),
            format!("http://{address}/live?token=provider-secret"),
            MpegTsRingConfig::new(32, 32).unwrap(),
        );
        source.set_startup_timeout(Duration::from_millis(40));
        source.set_recovery_policy(
            RecoveryPolicy::new(
                Duration::from_millis(300),
                Duration::from_millis(5),
                Duration::from_millis(20),
                Duration::from_millis(30),
            )
            .unwrap(),
        );
        let viewer = manager.open(source).await.unwrap();
        let mut stream = viewer.into_byte_stream();
        let initial = timeout(Duration::from_secs(1), stream.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert_eq!(packet_pid(&initial[..MPEG_TS_PACKET_SIZE]), 0);
        state.end_initial.notify_waiters();

        let attempts = timeout(Duration::from_secs(2), async {
            loop {
                match stream.next().await {
                    Some(Ok(_)) => {}
                    Some(Err(ViewerStreamError::RecoveryExpired { attempts })) => break attempts,
                    event => panic!("unexpected recovery-timeout event: {event:?}"),
                }
            }
        })
        .await
        .expect("bounded recovery must expire when responses hang");

        let snapshot = manager
            .list_snapshots()
            .into_iter()
            .next()
            .expect("the session must remain observable until expiry");
        assert_eq!(snapshot.state, SessionState::Failed);
        assert_eq!(
            snapshot.last_failure,
            Some(SessionFailureKind::RecoveryExpired)
        );
        assert_eq!(snapshot.reconnect_attempts, attempts);
        assert!(
            snapshot.failure_count >= 2,
            "the initial failure and at least one timeout must be recorded"
        );
        assert!(
            state.requests.load(Ordering::SeqCst) > 1,
            "recovery must attempt more than one request before expiry"
        );
        assert!(!format!("{snapshot:?}").contains("provider-secret"));

        drop(stream);
        server.abort();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    #[allow(clippy::too_many_lines)]
    async fn keepalive_null_packets_respect_the_configured_interval() {
        use std::convert::Infallible;

        use axum::{
            Router,
            body::Body,
            extract::State,
            response::{IntoResponse, Response},
            routing::get,
        };
        use tokio::{net::TcpListener, sync::Notify, time::timeout};

        #[derive(Clone)]
        struct KeepaliveState {
            requests: Arc<AtomicUsize>,
            end_initial: Arc<Notify>,
        }

        async fn upstream(State(state): State<KeepaliveState>) -> Response {
            let request = state.requests.fetch_add(1, Ordering::SeqCst);
            if request == 0 {
                let stream = async_stream::stream! {
                    yield Ok::<_, Infallible>(labelled_generation(1));
                    state.end_initial.notified().await;
                };
                return Body::from_stream(stream).into_response();
            }
            std::future::pending::<Response>().await
        }

        let state = KeepaliveState {
            requests: Arc::new(AtomicUsize::new(0)),
            end_initial: Arc::new(Notify::new()),
        };
        let app = Router::new()
            .route("/live", get(upstream))
            .with_state(state.clone());
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        let manager = HttpTsSessionManager::new(Client::new());
        manager.configure_provider(ProviderSpec::new("provider", 1));
        let mut source = native_ts_source(
            HttpTsSessionKey::new("provider", "keepalive-timing", 1),
            format!("http://{address}/live?token=provider-secret"),
            MpegTsRingConfig::new(64, 64).unwrap(),
        );
        source.set_startup_timeout(Duration::from_millis(30));
        let keepalive_interval = Duration::from_millis(50);
        source.set_recovery_policy(
            RecoveryPolicy::new(
                Duration::from_millis(500),
                Duration::from_millis(10),
                keepalive_interval,
                Duration::from_millis(30),
            )
            .unwrap(),
        );
        let viewer = manager.open(source).await.unwrap();
        let mut stream = viewer.into_byte_stream();
        let initial = timeout(Duration::from_secs(1), stream.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert_eq!(packet_pid(&initial[..MPEG_TS_PACKET_SIZE]), 0);
        state.end_initial.notify_waiters();

        let mut null_packets = 0_u32;
        let attempts = timeout(Duration::from_secs(2), async {
            loop {
                match stream.next().await {
                    Some(Ok(bytes)) => {
                        assert_eq!(bytes.len() % MPEG_TS_PACKET_SIZE, 0);
                        if bytes
                            .chunks_exact(MPEG_TS_PACKET_SIZE)
                            .all(|packet| packet_pid(packet) == 0x1fff)
                        {
                            null_packets = null_packets.saturating_add(
                                u32::try_from(bytes.len() / MPEG_TS_PACKET_SIZE)
                                    .unwrap_or(u32::MAX),
                            );
                        }
                    }
                    Some(Err(ViewerStreamError::RecoveryExpired { attempts })) => break attempts,
                    event => panic!("unexpected keepalive-timing event: {event:?}"),
                }
            }
        })
        .await
        .expect("bounded recovery must expire");

        // The recovery window is 500 ms and the keepalive interval is 50 ms.
        // Assert a bounded range so the test stays deterministic across CI
        // schedulers while it still verifies interval-paced emission.
        assert!(
            null_packets >= 3,
            "keepalive must emit null packets at the configured interval; saw {null_packets}"
        );
        assert!(
            null_packets <= 20,
            "keepalive must not emit null packets faster than the configured interval; saw {null_packets}"
        );
        assert!(attempts > 0);

        drop(stream);
        server.abort();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    #[allow(clippy::too_many_lines)]
    async fn multi_alternate_sequencing_cycles_to_the_second_alternate() {
        use std::{
            collections::HashMap,
            convert::Infallible,
            sync::{Arc, Mutex},
        };

        use axum::{
            Router,
            body::Body,
            extract::{Path, State},
            http::StatusCode,
            response::{IntoResponse, Response},
            routing::get,
        };
        use tokio::{net::TcpListener, sync::Notify, time::timeout};

        #[derive(Clone)]
        struct SequencingState {
            requests: Arc<Mutex<HashMap<String, usize>>>,
            end_primary: Arc<Notify>,
        }

        async fn upstream(
            Path(source): Path<String>,
            State(state): State<SequencingState>,
        ) -> Response {
            *state
                .requests
                .lock()
                .unwrap()
                .entry(source.clone())
                .or_default() += 1;
            match source.as_str() {
                "primary" => {
                    let stream = async_stream::stream! {
                        yield Ok::<_, Infallible>(labelled_generation(1));
                        state.end_primary.notified().await;
                    };
                    Body::from_stream(stream).into_response()
                }
                "alternate-one" => (StatusCode::SERVICE_UNAVAILABLE, Body::empty()).into_response(),
                "alternate-two" => {
                    let stream = async_stream::stream! {
                        let mut next = 200_u32;
                        loop {
                            yield Ok::<_, Infallible>(labelled_generation(next));
                            next = next.saturating_add(2);
                            tokio::time::sleep(Duration::from_millis(10)).await;
                        }
                    };
                    Body::from_stream(stream).into_response()
                }
                _ => unreachable!(),
            }
        }

        async fn next_media(stream: &mut ViewerByteStream) -> Bytes {
            loop {
                let bytes = timeout(Duration::from_secs(2), stream.next())
                    .await
                    .expect("viewer must remain live during multi-alternate recovery")
                    .expect("viewer stream must remain open")
                    .expect("multi-alternate recovery must not surface an error");
                if !bytes
                    .chunks_exact(MPEG_TS_PACKET_SIZE)
                    .all(|packet| packet_pid(packet) == 0x1fff)
                {
                    return bytes;
                }
            }
        }

        let state = SequencingState {
            requests: Arc::new(Mutex::new(HashMap::new())),
            end_primary: Arc::new(Notify::new()),
        };
        let app = Router::new()
            .route("/{source}", get(upstream))
            .with_state(state.clone());
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        let manager = HttpTsSessionManager::new(Client::new());
        manager.configure_provider(ProviderSpec::new("primary-pool", 1));
        manager.configure_provider(ProviderSpec::new("alternate-pool", 2));
        let recovery = RecoveryPolicy::new(
            Duration::from_millis(800),
            Duration::from_millis(5),
            Duration::from_millis(5),
            Duration::from_millis(100),
        )
        .unwrap();
        let mut source = native_ts_source(
            HttpTsSessionKey::new("primary-pool", "multi-alternate", 1),
            format!("http://{address}/primary?token=primary-secret"),
            MpegTsRingConfig::new(32, 32).unwrap(),
        );
        source.add_alternate(HttpTsEndpoint::for_provider(
            "alternate-pool",
            format!("http://{address}/alternate-one?token=alt-one-secret"),
        ));
        source.add_alternate(HttpTsEndpoint::for_provider(
            "alternate-pool",
            format!("http://{address}/alternate-two?token=alt-two-secret"),
        ));
        source.set_recovery_policy(recovery);

        let first = manager.open(source.clone()).await.unwrap();
        let second = manager.open(source).await.unwrap();
        let mut first = first.into_byte_stream();
        let mut second = second.into_byte_stream();
        let initial = next_media(&mut first).await;
        let _ = next_media(&mut second).await;
        assert!(media_labels(&initial).iter().all(|label| *label < 100));

        state.end_primary.notify_waiters();
        let resumed = next_media(&mut first).await;
        let _ = next_media(&mut second).await;
        assert!(
            media_labels(&resumed).iter().all(|label| *label >= 200),
            "recovery must sequence past the failed first alternate to the second"
        );

        timeout(Duration::from_secs(2), async {
            loop {
                let snapshot = manager
                    .list_snapshots()
                    .into_iter()
                    .find(|snapshot| snapshot.key.source_id.as_ref() == "multi-alternate")
                    .expect("the session must remain live");
                if snapshot.state == SessionState::Streaming {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("multi-alternate recovery must complete");

        let snapshot = manager
            .list_snapshots()
            .into_iter()
            .find(|snapshot| snapshot.key.source_id.as_ref() == "multi-alternate")
            .expect("the session must remain live");
        assert_eq!(
            snapshot.reconnect_attempts, 2,
            "recovery must try the first alternate then the second"
        );
        assert_eq!(snapshot.failover_attempts, 2);

        let requests = state.requests.lock().unwrap();
        assert_eq!(requests.get("primary"), Some(&1));
        assert_eq!(requests.get("alternate-one"), Some(&1));
        assert_eq!(requests.get("alternate-two"), Some(&1));
        drop(requests);

        drop(first);
        drop(second);
        server.abort();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    #[allow(clippy::too_many_lines)]
    async fn resumed_generation_boundary_includes_pat_then_pmt_before_media() {
        use std::{convert::Infallible, sync::Arc};

        use axum::{
            Router,
            body::Body,
            extract::State,
            response::{IntoResponse, Response},
            routing::get,
        };
        use tokio::{net::TcpListener, sync::Notify, time::timeout};

        #[derive(Clone)]
        struct BoundaryState {
            end_primary: Arc<Notify>,
        }

        async fn upstream(State(state): State<BoundaryState>) -> Response {
            let stream = async_stream::stream! {
                yield Ok::<_, Infallible>(labelled_generation(1));
                state.end_primary.notified().await;
            };
            Body::from_stream(stream).into_response()
        }

        let state = BoundaryState {
            end_primary: Arc::new(Notify::new()),
        };
        let app = Router::new()
            .route("/primary", get(upstream))
            .with_state(state.clone());
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        let manager = HttpTsSessionManager::new(Client::new());
        manager.configure_provider(ProviderSpec::new("provider", 1));
        manager.configure_provider(ProviderSpec::new("alternate-provider", 1));
        let recovery = RecoveryPolicy::new(
            Duration::from_millis(500),
            Duration::from_millis(5),
            Duration::from_millis(5),
            Duration::from_millis(100),
        )
        .unwrap();
        let mut source = native_ts_source(
            HttpTsSessionKey::new("provider", "boundary", 1),
            format!("http://{address}/primary?token=primary-secret"),
            MpegTsRingConfig::new(32, 32).unwrap(),
        );
        source.add_alternate(HttpTsEndpoint::for_provider(
            "alternate-provider",
            format!("http://{address}/primary?token=alternate-secret"),
        ));
        source.set_recovery_policy(recovery);

        let viewer = manager.open(source).await.unwrap();
        let mut stream = viewer.into_byte_stream();

        // Drain the initial generation until the first non-null media chunk.
        let mut saw_initial = false;
        let initial = timeout(Duration::from_secs(2), async {
            loop {
                let bytes = stream
                    .next()
                    .await
                    .expect("initial stream must remain open")
                    .expect("initial stream must not error");
                if bytes
                    .chunks_exact(MPEG_TS_PACKET_SIZE)
                    .any(|packet| packet_pid(packet) != 0x1fff)
                {
                    saw_initial = true;
                    return bytes;
                }
            }
        })
        .await
        .expect("initial media must arrive");
        assert!(saw_initial);
        // The initial generation must also start with PAT then PMT.
        assert_eq!(packet_pid(&initial[..MPEG_TS_PACKET_SIZE]), 0);
        assert_eq!(
            packet_pid(&initial[MPEG_TS_PACKET_SIZE..2 * MPEG_TS_PACKET_SIZE]),
            TEST_PMT_PID
        );

        state.end_primary.notify_waiters();

        // Collect the resumed generation. Skip null keepalive packets and
        // gather the first non-null chunk so the boundary is observable.
        let resumed = timeout(Duration::from_secs(2), async {
            loop {
                match stream.next().await {
                    Some(Ok(bytes)) => {
                        if bytes
                            .chunks_exact(MPEG_TS_PACKET_SIZE)
                            .any(|packet| packet_pid(packet) != 0x1fff)
                        {
                            return bytes;
                        }
                    }
                    Some(Err(error)) => panic!("recovery must not error: {error}"),
                    None => panic!("recovery must not close the viewer"),
                }
            }
        })
        .await
        .expect("resumed media must arrive after failover");

        let pids: Vec<u16> = resumed
            .chunks_exact(MPEG_TS_PACKET_SIZE)
            .map(packet_pid)
            .collect();
        assert_eq!(
            pids[0], 0,
            "the resumed generation must start with a PAT packet"
        );
        assert_eq!(
            pids[1], TEST_PMT_PID,
            "the resumed generation must include a PMT packet before any media"
        );
        assert!(
            pids.contains(&TEST_VIDEO_PID),
            "the resumed generation must include media packets after PAT and PMT"
        );
        // No media packet may appear before both PAT and PMT.
        let media_index = pids
            .iter()
            .position(|pid| *pid == TEST_VIDEO_PID)
            .expect("media must be present");
        assert!(
            media_index >= 2,
            "PAT and PMT must precede the first media packet; saw media at index {media_index}"
        );

        let snapshot = manager
            .list_snapshots()
            .into_iter()
            .next()
            .expect("the session must remain live");
        assert_eq!(snapshot.upstream_generation, 1);
        assert_eq!(snapshot.reconnect_attempts, 1);

        drop(stream);
        server.abort();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    #[allow(clippy::too_many_lines)]
    async fn native_http_ts_two_viewers_share_one_session_wrap_ring_without_restart_and_shutdown_within_two_seconds()
     {
        use std::convert::Infallible;

        use axum::{Router, body::Body, extract::State, http::header, routing::get};
        use tokio::{net::TcpListener, time::timeout};

        #[derive(Clone)]
        struct UpstreamState {
            requests: Arc<AtomicUsize>,
            disconnects: Arc<AtomicUsize>,
        }

        struct DisconnectGuard(Arc<AtomicUsize>);

        impl Drop for DisconnectGuard {
            fn drop(&mut self) {
                self.0.fetch_add(1, Ordering::SeqCst);
            }
        }

        async fn upstream(State(state): State<UpstreamState>) -> Body {
            state.requests.fetch_add(1, Ordering::SeqCst);
            let disconnects = Arc::clone(&state.disconnects);
            let stream = async_stream::stream! {
                let _guard = DisconnectGuard(disconnects);
                let mut id = 0_u32;
                loop {
                    yield Ok::<_, Infallible>(Bytes::copy_from_slice(&packet(id)));
                    id = id.wrapping_add(1);
                    tokio::time::sleep(Duration::from_millis(2)).await;
                }
            };
            Body::from_stream(stream)
        }

        let state = UpstreamState {
            requests: Arc::new(AtomicUsize::new(0)),
            disconnects: Arc::new(AtomicUsize::new(0)),
        };
        let app = Router::new()
            .route("/live.ts", get(upstream))
            .with_state(state.clone());
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        let manager = HttpTsSessionManager::new(Client::new());
        manager.configure_provider(ProviderSpec::new("provider", 1));
        let mut source = native_ts_source(
            HttpTsSessionKey::new("provider", "native-wrap", 1),
            format!("http://{address}/live.ts?username=provider-user&password=provider-password"),
            MpegTsRingConfig::new(3, 0).unwrap(),
        );
        source.headers_mut().insert(
            header::AUTHORIZATION,
            reqwest::header::HeaderValue::from_static("Bearer provider-secret"),
        );

        let first = manager.open(source.clone()).await.unwrap();
        let second = manager.open(source).await.unwrap();
        assert_eq!(first.lease_id(), second.lease_id());
        assert_eq!(first.input_adapter(), SessionInputAdapter::NativeTs);
        assert_eq!(second.input_adapter(), SessionInputAdapter::NativeTs);
        assert_eq!(state.requests.load(Ordering::SeqCst), 1);
        assert_eq!(
            manager
                .provider_snapshot("provider")
                .unwrap()
                .active_sessions,
            1
        );

        // Wait for the bounded ring to wrap while the single HTTP request keeps
        // streaming. A wrapped ring with one request proves no restart.
        timeout(Duration::from_secs(5), async {
            loop {
                let ring = first.ring_snapshot();
                if ring.first_sequence > 0
                    && ring.retained_packets == 3
                    && ring.closed.is_none()
                    && first.session_snapshot().state == SessionState::Streaming
                {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("the native ring must wrap without restarting the upstream");
        assert_eq!(
            state.requests.load(Ordering::SeqCst),
            1,
            "ring wrap must not restart the native HTTP request"
        );
        let diagnostics = format!("{:?}", manager.list_adapter_diagnostics());
        for secret in ["provider-user", "provider-password", "provider-secret"] {
            assert!(
                !diagnostics.contains(secret),
                "native diagnostics must not disclose {secret}"
            );
        }

        drop(first);
        assert_eq!(
            manager
                .provider_snapshot("provider")
                .unwrap()
                .active_sessions,
            1,
            "one remaining viewer must keep the shared session alive"
        );
        drop(second);
        timeout(Duration::from_secs(2), async {
            loop {
                if state.disconnects.load(Ordering::SeqCst) == 1
                    && manager
                        .provider_snapshot("provider")
                        .unwrap()
                        .active_sessions
                        == 0
                {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("the final native viewer must shut down within two seconds");
        assert_eq!(state.disconnects.load(Ordering::SeqCst), 1);

        server.abort();
    }

    #[cfg(unix)]
    #[allow(clippy::too_many_lines)]
    async fn fixed_adapter_ring_wrap_keeps_one_process_and_one_request(
        policy: InputAdapterPolicy,
        expected_adapter: SessionInputAdapter,
        upstream_is_live: bool,
    ) {
        use std::convert::Infallible;

        use axum::{
            Router,
            body::Body,
            extract::State,
            http::{HeaderMap, HeaderValue, header},
            response::Response,
            routing::get,
        };
        use tokio::{net::TcpListener, time::timeout};

        #[derive(Clone)]
        struct UpstreamState {
            requests: Arc<AtomicUsize>,
            disconnects: Arc<AtomicUsize>,
            fixture: Arc<Vec<u8>>,
            live: bool,
        }

        struct DisconnectGuard(Arc<AtomicUsize>);

        impl Drop for DisconnectGuard {
            fn drop(&mut self) {
                self.0.fetch_add(1, Ordering::SeqCst);
            }
        }

        async fn upstream(State(state): State<UpstreamState>, headers: HeaderMap) -> Response {
            assert_eq!(
                headers.get(header::AUTHORIZATION),
                Some(&HeaderValue::from_static("Bearer provider-secret"))
            );
            state.requests.fetch_add(1, Ordering::SeqCst);
            let stream = async_stream::stream! {
                let _guard = DisconnectGuard(Arc::clone(&state.disconnects));
                loop {
                    yield Ok::<_, Infallible>(Bytes::copy_from_slice(&state.fixture));
                    if !state.live {
                        return;
                    }
                    tokio::time::sleep(Duration::from_millis(2)).await;
                }
            };
            let mut response = Response::new(Body::from_stream(stream));
            response
                .headers_mut()
                .insert(header::CONTENT_TYPE, HeaderValue::from_static("video/mp2t"));
            response
        }

        let state = UpstreamState {
            requests: Arc::new(AtomicUsize::new(0)),
            disconnects: Arc::new(AtomicUsize::new(0)),
            fixture: Arc::new(fixed_adapter_fixture()),
            live: upstream_is_live,
        };
        let listener = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
            .await
            .unwrap();
        let address = listener.local_addr().unwrap();
        let server_state = state.clone();
        let server = tokio::spawn(async move {
            axum::serve(
                listener,
                Router::new()
                    .route("/live.ts", get(upstream))
                    .with_state(server_state),
            )
            .await
            .unwrap();
        });

        let manager = HttpTsSessionManager::new(Client::new());
        manager.configure_provider(ProviderSpec::new("provider", 1));
        let mut source = HttpTsSourceSpec::new(
            HttpTsSessionKey::new("provider", "wrap-channel", 1),
            format!("http://{address}/live.ts?username=provider-user&password=provider-password"),
            MpegTsRingConfig::new(3, 0).unwrap(),
        );
        source.set_adapter_policy(policy);
        source.headers_mut().insert(
            header::AUTHORIZATION,
            reqwest::header::HeaderValue::from_static("Bearer provider-secret"),
        );

        let first = manager.open(source.clone()).await.unwrap();
        let second = manager.open(source).await.unwrap();
        assert_eq!(first.lease_id(), second.lease_id());
        assert_eq!(first.input_adapter(), expected_adapter);
        assert_eq!(second.input_adapter(), expected_adapter);
        let diagnostics = manager.list_adapter_diagnostics();
        assert_eq!(diagnostics.len(), 1, "two viewers must share one process");
        assert!(diagnostics[0].process_id.is_some());
        assert_eq!(
            manager
                .provider_snapshot("provider")
                .unwrap()
                .active_sessions,
            1,
            "two viewers must share one provider slot"
        );

        // Wait for the bounded ring to wrap while one process keeps streaming.
        timeout(Duration::from_secs(5), async {
            loop {
                let ring = first.ring_snapshot();
                let wrapped = ring.next_sequence > 3 && ring.retained_packets == 3;
                let still_open = if upstream_is_live {
                    ring.closed.is_none()
                        && first.session_snapshot().state == SessionState::Streaming
                } else {
                    true
                };
                if wrapped && still_open {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("the fixed adapter must wrap its bounded ring without exit");
        if upstream_is_live {
            assert_eq!(
                state.requests.load(Ordering::SeqCst),
                1,
                "ring wrap must not restart the fixed adapter upstream request"
            );
        } else {
            // A finite upstream ends. The session then restarts the process for
            // its viewers, so more than one request is correct.
            assert!(state.requests.load(Ordering::SeqCst) >= 1);
        }
        let diagnostic_debug = format!("{:?}", manager.list_adapter_diagnostics());
        for secret in ["provider-user", "provider-password", "provider-secret"] {
            assert!(
                !diagnostic_debug.contains(secret),
                "fixed adapter diagnostics must not disclose {secret}"
            );
        }

        drop(first);
        drop(second);
        timeout(Duration::from_secs(2), async {
            loop {
                // Each upstream request ends with one disconnect.
                if state.disconnects.load(Ordering::SeqCst) == state.requests.load(Ordering::SeqCst)
                    && manager
                        .provider_snapshot("provider")
                        .unwrap()
                        .active_sessions
                        == 0
                {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("the final fixed adapter viewer must shut down within two seconds");

        server.abort();
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn ffmpeg_ring_wrap_does_not_restart_the_upstream() {
        fixed_adapter_ring_wrap_keeps_one_process_and_one_request(
            InputAdapterPolicy::Ffmpeg,
            SessionInputAdapter::Ffmpeg,
            true,
        )
        .await;
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn vlc_ring_wrap_does_not_restart_the_upstream() {
        fixed_adapter_ring_wrap_keeps_one_process_and_one_request(
            InputAdapterPolicy::Vlc,
            SessionInputAdapter::Vlc,
            false,
        )
        .await;
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn ended_process_input_restarts_for_remaining_viewers() {
        use axum::{
            Router,
            body::Body,
            extract::State,
            http::StatusCode,
            response::{IntoResponse, Response},
            routing::get,
        };
        use tokio::{net::TcpListener, time::timeout};

        #[derive(Clone)]
        struct UpstreamState {
            requests: Arc<AtomicUsize>,
            first_request: Arc<std::sync::Mutex<Option<std::time::Instant>>>,
            fixture: Arc<Vec<u8>>,
        }

        // The first response is finite media. The provider then refuses
        // requests for a while, so the adapter process gives up and exits.
        // After that the provider serves media again.
        async fn upstream(State(state): State<UpstreamState>) -> Response {
            state.requests.fetch_add(1, Ordering::SeqCst);
            let first = *state
                .first_request
                .lock()
                .unwrap()
                .get_or_insert_with(std::time::Instant::now);
            let outage = first.elapsed() > Duration::from_millis(1)
                && first.elapsed() < Duration::from_secs(6);
            if outage {
                return StatusCode::NOT_FOUND.into_response();
            }
            Response::new(Body::from(state.fixture.as_ref().clone()))
        }

        let state = UpstreamState {
            requests: Arc::new(AtomicUsize::new(0)),
            first_request: Arc::new(std::sync::Mutex::new(None)),
            fixture: Arc::new(fixed_adapter_fixture()),
        };
        let listener = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
            .await
            .unwrap();
        let address = listener.local_addr().unwrap();
        let server_state = state.clone();
        let server = tokio::spawn(async move {
            axum::serve(
                listener,
                Router::new()
                    .route("/live.ts", get(upstream))
                    .with_state(server_state),
            )
            .await
            .unwrap();
        });

        let manager = HttpTsSessionManager::new(Client::new());
        manager.configure_provider(ProviderSpec::new("provider", 1));
        let mut source = HttpTsSourceSpec::new(
            HttpTsSessionKey::new("provider", "restart-channel", 1),
            format!("http://{address}/live.ts"),
            MpegTsRingConfig::new(64, 0).unwrap(),
        );
        source.set_adapter_policy(InputAdapterPolicy::Ffmpeg);
        let viewer = manager.open(source).await.unwrap();
        let mut stream = viewer.into_byte_stream();
        let reader = tokio::spawn(async move { while stream.next().await.is_some() {} });

        timeout(Duration::from_secs(30), async {
            loop {
                let snapshot = manager
                    .list_snapshots()
                    .into_iter()
                    .next()
                    .expect("the session must stay registered while a viewer remains");
                if snapshot.reconnect_attempts >= 1
                    && snapshot.ring.generation >= 1
                    && snapshot.ring.next_sequence > 0
                    && snapshot.ring.closed.is_none()
                {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap_or_else(|_| {
            panic!(
                "an ended process input must restart while a viewer remains; requests={}, sessions={:?}",
                state.requests.load(Ordering::SeqCst),
                manager.list_snapshots(),
            )
        });
        assert_eq!(
            manager
                .provider_snapshot("provider")
                .unwrap()
                .active_sessions,
            1,
            "a restart must keep the one provider slot"
        );

        reader.abort();
        server.abort();
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    #[allow(clippy::too_many_lines)]
    async fn ended_process_input_moves_to_an_hls_stream_of_another_pool() {
        use std::collections::HashMap;

        use axum::{
            Router,
            body::Body,
            extract::{Path, State},
            http::{HeaderValue, StatusCode, header},
            response::{IntoResponse, Response},
            routing::get,
        };
        use tokio::{net::TcpListener, time::timeout};

        #[derive(Clone)]
        struct UpstreamState {
            requests: Arc<std::sync::Mutex<HashMap<String, usize>>>,
            fixture: Arc<Vec<u8>>,
        }

        // Pool A serves finite MPEG-TS one time and then refuses requests.
        // Pool B serves the same channel as HLS.
        async fn upstream(
            State(state): State<UpstreamState>,
            Path(path): Path<String>,
        ) -> Response {
            let hits = {
                let mut requests = state.requests.lock().unwrap();
                let hits = requests.entry(path.clone()).or_default();
                *hits += 1;
                *hits
            };
            match path.as_str() {
                "a/live.ts" if hits == 1 => {
                    Response::new(Body::from(state.fixture.as_ref().clone()))
                }
                "b/master.m3u8" => {
                    let mut response = Response::new(Body::from(
                        "#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-TARGETDURATION:1\n#EXT-X-MEDIA-SEQUENCE:0\n#EXTINF:1,Segment\nsegment.ts\n#EXT-X-ENDLIST\n",
                    ));
                    response.headers_mut().insert(
                        header::CONTENT_TYPE,
                        HeaderValue::from_static("application/vnd.apple.mpegurl"),
                    );
                    response
                }
                "b/segment.ts" => Response::new(Body::from(state.fixture.as_ref().clone())),
                _ => StatusCode::NOT_FOUND.into_response(),
            }
        }

        let state = UpstreamState {
            requests: Arc::new(std::sync::Mutex::new(HashMap::new())),
            fixture: Arc::new(fixed_adapter_fixture()),
        };
        let listener = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
            .await
            .unwrap();
        let address = listener.local_addr().unwrap();
        let server_state = state.clone();
        let server = tokio::spawn(async move {
            axum::serve(
                listener,
                Router::new()
                    .route("/{*path}", get(upstream))
                    .with_state(server_state),
            )
            .await
            .unwrap();
        });

        let manager = HttpTsSessionManager::new(Client::new());
        manager.configure_provider(ProviderSpec::new("pool-a", 1));
        manager.configure_provider(ProviderSpec::new("pool-b", 1));
        let mut source = HttpTsSourceSpec::new(
            HttpTsSessionKey::new("pool-a", "mixed-format-channel", 1),
            format!("http://{address}/a/live.ts"),
            MpegTsRingConfig::new(64, 0).unwrap(),
        );
        source.set_adapter_policy(InputAdapterPolicy::Ffmpeg);
        let mut hls =
            HttpTsEndpoint::for_provider("pool-b", format!("http://{address}/b/master.m3u8"));
        hls.set_input_format(BrokeredInputFormat::Hls(crate::HlsBrokerConfig::default()));
        hls.set_stream_id("stream-b");
        source.add_alternate(hls);
        source.set_stream_id("stream-a");
        let viewer = manager.open(source).await.unwrap();
        let active = viewer.active_stream();
        assert_eq!(active.stream_id().as_deref(), Some("stream-a"));
        let mut stream = viewer.into_byte_stream();
        let reader = tokio::spawn(async move { while stream.next().await.is_some() {} });

        timeout(Duration::from_secs(30), async {
            loop {
                let moved = manager
                    .provider_snapshot("pool-b")
                    .is_some_and(|snapshot| snapshot.active_sessions == 1);
                let snapshot = manager
                    .list_snapshots()
                    .into_iter()
                    .next()
                    .expect("the session must stay registered while a viewer remains");
                if moved
                    && snapshot.active_provider_pool_id.as_deref() == Some("pool-b")
                    && snapshot.ring.generation >= 1
                    && snapshot.ring.next_sequence > 0
                    && snapshot.ring.closed.is_none()
                {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap_or_else(|_| {
            panic!(
                "an ended MPEG-TS input must move to the HLS stream of the other pool; requests={:?}, sessions={:?}",
                state.requests.lock().unwrap(),
                manager.list_snapshots(),
            )
        });
        assert_eq!(
            manager.provider_snapshot("pool-a").unwrap().active_sessions,
            0,
            "the move must release the slot of the first pool"
        );
        assert_eq!(active.stream_id().as_deref(), Some("stream-b"));
        {
            let requests = state.requests.lock().unwrap();
            assert!(requests.get("b/master.m3u8").is_some_and(|hits| *hits >= 1));
            assert!(requests.get("b/segment.ts").is_some_and(|hits| *hits >= 1));
        }

        reader.abort();
        server.abort();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    #[allow(clippy::too_many_lines)]
    async fn silent_process_input_moves_to_an_hls_stream_of_another_pool() {
        use std::collections::HashMap;

        use axum::{
            Router,
            body::Body,
            extract::{Path, State},
            http::{HeaderValue, StatusCode, header},
            response::{IntoResponse, Response},
            routing::get,
        };
        use tokio::{net::TcpListener, time::timeout};

        #[derive(Clone)]
        struct UpstreamState {
            requests: Arc<std::sync::Mutex<HashMap<String, usize>>>,
            fixture: Arc<Vec<u8>>,
        }

        // Pool A accepts each request and then sends no data.
        // Pool B serves the same channel as HLS.
        async fn upstream(
            State(state): State<UpstreamState>,
            Path(path): Path<String>,
        ) -> Response {
            *state
                .requests
                .lock()
                .unwrap()
                .entry(path.clone())
                .or_default() += 1;
            match path.as_str() {
                "a/live.ts" => Response::new(Body::from_stream(futures_util::stream::pending::<
                    Result<bytes::Bytes, std::io::Error>,
                >())),
                "b/master.m3u8" => {
                    let mut response = Response::new(Body::from(
                        "#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-TARGETDURATION:1\n#EXT-X-MEDIA-SEQUENCE:0\n#EXTINF:1,Segment\nsegment.ts\n#EXT-X-ENDLIST\n",
                    ));
                    response.headers_mut().insert(
                        header::CONTENT_TYPE,
                        HeaderValue::from_static("application/vnd.apple.mpegurl"),
                    );
                    response
                }
                "b/segment.ts" => Response::new(Body::from(state.fixture.as_ref().clone())),
                _ => StatusCode::NOT_FOUND.into_response(),
            }
        }

        let state = UpstreamState {
            requests: Arc::new(std::sync::Mutex::new(HashMap::new())),
            fixture: Arc::new(fixed_adapter_fixture()),
        };
        let listener = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
            .await
            .unwrap();
        let address = listener.local_addr().unwrap();
        let server_state = state.clone();
        let server = tokio::spawn(async move {
            axum::serve(
                listener,
                Router::new()
                    .route("/{*path}", get(upstream))
                    .with_state(server_state),
            )
            .await
            .unwrap();
        });

        let manager = HttpTsSessionManager::new(Client::new());
        manager.configure_provider(ProviderSpec::new("pool-a", 1));
        manager.configure_provider(ProviderSpec::new("pool-b", 1));
        let mut source = HttpTsSourceSpec::new(
            HttpTsSessionKey::new("pool-a", "silent-channel", 1),
            format!("http://{address}/a/live.ts"),
            MpegTsRingConfig::new(64, 0).unwrap(),
        );
        source.set_adapter_policy(InputAdapterPolicy::Ffmpeg);
        // The stall limit is three read timeouts.
        source.set_read_timeout(Duration::from_secs(1));
        let mut hls =
            HttpTsEndpoint::for_provider("pool-b", format!("http://{address}/b/master.m3u8"));
        hls.set_input_format(BrokeredInputFormat::Hls(crate::HlsBrokerConfig::default()));
        source.add_alternate(hls);
        let viewer = manager.open(source).await.unwrap();
        let mut stream = viewer.into_byte_stream();
        let reader = tokio::spawn(async move { while stream.next().await.is_some() {} });

        timeout(Duration::from_secs(30), async {
            loop {
                let moved = manager
                    .provider_snapshot("pool-b")
                    .is_some_and(|snapshot| snapshot.active_sessions == 1);
                let snapshot = manager
                    .list_snapshots()
                    .into_iter()
                    .next()
                    .expect("the session must stay registered while a viewer remains");
                if moved
                    && snapshot.active_provider_pool_id.as_deref() == Some("pool-b")
                    && snapshot.ring.generation >= 1
                    && snapshot.ring.next_sequence > 0
                    && snapshot.ring.closed.is_none()
                {
                    // The silent pool A records no failure. The short HLS
                    // playlist of pool B can end, which is the only failure.
                    assert_ne!(
                        snapshot.first_failure,
                        Some(SessionFailureKind::UpstreamRead),
                        "a move before the first media must not record a failure"
                    );
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap_or_else(|_| {
            panic!(
                "a silent MPEG-TS input must move to the HLS stream of the other pool; requests={:?}, sessions={:?}",
                state.requests.lock().unwrap(),
                manager.list_snapshots(),
            )
        });
        assert_eq!(
            manager.provider_snapshot("pool-a").unwrap().active_sessions,
            0,
            "the move must release the slot of the first pool"
        );
        {
            let requests = state.requests.lock().unwrap();
            assert!(requests.get("b/master.m3u8").is_some_and(|hits| *hits >= 1));
            assert!(requests.get("b/segment.ts").is_some_and(|hits| *hits >= 1));
        }

        reader.abort();
        server.abort();
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    #[allow(clippy::too_many_lines)]
    async fn full_pools_are_skipped_during_process_recovery() {
        use axum::{
            Router,
            body::Body,
            extract::State,
            http::StatusCode,
            response::{IntoResponse, Response},
            routing::get,
        };
        use tokio::{net::TcpListener, time::timeout};

        #[derive(Clone)]
        struct UpstreamState {
            primary: Arc<AtomicUsize>,
            alternate: Arc<AtomicUsize>,
            fixture: Arc<Vec<u8>>,
        }

        async fn primary(State(state): State<UpstreamState>) -> Response {
            if state.primary.fetch_add(1, Ordering::SeqCst) == 0 {
                Response::new(Body::from(state.fixture.as_ref().clone()))
            } else {
                StatusCode::NOT_FOUND.into_response()
            }
        }

        async fn alternate(State(state): State<UpstreamState>) -> Response {
            state.alternate.fetch_add(1, Ordering::SeqCst);
            Response::new(Body::from(state.fixture.as_ref().clone()))
        }

        let state = UpstreamState {
            primary: Arc::new(AtomicUsize::new(0)),
            alternate: Arc::new(AtomicUsize::new(0)),
            fixture: Arc::new(fixed_adapter_fixture()),
        };
        let listener = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
            .await
            .unwrap();
        let address = listener.local_addr().unwrap();
        let server_state = state.clone();
        let server = tokio::spawn(async move {
            axum::serve(
                listener,
                Router::new()
                    .route("/a.ts", get(primary))
                    .route("/b.ts", get(alternate))
                    .with_state(server_state),
            )
            .await
            .unwrap();
        });

        let manager = HttpTsSessionManager::new(Client::new());
        manager.configure_provider(ProviderSpec::new("pool-a", 1));
        manager.configure_provider(ProviderSpec::new("pool-b", 1));
        // Another session holds the only slot of pool B.
        let occupier = manager
            .inner
            .providers
            .get("pool-b")
            .map(|broker| broker.clone())
            .unwrap()
            .try_acquire("occupier")
            .unwrap();
        let mut source = HttpTsSourceSpec::new(
            HttpTsSessionKey::new("pool-a", "full-alternate-channel", 1),
            format!("http://{address}/a.ts"),
            MpegTsRingConfig::new(64, 0).unwrap(),
        );
        source.set_adapter_policy(InputAdapterPolicy::Ffmpeg);
        source.add_alternate(HttpTsEndpoint::for_provider(
            "pool-b",
            format!("http://{address}/b.ts"),
        ));
        let viewer = manager.open(source).await.unwrap();
        let mut stream = viewer.into_byte_stream();
        let reader = tokio::spawn(async move { while stream.next().await.is_some() {} });

        // While pool B is full, recovery sends no request to it.
        timeout(Duration::from_secs(20), async {
            while state.primary.load(Ordering::SeqCst) < 3 {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("recovery must retry the primary pool");
        assert_eq!(state.alternate.load(Ordering::SeqCst), 0);

        // When pool B has a free slot, recovery moves to it.
        drop(occupier);
        timeout(Duration::from_secs(20), async {
            while state.alternate.load(Ordering::SeqCst) == 0 {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("recovery must use the alternate pool after it has a free slot");
        timeout(Duration::from_secs(5), async {
            while manager.provider_snapshot("pool-a").unwrap().active_sessions != 0 {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the move must release the slot of pool A");
        assert_eq!(
            manager.provider_snapshot("pool-b").unwrap().active_sessions,
            1
        );

        reader.abort();
        server.abort();
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    #[allow(clippy::too_many_lines)]
    async fn ended_process_input_restarts_while_a_lagging_viewer_drains() {
        use axum::{Router, body::Body, extract::State, response::Response, routing::get};
        use tokio::{net::TcpListener, time::timeout};

        #[derive(Clone)]
        struct UpstreamState {
            requests: Arc<AtomicUsize>,
            fixture: Arc<Vec<u8>>,
        }

        // The first response is finite media, so the first process ends.
        // Each later response repeats the media and stays open, like a live
        // provider stream.
        async fn upstream(State(state): State<UpstreamState>) -> Response {
            let request = state.requests.fetch_add(1, Ordering::SeqCst);
            let media = Bytes::from(state.fixture.as_ref().clone());
            if request == 0 {
                return Response::new(Body::from(media));
            }
            let live = futures_util::stream::unfold(media, |media| async move {
                tokio::time::sleep(Duration::from_millis(200)).await;
                Some((Ok::<_, std::io::Error>(media.clone()), media))
            });
            Response::new(Body::from_stream(live))
        }

        fn null_packets(bytes: &[u8]) -> usize {
            bytes
                .chunks_exact(MPEG_TS_PACKET_SIZE)
                .filter(|packet| packet[1] & 0x1f == 0x1f && packet[2] == 0xff)
                .count()
        }

        let fixture = fixed_adapter_fixture();
        let fixture_nulls = null_packets(&fixture);
        let state = UpstreamState {
            requests: Arc::new(AtomicUsize::new(0)),
            fixture: Arc::new(fixture),
        };
        let listener = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
            .await
            .unwrap();
        let address = listener.local_addr().unwrap();
        let server_state = state.clone();
        let server = tokio::spawn(async move {
            axum::serve(
                listener,
                Router::new()
                    .route("/live.ts", get(upstream))
                    .with_state(server_state),
            )
            .await
            .unwrap();
        });

        let manager = HttpTsSessionManager::new(Client::new());
        manager.configure_provider(ProviderSpec::new("provider", 1));
        let mut source = HttpTsSourceSpec::new(
            HttpTsSessionKey::new("provider", "lagging-channel", 1),
            format!("http://{address}/live.ts"),
            MpegTsRingConfig::new(4096, 4096).unwrap(),
        );
        source.set_adapter_policy(InputAdapterPolicy::Ffmpeg);
        let viewer = manager.open(source).await.unwrap();
        let mut stream = viewer.into_byte_stream();

        // The viewer reads nothing while the first process ends. The new
        // process must start before the viewer reads the old media.
        timeout(Duration::from_secs(8), async {
            loop {
                if state.requests.load(Ordering::SeqCst) >= 2 {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap_or_else(|_| {
            panic!(
                "the restart must not wait for a lagging viewer; sessions={:?}",
                manager.list_snapshots(),
            )
        });
        let waiting = manager.list_snapshots().into_iter().next().unwrap();
        assert_eq!(
            waiting.ring.generation, 0,
            "the old generation must stay until the viewer reads it"
        );
        assert!(waiting.ring.closed.is_none());
        // Give the new process time to stage its media.
        tokio::time::sleep(Duration::from_secs(2)).await;

        // The viewer now reads the old media, then the staged media.
        let mut received = BytesMut::new();
        timeout(Duration::from_secs(10), async {
            loop {
                let snapshot = manager.list_snapshots().into_iter().next().unwrap();
                if snapshot.ring.generation >= 1 && received.len() >= state.fixture.len() * 3 / 2 {
                    break;
                }
                match timeout(Duration::from_millis(500), stream.next()).await {
                    Ok(Some(Ok(bytes))) => received.extend_from_slice(&bytes),
                    Ok(Some(Err(error))) => panic!("the viewer stream failed: {error}"),
                    Ok(None) => panic!("the viewer stream ended"),
                    Err(_) => {}
                }
            }
        })
        .await
        .unwrap_or_else(|_| {
            panic!(
                "the viewer must receive the staged media; received={}, sessions={:?}",
                received.len(),
                manager.list_snapshots(),
            )
        });
        let keepalives = null_packets(&received).saturating_sub(fixture_nulls * 2);
        assert!(
            keepalives <= 4,
            "the staged media must follow the old media without a keepalive gap; keepalives={keepalives}"
        );
        let snapshot = manager.list_snapshots().into_iter().next().unwrap();
        assert!(snapshot.ring.closed.is_none());
        assert_eq!(
            manager
                .provider_snapshot("provider")
                .unwrap()
                .active_sessions,
            1,
            "a restart must keep the one provider slot"
        );

        drop(stream);
        server.abort();
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    #[allow(clippy::too_many_lines)]
    async fn hls_ffmpeg_ring_wrap_does_not_restart_manifest_and_shares_one_process_slot() {
        use std::{
            collections::HashMap,
            sync::{Arc, Mutex},
        };

        use axum::{
            Router,
            body::Body,
            extract::{Path, State},
            http::{HeaderMap, HeaderValue, header},
            response::Response,
            routing::get,
        };
        use tokio::{net::TcpListener, time::timeout};

        #[derive(Clone)]
        struct UpstreamState {
            requests: Arc<Mutex<HashMap<String, usize>>>,
            fixture: Arc<Vec<u8>>,
        }

        async fn upstream(
            State(state): State<UpstreamState>,
            Path(path): Path<String>,
            headers: HeaderMap,
        ) -> Response {
            assert_eq!(
                headers.get(header::AUTHORIZATION),
                Some(&HeaderValue::from_static("Bearer provider-secret"))
            );
            *state
                .requests
                .lock()
                .unwrap()
                .entry(path.clone())
                .or_default() += 1;
            let body = match path.as_str() {
                "master.m3u8" => "#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-STREAM-INF:BANDWIDTH=1\nnested/child.m3u8\n".as_bytes().to_vec(),
                "nested/child.m3u8" => "#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-TARGETDURATION:1\n#EXT-X-MEDIA-SEQUENCE:0\n#EXTINF:1,Segment\nsegment.ts\n#EXT-X-ENDLIST\n".as_bytes().to_vec(),
                "nested/segment.ts" => state.fixture.as_ref().clone(),
                _ => Vec::new(),
            };
            let mut response = Response::new(Body::from(body));
            if std::path::Path::new(&path)
                .extension()
                .is_some_and(|extension| extension.eq_ignore_ascii_case("m3u8"))
            {
                response.headers_mut().insert(
                    header::CONTENT_TYPE,
                    HeaderValue::from_static("application/vnd.apple.mpegurl"),
                );
            }
            response
        }

        let state = UpstreamState {
            requests: Arc::new(Mutex::new(HashMap::new())),
            fixture: Arc::new(fixed_adapter_fixture()),
        };
        let listener = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
            .await
            .unwrap();
        let address = listener.local_addr().unwrap();
        let server_state = state.clone();
        let server = tokio::spawn(async move {
            axum::serve(
                listener,
                Router::new()
                    .route("/{*path}", get(upstream))
                    .with_state(server_state),
            )
            .await
            .unwrap();
        });

        let manager = HttpTsSessionManager::new(Client::new());
        manager.configure_provider(ProviderSpec::new("provider", 1));
        let mut source = HttpTsSourceSpec::new(
            HttpTsSessionKey::new("provider", "hls-wrap", 1),
            format!(
                "http://{address}/master.m3u8?username=provider-user&password=provider-password"
            ),
            MpegTsRingConfig::new(3, 0).unwrap(),
        );
        source.set_adapter_policy(InputAdapterPolicy::Ffmpeg);
        source
            .set_process_input_format(BrokeredInputFormat::Hls(crate::HlsBrokerConfig::default()));
        source.headers_mut().insert(
            header::AUTHORIZATION,
            HeaderValue::from_static("Bearer provider-secret"),
        );

        let first = manager.open(source.clone()).await.unwrap();
        let second = manager.open(source).await.unwrap();
        assert_eq!(first.lease_id(), second.lease_id());
        assert_eq!(first.input_adapter(), SessionInputAdapter::Ffmpeg);
        let diagnostics = manager.list_adapter_diagnostics();
        assert_eq!(
            diagnostics.len(),
            1,
            "two HLS viewers must share one process"
        );
        assert!(diagnostics[0].process_id.is_some());
        assert_eq!(
            manager
                .provider_snapshot("provider")
                .unwrap()
                .active_sessions,
            1,
            "two HLS viewers must share one provider slot"
        );

        // Wait for the bounded ring to wrap while the single FFmpeg process
        // reads the manifest and segment exactly once.
        timeout(Duration::from_secs(5), async {
            loop {
                let ring = first.ring_snapshot();
                if ring.next_sequence > 3 && ring.retained_packets == 3 {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("the HLS ring must wrap during one segment read");
        {
            let requests = state.requests.lock().unwrap();
            assert_eq!(
                requests.get("master.m3u8"),
                Some(&1),
                "ring wrap must not restart the HLS manifest fetch"
            );
            assert_eq!(requests.get("nested/child.m3u8"), Some(&1));
            assert_eq!(requests.get("nested/segment.ts"), Some(&1));
        }
        let diagnostic_debug = format!("{:?}", manager.list_adapter_diagnostics());
        for secret in ["provider-user", "provider-password", "provider-secret"] {
            assert!(
                !diagnostic_debug.contains(secret),
                "HLS diagnostics must not disclose {secret}"
            );
        }

        drop(first);
        drop(second);
        timeout(Duration::from_secs(2), async {
            loop {
                if manager
                    .provider_snapshot("provider")
                    .unwrap()
                    .active_sessions
                    == 0
                {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("the final HLS viewer must release the process slot within two seconds");

        server.abort();
    }

    // ---- Paced viewer (WP12) ----

    const PCR_SECOND: u64 = crate::pacing::PCR_TICKS_PER_SECOND;

    /// PAT, PMT and one PCR packet each second, starting at `first_pcr`.
    /// Each PCR packet carries the second number as its label bytes.
    fn paced_media(first_pcr: u64, seconds: u64) -> Vec<u8> {
        let mut bytes = Vec::new();
        bytes.extend_from_slice(&pat_packet());
        bytes.extend_from_slice(&pmt_packet());
        for second in 0..seconds {
            let raw = (first_pcr + second * PCR_SECOND) % ((1_u64 << 33) * 300);
            bytes.extend_from_slice(&crate::pacing::test_support::pcr_packet(
                TEST_VIDEO_PID,
                raw,
                false,
            ));
        }
        bytes
    }

    /// Like `paced_media`, but repeats PAT and PMT each second, as a provider does.
    fn paced_media_with_psi(first_pcr: u64, seconds: u64) -> Vec<u8> {
        let mut bytes = Vec::new();
        for second in 0..seconds {
            bytes.extend_from_slice(&pat_packet());
            bytes.extend_from_slice(&pmt_packet());
            bytes.extend_from_slice(&crate::pacing::test_support::pcr_packet(
                TEST_VIDEO_PID,
                first_pcr + second * PCR_SECOND,
                false,
            ));
        }
        bytes
    }

    async fn next_chunk(stream: &mut ViewerByteStream) -> Bytes {
        stream.next().await.expect("open").expect("no error")
    }

    #[tokio::test(start_paused = true)]
    async fn paced_viewer_releases_a_burst_at_real_time() {
        let (viewer, ring, _) = local_viewer_with_delay(4_096, 0, Duration::from_secs(30));
        // A provider burst: 10 s of media arrives at once.
        ring.push(&paced_media(1_000 * PCR_SECOND, 10)).unwrap();
        let mut stream = viewer.into_byte_stream();
        let start = tokio::time::Instant::now();
        let mut packets = 0;
        while packets < 12 {
            packets += next_chunk(&mut stream).await.len() / MPEG_TS_PACKET_SIZE;
        }
        // The test batch holds two packets. The last batch starts at PCR 8,
        // so it is due 8 s after the first.
        assert_eq!(start.elapsed(), Duration::from_secs(8));
    }

    #[tokio::test(start_paused = true)]
    async fn paced_viewer_catches_up_before_a_burst_overwrites_it() {
        // A 40-packet ring. The viewer is paced 1 s per PCR packet, and a
        // second burst then leaves it 34 packets behind: past three quarters
        // of the ring. It must send at once instead of holding, so the next
        // burst cannot overwrite it.
        let (viewer, ring, diagnostics) = local_viewer_with_delay(40, 0, Duration::from_secs(30));
        ring.push(&paced_media(1_000 * PCR_SECOND, 10)).unwrap();
        let mut stream = viewer.into_byte_stream();
        next_chunk(&mut stream).await;
        ring.push(&paced_media_with_psi(1_010 * PCR_SECOND, 8))
            .unwrap();
        let start = tokio::time::Instant::now();
        for _ in 0..3 {
            next_chunk(&mut stream).await;
        }
        // Without catch-up, the batch that starts at PCR 1002 is due 2 s after
        // the anchor.
        assert!(start.elapsed() < Duration::from_secs(1));
        assert_eq!(diagnostics.snapshot(ring.snapshot()).ring_lag_events, 0);
    }

    #[tokio::test(start_paused = true)]
    async fn zero_delay_keeps_unpaced_behavior() {
        let (viewer, ring, _) = local_viewer_with_delay(4_096, 0, Duration::ZERO);
        ring.push(&paced_media(1_000 * PCR_SECOND, 10)).unwrap();
        let mut stream = viewer.into_byte_stream();
        let start = tokio::time::Instant::now();
        let mut packets = 0;
        while packets < 12 {
            packets += next_chunk(&mut stream).await.len() / MPEG_TS_PACKET_SIZE;
        }
        assert_eq!(start.elapsed(), Duration::ZERO);
    }

    #[tokio::test(start_paused = true)]
    async fn paced_viewer_follows_the_pcr_across_the_33_bit_wrap() {
        let wrap = (1_u64 << 33) * 300;
        let (viewer, ring, _) = local_viewer_with_delay(4_096, 0, Duration::from_secs(30));
        ring.push(&paced_media(wrap - 3 * PCR_SECOND, 8)).unwrap();
        let mut stream = viewer.into_byte_stream();
        let start = tokio::time::Instant::now();
        let mut packets = 0;
        while packets < 10 {
            packets += next_chunk(&mut stream).await.len() / MPEG_TS_PACKET_SIZE;
        }
        // The last two-packet batch starts at PCR 6, across the wrap.
        assert_eq!(start.elapsed(), Duration::from_secs(6));
    }

    #[tokio::test(start_paused = true)]
    async fn paced_viewer_restarts_the_clock_at_a_generation_boundary() {
        let (viewer, ring, _) = local_viewer_with_delay(4_096, 0, Duration::from_secs(30));
        ring.push(&paced_media(5_000 * PCR_SECOND, 3)).unwrap();
        let mut stream = viewer.into_byte_stream();
        let start = tokio::time::Instant::now();
        let mut packets = 0;
        while packets < 5 {
            packets += next_chunk(&mut stream).await.len() / MPEG_TS_PACKET_SIZE;
        }
        assert_eq!(start.elapsed(), Duration::from_secs(2));
        // The new generation restarts its PCR near zero. The viewer must
        // neither stall for hours nor release the new data in one burst.
        ring.start_new_generation().unwrap();
        ring.push(&paced_media(0, 3)).unwrap();
        let resumed = tokio::time::Instant::now();
        let mut packets = 0;
        while packets < 5 {
            packets += next_chunk(&mut stream).await.len() / MPEG_TS_PACKET_SIZE;
        }
        assert_eq!(resumed.elapsed(), Duration::from_secs(2));
    }

    #[tokio::test(start_paused = true)]
    async fn late_joiner_starts_one_delay_behind_the_head() {
        let (first, ring, diagnostics) = local_viewer_with_delay(4_096, 0, Duration::from_secs(10));
        ring.push(&paced_media_with_psi(1_000 * PCR_SECOND, 40))
            .unwrap();
        // The late joiner shares the session and the ring. It opens no
        // provider connection.
        let late = first.fork();
        let leads = {
            let positions = diagnostics.viewer_positions();
            positions
                .into_iter()
                .filter_map(|(generation, sequence)| ring.lead_millis(generation, sequence))
                .collect::<Vec<_>>()
        };
        assert_eq!(leads.len(), 2);
        assert!(
            (9_000..=11_000).contains(&leads[1]),
            "late joiner lead was {}",
            leads[1]
        );
        // Both viewers read from the same ring.
        assert_eq!(late.session_snapshot().viewer_count, 2);
        let mut stream = late.into_byte_stream();
        let chunk = next_chunk(&mut stream).await;
        assert!(!chunk.is_empty());
        assert_eq!(first.session_snapshot().viewer_lead_millis.len(), 2);
    }

    #[tokio::test(start_paused = true)]
    async fn short_startup_burst_starts_with_the_data_that_exists() {
        let (viewer, ring, _) = local_viewer_with_delay(4_096, 0, Duration::from_secs(30));
        ring.push(&paced_media(1_000 * PCR_SECOND, 4)).unwrap();
        let mut stream = viewer.into_byte_stream();
        let start = tokio::time::Instant::now();
        let first = next_chunk(&mut stream).await;
        assert!(!first.is_empty());
        assert_eq!(start.elapsed(), Duration::ZERO);
    }

    #[tokio::test(start_paused = true)]
    async fn paced_viewer_re_anchors_after_catching_the_head() {
        let (viewer, ring, _) = local_viewer_with_delay(4_096, 0, Duration::from_secs(30));
        ring.push(&paced_media(1_000 * PCR_SECOND, 2)).unwrap();
        let mut stream = viewer.into_byte_stream();
        let mut packets = 0;
        while packets < 4 {
            packets += next_chunk(&mut stream).await.len() / MPEG_TS_PACKET_SIZE;
        }
        // A long provider gap, then a burst. The burst must play at real time.
        // Poll the stream through the gap, as an HTTP body does.
        assert!(
            tokio::time::timeout(Duration::from_secs(20), stream.next())
                .await
                .is_err()
        );
        let mut burst = Vec::new();
        for second in 2..6_u64 {
            burst.extend_from_slice(&crate::pacing::test_support::pcr_packet(
                TEST_VIDEO_PID,
                (1_000 + second) * PCR_SECOND,
                false,
            ));
        }
        ring.push(&burst).unwrap();
        let start = tokio::time::Instant::now();
        let mut packets = 0;
        while packets < 4 {
            packets += next_chunk(&mut stream).await.len() / MPEG_TS_PACKET_SIZE;
        }
        assert_eq!(start.elapsed(), Duration::from_secs(2));
    }

    #[tokio::test(start_paused = true)]
    async fn recovery_drain_waits_for_a_viewer_far_behind_the_live_edge() {
        // A viewer that is 60 seconds behind the live edge keeps reading.
        // The drain must wait for it, even though the stall limit is 10
        // seconds.
        let diagnostics =
            SessionDiagnostics::new(HttpTsSessionKey::new("pool", "lagging", 1), None);
        let viewer = diagnostics.register_viewer(0, 0);
        let target = 600_u64;
        let reader = tokio::spawn(async move {
            for sequence in 1..=target {
                tokio::time::sleep(Duration::from_millis(100)).await;
                viewer.update(0, sequence);
            }
            viewer
        });
        let started = Instant::now();
        let outcome = wait_for_viewer_drain(&diagnostics, 0, target, Duration::from_secs(10)).await;
        assert_eq!(outcome, DrainOutcome::Drained);
        assert!(started.elapsed() >= Duration::from_mins(1));
        drop(reader.await.unwrap());
    }

    #[tokio::test(start_paused = true)]
    async fn recovery_drain_stops_when_viewers_stop_reading() {
        let diagnostics =
            SessionDiagnostics::new(HttpTsSessionKey::new("pool", "stalled", 1), None);
        let viewer = diagnostics.register_viewer(0, 0);
        viewer.update(0, 10);
        let started = Instant::now();
        let outcome = wait_for_viewer_drain(&diagnostics, 0, 100, Duration::from_secs(10)).await;
        assert_eq!(outcome, DrainOutcome::Stalled);
        let elapsed = started.elapsed();
        assert!(elapsed >= Duration::from_secs(10));
        assert!(elapsed < Duration::from_secs(11));
        drop(viewer);
    }

    #[tokio::test(start_paused = true)]
    async fn recovery_drain_ends_when_the_last_lagging_viewer_leaves() {
        let diagnostics = SessionDiagnostics::new(HttpTsSessionKey::new("pool", "leave", 1), None);
        let viewer = diagnostics.register_viewer(0, 5);
        let leaver = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_secs(2)).await;
            drop(viewer);
        });
        let outcome = wait_for_viewer_drain(&diagnostics, 0, 100, Duration::from_secs(10)).await;
        assert_eq!(outcome, DrainOutcome::Drained);
        leaver.await.unwrap();
    }
}
