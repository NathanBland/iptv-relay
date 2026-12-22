//! Deterministic provider used by connection-sharing acceptance tests.

use std::{
    env,
    fmt::Write as _,
    net::SocketAddr,
    process::Stdio,
    sync::{
        Arc, OnceLock,
        atomic::{AtomicU64, AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};

use anyhow::{Context, Result};
use async_stream::stream;
use axum::{
    Json, Router,
    body::Body,
    extract::{Path, State},
    http::{HeaderValue, StatusCode, header},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use bytes::Bytes;
use serde::Serialize;
use tokio::{io::AsyncReadExt, net::TcpListener, process::Command, signal};

const CHANNEL_COUNT: usize = 3;
/// The duration of one HLS segment, in seconds.
const HLS_SEGMENT_SECONDS: u64 = 2;
/// The number of segments in each live HLS playlist.
const HLS_WINDOW_SEGMENTS: u64 = 3;

#[derive(Debug)]
struct Counters {
    active: AtomicUsize,
    high_water: AtomicUsize,
    opens: [AtomicU64; CHANNEL_COUNT],
    rejected: AtomicU64,
    max_connections: usize,
}

impl Counters {
    fn new(max_connections: usize) -> Self {
        Self {
            active: AtomicUsize::new(0),
            high_water: AtomicUsize::new(0),
            opens: std::array::from_fn(|_| AtomicU64::new(0)),
            rejected: AtomicU64::new(0),
            max_connections,
        }
    }

    fn reserve(self: &Arc<Self>, channel: usize) -> Option<ConnectionGuard> {
        loop {
            let active = self.active.load(Ordering::SeqCst);
            if active >= self.max_connections {
                self.rejected.fetch_add(1, Ordering::SeqCst);
                return None;
            }
            if self
                .active
                .compare_exchange(active, active + 1, Ordering::SeqCst, Ordering::SeqCst)
                .is_ok()
            {
                self.high_water.fetch_max(active + 1, Ordering::SeqCst);
                self.opens[channel].fetch_add(1, Ordering::SeqCst);
                return Some(ConnectionGuard {
                    counters: Arc::clone(self),
                });
            }
        }
    }
}

#[derive(Debug)]
struct ConnectionGuard {
    counters: Arc<Counters>,
}

impl Drop for ConnectionGuard {
    fn drop(&mut self) {
        self.counters.active.fetch_sub(1, Ordering::SeqCst);
    }
}

#[derive(Clone, Debug)]
struct AppState {
    counters: Arc<Counters>,
    base_url: Arc<str>,
    /// True when the playlist lists HLS streams in place of MPEG-TS streams.
    hls: bool,
    /// The media format of each MPEG-TS channel.
    formats: [ChannelFormat; CHANNEL_COUNT],
    /// The time between the request and the media of each MPEG-TS channel.
    start_delays: [Duration; CHANNEL_COUNT],
    /// The time after its first request that each MPEG-TS channel is down.
    outages: [Duration; CHANNEL_COUNT],
    first_requests: Arc<[OnceLock<Instant>; CHANNEL_COUNT]>,
}

/// The media format of one MPEG-TS channel.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum ChannelFormat {
    Mpeg2,
    H264,
    /// H.265 with the Main 10 profile.
    Hevc10,
}

impl ChannelFormat {
    fn parse(value: &str) -> Result<Self> {
        match value {
            "mpeg2" => Ok(Self::Mpeg2),
            "h264" => Ok(Self::H264),
            "hevc10" => Ok(Self::Hevc10),
            other => anyhow::bail!(
                "FAKE_PROVIDER_VIDEO_FORMATS must have mpeg2, h264, or hevc10, not {other}"
            ),
        }
    }

    /// The `FFmpeg` codec arguments. H.264 and H.265 have B-frames, as most
    /// live streams have.
    fn arguments(self) -> &'static [&'static str] {
        match self {
            Self::Mpeg2 => &["-c:v", "mpeg2video", "-c:a", "mp2"],
            Self::H264 => &[
                "-c:v", "libx264", "-preset", "veryfast", "-bf", "3", "-pix_fmt", "yuv420p",
                "-c:a", "aac",
            ],
            Self::Hevc10 => &[
                "-c:v",
                "libx265",
                "-preset",
                "ultrafast",
                "-x265-params",
                "log-level=error:bframes=3:b-adapt=0",
                "-pix_fmt",
                "yuv420p10le",
                "-c:a",
                "aac",
            ],
        }
    }
}

/// Reads one value for each channel from a comma-separated list. No value
/// gives `default` for each channel.
fn parse_channel_values<T: Copy>(
    name: &str,
    default: T,
    parse: impl Fn(&str) -> Result<T>,
    value: Option<&str>,
) -> Result<[T; CHANNEL_COUNT]> {
    let value = value.map(str::trim).unwrap_or_default();
    if value.is_empty() {
        return Ok([default; CHANNEL_COUNT]);
    }
    let values = value
        .split(',')
        .map(|item| parse(item.trim()))
        .collect::<Result<Vec<_>>>()?;
    values
        .try_into()
        .map_err(|_| anyhow::anyhow!("{name} must have {CHANNEL_COUNT} values"))
}

fn parse_seconds(value: &str) -> Result<Duration> {
    value
        .parse()
        .map(Duration::from_secs)
        .context("a channel time must have whole seconds")
}

#[derive(Debug, Serialize)]
struct Metrics {
    active_streams: usize,
    high_water: usize,
    max_connections: usize,
    stream_opens: [u64; CHANNEL_COUNT],
    rejected_connections: u64,
}

#[tokio::main]
async fn main() -> Result<()> {
    let bind: SocketAddr = env::var("FAKE_PROVIDER_BIND")
        .unwrap_or_else(|_| "0.0.0.0:8090".to_owned())
        .parse()
        .context("parse FAKE_PROVIDER_BIND")?;
    let max_connections = env::var("FAKE_PROVIDER_MAX_CONNECTIONS")
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(CHANNEL_COUNT);
    let state = AppState {
        counters: Arc::new(Counters::new(max_connections)),
        base_url: env::var("FAKE_PROVIDER_BASE_URL")
            .unwrap_or_else(|_| format!("http://{bind}"))
            .trim_end_matches('/')
            .into(),
        hls: parse_stream_format(env::var("FAKE_PROVIDER_FORMAT").ok().as_deref())?,
        formats: parse_channel_values(
            "FAKE_PROVIDER_VIDEO_FORMATS",
            ChannelFormat::Mpeg2,
            ChannelFormat::parse,
            env::var("FAKE_PROVIDER_VIDEO_FORMATS").ok().as_deref(),
        )?,
        start_delays: parse_channel_values(
            "FAKE_PROVIDER_START_DELAYS",
            Duration::ZERO,
            parse_seconds,
            env::var("FAKE_PROVIDER_START_DELAYS").ok().as_deref(),
        )?,
        outages: parse_channel_values(
            "FAKE_PROVIDER_OUTAGES",
            Duration::ZERO,
            parse_seconds,
            env::var("FAKE_PROVIDER_OUTAGES").ok().as_deref(),
        )?,
        first_requests: Arc::default(),
    };
    let app = Router::new()
        .route("/health", get(|| async { StatusCode::NO_CONTENT }))
        .route("/playlist.m3u", get(playlist))
        .route("/xmltv.xml", get(xmltv))
        .route("/stream/{*channel_path}", get(stream))
        .route("/hls/{channel}/{file}", get(hls))
        .route("/metrics.json", get(metrics))
        .route("/reset", post(reset))
        .with_state(state);
    let listener = TcpListener::bind(bind).await?;
    println!("fake provider listening on {bind}");
    axum::serve(listener, app)
        .with_graceful_shutdown(async {
            signal::ctrl_c().await.ok();
        })
        .await?;
    Ok(())
}

/// Returns true for the `hls` stream format and false for `ts` or no value.
fn parse_stream_format(value: Option<&str>) -> Result<bool> {
    match value.map(str::trim) {
        None | Some("" | "ts") => Ok(false),
        Some("hls") => Ok(true),
        Some(other) => anyhow::bail!("FAKE_PROVIDER_FORMAT must be ts or hls, not {other}"),
    }
}

async fn playlist(State(state): State<AppState>) -> Response {
    typed_body(
        "application/vnd.apple.mpegurl",
        playlist_body(&state.base_url, state.hls),
    )
}

fn playlist_body(base_url: &str, hls: bool) -> String {
    let mut body = format!("#EXTM3U x-tvg-url=\"{base_url}/xmltv.xml\"\n");
    for channel in 1..=CHANNEL_COUNT {
        let stream_url = if hls {
            format!("{base_url}/hls/{channel}/index.m3u8")
        } else {
            format!("{base_url}/stream/{channel}.ts")
        };
        write!(
            &mut body,
            "#EXTINF:-1 tvg-id=\"fake.{channel}\" tvg-name=\"Test Channel {channel}\" group-title=\"Acceptance\",Test Channel {channel}\n{stream_url}\n",
        )
        .expect("writing to a String cannot fail");
    }
    body
}

/// Returns a live HLS media playlist that ends at segment `current`.
fn hls_media_playlist(current: u64) -> String {
    let first = current.saturating_sub(HLS_WINDOW_SEGMENTS - 1);
    let mut body = format!(
        "#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-TARGETDURATION:{HLS_SEGMENT_SECONDS}\n#EXT-X-MEDIA-SEQUENCE:{first}\n"
    );
    for sequence in first..=current {
        write!(
            &mut body,
            "#EXTINF:{HLS_SEGMENT_SECONDS}.0,\n{sequence}.ts\n"
        )
        .expect("writing to a String cannot fail");
    }
    body
}

/// Serves a live HLS playlist and its segments.
///
/// Each segment is a new `FFmpeg` encode with the timestamps of its place in
/// the live stream. The provider does not count HLS requests against its
/// connection limit, because each request is short.
async fn hls(
    State(state): State<AppState>,
    Path((channel, file)): Path<(usize, String)>,
) -> Response {
    if !(1..=CHANNEL_COUNT).contains(&channel) {
        return StatusCode::NOT_FOUND.into_response();
    }
    if file == "index.m3u8" {
        state.counters.opens[channel - 1].fetch_add(1, Ordering::SeqCst);
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |elapsed| elapsed.as_secs());
        return typed_body(
            "application/vnd.apple.mpegurl",
            hls_media_playlist(now / HLS_SEGMENT_SECONDS),
        );
    }
    let Some(sequence) = file
        .strip_suffix(".ts")
        .and_then(|value| value.parse::<u64>().ok())
    else {
        return StatusCode::NOT_FOUND.into_response();
    };
    // MPEG-TS timestamps wrap after about 26 hours, so the offset wraps
    // each day.
    let offset = (sequence.saturating_mul(HLS_SEGMENT_SECONDS) % 86_400).to_string();
    let duration = HLS_SEGMENT_SECONDS.to_string();
    let (video_source, audio_source) = lavfi_sources(channel);
    let service_id = channel.to_string();
    let Ok(output) = Command::new("ffmpeg")
        .args([
            "-hide_banner",
            "-loglevel",
            "error",
            "-f",
            "lavfi",
            "-i",
            &video_source,
            "-f",
            "lavfi",
            "-i",
            &audio_source,
            "-t",
            &duration,
            "-map",
            "0:v:0",
            "-map",
            "1:a:0",
            "-c:v",
            "mpeg2video",
            "-b:v",
            "1200k",
            "-g",
            "30",
            "-c:a",
            "mp2",
            "-b:a",
            "128k",
            "-output_ts_offset",
            &offset,
            "-mpegts_service_id",
            &service_id,
            // Each segment is a new encode. The flag marks the counter
            // restart, so a reader does not report corrupt packets.
            "-mpegts_flags",
            "+initial_discontinuity",
            "-f",
            "mpegts",
            "pipe:1",
        ])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .output()
        .await
    else {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    };
    if !output.status.success() || output.stdout.is_empty() {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    }
    let mut response = Response::new(Body::from(output.stdout));
    response
        .headers_mut()
        .insert(header::CONTENT_TYPE, HeaderValue::from_static("video/mp2t"));
    response
}

