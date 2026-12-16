# Sources

A source is an M3U playlist, an Xtream Codes account, an XMLTV guide, or a network-tuner record. The worker downloads, parses, and activates supported sources on a schedule.

## Source types

| Type | `kind` value | Description |
|------|--------------|-------------|
| M3U | `M3U` | HTTP playlist of `#EXTINF` stream entries. |
| Xtream | `Xtream` | Xtream Codes live-stream account. |
| XMLTV | `XMLTV` | XMLTV guide document. |
| Network tuner | `Network tuner` | Reserved source record. The refresh worker does not ingest this source type. |

The `kind` value is case-sensitive. Use the exact value from the table.

## HLS streams

The relay plays HLS streams from M3U sources. A stream is an HLS stream when its URL path ends in `.m3u8` or `.m3u`. The relay ignores the query string for this test.

The relay plays an HLS stream through a process adapter. When the media adapter is `native-ts`, the relay uses `ffmpeg` for HLS streams. The relay keeps an explicit `vlc` adapter.

The relay sends the player only a local URL. A local proxy downloads each playlist and segment from the upstream server. The proxy follows redirects and resolves relative playlist paths from the URL after the redirect.

The playback plan of a channel can hold HLS streams and transport streams together. When any stream of the plan is HLS, the relay uses a process adapter for the full session. The process adapter reads both formats. Thus the session can move between an HLS stream and a transport stream.

The relay does not apply `#EXTVLCOPT` header directives from an M3U playlist. If a stream requires a referrer or a special User-Agent, playback can fail.

## URL attempt limits

The relay tries the alternate URLs of a stream in order when the first URL fails. These limits apply to each attempt:

- A connection to a provider host stops after 5 seconds.
- A URL attempt stops after 5 seconds when another URL remains.
- The last URL can use the remainder of the startup time.

A provider host that drops packets does not refuse the connection. These limits let the relay try the alternate URLs before the startup time ends.

## Provider failover at startup

The playback plan of a channel can hold streams from more than one provider pool. At startup, the relay tries the pools in plan order:

1. The relay gets a slot in the pool. If the pool has no free slot, the relay goes to the next pool. It sends no request to a full pool.
2. The relay tries each URL of the pool in order. The URL attempt limits apply.
3. If no URL of the pool opens, the relay releases the slot and goes to the next pool.

A client error, for example `404`, stops the URL attempts in a pool. The relay then tries the next pool.

If every pool is full, the relay waits for a free slot in the first pool. The wait stops at the end of the startup time.

The relay spreads new sessions across the alternate URLs of the first pool. This rotation does not change the order of the pools.

## Provider failover during playback

A process adapter session can move to another provider stream when its input stops. Viewers stay connected, and the relay sends the new stream on the same output.

1. The relay restarts the process on the same stream first.
2. If the process stops in less than 10 seconds, the relay tries the next stream in plan order first.
3. The relay gets a slot in the pool of the next stream before it starts the process. If the pool has no free slot, the relay goes to the next stream.
4. When the process starts on a stream of another pool, the relay releases the slot of the old pool.
5. If the process sends no media for three read timeouts, the relay stops the process. The default limit is 15 seconds. The relay then tries the next stream in plan order first.

A process starts before it connects to the provider. Thus a startup failure of a process adapter shows as a quick stop, and recovery moves to the next stream.

Before a session sends its first media, a stop of one stream is not a session failure. The relay tries each other pool and format first. A viewer that waits for its first media thus stays on the same session. The relay records a failure only when the last stream also stops.

The **Sessions** page shows the active provider pool. When a session moves to another pool, the page shows **Now on** and the new pool.

## Add a source with the API

Create an M3U source:

```bash
curl -X POST http://localhost:8080/api/v1/sources \
  -H "Authorization: Bearer $IPTV_ADMIN_BOOTSTRAP_TOKEN" \
  -H "Content-Type: application/json" \
  -d '{
    "kind": "M3U",
    "name": "My M3U source",
    "endpoint": "https://example.com/playlist.m3u"
  }'
```

The endpoint returns the created source with its ID. The worker enqueues a `refresh-source` job.

### Add an Xtream source

Enter the server URL, username, and password in separate fields.
The API creates the `player_api.php` endpoint.
The API stores the endpoint in encrypted form.
The source list shows a redacted endpoint.

Use this request:

```bash
curl -X POST http://localhost:8080/api/v1/sources \
  -H "Authorization: Bearer $IPTV_ADMIN_BOOTSTRAP_TOKEN" \
  -H "Content-Type: application/json" \
  -d '{
    "kind": "Xtream",
    "name": "My Xtream source",
    "serverUrl": "https://example.com:8080",
    "username": "provider-user",
    "password": "provider-password"
  }'
```

Use the advanced endpoint field when the provider requires a complete
`player_api.php` URL with query parameters.
Do not send an advanced endpoint with separate Xtream credential fields.

Do not use `Network tuner` as an active ingestion source. The API stores this record, but the refresh worker marks its sync as unsupported.

### Set the XMLTV timezone

