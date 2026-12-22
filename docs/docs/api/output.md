# Output API

The output endpoints deliver M3U, XMLTV, and HDHomeRun-compatible data to clients. All output endpoints use a token in the path.

Replace `{token}` with the value of `IPTV_OUTPUT_TOKEN`.

At startup, the core stores the token hash in the environment output profile.

The initial profile includes all enabled channels. Output requests use the channel selection and tuner count from this profile.

After a token rotation, the previous token stays valid for the configured overlap window. The default overlap is five minutes.

The current UI does not configure output-profile channel selections.

## Endpoints

| Method | Endpoint | Description |
|--------|----------|-------------|
| GET | `/out/{token}/playlist.m3u` | Return the M3U playlist. |
| GET | `/out/{token}/xmltv.xml` | Return the XMLTV guide. |
| GET | `/out/{token}/stream/{*channel_path}` | Stream a channel as MPEG-TS. |
| GET | `/out/{token}/hdhr/discover.json` | Return the HDHomeRun discovery document. |
| GET | `/out/{token}/hdhr/lineup.json` | Return the HDHomeRun lineup. |
| GET | `/out/{token}/hdhr/lineup_status.json` | Return the HDHomeRun lineup status. |
| GET | `/out/{token}/hdhr/device.xml` | Return the HDHomeRun device XML. |

## M3U playlist

```bash
curl http://localhost:8080/out/{token}/playlist.m3u
```

The playlist includes selected channels where `enabled = true`. Stream URLs use `IPTV_PUBLIC_BASE_URL` as the base.

## XMLTV guide

```bash
curl http://localhost:8080/out/{token}/xmltv.xml
```

The guide includes programmes for selected and enabled channels only.
The output writes normalized UTC times with a `+0000` offset.
The output includes imported programmes and active generated event or filler programmes.

## Stream a channel

```bash
curl http://localhost:8080/out/{token}/stream/{channel_path}
```

The endpoint delivers the raw MPEG-TS stream. The media plane shares one upstream provider session across multiple viewers.

### Stream slates

The endpoint does not send an HTTP error for a provider problem. When live media is not available, the endpoint sends a slate. A slate is a short video with a message:

| Condition | Slate message |
|---|---|
| The live buffer fills | Stream starting in N seconds |
| All provider connections are in use | All tuners in use, stay tuned for one to open up |
| The provider or the input adapter fails | Having trouble reaching this channel, retrying |

The relay retries the provider while the slate plays. Each retry opens at most one provider connection, and the relay obeys the connection limit of the provider pool.

- When the pool is full, the relay retries each 500 ms.
- After a provider error, the relay waits 1 s, then 2 s, then 4 s, up to 30 s.

When live media is ready, the relay splices it into the same response.

The slate has the same format as the live media. The format includes the resolution, the frame rate, the bit depth, and the codecs. The relay gets the format from these sources, in this order:

1. The live media, when the provider sent data before the slate starts.
2. The last measurement of the channel. A provider refresh does not remove this measurement.
3. The default format: 1280x720 H.264 at 30 fps with 48 kHz stereo AAC.

An H.265 slate can have a lower frame rate than the live media. The relay decreases the rate until the slate has the pixel rate of 4K at 7.5 fps or less. For example, a 1080p slate has 30 fps or less. The resolution, the codec, and the bit depth do not change.

The relay stores each measurement for the provider stream that sent the media. A measurement of an alternate stream does not change the format of the primary stream.

A request waits 3 s for live media before the slate starts. The wait is longer in these conditions:

- When live media is in the buffer, the request waits a maximum of 9 s.
- When the relay does not know the video codec, the request waits a maximum of 16 s. A silent provider then gets a slate in the default format.

A Matroska track cannot change its video codec. If the live media has a different video codec than the slate, the relay ends the Matroska response before the live media. The relay stores the new codec, and the next request gets a slate in that codec. An MPEG-TS response continues with the new codec.

A slate can have only H.264 or H.265 video. If a Matroska response needs a different video codec, the relay does not send a slate. The response then stays open without media until live media is ready.

The endpoint sends an HTTP error only for a channel without a source or for a configuration error.

## HDHomeRun emulation

The HDHomeRun endpoints emulate an HDHomeRun device. Clients that require HDHomeRun discovery use these endpoints.

```bash
curl http://localhost:8080/out/{token}/hdhr/discover.json
```

```bash
curl http://localhost:8080/out/{token}/hdhr/lineup.json
```

## Jellyfin setup

The gateway does not accept a `PUT /api/v1/jellyfin` request. Use the Jellyfin setup endpoints to read the published URLs and to rotate the output token.

These endpoints require an authenticated session or an operator API token with the `output` or `admin` scope. Session mutations also require CSRF protection.

Read the published setup URLs:

```bash
curl http://localhost:8080/api/v1/jellyfin/setup \
  -H "Authorization: Bearer $IPTV_ADMIN_BOOTSTRAP_TOKEN"
```

Rotate the output token:

```bash
curl -X POST http://localhost:8080/api/v1/jellyfin/setup/rotate \
  -H "Authorization: Bearer $IPTV_ADMIN_BOOTSTRAP_TOKEN" \
  -H "Content-Type: application/json" \
  -d '{"overlapSeconds": 300}'
```

See the [Jellyfin configuration guide](../configuration/jellyfin.md) for the full setup procedure.

## Security

The output token protects all output endpoints. Use a random 256-bit value for `IPTV_OUTPUT_TOKEN`. Do not expose the token in logs.

The database stores only the token hash. Output URLs contain the plaintext token in the path.
