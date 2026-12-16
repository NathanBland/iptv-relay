//! Compose-level cross-provider failover acceptance runner.
//!
//! This runner uses two deterministic providers that carry the same
//! channels. Provider A sends MPEG-TS through toxiproxy. Provider B sends
//! HLS. The relay links the channels of the two providers automatically.
//!
//! The runner proves these outcomes through the public API and the
//! token-protected output:
//! - A viewer of a channel of provider A gets media from provider B when
//!   provider A accepts the connection and then sends no data.
//! - A viewer that plays from provider A stays connected when provider A
//!   stops sending data. The session moves to provider B, and media continues.
//! - The session list shows the provider pool that serves the session now.

use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::Duration,
};

use anyhow::{Context, Result, bail, ensure};
use futures_util::StreamExt;
use serde::Deserialize;
use tokio::{task::JoinHandle, time::Instant};

const SOURCE_A: &str = "failover-acceptance-provider-a";
const SOURCE_B: &str = "failover-acceptance-provider-b";
const CHANNEL_NAME: &str = "Test Channel 1";
const PROXY_NAME: &str = "failover-provider-a";
const BLACK_HOLE_TOXIC: &str = "failover-black-hole";
/// A lower playback priority plays first, so provider A is the first choice.
const PRIORITY_A: u16 = 10;
const PRIORITY_B: u16 = 100;
/// The longest wait for media after the relay must move to provider B.
///
/// A process input stops after three read timeouts (15 seconds) without
/// output. The relay then starts the HLS input of provider B.
const FAILOVER_DEADLINE: Duration = Duration::from_secs(75);
const DEFAULT_STEADY_SECONDS: u64 = 10;
/// The amount of media that proves that a viewer plays.
const MIN_MEDIA_BYTES: u64 = 188 * 1_000;

#[derive(Debug)]
struct Config {
    gateway_url: String,
    output_token: String,
    bootstrap_token: String,
    provider_a_url: String,
    provider_a_upstream: String,
    provider_b_url: String,
    toxiproxy_url: String,
    proxy_port: u16,
    steady_seconds: u64,
}

impl Config {
    fn from_env() -> Result<Self> {
        Ok(Self {
            gateway_url: trimmed(&env_required("IPTV_GATEWAY_URL")?),
            output_token: env_required("IPTV_OUTPUT_TOKEN")?,
            bootstrap_token: env_required("IPTV_ADMIN_BOOTSTRAP_TOKEN")?,
            provider_a_url: trimmed(&env_required("FAILOVER_PROVIDER_A_URL")?),
            provider_a_upstream: env_required("FAILOVER_PROVIDER_A_UPSTREAM")?,
            provider_b_url: trimmed(&env_required("FAILOVER_PROVIDER_B_URL")?),
            toxiproxy_url: trimmed(&env_required("TOXIPROXY_URL")?),
            proxy_port: env_parse("TOXIPROXY_PROXY_PORT", 8669)?,
            steady_seconds: env_parse("FAILOVER_ACCEPTANCE_SECONDS", DEFAULT_STEADY_SECONDS)?,
        })
    }

    fn output_stream_url(&self, channel_id: &str) -> String {
        format!(
            "{}/out/{}/stream/{channel_id}.ts",
            self.gateway_url, self.output_token
        )
    }

    fn admin(
        &self,
        client: &reqwest::Client,
        method: reqwest::Method,
        path: &str,
    ) -> reqwest::RequestBuilder {
        client
            .request(method, format!("{}{path}", self.gateway_url))
            .header(
                reqwest::header::AUTHORIZATION,
                format!("Bearer {}", self.bootstrap_token),
            )
    }
}

#[derive(Debug, Deserialize)]
struct SourceResponse {
    id: String,
    name: String,
}

#[derive(Debug, Deserialize)]
struct ChannelPage {
    items: Vec<ChannelItem>,
}

