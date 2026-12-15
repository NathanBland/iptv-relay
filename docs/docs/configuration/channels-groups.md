# Channels and Groups

Channels are canonical catalog entries. Each channel has a stable local UUID. Groups collect channels by their provider group name.

## List channels

The channels API returns a paginated response with `total`, `limit`, `offset`, and `items`.

```bash
curl "http://localhost:8080/api/v1/channels?limit=50&offset=0&search=news" \
  -H "Authorization: Bearer $IPTV_ADMIN_BOOTSTRAP_TOKEN"
```

The `search` parameter filters channels by name with a case-insensitive match.

## Enable and disable channels

Enable or disable one channel:

```bash
curl -X PATCH http://localhost:8080/api/v1/channels/{channel_id}/enabled \
  -H "Authorization: Bearer $IPTV_ADMIN_BOOTSTRAP_TOKEN" \
  -H "Content-Type: application/json" \
  -d '{"enabled": false}'
```

The playlist and XMLTV endpoints include selected channels where `enabled = true`.

## Channel links

A channel link connects two channels with the same programming. Each channel can come from a different provider. Examples in this section use the made-up channel `Network One` from `Provider A` and `Provider B`.

The relay keeps links in the `channel_links` table. Provider reconciliation changes only automatic links. When reconciliation deletes a channel, the relay also deletes the links of that channel.

### Playback order

When a viewer opens a channel, the playback plan contains these streams:

1. The streams of the channel.
2. The streams of each linked channel, in link position order.

The relay puts dead streams last. A lower provider playback priority comes before the link position. Refer to [playback priority](sources.md#playback-priority). A stream appears in the plan only one time.

A linked channel can be disabled. Its streams stay in the plan as fallbacks. A disabled channel does not appear in the lineup. The channel that the viewer opens keeps its own EPG mapping.

### Review status

Each link has one of these review status values:

| Value | Playback | Meaning |
|-------|----------|---------|
| `applied` | Yes | An automatic match. |
| `review` | No | An ambiguous automatic match. An operator must decide. |
| `manual` | Yes | An operator link. Automatic linking does not change it. |
| `rejected` | No | An operator unlink. Automatic linking does not restore it. |

### Automatic linking

After each provider refresh, the relay links automatic channels across providers. It does not link two channels from the same provider. It uses the first key that matches:

| Method | Key | Confidence |
|--------|-----|------------|
| `tvg_id` | The `tvg-id` value, without case. | 1.0 |
| `alias` | The canonical name from the channel aliases. | 0.85 |
| `name` | The normalized channel name. | 0.7 |

When one provider has more than one match for a channel, the relay sets each of these links to `review`. When a key matches more than 32 channels, the relay ignores that key.

The relay removes `applied` and `review` links that do not match after a refresh. It does not change `manual` or `rejected` links. Load channel aliases through `POST /api/v1/channel-aliases/import`.

If automatic linking fails, the relay writes a warning to the log. The refresh continues.

### Manage links in the web UI

To see the links of a channel, open **Channels** and click the link button in the **Links** column. The dialog shows each linked channel with its provider and stream health.

In the dialog, you can do these tasks:

- Click the arrow buttons to change the fallback order.
- Click the unlink button to remove a link. The link then has the `rejected` status.
- Click **Link** to approve a `review` link or to restore a `rejected` link.
- Type a channel name in the search field, and then click **Link** to add a manual link.

To set the playback priority of a provider, open **Sources** and edit the source. Refer to [playback priority](sources.md#playback-priority). The API for links is in [channel links](../api/channels.md#channel-links).

## Groups

List groups with channel counts:

```bash
curl http://localhost:8080/api/v1/groups \
  -H "Authorization: Bearer $IPTV_ADMIN_BOOTSTRAP_TOKEN"
```

The response includes `channelCount` and `enabledCount` for each group.

Enable or disable all channels in one group:

```bash
curl -X PATCH http://localhost:8080/api/v1/groups/{group_name}/enabled \
  -H "Authorization: Bearer $IPTV_ADMIN_BOOTSTRAP_TOKEN" \
  -H "Content-Type: application/json" \
  -d '{"enabled": true}'
```

Enable or disable all groups at once:

```bash
curl -X PATCH http://localhost:8080/api/v1/groups/enabled \
  -H "Authorization: Bearer $IPTV_ADMIN_BOOTSTRAP_TOKEN" \
  -H "Content-Type: application/json" \
  -d '{"enabled": true}'
```

## Channels page

The channels page provides:

- A searchable group filter combobox.
- Server-side search with debounce.
- An enable or disable toggle per channel.
- Enable-all and disable-all buttons when a group filter is active.
- A stream preview button per channel.

## Groups page

The `/groups` page provides:

- A search input to filter groups by name.
- Bulk enable and disable buttons for all groups.
- A summary count of enabled and total channels.
- A card per group with a status badge.
- Enable-all and disable-all buttons per group.

## Stream preview

The preview button opens a video element that plays the raw MPEG-TS stream with `mpegts.js`.

The preview endpoint returns the stream URL. The stream endpoint proxies the MPEG-TS stream through the admin session.

The preview does not use slates. A browser decoder cannot always continue across the splice from a slate to live media. The preview shows "Connecting to stream" until live media arrives.

After a decode error, the preview starts a new player one time. If the error occurs again, the preview shows the browser error detail.
