//! Compose-level stream slate acceptance runner.
//!
//! This runner uses one deterministic MPEG-TS provider that waits before it
//! sends media. No measurement of a channel exists at the start. The relay uses
//! its default input adapter. The runner reads the Matroska output and proves
//! these outcomes:
//! - The first open of a slow H.265 Main 10 channel does not get a slate in
//!   another codec. The relay waits for the codec of the media.
//! - The second open gets an H.265 slate. A client that reads only the slate
//!   sees the codec of the media. The output decodes without errors through the
//!   change from the slate to the media.
//! - A slow H.264 channel has the same results.
//! - A channel that is down for longer than the codec wait gets a default
//!   slate. The output then ends and has no media in another codec. The next
//!   open gets a slate in the measured codec.

use std::{
    path::{Path, PathBuf},
    process::Stdio,
    time::Duration,
};

use anyhow::{Context, Result, bail, ensure};
use futures_util::StreamExt;
use serde::Deserialize;
use tokio::{io::AsyncWriteExt, process::Command, time::Instant};

const SOURCE_NAME: &str = "slate-acceptance-provider";
const HEVC_CHANNEL: &str = "Test Channel 1";
const H264_CHANNEL: &str = "Test Channel 2";
const DOWN_CHANNEL: &str = "Test Channel 3";
/// The output that a client reads before it selects its decoder.
const PROBE_BYTES: usize = 24 * 1024;
const DEFAULT_CAPTURE_SECONDS: u64 = 25;
/// The longest time that the default slate of the third channel can play.
const DOWN_LIMIT: Duration = Duration::from_secs(75);
/// The fewest slate frames and media frames that prove the change.
const MIN_FRAMES: usize = 25;

#[derive(Clone, Debug)]
struct Config {
    gateway_url: String,
    output_token: String,
    bootstrap_token: String,
    provider_url: String,
    capture: Duration,
}

impl Config {
    fn from_env() -> Result<Self> {
        let seconds = match std::env::var("SLATE_ACCEPTANCE_SECONDS") {
            Ok(value) if !value.trim().is_empty() => value
                .trim()
                .parse()
                .context("SLATE_ACCEPTANCE_SECONDS has an invalid value")?,
            _ => DEFAULT_CAPTURE_SECONDS,
        };
        Ok(Self {
            gateway_url: env_url("IPTV_GATEWAY_URL")?,
            output_token: env_required("IPTV_OUTPUT_TOKEN")?,
            bootstrap_token: env_required("IPTV_ADMIN_BOOTSTRAP_TOKEN")?,
            provider_url: env_url("SLATE_PROVIDER_URL")?,
            capture: Duration::from_secs(seconds),
        })
    }

    fn admin(
        &self,
        client: &reqwest::Client,
        method: reqwest::Method,
        path: &str,
    ) -> reqwest::RequestBuilder {
        client
            .request(method, format!("{}{path}", self.gateway_url))
            .bearer_auth(&self.bootstrap_token)
            .timeout(Duration::from_secs(30))
    }
}

#[derive(Debug, Deserialize)]
struct NamedItem {
    id: String,
    name: String,
}

#[derive(Debug, Deserialize)]
struct ChannelPage {
    items: Vec<NamedItem>,
}

/// The output of one viewer.
struct Capture {
    path: PathBuf,
    /// True when the relay ended the response before the capture time.
    ended: bool,
    elapsed: Duration,
}

/// The decoded frames of one output.
#[derive(Debug, Default, Eq, PartialEq)]
struct Frames {
    slate: usize,
    media: usize,
}

#[tokio::main]
async fn main() -> Result<()> {
    let config = Config::from_env()?;
    let client = reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(10))
        .build()?;
    wait_for_ready(&client, &config).await?;
    let source = create_source(&client, &config).await?;
    let hevc = wait_for_channel(&client, &config, &source, HEVC_CHANNEL).await?;
    let h264 = wait_for_channel(&client, &config, &source, H264_CHANNEL).await?;
    let down = wait_for_channel(&client, &config, &source, DOWN_CHANNEL).await?;

    tokio::try_join!(
        slow_channel(&client, &config, &hevc, "hevc", "yuv420p10le"),
        slow_channel(&client, &config, &h264, "h264", "yuv420p"),
        down_channel(&client, &config, &down),
    )?;
    println!("Slate acceptance passed: each slate and its media had one video codec");
    Ok(())
}

/// Opens a slow channel without a measurement, and then with one.
async fn slow_channel(
    client: &reqwest::Client,
    config: &Config,
    channel: &str,
    codec: &str,
    pixel_format: &str,
) -> Result<()> {
    // The live buffer can be full when the codec is known. Then the first
    // open needs no slate.
    one_codec(client, config, channel, codec, pixel_format, 0)
        .await
        .context("the first open")?;
    one_codec(client, config, channel, codec, pixel_format, MIN_FRAMES)
        .await
        .context("the second open")
}