#[derive(Debug, Deserialize)]
struct ChannelItem {
    id: String,
    name: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ChannelLink {
    linked_channel_id: String,
    review_status: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
#[allow(clippy::struct_field_names)]
struct SessionItem {
    provider_pool_id: String,
    source_id: String,
    active_provider_pool_id: Option<String>,
}

/// One downstream viewer of the output stream.
struct Viewer {
    bytes: Arc<AtomicU64>,
    ended: Arc<AtomicBool>,
    task: JoinHandle<Result<()>>,
}

impl Viewer {
    fn open(client: &reqwest::Client, url: String) -> Self {
        let bytes = Arc::new(AtomicU64::new(0));
        let ended = Arc::new(AtomicBool::new(false));
        let task = {
            let client = client.clone();
            let bytes = Arc::clone(&bytes);
            let ended = Arc::clone(&ended);
            tokio::spawn(async move {
                let result = async {
                    let response = client
                        .get(url)
                        .send()
                        .await
                        .context("open the output stream")?
                        .error_for_status()
                        .context("the output stream returned an error status")?;
                    let mut body = response.bytes_stream();
                    while let Some(chunk) = body.next().await {
                        let chunk = chunk.context("read the output stream")?;
                        bytes.fetch_add(chunk.len() as u64, Ordering::Relaxed);
                    }
                    Ok(())
                }
                .await;
                ended.store(true, Ordering::Relaxed);
                result
            })
        };
        Self { bytes, ended, task }
    }

    fn byte_count(&self) -> u64 {
        self.bytes.load(Ordering::Relaxed)
    }

    fn has_ended(&self) -> bool {
        self.ended.load(Ordering::Relaxed)
    }

    async fn stop(self) {
        self.task.abort();
        let _ = self.task.await;
    }
}

#[tokio::main]
async fn main() -> Result<()> {
    let config = Config::from_env()?;
    let client = reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(10))
        .timeout(Duration::from_secs(30))
        .build()?;
    let stream_client = reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(10))
        .build()?;

    wait_for_ready(&client, &config).await?;
    reset_toxiproxy(&client, &config).await?;
    create_proxy(&client, &config).await?;

    let source_a = ensure_source(
        &client,
        &config,
        SOURCE_A,
        &format!("{}/playlist.m3u", config.provider_a_url),
        PRIORITY_A,
    )
    .await?;
    let source_b = ensure_source(
        &client,
        &config,
        SOURCE_B,
        &format!("{}/playlist.m3u", config.provider_b_url),
        PRIORITY_B,
    )
    .await?;
    let channel_a = wait_for_channel(&client, &config, &source_a).await?;
    let channel_b = wait_for_channel(&client, &config, &source_b).await?;
    ensure_link(&client, &config, &channel_a, &channel_b).await?;
    println!("channel of provider A is linked to the channel of provider B");

    startup_failover(&client, &stream_client, &config, &channel_a, &source_b).await?;
    wait_for_no_session(&client, &config, &channel_a).await?;
    playback_failover(
        &client,
        &stream_client,
        &config,
        &channel_a,
        &source_a,
        &source_b,
    )
    .await?;
    wait_for_no_session(&client, &config, &channel_a).await?;

    println!(
        "Failover acceptance passed: startup and playback moved from provider A (MPEG-TS) to provider B (HLS)"
    );
    Ok(())
}

/// Provider A accepts connections and sends no data before the viewer opens.
async fn startup_failover(
    client: &reqwest::Client,
    stream_client: &reqwest::Client,
    config: &Config,
    channel_a: &str,
    source_b: &str,
) -> Result<()> {
    add_black_hole(client, config).await?;
    let viewer = Viewer::open(stream_client, config.output_stream_url(channel_a));
    let result = async {
        wait_for_media(&viewer, MIN_MEDIA_BYTES, FAILOVER_DEADLINE)
            .await
            .context("startup: no media arrived from provider B")?;
        let session = wait_for_active_pool(client, config, channel_a, source_b).await?;
        println!(
            "startup: session started for pool {} and plays from pool {source_b}",
            session.provider_pool_id
        );
        expect_steady_media(&viewer, config.steady_seconds).await
    }
    .await;
    viewer.stop().await;
    remove_black_hole(client, config).await?;
    result
}

/// Provider A stops sending data while a viewer plays.
async fn playback_failover(
    client: &reqwest::Client,
    stream_client: &reqwest::Client,
    config: &Config,
    channel_a: &str,
    source_a: &str,
    source_b: &str,
) -> Result<()> {
    let viewer = Viewer::open(stream_client, config.output_stream_url(channel_a));
    let result = async {
        wait_for_media(&viewer, MIN_MEDIA_BYTES, Duration::from_secs(30))
            .await
            .context("playback: no media arrived from provider A")?;
        wait_for_active_pool(client, config, channel_a, source_a).await?;
        println!("playback: the viewer plays from pool {source_a}");
        add_black_hole(client, config).await?;
        let before = viewer.byte_count();
        wait_for_active_pool(client, config, channel_a, source_b)
            .await
            .context("playback: the session did not move to provider B")?;
        wait_for_media(&viewer, before + MIN_MEDIA_BYTES, FAILOVER_DEADLINE)
            .await
            .context("playback: no media arrived after the move to provider B")?;
        ensure!(
            !viewer.has_ended(),
            "playback: the viewer connection closed during the move"
        );
        println!("playback: the viewer stayed connected and plays from pool {source_b}");
        expect_steady_media(&viewer, config.steady_seconds).await
    }
    .await;
    viewer.stop().await;
    remove_black_hole(client, config).await?;
    result
}

