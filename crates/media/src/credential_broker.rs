//! Loopback credential broker for fixed media processes.

use std::{
    collections::HashMap,
    fmt,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};

use axum::{
    Router,
    body::Body,
    extract::{Path, State},
    http::{HeaderMap, HeaderValue, StatusCode, header},
    response::Response,
    routing::get,
};
use bytes::Bytes;
use futures_util::StreamExt;
use reqwest::Client;
use sha2::{Digest, Sha256};
use thiserror::Error;
use tokio::{
    net::TcpListener,
    sync::{Mutex, oneshot},
    task::JoinHandle,
};
use uuid::Uuid;

use crate::{InputSource, InputSourceError};

const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(2);
const DEFAULT_HLS_TOKEN_TTL: Duration = Duration::from_secs(30);
const DEFAULT_HLS_TOKEN_REQUESTS: usize = 4;
const DEFAULT_HLS_MAX_RESPONSE_BYTES: usize = 16 * 1024 * 1024;
const DEFAULT_HLS_MAX_URI_BYTES: usize = 8 * 1024;
const DEFAULT_HLS_MAX_TOKENS: usize = 4_096;

/// One provider endpoint for a process session.
///
/// The endpoint can hold alternate URLs for the same provider stream. The
/// stream broker tries an alternate when the provider cannot be reached or
/// returns a server error.
#[derive(Clone, Eq, PartialEq)]
pub struct CredentialBrokerEndpoint {
    url: Arc<str>,
    headers: HeaderMap,
    alternates: Vec<CredentialBrokerAlternate>,
    attempt_timeout: Duration,
}

/// One alternate URL for the same provider stream.
#[derive(Clone, Eq, PartialEq)]
struct CredentialBrokerAlternate {
    url: Arc<str>,
    headers: HeaderMap,
}

impl fmt::Debug for CredentialBrokerEndpoint {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("CredentialBrokerEndpoint")
            .field("url", &"<redacted>")
            .field(
                "header_names",
                &self
                    .headers
                    .keys()
                    .map(axum::http::HeaderName::as_str)
                    .collect::<Vec<_>>(),
            )
            .field("alternate_count", &self.alternates.len())
            .field("attempt_timeout", &self.attempt_timeout)
            .finish()
    }
}

impl CredentialBrokerEndpoint {
    pub fn new(url: impl Into<Arc<str>>) -> Self {
        Self {
            url: url.into(),
            headers: HeaderMap::new(),
            alternates: Vec::new(),
            attempt_timeout: crate::session::DEFAULT_URL_ATTEMPT_TIMEOUT,
        }
    }

    /// Sets the longest wait for one URL when another URL remains.
    ///
    /// The last URL has no limit from this value.
    pub fn set_attempt_timeout(&mut self, timeout: Duration) {
        self.attempt_timeout = timeout;
    }

    /// Header values can contain credentials. Debug output does not include the values.
    pub fn headers_mut(&mut self) -> &mut HeaderMap {
        &mut self.headers
    }

    /// Add an alternate URL for the same provider stream.
    ///
    /// Header values can contain credentials. Debug output does not include
    /// the URL or the values.
    pub fn add_alternate(&mut self, url: impl Into<Arc<str>>, headers: HeaderMap) {
        self.alternates.push(CredentialBrokerAlternate {
            url: url.into(),
            headers,
        });
    }

    /// The number of URLs that the stream broker can try.
    #[must_use]
    pub fn url_count(&self) -> usize {
        1 + self.alternates.len()
    }

    fn candidate(&self, index: usize) -> (&str, &HeaderMap) {
        match index.checked_sub(1).and_then(|i| self.alternates.get(i)) {
            Some(alternate) => (alternate.url.as_ref(), &alternate.headers),
            None => (self.url.as_ref(), &self.headers),
        }
    }
}

/// Bounds for one HLS credential-broker session.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct HlsBrokerConfig {
    token_ttl: Duration,
    max_requests_per_token: usize,
    max_response_bytes: usize,
    max_uri_bytes: usize,
    max_tokens: usize,
}

#[derive(Clone, Copy, Debug, Error, Eq, PartialEq)]
pub enum HlsBrokerConfigError {
    #[error("the HLS token lifetime must be greater than zero")]
    ZeroTokenLifetime,
    #[error("the HLS token request limit must be greater than zero")]
    ZeroTokenRequests,
    #[error("the HLS response-size limit must be greater than zero")]
    ZeroResponseSize,
    #[error("the HLS URI-size limit must be greater than zero")]
    ZeroUriSize,
    #[error("the HLS token limit must be greater than zero")]
    ZeroTokens,
}

impl Default for HlsBrokerConfig {
    fn default() -> Self {
        Self {
            token_ttl: DEFAULT_HLS_TOKEN_TTL,
            max_requests_per_token: DEFAULT_HLS_TOKEN_REQUESTS,
            max_response_bytes: DEFAULT_HLS_MAX_RESPONSE_BYTES,
            max_uri_bytes: DEFAULT_HLS_MAX_URI_BYTES,
            max_tokens: DEFAULT_HLS_MAX_TOKENS,
        }
    }
}

impl HlsBrokerConfig {
    /// Create bounded HLS broker settings.
    ///
    /// # Errors
    ///
    /// Returns an error when a required limit is zero.
    pub const fn new(
        token_ttl: Duration,
        max_requests_per_token: usize,
        max_response_bytes: usize,
        max_uri_bytes: usize,
        max_tokens: usize,
    ) -> Result<Self, HlsBrokerConfigError> {
        if token_ttl.is_zero() {
            return Err(HlsBrokerConfigError::ZeroTokenLifetime);
        }
        if max_requests_per_token == 0 {
            return Err(HlsBrokerConfigError::ZeroTokenRequests);
        }
        if max_response_bytes == 0 {
            return Err(HlsBrokerConfigError::ZeroResponseSize);
        }
        if max_uri_bytes == 0 {
            return Err(HlsBrokerConfigError::ZeroUriSize);
        }
        if max_tokens == 0 {
            return Err(HlsBrokerConfigError::ZeroTokens);
        }
        Ok(Self {
            token_ttl,
            max_requests_per_token,
            max_response_bytes,
            max_uri_bytes,
            max_tokens,
        })
    }

    fn validate(self) -> Result<(), HlsBrokerConfigError> {
        let _ = Self::new(
            self.token_ttl,
            self.max_requests_per_token,
            self.max_response_bytes,
            self.max_uri_bytes,
            self.max_tokens,
        )?;
        Ok(())
    }
}