Set `timezone` when an XMLTV source contains local timestamps without offsets.
Use a valid IANA timezone name.
The default value is `UTC`.
An explicit numeric offset or `Z` marker takes precedence over this setting.
M3U records do not contain programme times, so this setting does not shift M3U metadata.

```bash
curl -X POST http://localhost:8080/api/v1/sources \
  -H "Authorization: Bearer $IPTV_ADMIN_BOOTSTRAP_TOKEN" \
  -H "Content-Type: application/json" \
  -d '{
    "kind": "XMLTV",
    "name": "Local XMLTV guide",
    "endpoint": "https://example.com/guide.xml",
    "timezone": "America/Denver"
  }'
```

## Add a source with the UI

1. Open the **Sources** page.
2. Select **Add source**.
3. Choose the source type.
4. Enter the source name and connection details.
5. Save the source.

The sources page shows the source state, last refreshed time, and refresh interval.

## Refresh intervals

Each source has a `refreshIntervalSeconds` value. A value of `0` disables automatic refresh.

Set the refresh interval with the API:

```bash
curl -X PATCH http://localhost:8080/api/v1/sources/{source_id}/refresh-interval \
  -H "Authorization: Bearer $IPTV_ADMIN_BOOTSTRAP_TOKEN" \
  -H "Content-Type: application/json" \
  -d '{"refreshIntervalSeconds": 3600}'
```

The refresh scheduler runs every 60 seconds. It enqueues a `refresh-source` job for each due source.

## Manual sync

Trigger a manual sync for one source:

```bash
curl -X POST http://localhost:8080/api/v1/sources/{source_id}/sync \
  -H "Authorization: Bearer $IPTV_ADMIN_BOOTSTRAP_TOKEN"
```

The endpoint returns `202` with the job ID. A second sync request returns `409` when a refresh job is already active.

## Sync status

Read the sync status for one source:

```bash
curl http://localhost:8080/api/v1/sources/{source_id}/sync-status \
  -H "Authorization: Bearer $IPTV_ADMIN_BOOTSTRAP_TOKEN"
```

The endpoint returns the current job status, progress, and attempts. The endpoint returns `404` when no refresh job exists for the source.

## Cancel a sync

Cancel an active refresh job for one source:

```bash
curl -X POST http://localhost:8080/api/v1/sources/{source_id}/sync/cancel \
  -H "Authorization: Bearer $IPTV_ADMIN_BOOTSTRAP_TOKEN"
```

The endpoint returns `200` when the cancel succeeds. The endpoint returns `404` when no active job exists. The endpoint returns `409` when the job is already in a terminal state.

## Edit a source

Update the max connections, timezone, or enabled flag:

```bash
curl -X PATCH http://localhost:8080/api/v1/sources/{source_id} \
  -H "Authorization: Bearer $IPTV_ADMIN_BOOTSTRAP_TOKEN" \
  -H "Content-Type: application/json" \
  -d '{"maxConnections": 8, "timezone": "America/Denver", "enabled": true}'
```

The endpoint rejects `maxConnections` values less than 1.

### Playback priority

Each provider account has a `playbackPriority` value from 0 to 1000. The default value is 100. A lower value plays first.

The playback plan of a channel can hold streams from more than one provider account. This occurs when the channel has linked channels. The relay orders the streams in this sequence:

1. Streams that are not dead come before dead streams.
2. A lower provider playback priority comes first.
3. The streams of the channel come before the streams of linked channels.
4. Health, quality rank, and stream priority set the remaining order.

To prefer `Provider B` for all linked channels, send this request:

```bash
curl -X PATCH http://localhost:8080/api/v1/sources/{source_id} \
  -H "Authorization: Bearer $IPTV_ADMIN_BOOTSTRAP_TOKEN" \
  -H "Content-Type: application/json" \
  -d '{"playbackPriority": 10}'
```

The worker stores normalized programme instants in UTC.
The worker retains the original XMLTV start and stop values for source review.

## Delete a source

Delete a source and its related data:

```bash
curl -X DELETE http://localhost:8080/api/v1/sources/{source_id} \
  -H "Authorization: Bearer $IPTV_ADMIN_BOOTSTRAP_TOKEN"
```

The deletion removes the source record, provider streams, and related catalog data.

## Reconciliation

The worker calls reconciliation after each successful source refresh. Reconciliation groups provider streams by `tvg-id` and merges streams that share the same identifier. Streams without a `tvg-id` receive a fallback canonical key.

## Reconciliation history and rollback

List the reconciliation revisions for one source:

```bash
curl http://localhost:8080/api/v1/sources/{source_id}/reconcile/revisions \
  -H "Authorization: Bearer $IPTV_ADMIN_BOOTSTRAP_TOKEN"
```

Roll back to a previous revision:

```bash
curl -X POST http://localhost:8080/api/v1/sources/{source_id}/reconcile/rollback \
  -H "Authorization: Bearer $IPTV_ADMIN_BOOTSTRAP_TOKEN" \
  -H "Content-Type: application/json" \
  -d '{"revision": 3}'
```

The rollback restores channels, streams, and EPG mappings to the target revision.