/// Returns the `FFmpeg` lavfi video and audio sources of a channel.
fn lavfi_sources(channel: usize) -> (String, String) {
    let frequency = 300 + channel * 220;
    let color = match channel {
        1 => "red",
        2 => "green",
        _ => "blue",
    };
    (
        format!("color=c={color}:size=640x360:rate=30"),
        format!("sine=frequency={frequency}:sample_rate=48000"),
    )
}

async fn xmltv() -> Response {
    let mut body = String::from(
        "<?xml version=\"1.0\"?><tv generator-info-name=\"IPTV Gateway Test Provider\">",
    );
    for channel in 1..=CHANNEL_COUNT {
        write!(
            &mut body,
            "<channel id=\"fake.{channel}\"><display-name>Test Channel {channel}</display-name></channel>"
        )
        .expect("writing to a String cannot fail");
        write!(
            &mut body,
            "<programme channel=\"fake.{channel}\" start=\"20260101000000 +0000\" stop=\"20300101000000 +0000\"><title>Continuous Test Pattern {channel}</title></programme>"
        )
        .expect("writing to a String cannot fail");
    }
    body.push_str("</tv>");
    typed_body("application/xml", body)
}

async fn stream(State(state): State<AppState>, Path(channel_path): Path<String>) -> Response {
    let Some(channel) = channel_path
        .strip_suffix(".ts")
        .and_then(|value| value.parse::<usize>().ok())
    else {
        return StatusCode::NOT_FOUND.into_response();
    };
    if !(1..=CHANNEL_COUNT).contains(&channel) {
        return StatusCode::NOT_FOUND.into_response();
    }
    let first_request = state.first_requests[channel - 1].get_or_init(Instant::now);
    if first_request.elapsed() < state.outages[channel - 1] {
        return StatusCode::BAD_GATEWAY.into_response();
    }
    let Some(guard) = state.counters.reserve(channel - 1) else {
        let mut response = StatusCode::SERVICE_UNAVAILABLE.into_response();
        response
            .headers_mut()
            .insert(header::RETRY_AFTER, HeaderValue::from_static("5"));
        return response;
    };

    let (video_source, audio_source) = lavfi_sources(channel);
    let service_id = channel.to_string();
    let format = state.formats[channel - 1];
    // The encoder starts after the delay, so its output is in real time.
    tokio::time::sleep(state.start_delays[channel - 1]).await;
    let Ok(mut child) = Command::new("ffmpeg")
        .args([
            "-hide_banner",
            "-loglevel",
            "error",
            "-re",
            "-f",
            "lavfi",
            "-i",
            &video_source,
            "-f",
            "lavfi",
            "-i",
            &audio_source,
            "-map",
            "0:v:0",
            "-map",
            "1:a:0",
        ])
        .args(format.arguments())
        .args([
            "-b:v",
            "1200k",
            "-g",
            "30",
            "-b:a",
            "128k",
            "-mpegts_service_id",
            &service_id,
            "-mpegts_flags",
            "+resend_headers",
            "-f",
            "mpegts",
            "pipe:1",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
    else {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    };
    let Some(mut stdout) = child.stdout.take() else {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    };
    let body_stream = stream! {
        let _guard = guard;
        let _child = child;
        let mut buffer = vec![0_u8; 32 * 1024];
        loop {
            match stdout.read(&mut buffer).await {
                Ok(0) => break,
                Ok(read) => {
                    yield Ok::<Bytes, std::io::Error>(Bytes::copy_from_slice(&buffer[..read]));
                }
                Err(error) => {
                    yield Err::<Bytes, std::io::Error>(error);
                    break;
                }
            }
        }
    };
    let mut response = Response::new(Body::from_stream(body_stream));
    response
        .headers_mut()
        .insert(header::CONTENT_TYPE, HeaderValue::from_static("video/mp2t"));
    response
}

async fn metrics(State(state): State<AppState>) -> Json<Metrics> {
    Json(Metrics {
        active_streams: state.counters.active.load(Ordering::SeqCst),
        high_water: state.counters.high_water.load(Ordering::SeqCst),
        max_connections: state.counters.max_connections,
        stream_opens: std::array::from_fn(|index| {
            state.counters.opens[index].load(Ordering::SeqCst)
        }),
        rejected_connections: state.counters.rejected.load(Ordering::SeqCst),
    })
}

async fn reset(State(state): State<AppState>) -> Response {
    if state.counters.active.load(Ordering::SeqCst) != 0 {
        return (
            StatusCode::CONFLICT,
            "cannot reset while streams are active",
        )
            .into_response();
    }
    state.counters.high_water.store(0, Ordering::SeqCst);
    state.counters.rejected.store(0, Ordering::SeqCst);
    for count in &state.counters.opens {
        count.store(0, Ordering::SeqCst);
    }
    StatusCode::NO_CONTENT.into_response()
}

fn typed_body(content_type: &'static str, body: String) -> Response {
    let mut response = Response::new(Body::from(body));
    response
        .headers_mut()
        .insert(header::CONTENT_TYPE, HeaderValue::from_static(content_type));
    response
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hard_cap_never_oversubscribes() {
        let counters = Arc::new(Counters::new(2));
        let first = counters.reserve(0).unwrap();
        let second = counters.reserve(1).unwrap();
        assert!(counters.reserve(2).is_none());
        assert_eq!(counters.active.load(Ordering::SeqCst), 2);
        assert_eq!(counters.high_water.load(Ordering::SeqCst), 2);
        drop(first);
        assert!(counters.reserve(2).is_some());
        drop(second);
    }

    #[test]
    fn playlist_lists_the_selected_stream_format() {
        let ts = playlist_body("http://provider.test", false);
        assert!(ts.contains("http://provider.test/stream/1.ts"));
        assert!(!ts.contains(".m3u8"));
        let hls = playlist_body("http://provider.test", true);
        assert!(hls.contains("http://provider.test/hls/3/index.m3u8"));
        assert!(hls.contains("tvg-id=\"fake.2\""));
        assert!(!hls.contains("/stream/"));
    }

    #[test]
    fn stream_format_accepts_only_ts_and_hls() {
        assert!(!parse_stream_format(None).unwrap());
        assert!(!parse_stream_format(Some("ts")).unwrap());
        assert!(parse_stream_format(Some("hls")).unwrap());
        assert!(parse_stream_format(Some("dash")).is_err());
    }

    #[test]
    fn live_hls_playlist_slides_a_window_of_segments() {
        let playlist = hls_media_playlist(10);
        assert!(playlist.contains("#EXT-X-MEDIA-SEQUENCE:8\n"));
        assert!(playlist.contains("8.ts\n#EXTINF:2.0,\n9.ts\n#EXTINF:2.0,\n10.ts\n"));
        assert!(playlist.contains("10.ts"));
        assert!(!playlist.contains("ENDLIST"));
        assert!(hls_media_playlist(0).contains("#EXT-X-MEDIA-SEQUENCE:0\n"));
    }

    #[test]
    fn channel_values_need_one_value_for_each_channel() {
        let formats = |value| {
            parse_channel_values("FORMATS", ChannelFormat::Mpeg2, ChannelFormat::parse, value)
        };
        assert_eq!(formats(None).unwrap(), [ChannelFormat::Mpeg2; 3]);
        assert_eq!(formats(Some(" ")).unwrap(), [ChannelFormat::Mpeg2; 3]);
        assert_eq!(
            formats(Some("hevc10, h264,mpeg2")).unwrap(),
            [
                ChannelFormat::Hevc10,
                ChannelFormat::H264,
                ChannelFormat::Mpeg2
            ]
        );
        assert!(formats(Some("h264")).is_err());
        assert!(formats(Some("h264,h264,vp9")).is_err());
        let delays = parse_channel_values("DELAYS", Duration::ZERO, parse_seconds, Some("5,0,20"));
        assert_eq!(delays.unwrap()[2], Duration::from_secs(20));
        assert!(parse_seconds("x").is_err());
    }

    #[test]
    fn final_guard_releases_connection() {
        let counters = Arc::new(Counters::new(1));
        let guard = counters.reserve(0).unwrap();
        assert_eq!(counters.active.load(Ordering::SeqCst), 1);
        drop(guard);
        assert_eq!(counters.active.load(Ordering::SeqCst), 0);
    }
}