#[derive(Clone, Debug, Error, Eq, PartialEq)]
pub enum CredentialBrokerError {
    #[error("the loopback credential broker could not bind ({kind:?})")]
    Bind { kind: std::io::ErrorKind },
    #[error("the loopback credential broker produced an invalid process URL")]
    InputSource(#[from] InputSourceError),
    #[error("the HLS credential broker endpoint is invalid")]
    InvalidHlsEndpoint,
    #[error(transparent)]
    HlsConfig(#[from] HlsBrokerConfigError),
    #[error("the loopback credential broker task stopped unexpectedly")]
    TaskStopped,
}

/// A reconnectable loopback broker for one process session.
pub struct CredentialBroker {
    input_source: InputSource,
    active_url: Arc<AtomicUsize>,
    shutdown: Option<oneshot::Sender<()>>,
    task: Option<JoinHandle<()>>,
}

impl fmt::Debug for CredentialBroker {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("CredentialBroker")
            .field("input_source", &self.input_source)
            .field("active", &self.shutdown.is_some())
            .finish_non_exhaustive()
    }
}

impl Drop for CredentialBroker {
    fn drop(&mut self) {
        self.request_shutdown();
        if let Some(task) = self.task.take() {
            task.abort();
        }
    }
}

impl CredentialBroker {
    /// Start a broker on an operating-system assigned IPv4 loopback port.
    ///
    /// # Errors
    ///
    /// Returns a redacted error if the listener or process URL cannot start.
    pub async fn start(
        client: Client,
        endpoint: CredentialBrokerEndpoint,
    ) -> Result<Self, CredentialBrokerError> {
        let listener = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
            .await
            .map_err(|error| CredentialBrokerError::Bind { kind: error.kind() })?;
        let address = listener
            .local_addr()
            .map_err(|error| CredentialBrokerError::Bind { kind: error.kind() })?;
        let token = new_session_token();
        let token_hash = digest(token.as_bytes());
        let active_url = Arc::new(AtomicUsize::new(0));
        let state = BrokerState {
            client,
            endpoint,
            token_hash,
            request_lock: Arc::new(Mutex::new(())),
            preferred: Arc::clone(&active_url),
        };
        let app = Router::new()
            .route("/session/{token}", get(proxy_session))
            .with_state(state);
        let (shutdown, shutdown_rx) = oneshot::channel();
        let task = tokio::spawn(async move {
            let _ = axum::serve(listener, app)
                .with_graceful_shutdown(async move {
                    let _ = shutdown_rx.await;
                })
                .await;
        });
        let broker_url = format!("http://{address}/session/{token}");
        let input_source = InputSource::loopback_http(&broker_url)?;
        Ok(Self {
            input_source,
            active_url,
            shutdown: Some(shutdown),
            task: Some(task),
        })
    }

    /// Start a bounded HLS manifest and resource broker.
    ///
    /// The input URL has no provider credentials. Each rewritten manifest URI
    /// has a short-lived, request-limited loopback token.
    ///
    /// # Errors
    ///
    /// Returns a redacted error if the endpoint, listener, or input URL is invalid.
    pub async fn start_hls(
        client: Client,
        endpoint: CredentialBrokerEndpoint,
        config: HlsBrokerConfig,
    ) -> Result<Self, CredentialBrokerError> {
        config.validate()?;
        let manifest_url = validated_hls_url(endpoint.url.as_ref(), config.max_uri_bytes)
            .map_err(|()| CredentialBrokerError::InvalidHlsEndpoint)?;
        let listener = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
            .await
            .map_err(|error| CredentialBrokerError::Bind { kind: error.kind() })?;
        let address = listener
            .local_addr()
            .map_err(|error| CredentialBrokerError::Bind { kind: error.kind() })?;
        let base_url: Arc<str> = format!("http://{address}/hls").into();
        let session_token = new_session_token();
        let state = HlsBrokerState {
            client,
            endpoint,
            config,
            base_url: Arc::clone(&base_url),
            tokens: Arc::new(Mutex::new(HashMap::new())),
        };
        state
            .insert_token(
                session_token.clone(),
                manifest_url,
                HlsResourceKind::Manifest,
            )
            .await
            .map_err(|()| CredentialBrokerError::InvalidHlsEndpoint)?;
        let app = Router::new()
            .route("/hls/{token}/{resource}", get(proxy_hls_resource))
            .with_state(state);
        let (shutdown, shutdown_rx) = oneshot::channel();
        let task = tokio::spawn(async move {
            let _ = axum::serve(listener, app)
                .with_graceful_shutdown(async move {
                    let _ = shutdown_rx.await;
                })
                .await;
        });
        let input_source =
            InputSource::loopback_http(&format!("{base_url}/{session_token}/manifest.m3u8"))?;
        Ok(Self {
            input_source,
            // The HLS broker reads only the first URL.
            active_url: Arc::new(AtomicUsize::new(0)),
            shutdown: Some(shutdown),
            task: Some(task),
        })
    }

    /// The index of the URL that most recently opened the stream.
    pub(crate) fn active_url(&self) -> Arc<AtomicUsize> {
        Arc::clone(&self.active_url)
    }

    pub fn input_source(&self) -> &InputSource {
        &self.input_source
    }

    pub fn request_shutdown(&mut self) {
        if let Some(shutdown) = self.shutdown.take() {
            let _ = shutdown.send(());
        }
    }

    /// Stop the listener and wait for the broker task.
    ///
    /// If the task does not stop in two seconds, abort the task.
    ///
    /// # Errors
    ///
    /// Returns an error if the broker task panics or ends unexpectedly.
    pub async fn shutdown(mut self) -> Result<(), CredentialBrokerError> {
        self.request_shutdown();
        let Some(mut task) = self.task.take() else {
            return Ok(());
        };
        match tokio::time::timeout(SHUTDOWN_TIMEOUT, &mut task).await {
            Ok(Ok(())) => Ok(()),
            Ok(Err(_)) => Err(CredentialBrokerError::TaskStopped),
            Err(_) => {
                task.abort();
                let _ = task.await;
                Ok(())
            }
        }
    }
}

#[derive(Clone)]
struct BrokerState {
    client: Client,
    endpoint: CredentialBrokerEndpoint,
    token_hash: [u8; 32],
    request_lock: Arc<Mutex<()>>,
    /// The URL index that most recently opened the stream.
    preferred: Arc<AtomicUsize>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum HlsResourceKind {
    Manifest,
    Binary,
}

#[derive(Clone)]
struct HlsResourceToken {
    url: reqwest::Url,
    kind: HlsResourceKind,
    expires_at: Instant,
    remaining_requests: usize,
}

#[derive(Clone)]
struct HlsBrokerState {
    client: Client,
    endpoint: CredentialBrokerEndpoint,
    config: HlsBrokerConfig,
    base_url: Arc<str>,
    tokens: Arc<Mutex<HashMap<[u8; 32], HlsResourceToken>>>,
}

impl fmt::Debug for HlsBrokerState {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("HlsBrokerState")
            .field("endpoint", &self.endpoint)
            .field("config", &self.config)
            .field("base_url", &"http://<loopback>/hls")
            .field("tokens", &"<redacted>")
            .finish_non_exhaustive()
    }
}

impl HlsBrokerState {
    async fn insert_token(
        &self,
        token: String,
        url: reqwest::Url,
        kind: HlsResourceKind,
    ) -> Result<(), ()> {
        let mut tokens = self.tokens.lock().await;
        tokens.retain(|_, resource| {
            resource.expires_at > Instant::now() && resource.remaining_requests > 0
        });
        if tokens.len() >= self.config.max_tokens {
            return Err(());
        }
        tokens.insert(
            digest(token.as_bytes()),
            HlsResourceToken {
                url,
                kind,
                expires_at: Instant::now() + self.config.token_ttl,
                remaining_requests: self.config.max_requests_per_token,
            },
        );
        Ok(())
    }