async fn wait_for_ready(client: &reqwest::Client, config: &Config) -> Result<()> {
    let deadline = Instant::now() + Duration::from_mins(2);
    let checks = [
        format!("{}/health/ready", config.gateway_url),
        format!("{}/health", config.provider_a_url),
        format!("{}/health", config.provider_b_url),
        format!("{}/version", config.toxiproxy_url),
    ];
    loop {
        let mut ready = true;
        for url in &checks {
            ready &= client
                .get(url)
                .send()
                .await
                .is_ok_and(|response| response.status().is_success());
        }
        if ready {
            return Ok(());
        }
        ensure!(
            Instant::now() < deadline,
            "the gateway, the providers, and toxiproxy did not become ready"
        );
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
}

async fn reset_toxiproxy(client: &reqwest::Client, config: &Config) -> Result<()> {
    client
        .post(format!("{}/reset", config.toxiproxy_url))
        .send()
        .await
        .context("reset toxiproxy")?
        .error_for_status()
        .context("toxiproxy rejected the reset")?;
    Ok(())
}

async fn create_proxy(client: &reqwest::Client, config: &Config) -> Result<()> {
    let response = client
        .post(format!("{}/proxies", config.toxiproxy_url))
        .json(&serde_json::json!({
            "name": PROXY_NAME,
            "listen": format!("0.0.0.0:{}", config.proxy_port),
            "upstream": config.provider_a_upstream,
            "enabled": true,
        }))
        .send()
        .await
        .context("create the provider A proxy")?;
    if !response.status().is_success() && response.status().as_u16() != 409 {
        bail!(
            "toxiproxy rejected the provider A proxy: {}",
            response.status()
        );
    }
    Ok(())
}

/// Makes the proxy accept connections and drop all data without a close.
async fn add_black_hole(client: &reqwest::Client, config: &Config) -> Result<()> {
    let response = client
        .post(format!(
            "{}/proxies/{PROXY_NAME}/toxics",
            config.toxiproxy_url
        ))
        .json(&serde_json::json!({
            "name": BLACK_HOLE_TOXIC,
            "type": "timeout",
            "stream": "downstream",
            "toxicity": 1.0,
            "attributes": {"timeout": 0},
        }))
        .send()
        .await
        .context("add the black-hole toxic")?;
    if !response.status().is_success() && response.status().as_u16() != 409 {
        bail!(
            "toxiproxy rejected the black-hole toxic: {}",
            response.status()
        );
    }
    Ok(())
}

async fn remove_black_hole(client: &reqwest::Client, config: &Config) -> Result<()> {
    let response = client
        .delete(format!(
            "{}/proxies/{PROXY_NAME}/toxics/{BLACK_HOLE_TOXIC}",
            config.toxiproxy_url
        ))
        .send()
        .await
        .context("remove the black-hole toxic")?;
    if !response.status().is_success() && response.status().as_u16() != 404 {
        bail!(
            "toxiproxy rejected the black-hole removal: {}",
            response.status()
        );
    }
    Ok(())
}

/// Creates or updates a source and starts a refresh. Returns the source ID.
async fn ensure_source(
    client: &reqwest::Client,
    config: &Config,
    name: &str,
    endpoint: &str,
    priority: u16,
) -> Result<String> {
    let sources: Vec<SourceResponse> = config
        .admin(client, reqwest::Method::GET, "/api/v1/sources")
        .send()
        .await
        .context("list sources")?
        .error_for_status()
        .context("the gateway rejected the source list")?
        .json()
        .await
        .context("parse the source list")?;
    let id = if let Some(source) = sources.into_iter().find(|source| source.name == name) {
        source.id
    } else {
        config
            .admin(client, reqwest::Method::POST, "/api/v1/sources")
            .json(&serde_json::json!({"name": name, "kind": "M3U", "endpoint": endpoint}))
            .send()
            .await
            .with_context(|| format!("create source {name}"))?
            .error_for_status()
            .with_context(|| format!("the gateway rejected source {name}"))?
            .json::<SourceResponse>()
            .await
            .context("parse the created source")?
            .id
    };
    config
        .admin(
            client,
            reqwest::Method::PATCH,
            &format!("/api/v1/sources/{id}"),
        )
        .json(&serde_json::json!({"maxConnections": 2, "playbackPriority": priority}))
        .send()
        .await
        .with_context(|| format!("update source {name}"))?
        .error_for_status()
        .with_context(|| format!("the gateway rejected the update of source {name}"))?;
    let sync = config
        .admin(
            client,
            reqwest::Method::POST,
            &format!("/api/v1/sources/{id}/sync"),
        )
        .send()
        .await
        .with_context(|| format!("refresh source {name}"))?;
    ensure!(
        sync.status().is_success() || sync.status().as_u16() == 409,
        "the gateway rejected the refresh of source {name}: {}",
        sync.status()
    );
    Ok(id)
}

/// Waits for the test channel of a source. Returns the channel ID.
async fn wait_for_channel(
    client: &reqwest::Client,
    config: &Config,
    source_id: &str,
) -> Result<String> {
    let deadline = Instant::now() + Duration::from_mins(2);
    loop {
        let page: ChannelPage = config
            .admin(client, reqwest::Method::GET, "/api/v1/channels")
            .query(&[("providerId", source_id), ("search", CHANNEL_NAME)])
            .send()
            .await
            .context("list channels")?
            .error_for_status()
            .context("the gateway rejected the channel list")?
            .json()
            .await
            .context("parse the channel list")?;
        if let Some(channel) = page
            .items
            .into_iter()
            .find(|item| item.name == CHANNEL_NAME)
        {
            return Ok(channel.id);
        }
        ensure!(
            Instant::now() < deadline,
            "source {source_id} did not import {CHANNEL_NAME}"
        );
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
}

/// Waits for the automatic link between the two channels.
///
/// The relay links the channels after a refresh, because both providers send
/// the same tvg-id. A link that waits for review gets an operator decision.
async fn ensure_link(
    client: &reqwest::Client,
    config: &Config,
    channel_a: &str,
    channel_b: &str,
) -> Result<()> {
    let deadline = Instant::now() + Duration::from_mins(2);
    loop {
        let links: Vec<ChannelLink> = config
            .admin(
                client,
                reqwest::Method::GET,
                &format!("/api/v1/channels/{channel_a}/links"),
            )
            .send()
            .await
            .context("list channel links")?
            .error_for_status()
            .context("the gateway rejected the channel link list")?
            .json()
            .await
            .context("parse the channel link list")?;
        match links
            .iter()
            .find(|link| link.linked_channel_id == channel_b)
            .map(|link| link.review_status.as_str())
        {
            Some("applied" | "manual") => return Ok(()),
            Some("review") => {
                config
                    .admin(
                        client,
                        reqwest::Method::PUT,
                        &format!("/api/v1/channels/{channel_a}/links/{channel_b}"),
                    )
                    .json(&serde_json::json!({"decision": "link"}))
                    .send()
                    .await
                    .context("link the channels")?
                    .error_for_status()
                    .context("the gateway rejected the channel link")?;
                return Ok(());
            }
            _ => {}
        }
        ensure!(
            Instant::now() < deadline,
            "the relay did not link the channels of the two providers"
        );
        // A refresh can finish before the other provider has channels. A
        // new refresh runs the link pass again.
        tokio::time::sleep(Duration::from_secs(5)).await;
        for source in [SOURCE_A, SOURCE_B] {
            let _ = refresh_source_by_name(client, config, source).await;
        }
    }
}

async fn refresh_source_by_name(
    client: &reqwest::Client,
    config: &Config,
    name: &str,
) -> Result<()> {
    let sources: Vec<SourceResponse> = config
        .admin(client, reqwest::Method::GET, "/api/v1/sources")
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    if let Some(source) = sources.into_iter().find(|source| source.name == name) {
        config
            .admin(
                client,
                reqwest::Method::POST,
                &format!("/api/v1/sources/{}/sync", source.id),
            )
            .send()
            .await?;
    }
    Ok(())
}

async fn sessions(client: &reqwest::Client, config: &Config) -> Result<Vec<SessionItem>> {
    config
        .admin(client, reqwest::Method::GET, "/api/v1/sessions")
        .send()
        .await
        .context("list sessions")?
        .error_for_status()
        .context("the gateway rejected the session list")?
        .json()
        .await
        .context("parse the session list")
}

/// Waits until the session of the channel plays from the pool.
async fn wait_for_active_pool(
    client: &reqwest::Client,
    config: &Config,
    channel_id: &str,
    pool_id: &str,
) -> Result<SessionItem> {
    let deadline = Instant::now() + FAILOVER_DEADLINE;
    loop {
        let session = sessions(client, config)
            .await?
            .into_iter()
            .find(|session| session.source_id == channel_id);
        if let Some(session) = session {
            if session.active_provider_pool_id.as_deref() == Some(pool_id) {
                return Ok(session);
            }
            ensure!(
                Instant::now() < deadline,
                "the session plays from pool {:?}; expected pool {pool_id}",
                session.active_provider_pool_id
            );
        } else {
            ensure!(
                Instant::now() < deadline,
                "no session plays channel {channel_id}"
            );
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
}

async fn wait_for_no_session(
    client: &reqwest::Client,
    config: &Config,
    channel_id: &str,
) -> Result<()> {
    let deadline = Instant::now() + Duration::from_secs(45);
    loop {
        if !sessions(client, config)
            .await?
            .iter()
            .any(|session| session.source_id == channel_id)
        {
            return Ok(());
        }
        ensure!(
            Instant::now() < deadline,
            "the session of channel {channel_id} did not close after the viewer left"
        );
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
}

async fn wait_for_media(viewer: &Viewer, bytes: u64, limit: Duration) -> Result<()> {
    let deadline = Instant::now() + limit;
    while viewer.byte_count() < bytes {
        ensure!(
            !viewer.has_ended(),
            "the viewer connection closed after {} bytes",
            viewer.byte_count()
        );
        ensure!(
            Instant::now() < deadline,
            "the viewer got {} of {bytes} bytes in {}s",
            viewer.byte_count(),
            limit.as_secs()
        );
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    Ok(())
}

/// Checks that media continues to arrive for each second of `seconds`.
async fn expect_steady_media(viewer: &Viewer, seconds: u64) -> Result<()> {
    let mut previous = viewer.byte_count();
    let mut stalled_seconds = 0;
    for _ in 0..seconds {
        tokio::time::sleep(Duration::from_secs(1)).await;
        ensure!(!viewer.has_ended(), "the viewer connection closed");
        let now = viewer.byte_count();
        if now == previous {
            stalled_seconds += 1;
        }
        previous = now;
    }
    // Null packets and HLS segment requests can make short pauses.
    ensure!(
        stalled_seconds * 3 <= seconds,
        "media stopped for {stalled_seconds} of {seconds} seconds"
    );
    Ok(())
}

fn trimmed(value: &str) -> String {
    value.trim_end_matches('/').to_owned()
}

fn env_required(name: &str) -> Result<String> {
    std::env::var(name).with_context(|| format!("{name} is required"))
}

fn env_parse<T: std::str::FromStr>(name: &str, default: T) -> Result<T> {
    parse_env_value(std::env::var(name).ok().as_deref(), name, default)
}

fn parse_env_value<T: std::str::FromStr>(value: Option<&str>, name: &str, default: T) -> Result<T> {
    match value.map(str::trim) {
        None | Some("") => Ok(default),
        Some(value) => value
            .parse()
            .map_err(|_| anyhow::anyhow!("{name} has an invalid value")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn env_values_use_the_default_only_when_empty() {
        assert_eq!(parse_env_value::<u16>(None, "PORT", 8669).unwrap(), 8669);
        assert_eq!(
            parse_env_value::<u16>(Some(" "), "PORT", 8669).unwrap(),
            8669
        );
        assert_eq!(
            parse_env_value::<u16>(Some("9000"), "PORT", 8669).unwrap(),
            9000
        );
        assert!(parse_env_value::<u16>(Some("port"), "PORT", 8669).is_err());
    }

    #[test]
    fn output_stream_url_uses_the_token_route() {
        let config = Config {
            gateway_url: "http://gateway:8080".to_owned(),
            output_token: "output-token".to_owned(),
            bootstrap_token: "admin-token".to_owned(),
            provider_a_url: "http://provider-a:8090".to_owned(),
            provider_a_upstream: "provider-a:8090".to_owned(),
            provider_b_url: "http://provider-b:8090".to_owned(),
            toxiproxy_url: "http://toxiproxy:8474".to_owned(),
            proxy_port: 8669,
            steady_seconds: 1,
        };
        assert_eq!(
            config.output_stream_url("channel-1"),
            "http://gateway:8080/out/output-token/stream/channel-1.ts"
        );
        assert_eq!(trimmed("http://gateway:8080/"), "http://gateway:8080");
    }
}