/// Reads a channel and proves that the slate and the media have one codec.
async fn one_codec(
    client: &reqwest::Client,
    config: &Config,
    channel: &str,
    codec: &str,
    pixel_format: &str,
    min_slate_frames: usize,
) -> Result<()> {
    let capture = capture_output(client, config, channel, config.capture)
        .await
        .with_context(|| format!("{codec}: read the output"))?;
    ensure!(!capture.ended, "{codec}: the relay ended the output");
    let probe = probe_start(&capture.path).await?;
    ensure!(
        probe == format!("{codec},640,360,{pixel_format}"),
        "{codec}: a client that reads the slate sees {probe}"
    );
    let frames = decode(&capture.path).await?;
    ensure!(
        frames.slate >= min_slate_frames && frames.media >= MIN_FRAMES,
        "{codec}: the output has {frames:?}; expected {min_slate_frames} slate frames and {MIN_FRAMES} media frames"
    );
    remux_to_hls(&capture.path).await?;
    println!("{codec}: the slate and the media decode as {probe} ({frames:?})");
    Ok(())
}

/// The first open ends before the media, and the second open knows the codec.
async fn down_channel(client: &reqwest::Client, config: &Config, channel: &str) -> Result<()> {
    let capture = capture_output(client, config, channel, DOWN_LIMIT).await?;
    ensure!(
        capture.ended,
        "down: the output continued with media in another codec"
    );
    let probe = probe_start(&capture.path).await?;
    ensure!(
        probe.starts_with("h264,"),
        "down: the default slate has the format {probe}"
    );
    let frames = decode(&capture.path).await?;
    ensure!(
        frames.slate >= MIN_FRAMES && frames.media == 0,
        "down: the output has {frames:?}; expected only slate frames"
    );
    println!(
        "down: the output ended after {}s with {frames:?}",
        capture.elapsed.as_secs()
    );
    one_codec(client, config, channel, "hevc", "yuv420p10le", MIN_FRAMES)
        .await
        .context("down: the second open")
}

/// Writes the Matroska output of one viewer to a file.
async fn capture_output(
    client: &reqwest::Client,
    config: &Config,
    channel: &str,
    limit: Duration,
) -> Result<Capture> {
    let path = std::env::temp_dir().join(format!("slate-{channel}.mkv"));
    let mut file = tokio::fs::File::create(&path).await?;
    let started = Instant::now();
    let deadline = started + limit;
    let mut body = client
        .get(format!(
            "{}/out/{}/stream/{channel}.mkv",
            config.gateway_url, config.output_token
        ))
        .send()
        .await
        .context("open the output")?
        .error_for_status()
        .context("the output returned an error status")?
        .bytes_stream();
    let mut ended = false;
    while let Ok(chunk) = tokio::time::timeout_at(deadline, body.next()).await {
        let Some(chunk) = chunk else {
            ended = true;
            break;
        };
        file.write_all(&chunk.context("the output did not end cleanly")?)
            .await?;
    }
    file.flush().await?;
    Ok(Capture {
        path,
        ended,
        elapsed: started.elapsed(),
    })
}

/// Returns the video format that a client reads from the start of the output.
async fn probe_start(path: &Path) -> Result<String> {
    let bytes = tokio::fs::read(path).await?;
    let start = path.with_extension("start.mkv");
    tokio::fs::write(&start, &bytes[..bytes.len().min(PROBE_BYTES)]).await?;
    let output = run(Command::new("ffprobe")
        .args(["-v", "quiet", "-select_streams", "v:0"])
        .args(["-show_entries", "stream=codec_name,width,height,pix_fmt"])
        .args(["-of", "csv=p=0"])
        .arg(&start))
    .await?;
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_owned())
}

/// Decodes the output. An `FFmpeg` error message is a failure.
async fn decode(path: &Path) -> Result<Frames> {
    let output = run(Command::new("ffmpeg")
        .args(["-hide_banner", "-loglevel", "error", "-i"])
        .arg(path)
        .args(["-map", "0:v:0", "-fps_mode", "passthrough"])
        .args(["-vf", "scale=1:1:flags=area", "-pix_fmt", "rgb24"])
        .args(["-f", "rawvideo", "pipe:1"])
        .args(["-map", "0:a:0", "-f", "null", "-"]))
    .await?;
    let messages = messages(&output.stderr);
    ensure!(messages.is_empty(), "decode errors: {messages:?}");
    Ok(count_frames(&output.stdout))
}