    async fn take_token(&self, token: &str) -> Option<HlsResourceToken> {
        let key = digest(token.as_bytes());
        let mut tokens = self.tokens.lock().await;
        let resource = tokens.get_mut(&key)?;
        let now = Instant::now();
        if resource.expires_at <= now || resource.remaining_requests == 0 {
            tokens.remove(&key);
            return None;
        }
        // A live playlist is read again at each target duration. A manifest
        // token therefore has no request limit, and each read extends its
        // lifetime. A token that is not read for one lifetime expires.
        if matches!(resource.kind, HlsResourceKind::Manifest) {
            resource.expires_at = now + self.config.token_ttl;
        } else {
            resource.remaining_requests -= 1;
        }
        Some(resource.clone())
    }

    async fn rewrite_url(
        &self,
        base: &reqwest::Url,
        raw_uri: &str,
        kind: HlsResourceKind,
    ) -> Result<String, ()> {
        let url = resolve_hls_uri(base, raw_uri, self.config.max_uri_bytes)?;
        let kind = if matches!(kind, HlsResourceKind::Manifest) || is_manifest_url(&url) {
            HlsResourceKind::Manifest
        } else {
            HlsResourceKind::Binary
        };
        let token = new_session_token();
        self.insert_token(token.clone(), url, kind).await?;
        let resource_name = match kind {
            HlsResourceKind::Manifest => "manifest.m3u8",
            HlsResourceKind::Binary => hls_resource_name(raw_uri),
        };
        Ok(format!("{}/{token}/{resource_name}", self.base_url))
    }
}

/// Local resource names for upstream extensions that the `FFmpeg` HLS demuxer
/// accepts. The demuxer rejects a segment URL with another extension, so an
/// unknown extension gets the transport stream name.
const HLS_RESOURCE_NAMES: &[(&str, &str)] = &[
    ("aac", "resource.aac"),
    ("ac3", "resource.ac3"),
    ("cmfa", "resource.cmfa"),
    ("cmfv", "resource.cmfv"),
    ("eac3", "resource.eac3"),
    ("ec3", "resource.ec3"),
    ("fmp4", "resource.fmp4"),
    ("key", "resource.key"),
    ("m4a", "resource.m4a"),
    ("m4s", "resource.m4s"),
    ("m4v", "resource.m4v"),
    ("mp3", "resource.mp3"),
    ("mp4", "resource.mp4"),
    ("mpegts", "resource.mpegts"),
    ("ts", "resource.ts"),
    ("vtt", "resource.vtt"),
    ("webvtt", "resource.webvtt"),
];

fn hls_resource_name(raw_uri: &str) -> &'static str {
    let path = raw_uri.split(['?', '#']).next().unwrap_or_default();
    std::path::Path::new(path)
        .extension()
        .and_then(std::ffi::OsStr::to_str)
        .and_then(|extension| {
            HLS_RESOURCE_NAMES
                .iter()
                .find(|(known, _)| known.eq_ignore_ascii_case(extension))
        })
        .map_or("resource.ts", |(_, name)| name)
}

impl fmt::Debug for BrokerState {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("BrokerState")
            .field("endpoint", &self.endpoint)
            .field("token_hash", &"<redacted>")
            .field("request_lock", &"<redacted>")
            .finish_non_exhaustive()
    }
}

async fn proxy_hls_resource(
    State(state): State<HlsBrokerState>,
    Path((token, _resource)): Path<(String, String)>,
) -> Response {
    let Some(resource) = state.take_token(&token).await else {
        return empty_response(StatusCode::NOT_FOUND);
    };
    let Ok((final_url, headers, bytes)) = fetch_hls_resource(&state, resource.url.clone()).await
    else {
        return empty_response(StatusCode::BAD_GATEWAY);
    };

    let body = match resource.kind {
        // Resolve relative URIs from the URL after redirects, as a player does.
        HlsResourceKind::Manifest => match rewrite_hls_manifest(&state, &final_url, &bytes).await {
            Ok(manifest) => Bytes::from(manifest),
            Err(()) => return empty_response(StatusCode::BAD_GATEWAY),
        },
        HlsResourceKind::Binary => bytes,
    };
    let mut response = Response::new(Body::from(body));
    let response_headers = response.headers_mut();
    response_headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response_headers.insert("x-accel-buffering", HeaderValue::from_static("no"));
    if let Some(content_type) = headers.get(header::CONTENT_TYPE) {
        response_headers.insert(header::CONTENT_TYPE, content_type.clone());
    } else if matches!(resource.kind, HlsResourceKind::Manifest) {
        response_headers.insert(
            header::CONTENT_TYPE,
            HeaderValue::from_static("application/vnd.apple.mpegurl"),
        );
    }
    response
}

async fn fetch_hls_resource(
    state: &HlsBrokerState,
    url: reqwest::Url,
) -> Result<(reqwest::Url, HeaderMap, Bytes), ()> {
    let upstream = state
        .client
        .get(url.clone())
        .headers(state.endpoint.headers.clone())
        .send()
        .await
        .map_err(|error| log_upstream_request_error("hls", error))?;
    let summary = UpstreamResponseSummary::new(url.as_str(), &upstream);
    if !upstream.status().is_success() {
        let body = upstream_error_excerpt(upstream).await;
        summary.log_rejected("hls", &body);
        return Err(());
    }
    if upstream
        .content_length()
        .is_some_and(|length| length > u64::try_from(state.config.max_response_bytes).unwrap())
    {
        return Err(());
    }
    let final_url = upstream.url().clone();
    validate_hls_url(&final_url)?;
    let headers = upstream.headers().clone();
    let mut stream = upstream.bytes_stream();
    let mut bytes = Vec::new();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|_| ())?;
        if bytes.len().saturating_add(chunk.len()) > state.config.max_response_bytes {
            return Err(());
        }
        bytes.extend_from_slice(&chunk);
    }
    Ok((final_url, headers, Bytes::from(bytes)))
}

