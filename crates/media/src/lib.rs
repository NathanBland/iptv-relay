//! Media-plane primitives for sharing IPTV upstreams safely.
//!
//! A shared upstream session can own a [`SlotLease`], publish packets through an
//! [`MpegTsRing`], and be deduplicated by a [`SharedSessionRegistry`]. Native
//! HTTP and fixed `FFmpeg`/VLC adapters provide the corresponding input edges.

pub mod broker;
pub mod credential_broker;
pub mod meter;
mod pacing;
pub mod passive;
pub mod probe;
pub mod process;
mod psi;
pub mod recovery;
pub mod registry;
pub mod remux;
pub mod ring;
pub mod session;
pub mod slate;

pub use broker::{AcquireError, PoolSnapshot, ProviderSlotBroker, SlotLease};
pub use credential_broker::{
    CredentialBroker, CredentialBrokerEndpoint, CredentialBrokerError, HlsBrokerConfig,
    HlsBrokerConfigError,
};
pub use meter::StreamRates;
pub use passive::{PassiveStreamAnalyzer, StreamMetadata, sample_cursor_metadata};
pub use probe::{
    StreamProbe, StreamProbeFailure, StreamProbeOutcome, StreamProbeQuality, StreamProbeSpec,
};
pub use process::{
    AuditedProcessCommand, BrokeredInputFormat, BrokeredProcessInputSession,
    BrokeredProcessStartError, FfmpegInputAdapter, InputSource, InputSourceError,
    LeasedBrokeredProcessInputSession, ProcessAdapterError, ProcessAdapterKind, ProcessExit,
    ProcessFailureStage, ProcessInputSession, VlcInputAdapter,
};
pub use recovery::{
    ActiveStreamReader, DEFAULT_RECOVERY_WINDOW, HttpTsSessionSnapshot, MAX_RECOVERY_WINDOW,
    RecoveryConfigError, RecoveryPolicy, SessionFailureKind, SessionState,
};
pub use registry::SharedSessionRegistry;
pub use remux::{
    MatroskaBitrates, MatroskaByteStream, RemuxExit, RemuxInputEnd, RemuxOutputEnd, RemuxReport,
    RemuxSide, RemuxSummary, spawn_matroska_remux, spawn_matroska_remux_with_report,
};
pub use ring::{
    DEFAULT_PRE_ROLL, MPEG_TS_PACKET_SIZE, MpegTsRing, MpegTsRingConfig, RingCloseReason,
    RingConfigError, RingCursor, RingRateReader, RingRead, RingReadError, RingSnapshot,
    RingWriteError, WriteOutcome,
};
pub use session::{
    HttpTsEndpoint, HttpTsSessionKey, HttpTsSessionManager, HttpTsSourceSpec, InputAdapterPolicy,
    MpegTsPacketizer, PacketizerError, ProviderSpec, SessionAdapterDiagnostics,
    SessionInputAdapter, SessionStartError, ViewerByteStream, ViewerHandle, ViewerStreamError,
};
pub use slate::{
    MeasuredStreamProfile, SlateKind, SlateOptions, SlateProfile, SlatedOpen, SlatedStream,
    SpliceMuxer, StartFailure, open_with_slates,
};

/// The longest wait for a TCP or TLS connection to a provider host.
///
/// A host that drops packets does not refuse the connection. This limit stops
/// one connection attempt from using all of the startup time.
pub const PROVIDER_CONNECT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

/// Returns the HTTP client for provider media requests.
///
/// The client sends the provider User-Agent from
/// [`iptv_domain::provider_user_agent`]. Some providers refuse stream
/// requests without a player User-Agent. Each connection attempt stops after
/// [`PROVIDER_CONNECT_TIMEOUT`].
#[must_use]
pub fn provider_http_client() -> reqwest::Client {
    reqwest::Client::builder()
        .user_agent(iptv_domain::provider_user_agent())
        .connect_timeout(PROVIDER_CONNECT_TIMEOUT)
        .build()
        .unwrap_or_else(|_error| {
            tracing::warn!(
                "provider HTTP client construction failed; the client sends no User-Agent"
            );
            reqwest::Client::new()
        })
}

#[cfg(test)]
mod provider_client_tests {
    use axum::{Router, http::HeaderMap, routing::get};

    #[tokio::test]
    async fn provider_client_sends_the_provider_user_agent() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let app = Router::new().route(
            "/",
            get(|headers: HeaderMap| async move {
                headers
                    .get(reqwest::header::USER_AGENT)
                    .and_then(|value| value.to_str().ok())
                    .unwrap_or_default()
                    .to_owned()
            }),
        );
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let body = super::provider_http_client()
            .get(format!("http://{address}/"))
            .send()
            .await
            .unwrap()
            .text()
            .await
            .unwrap();
        assert_eq!(body, iptv_domain::provider_user_agent());
    }
}