/// Copies the output to HLS, as a media server does. The timestamps must
/// increase through the change to the media.
async fn remux_to_hls(path: &Path) -> Result<()> {
    let output = run(Command::new("ffmpeg")
        .args(["-hide_banner", "-loglevel", "warning", "-i"])
        .arg(path)
        .args(["-map", "0", "-c", "copy", "-f", "hls", "-hls_time", "3"])
        .args(["-hls_segment_type", "mpegts", "-y"])
        .arg(path.with_extension("m3u8")))
    .await?;
    let messages: Vec<String> = messages(&output.stderr)
        .into_iter()
        .filter(|line| line.to_ascii_lowercase().contains("monoton"))
        .collect();
    ensure!(
        messages.is_empty(),
        "the HLS copy changed {} timestamps",
        messages.len()
    );
    Ok(())
}

async fn run(command: &mut Command) -> Result<std::process::Output> {
    let output = command
        .stdin(Stdio::null())
        .output()
        .await
        .context("start the media tool")?;
    if !output.status.success() {
        bail!(
            "the media tool failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
    Ok(output)
}

/// Returns the message lines. The capture stops in the middle of a Matroska
/// block, so the message about the file end is correct.
fn messages(stderr: &[u8]) -> Vec<String> {
    String::from_utf8_lossy(stderr)
        .lines()
        .filter(|line| !line.trim().is_empty() && !line.contains("File ended prematurely"))
        .map(str::to_owned)
        .collect()
}

/// Counts frames from one average RGB color for each frame. The slate is
/// almost black, and each test channel has one bright color.
fn count_frames(colors: &[u8]) -> Frames {
    let mut frames = Frames::default();
    for color in colors.chunks_exact(3) {
        if color.iter().all(|value| *value < 80) {
            frames.slate += 1;
        } else {
            frames.media += 1;
        }
    }
    frames
}

async fn wait_for_ready(client: &reqwest::Client, config: &Config) -> Result<()> {
    let deadline = Instant::now() + Duration::from_mins(2);
    for url in [
        format!("{}/health/ready", config.gateway_url),
        format!("{}/health", config.provider_url),
    ] {
        while !client
            .get(&url)
            .send()
            .await
            .is_ok_and(|response| response.status().is_success())
        {
            ensure!(Instant::now() < deadline, "a service did not become ready");
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
    }
    Ok(())
}

/// Creates the source and starts a refresh. Returns the source ID.
async fn create_source(client: &reqwest::Client, config: &Config) -> Result<String> {
    let source: NamedItem = config
        .admin(client, reqwest::Method::POST, "/api/v1/sources")
        .json(&serde_json::json!({
            "name": SOURCE_NAME,
            "kind": "M3U",
            "endpoint": format!("{}/playlist.m3u", config.provider_url),
        }))
        .send()
        .await
        .context("create the source")?
        .error_for_status()
        .context("the gateway rejected the source")?
        .json()
        .await
        .context("parse the created source")?;
    let path = format!("/api/v1/sources/{}", source.id);
    config
        .admin(client, reqwest::Method::PATCH, &path)
        .json(&serde_json::json!({"maxConnections": 3}))
        .send()
        .await
        .context("update the source")?
        .error_for_status()
        .context("the gateway rejected the source update")?;
    let sync = config
        .admin(client, reqwest::Method::POST, &format!("{path}/sync"))
        .send()
        .await
        .context("refresh the source")?;
    ensure!(
        sync.status().is_success() || sync.status().as_u16() == 409,
        "the gateway rejected the source refresh: {}",
        sync.status()
    );
    Ok(source.id)
}

/// Waits for one test channel of the source. Returns the channel ID.
async fn wait_for_channel(
    client: &reqwest::Client,
    config: &Config,
    source: &str,
    name: &str,
) -> Result<String> {
    let deadline = Instant::now() + Duration::from_mins(2);
    loop {
        let page: ChannelPage = config
            .admin(client, reqwest::Method::GET, "/api/v1/channels")
            .query(&[("providerId", source), ("search", name)])
            .send()
            .await
            .context("list channels")?
            .error_for_status()
            .context("the gateway rejected the channel list")?
            .json()
            .await
            .context("parse the channel list")?;
        if let Some(channel) = page.items.into_iter().find(|item| item.name == name) {
            return Ok(channel.id);
        }
        ensure!(
            Instant::now() < deadline,
            "the source did not import {name}"
        );
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
}

fn env_required(name: &str) -> Result<String> {
    std::env::var(name).with_context(|| format!("{name} is required"))
}

fn env_url(name: &str) -> Result<String> {
    Ok(env_required(name)?.trim_end_matches('/').to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frame_colors_separate_the_slate_from_the_media() {
        let colors = [9, 18, 32, 20, 28, 41, 254, 0, 0, 0, 128, 0];
        assert_eq!(count_frames(&colors), Frames { slate: 2, media: 2 });
        assert_eq!(count_frames(&[]), Frames::default());
    }

    #[test]
    fn only_the_file_end_message_is_correct() {
        assert!(messages(b"\n[matroska] File ended prematurely at pos. 9\n").is_empty());
        assert_eq!(messages(b"[hevc] Invalid data found\n").len(), 1);
    }
}