async fn rewrite_hls_manifest(
    state: &HlsBrokerState,
    base: &reqwest::Url,
    body: &[u8],
) -> Result<String, ()> {
    if body.len() > state.config.max_response_bytes {
        return Err(());
    }
    let manifest = std::str::from_utf8(body).map_err(|_| ())?;
    let manifest = manifest.strip_prefix('\u{feff}').unwrap_or(manifest);
    let mut lines = manifest.lines();
    if lines.next() != Some("#EXTM3U") {
        return Err(());
    }
    let mut rewritten = String::from("#EXTM3U\n");
    for line in lines {
        if line.len() > state.config.max_uri_bytes || line.contains('\0') {
            return Err(());
        }
        if line.starts_with('#') {
            rewritten.push_str(&rewrite_hls_attributes(state, base, line).await?);
        } else if line.trim().is_empty() {
            rewritten.push_str(line);
        } else {
            if line.trim() != line {
                return Err(());
            }
            rewritten.push_str(
                &state
                    .rewrite_url(base, line, HlsResourceKind::Binary)
                    .await?,
            );
        }
        rewritten.push('\n');
    }
    Ok(rewritten)
}

async fn rewrite_hls_attributes(
    state: &HlsBrokerState,
    base: &reqwest::Url,
    line: &str,
) -> Result<String, ()> {
    let mut output = String::new();
    let mut remaining = line;
    loop {
        let Some(offset) = remaining.find("URI=") else {
            output.push_str(remaining);
            return Ok(output);
        };
        let attribute_start = offset == 0
            || remaining.as_bytes()[offset.saturating_sub(1)] == b','
            || remaining.as_bytes()[offset.saturating_sub(1)] == b':';
        if !attribute_start {
            let split = offset.saturating_add(4);
            output.push_str(&remaining[..split]);
            remaining = &remaining[split..];
            continue;
        }
        output.push_str(&remaining[..offset + 4]);
        let after_key = &remaining[offset + 4..];
        let Some(uri_tail) = after_key.strip_prefix('"') else {
            return Err(());
        };
        let Some(end) = uri_tail.find('"') else {
            return Err(());
        };
        let uri = &uri_tail[..end];
        output.push('"');
        output.push_str(
            &state
                .rewrite_url(base, uri, HlsResourceKind::Binary)
                .await?,
        );
        output.push('"');
        remaining = &uri_tail[end + 1..];
    }
}

fn validated_hls_url(value: &str, max_uri_bytes: usize) -> Result<reqwest::Url, ()> {
    if value.len() > max_uri_bytes || value.contains('\0') {
        return Err(());
    }
    let url = reqwest::Url::parse(value).map_err(|_| ())?;
    validate_hls_url(&url)?;
    Ok(url)
}

fn resolve_hls_uri(
    base: &reqwest::Url,
    value: &str,
    max_uri_bytes: usize,
) -> Result<reqwest::Url, ()> {
    if value.is_empty()
        || value.len() > max_uri_bytes
        || value.contains('\0')
        || value.starts_with("//")
    {
        return Err(());
    }
    let url = base.join(value).map_err(|_| ())?;
    validate_hls_url(&url)?;
    Ok(url)
}

fn validate_hls_url(url: &reqwest::Url) -> Result<(), ()> {
    if !matches!(url.scheme(), "http" | "https") || url.fragment().is_some() {
        return Err(());
    }
    Ok(())
}

fn is_manifest_url(url: &reqwest::Url) -> bool {
    std::path::Path::new(url.path())
        .extension()
        .is_some_and(|extension| {
            extension.eq_ignore_ascii_case("m3u8") || extension.eq_ignore_ascii_case("m3u")
        })
}

async fn proxy_session(State(state): State<BrokerState>, Path(token): Path<String>) -> Response {
    if !constant_time_eq(&digest(token.as_bytes()), &state.token_hash) {
        return empty_response(StatusCode::NOT_FOUND);
    }
    let request_guard = Arc::clone(&state.request_lock).lock_owned().await;

    let Some(upstream) = open_stream_upstream(&state).await else {
        return empty_response(StatusCode::BAD_GATEWAY);
    };

    let content_type = upstream.headers().get(header::CONTENT_TYPE).cloned();
    let mut tally = UpstreamBodyTally::default();
    let stream = upstream.bytes_stream().map(move |chunk| {
        let _request_guard = &request_guard;
        match chunk {
            Ok(chunk) => {
                tally.add(chunk.len());
                Ok(chunk)
            }
            Err(error) => {
                tally.fail(error);
                Err(std::io::Error::other("upstream media read failed"))
            }
        }
    });
    let mut response = Response::new(Body::from_stream(stream));
    let headers = response.headers_mut();
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    headers.insert("x-accel-buffering", HeaderValue::from_static("no"));
    if let Some(content_type) = content_type {
        headers.insert(header::CONTENT_TYPE, content_type);
    }
    response
}

/// Open the provider stream, and try each alternate URL in turn.
///
/// The broker starts with the URL that most recently worked. It moves to the
/// next URL only when the provider cannot be reached or returns a server
/// error. A client error, such as a rejected credential, stops the attempt,
/// because the alternate URLs use the same account.
async fn open_stream_upstream(state: &BrokerState) -> Option<reqwest::Response> {
    let count = state.endpoint.url_count();
    let start = state.preferred.load(Ordering::Relaxed) % count;
    for offset in 0..count {
        let index = (start + offset) % count;
        let (url, headers) = state.endpoint.candidate(index);
        let request = state.client.get(url).headers(headers.clone()).send();
        let result = if offset + 1 < count {
            if let Ok(result) = tokio::time::timeout(state.endpoint.attempt_timeout, request).await
            {
                result
            } else {
                tracing::warn!(
                    url_index = index,
                    url_count = count,
                    "media broker provider stream request reached the URL attempt limit"
                );
                log_next_alternate(offset, count, index);
                continue;
            }
        } else {
            request.await
        };
        let upstream = match result {
            Ok(upstream) => upstream,
            Err(error) => {
                log_upstream_request_error("stream", error);
                log_next_alternate(offset, count, index);
                continue;
            }
        };
        let summary = UpstreamResponseSummary::new(url, &upstream);
        let status = upstream.status();
        if !status.is_success() {
            let body = upstream_error_excerpt(upstream).await;
            summary.log_rejected("stream", &body);
            if status.is_server_error() {
                log_next_alternate(offset, count, index);
                continue;
            }
            return None;
        }
        summary.log_accepted("stream");
        if index != start {
            tracing::info!(
                url_index = index,
                url_count = count,
                "media broker opened the provider stream on an alternate URL"
            );
        }
        state.preferred.store(index, Ordering::Relaxed);
        return Some(upstream);
    }
    None
}

fn log_next_alternate(offset: usize, count: usize, index: usize) {
    if offset + 1 < count {
        tracing::info!(
            failed_url_index = index,
            url_count = count,
            "media broker will try an alternate provider URL"
        );
    }
}

/// The largest provider error body that the broker reads for a log excerpt.
const UPSTREAM_ERROR_EXCERPT_BYTES: usize = 160;

/// Redacted facts about one provider response.
///
/// The provider URL and the header values can contain credentials. This
/// summary keeps only the status, the content type, the content length, and
/// whether the provider redirected to a different host.
struct UpstreamResponseSummary {
    status: u16,
    content_type: String,
    content_length: Option<u64>,
    redirected_to_other_host: bool,
}

impl UpstreamResponseSummary {
    fn new(requested_url: &str, response: &reqwest::Response) -> Self {
        let requested_host = reqwest::Url::parse(requested_url)
            .ok()
            .and_then(|url| url.host_str().map(str::to_owned));
        Self {
            status: response.status().as_u16(),
            content_type: response
                .headers()
                .get(header::CONTENT_TYPE)
                .and_then(|value| value.to_str().ok())
                .map_or_else(|| "none".to_owned(), sanitize_log_text),
            content_length: response.content_length(),
            redirected_to_other_host: requested_host.as_deref() != response.url().host_str(),
        }
    }

    fn log_accepted(&self, request: &'static str) {
        tracing::info!(
            request,
            status = self.status,
            content_type = %self.content_type,
            content_length = ?self.content_length,
            redirected_to_other_host = self.redirected_to_other_host,
            "media broker opened the provider response"
        );
    }

    fn log_rejected(&self, request: &'static str, body: &str) {
        tracing::warn!(
            request,
            status = self.status,
            content_type = %self.content_type,
            content_length = ?self.content_length,
            redirected_to_other_host = self.redirected_to_other_host,
            body_excerpt = %body,
            "media broker received an unsuccessful provider status"
        );
    }
}

fn log_upstream_request_error(request: &'static str, error: reqwest::Error) {
    tracing::warn!(
        request,
        timeout = error.is_timeout(),
        connect = error.is_connect(),
        redirect = error.is_redirect(),
        error = %error.without_url(),
        "media broker could not reach the provider"
    );
}

/// Read a short, printable excerpt of a provider error body.
///
/// Provider error pages can echo the request. The excerpt drops URL text and
/// any `key=value` pair so that credentials do not reach the log.
async fn upstream_error_excerpt(response: reqwest::Response) -> String {
    let mut stream = response.bytes_stream();
    let mut bytes = Vec::new();
    while bytes.len() < UPSTREAM_ERROR_EXCERPT_BYTES {
        match tokio::time::timeout(Duration::from_secs(2), stream.next()).await {
            Ok(Some(Ok(chunk))) => bytes.extend_from_slice(&chunk),
            _ => break,
        }
    }
    bytes.truncate(UPSTREAM_ERROR_EXCERPT_BYTES);
    redact_log_excerpt(&String::from_utf8_lossy(&bytes))
}

fn redact_log_excerpt(text: &str) -> String {
    sanitize_log_text(text)
        .split_whitespace()
        .map(|word| {
            let lower = word.to_ascii_lowercase();
            if lower.contains("://") || word.contains('=') || lower.contains("password") {
                "<redacted>"
            } else {
                word
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

fn sanitize_log_text(text: &str) -> String {
    text.chars()
        .map(|character| {
            if character.is_control() {
                ' '
            } else {
                character
            }
        })
        .collect()
}

/// Count the bytes of one provider stream body and log the total at the end.
#[derive(Default)]
struct UpstreamBodyTally {
    bytes: u64,
    failure: Option<String>,
}

impl UpstreamBodyTally {
    fn add(&mut self, length: usize) {
        self.bytes = self
            .bytes
            .saturating_add(u64::try_from(length).unwrap_or(u64::MAX));
    }

    fn fail(&mut self, error: reqwest::Error) {
        self.failure = Some(error.without_url().to_string());
    }
}

impl Drop for UpstreamBodyTally {
    fn drop(&mut self) {
        if let Some(error) = &self.failure {
            tracing::warn!(
                bytes = self.bytes,
                error = %error,
                "media broker provider stream failed"
            );
        } else {
            tracing::info!(bytes = self.bytes, "media broker provider stream ended");
        }
    }
}

fn empty_response(status: StatusCode) -> Response {
    let mut response = Response::new(Body::empty());
    *response.status_mut() = status;
    response
}

fn new_session_token() -> String {
    format!(
        "{}{}{}",
        Uuid::new_v4().simple(),
        Uuid::new_v4().simple(),
        Uuid::new_v4().simple()
    )
}

fn digest(value: &[u8]) -> [u8; 32] {
    Sha256::digest(value).into()
}

fn constant_time_eq(left: &[u8; 32], right: &[u8; 32]) -> bool {
    left.iter()
        .zip(right)
        .fold(0_u8, |difference, (left, right)| {
            difference | (left ^ right)
        })
        == 0
}

#[cfg(test)]
mod tests {
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };

    use axum::{
        extract::State,
        http::{HeaderMap, StatusCode, header},
        routing::get,
    };

    use super::*;

    #[test]
    fn error_excerpts_drop_urls_and_key_value_pairs() {
        let excerpt = redact_log_excerpt(
            "Forbidden\r\nsee http://host/live/user/secret/1.ts token=abc Password: x",
        );
        assert_eq!(excerpt, "Forbidden see <redacted> <redacted> <redacted> x");
    }

    #[test]
    fn tokens_have_more_than_256_bits_of_random_input() {
        let first = new_session_token();
        let second = new_session_token();
        assert_eq!(first.len(), 96);
        assert!(first.chars().all(|character| character.is_ascii_hexdigit()));
        assert_ne!(first, second);
        assert!(constant_time_eq(
            &digest(first.as_bytes()),
            &digest(first.as_bytes())
        ));
        assert!(!constant_time_eq(
            &digest(first.as_bytes()),
            &digest(second.as_bytes())
        ));
    }

    #[test]
    fn hls_configuration_rejects_zero_limits() {
        assert_eq!(
            HlsBrokerConfig::new(Duration::ZERO, 1, 1, 1, 1),
            Err(HlsBrokerConfigError::ZeroTokenLifetime)
        );
        assert_eq!(
            HlsBrokerConfig::new(Duration::from_secs(1), 0, 1, 1, 1),
            Err(HlsBrokerConfigError::ZeroTokenRequests)
        );
        assert_eq!(
            HlsBrokerConfig::new(Duration::from_secs(1), 1, 0, 1, 1),
            Err(HlsBrokerConfigError::ZeroResponseSize)
        );
        assert_eq!(
            HlsBrokerConfig::new(Duration::from_secs(1), 1, 1, 0, 1),
            Err(HlsBrokerConfigError::ZeroUriSize)
        );
        assert_eq!(
            HlsBrokerConfig::new(Duration::from_secs(1), 1, 1, 1, 0),
            Err(HlsBrokerConfigError::ZeroTokens)
        );
    }

    #[tokio::test]
    async fn broker_supports_reconnects_and_redacts_all_credentials() {
        #[derive(Clone)]
        struct UpstreamState {
            requests: Arc<AtomicUsize>,
        }

        async fn upstream(State(state): State<UpstreamState>, headers: HeaderMap) -> String {
            state.requests.fetch_add(1, Ordering::SeqCst);
            let authorization = headers
                .get(header::AUTHORIZATION)
                .and_then(|value| value.to_str().ok())
                .unwrap_or_default();
            let cookie = headers
                .get(header::COOKIE)
                .and_then(|value| value.to_str().ok())
                .unwrap_or_default();
            format!("{authorization}|{cookie}")
        }

        let requests = Arc::new(AtomicUsize::new(0));
        let upstream_listener = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
            .await
            .unwrap();
        let upstream_address = upstream_listener.local_addr().unwrap();
        let upstream_requests = Arc::clone(&requests);
        let upstream_task = tokio::spawn(async move {
            axum::serve(
                upstream_listener,
                Router::new()
                    .route("/provider/live", get(upstream))
                    .with_state(UpstreamState {
                        requests: upstream_requests,
                    }),
            )
            .await
            .unwrap();
        });

        let provider_url = format!(
            "http://{upstream_address}/provider/live?username=provider-user&password=provider-password"
        );
        let mut endpoint = CredentialBrokerEndpoint::new(provider_url.clone());
        endpoint.headers_mut().insert(
            header::AUTHORIZATION,
            HeaderValue::from_static("Bearer provider-secret"),
        );
        endpoint.headers_mut().insert(
            header::COOKIE,
            HeaderValue::from_static("session=provider-cookie"),
        );
        let broker = CredentialBroker::start(Client::new(), endpoint.clone())
            .await
            .unwrap();
        let broker_debug = format!("{broker:?} {endpoint:?}");
        for secret in [
            "provider-user",
            "provider-password",
            "provider-secret",
            "provider-cookie",
        ] {
            assert!(!broker_debug.contains(secret));
        }

        let process_url = broker.input_source.broker_url().as_str().to_owned();
        assert!(process_url.starts_with("http://127.0.0.1:"));
        assert!(!process_url.contains("provider-"));
        let response = Client::new().get(&process_url).send().await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.headers()[header::CACHE_CONTROL], "no-store");
        let body = response.text().await.unwrap();
        assert_eq!(body, "Bearer provider-secret|session=provider-cookie");

        let replay = Client::new().get(&process_url).send().await.unwrap();
        assert_eq!(replay.status(), StatusCode::OK);
        assert_eq!(
            replay.text().await.unwrap(),
            "Bearer provider-secret|session=provider-cookie"
        );
        assert_eq!(requests.load(Ordering::SeqCst), 2);

        broker.shutdown().await.unwrap();
        upstream_task.abort();
    }

    async fn status_upstream(status: StatusCode, hits: Arc<AtomicUsize>) -> String {
        let listener = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
            .await
            .unwrap();
        let address = listener.local_addr().unwrap();
        let app = Router::new().route(
            "/live",
            get(move || {
                let hits = Arc::clone(&hits);
                async move {
                    hits.fetch_add(1, Ordering::SeqCst);
                    (status, "media-bytes")
                }
            }),
        );
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        format!("http://{address}/live")
    }

    #[tokio::test]
    async fn stream_broker_uses_an_alternate_url_when_the_primary_refuses() {
        let hits = Arc::new(AtomicUsize::new(0));
        let alternate = status_upstream(StatusCode::OK, Arc::clone(&hits)).await;
        let mut endpoint = CredentialBrokerEndpoint::new("http://127.0.0.1:1/live");
        endpoint.add_alternate(alternate, HeaderMap::new());
        assert_eq!(endpoint.url_count(), 2);
        let broker = CredentialBroker::start(Client::new(), endpoint)
            .await
            .unwrap();
        let active_url = broker.active_url();
        assert_eq!(active_url.load(Ordering::Relaxed), 0);
        for _ in 0..2 {
            let response = Client::new()
                .get(broker.input_source.broker_url().as_str())
                .send()
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::OK);
            assert_eq!(response.text().await.unwrap(), "media-bytes");
        }
        assert_eq!(hits.load(Ordering::SeqCst), 2);
        assert_eq!(active_url.load(Ordering::Relaxed), 1);
        broker.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn stream_broker_reaches_an_alternate_when_the_primary_never_answers() {
        let listener = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
            .await
            .unwrap();
        let black_hole = format!("http://{}/live", listener.local_addr().unwrap());
        let held = tokio::spawn(async move {
            let mut sockets = Vec::new();
            while let Ok((socket, _)) = listener.accept().await {
                sockets.push(socket);
            }
        });
        let hits = Arc::new(AtomicUsize::new(0));
        let alternate = status_upstream(StatusCode::OK, Arc::clone(&hits)).await;
        let mut endpoint = CredentialBrokerEndpoint::new(black_hole);
        endpoint.add_alternate(alternate, HeaderMap::new());
        endpoint.set_attempt_timeout(Duration::from_millis(100));
        let broker = CredentialBroker::start(Client::new(), endpoint)
            .await
            .unwrap();
        let started = std::time::Instant::now();
        let response = Client::new()
            .get(broker.input_source.broker_url().as_str())
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(hits.load(Ordering::SeqCst), 1);
        assert!(started.elapsed() < Duration::from_secs(2));
        broker.shutdown().await.unwrap();
        held.abort();
    }

    #[tokio::test]
    async fn stream_broker_tries_an_alternate_after_a_server_error() {
        let primary_hits = Arc::new(AtomicUsize::new(0));
        let alternate_hits = Arc::new(AtomicUsize::new(0));
        let primary =
            status_upstream(StatusCode::SERVICE_UNAVAILABLE, Arc::clone(&primary_hits)).await;
        let alternate = status_upstream(StatusCode::OK, Arc::clone(&alternate_hits)).await;
        let mut endpoint = CredentialBrokerEndpoint::new(primary);
        endpoint.add_alternate(alternate, HeaderMap::new());
        let broker = CredentialBroker::start(Client::new(), endpoint)
            .await
            .unwrap();
        let response = Client::new()
            .get(broker.input_source.broker_url().as_str())
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(primary_hits.load(Ordering::SeqCst), 1);
        assert_eq!(alternate_hits.load(Ordering::SeqCst), 1);
        broker.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn stream_broker_does_not_try_an_alternate_after_a_client_error() {
        let primary_hits = Arc::new(AtomicUsize::new(0));
        let alternate_hits = Arc::new(AtomicUsize::new(0));
        let primary = status_upstream(StatusCode::FORBIDDEN, Arc::clone(&primary_hits)).await;
        let alternate = status_upstream(StatusCode::OK, Arc::clone(&alternate_hits)).await;
        let mut endpoint = CredentialBrokerEndpoint::new(primary);
        endpoint.add_alternate(alternate, HeaderMap::new());
        let broker = CredentialBroker::start(Client::new(), endpoint)
            .await
            .unwrap();
        let response = Client::new()
            .get(broker.input_source.broker_url().as_str())
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_GATEWAY);
        assert_eq!(primary_hits.load(Ordering::SeqCst), 1);
        assert_eq!(alternate_hits.load(Ordering::SeqCst), 0);
        broker.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn stream_broker_returns_a_gateway_error_when_every_url_refuses() {
        let mut endpoint = CredentialBrokerEndpoint::new("http://127.0.0.1:1/live");
        endpoint.add_alternate("http://127.0.0.1:1/other", HeaderMap::new());
        let broker = CredentialBroker::start(Client::new(), endpoint)
            .await
            .unwrap();
        let response = Client::new()
            .get(broker.input_source.broker_url().as_str())
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_GATEWAY);
        broker.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn upstream_failures_return_only_a_redacted_gateway_error() {
        let endpoint = CredentialBrokerEndpoint::new(
            "http://127.0.0.1:1/live?username=secret&password=secret",
        );
        let broker = CredentialBroker::start(Client::new(), endpoint)
            .await
            .unwrap();
        let response = Client::new()
            .get(broker.input_source.broker_url().as_str())
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_GATEWAY);
        assert!(response.text().await.unwrap().is_empty());
        broker.shutdown().await.unwrap();
    }

    #[tokio::test]
    #[allow(clippy::too_many_lines)]
    async fn hls_broker_rewrites_nested_playlists_segments_keys_and_maps() {
        use std::{collections::HashMap, sync::Mutex};

        use axum::{
            Router,
            body::Body,
            extract::{Path, State},
            response::Response,
            routing::get,
        };

        #[derive(Clone)]
        struct UpstreamState {
            address: Arc<Mutex<Option<std::net::SocketAddr>>>,
            requests: Arc<Mutex<HashMap<String, usize>>>,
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
            let address = state.address.lock().unwrap().unwrap();
            let body = match path.as_str() {
                "master.m3u8" => format!(
                    "#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=1\nnested/child.m3u8\n#EXT-X-KEY:METHOD=AES-128,URI=\"keys/key.bin\"\n#EXT-X-MAP:URI=\"/maps/init.mp4\"\nsegments/one.ts\nhttp://{address}/absolute/two.ts?provider-token=secret\n"
                ),
                "nested/child.m3u8" => "#EXTM3U\n#EXTINF:2,Child\nchild/two.ts\n".to_owned(),
                "keys/key.bin" => "key-data".to_owned(),
                "maps/init.mp4" => "map-data".to_owned(),
                "segments/one.ts" => "segment-one".to_owned(),
                "absolute/two.ts" => "segment-two".to_owned(),
                _ => "missing".to_owned(),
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
            address: Arc::new(Mutex::new(None)),
            requests: Arc::new(Mutex::new(HashMap::new())),
        };
        let listener = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
            .await
            .unwrap();
        let address = listener.local_addr().unwrap();
        *state.address.lock().unwrap() = Some(address);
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

        let mut endpoint = CredentialBrokerEndpoint::new(format!(
            "http://{address}/master.m3u8?username=provider-user&password=provider-password"
        ));
        endpoint.headers_mut().insert(
            header::AUTHORIZATION,
            HeaderValue::from_static("Bearer provider-secret"),
        );
        let broker = CredentialBroker::start_hls(
            Client::new(),
            endpoint.clone(),
            HlsBrokerConfig::default(),
        )
        .await
        .unwrap();
        let debug = format!("{broker:?} {endpoint:?}");
        for secret in ["provider-user", "provider-password", "provider-secret"] {
            assert!(!debug.contains(secret));
        }

        let master_url = broker.input_source().broker_url().as_str().to_owned();
        let master = Client::new()
            .get(&master_url)
            .send()
            .await
            .unwrap()
            .text()
            .await
            .unwrap();
        assert!(master.starts_with("#EXTM3U\n"));
        for secret in [
            "provider-user",
            "provider-password",
            "provider-secret",
            "provider-token",
        ] {
            assert!(!master.contains(secret));
        }
        let urls = hls_urls(&master);
        assert_eq!(urls.len(), 5);
        assert!(urls.iter().all(|url| url.starts_with("http://127.0.0.1:")));

        let nested = Client::new()
            .get(&urls[0])
            .send()
            .await
            .unwrap()
            .text()
            .await
            .unwrap();
        assert!(nested.starts_with("#EXTM3U\n"));
        let nested_urls = hls_urls(&nested);
        assert_eq!(nested_urls.len(), 1);
        assert_eq!(
            Client::new()
                .get(&nested_urls[0])
                .send()
                .await
                .unwrap()
                .status(),
            StatusCode::OK
        );

        for (url, expected) in
            urls.iter()
                .skip(1)
                .zip(["key-data", "map-data", "segment-one", "segment-two"])
        {
            let response = Client::new().get(url).send().await.unwrap();
            assert_eq!(response.status(), StatusCode::OK);
            assert_eq!(response.text().await.unwrap(), expected);
        }
        {
            let requests = state.requests.lock().unwrap();
            for path in [
                "master.m3u8",
                "nested/child.m3u8",
                "nested/child/two.ts",
                "keys/key.bin",
                "maps/init.mp4",
                "segments/one.ts",
                "absolute/two.ts",
            ] {
                assert_eq!(requests.get(path), Some(&1));
            }
        }

        broker.shutdown().await.unwrap();
        server.abort();
    }

    #[tokio::test]
    async fn hls_broker_rejects_unknown_expired_limited_and_invalid_resources() {
        use axum::{Router, body::Body, extract::Path, response::Response, routing::get};

        async fn upstream(Path(path): Path<String>) -> Response {
            let body = match path.as_str() {
                "valid.m3u8" => "#EXTM3U\n#EXTINF:2,Valid\nsegment.ts\n",
                "malformed.m3u8" => "not-a-manifest\n",
                "scheme.m3u8" => "#EXTM3U\nfile:///secret.ts\n",
                "large.m3u8" => "#EXTM3U\n012345678901234567890123456789\n",
                _ => "segment",
            };
            Response::new(Body::from(body))
        }

        let listener = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
            .await
            .unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            axum::serve(listener, Router::new().route("/{*path}", get(upstream)))
                .await
                .unwrap();
        });
        let client = Client::new();

        let config = HlsBrokerConfig::new(Duration::from_millis(20), 1, 24, 128, 8).unwrap();
        let broker = CredentialBroker::start_hls(
            client.clone(),
            CredentialBrokerEndpoint::new(format!("http://{address}/valid.m3u8")),
            config,
        )
        .await
        .unwrap();
        let input_url = broker.input_source().broker_url().as_str().to_owned();
        let unknown = input_url.replacen("/hls/", "/hls/unknown-", 1);
        assert_eq!(
            client.get(unknown).send().await.unwrap().status(),
            StatusCode::NOT_FOUND
        );
        tokio::time::sleep(Duration::from_millis(25)).await;
        assert_eq!(
            client.get(&input_url).send().await.unwrap().status(),
            StatusCode::NOT_FOUND
        );
        broker.shutdown().await.unwrap();

        for path in ["malformed.m3u8", "scheme.m3u8", "large.m3u8"] {
            let broker = CredentialBroker::start_hls(
                client.clone(),
                CredentialBrokerEndpoint::new(format!("http://{address}/{path}")),
                HlsBrokerConfig::new(Duration::from_secs(1), 1, 24, 128, 8).unwrap(),
            )
            .await
            .unwrap();
            let response = client
                .get(broker.input_source().broker_url().as_str())
                .send()
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::BAD_GATEWAY, "{path}");
            broker.shutdown().await.unwrap();
        }

        let broker = CredentialBroker::start_hls(
            client.clone(),
            CredentialBrokerEndpoint::new(format!("http://{address}/valid.m3u8")),
            HlsBrokerConfig::new(Duration::from_secs(1), 1, 1_024, 128, 8).unwrap(),
        )
        .await
        .unwrap();
        let input_url = broker.input_source().broker_url().as_str().to_owned();
        // A live player reads the same playlist again and again. The
        // request limit applies only to segments.
        let mut manifest = String::new();
        for _ in 0..3 {
            let response = client.get(&input_url).send().await.unwrap();
            assert_eq!(response.status(), StatusCode::OK);
            manifest = response.text().await.unwrap();
        }
        let segment_url = hls_urls(&manifest).pop().expect("segment URL");
        assert_eq!(
            client.get(&segment_url).send().await.unwrap().status(),
            StatusCode::OK
        );
        assert_eq!(
            client.get(&segment_url).send().await.unwrap().status(),
            StatusCode::NOT_FOUND
        );
        broker.shutdown().await.unwrap();
        server.abort();
    }

    #[test]
    fn hls_resource_names_keep_demuxer_extensions() {
        assert_eq!(hls_resource_name("segment.ts?token=1"), "resource.ts");
        assert_eq!(hls_resource_name("captions/part_1.VTT"), "resource.vtt");
        assert_eq!(hls_resource_name("audio.aac#t=1"), "resource.aac");
        assert_eq!(hls_resource_name("init.mp4"), "resource.mp4");
        assert_eq!(hls_resource_name("key.key"), "resource.key");
        assert_eq!(hls_resource_name("segment.php"), "resource.ts");
        assert_eq!(hls_resource_name("segment"), "resource.ts");
    }

    #[tokio::test]
    async fn hls_broker_keeps_a_read_manifest_alive_and_follows_redirects() {
        use axum::{
            Router, body::Body, extract::Path, http::header::LOCATION, response::Response,
            routing::get,
        };

        async fn upstream(Path(path): Path<String>) -> Response {
            match path.as_str() {
                "start.m3u8" => {
                    let mut response = Response::new(Body::empty());
                    *response.status_mut() = StatusCode::FOUND;
                    response
                        .headers_mut()
                        .insert(LOCATION, HeaderValue::from_static("/cdn/live/index.m3u8"));
                    response
                }
                "cdn/live/index.m3u8" => Response::new(Body::from(
                    "#EXTM3U\n#EXTINF:2,\n../segment.ts\n#EXTINF:2,\nsegment.ts\n",
                )),
                "cdn/segment.ts" => Response::new(Body::from("parent-segment")),
                "cdn/live/segment.ts" => Response::new(Body::from("redirected-segment")),
                _ => {
                    let mut response = Response::new(Body::empty());
                    *response.status_mut() = StatusCode::NOT_FOUND;
                    response
                }
            }
        }

        let listener = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
            .await
            .unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            axum::serve(listener, Router::new().route("/{*path}", get(upstream)))
                .await
                .unwrap();
        });
        let client = Client::new();
        let ttl = Duration::from_millis(200);
        let broker = CredentialBroker::start_hls(
            client.clone(),
            CredentialBrokerEndpoint::new(format!("http://{address}/start.m3u8")),
            HlsBrokerConfig::new(ttl, 1, 1_024, 256, 64).unwrap(),
        )
        .await
        .unwrap();
        let input_url = broker.input_source().broker_url().as_str().to_owned();

        // Each read extends the lifetime, so reads that together last longer
        // than one lifetime still succeed.
        let mut manifest = String::new();
        for _ in 0..4 {
            let response = client.get(&input_url).send().await.unwrap();
            assert_eq!(response.status(), StatusCode::OK);
            manifest = response.text().await.unwrap();
            tokio::time::sleep(ttl / 2).await;
        }
        // Segment paths resolve from the URL after the redirect. A `../`
        // path resolves as it does in a player.
        let segment_urls = hls_urls(&manifest);
        assert_eq!(segment_urls.len(), 2);
        for (url, expected) in segment_urls
            .iter()
            .zip(["parent-segment", "redirected-segment"])
        {
            let response = client.get(url).send().await.unwrap();
            assert_eq!(response.status(), StatusCode::OK);
            assert_eq!(response.text().await.unwrap(), expected);
        }

        // A manifest that nobody reads for one lifetime expires.
        tokio::time::sleep(ttl + Duration::from_millis(50)).await;
        assert_eq!(
            client.get(&input_url).send().await.unwrap().status(),
            StatusCode::NOT_FOUND
        );
        broker.shutdown().await.unwrap();
        server.abort();
    }

    fn hls_urls(manifest: &str) -> Vec<String> {
        manifest
            .lines()
            .flat_map(|line| {
                let mut urls = Vec::new();
                if line.starts_with("http://") {
                    urls.push(line.to_owned());
                }
                let mut remaining = line;
                while let Some(start) = remaining.find("URI=\"") {
                    let after_start = &remaining[start + 5..];
                    let end = after_start.find('"').unwrap();
                    urls.push(after_start[..end].to_owned());
                    remaining = &after_start[end + 1..];
                }
                urls
            })
            .collect()
    }
}
