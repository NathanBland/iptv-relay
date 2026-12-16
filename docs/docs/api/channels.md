# Channels API

The channels API lists, creates, and manages canonical channels and groups.

## Endpoints

| Method | Endpoint | Description |
|--------|----------|-------------|
| GET | `/api/v1/channels` | List channels with pagination and search. |
| POST | `/api/v1/channels` | Create a channel. |
| GET | `/api/v1/channels/{channel_id}/preview` | Return the preview stream URL. |
| GET | `/api/v1/channels/{channel_id}/stream` | Proxy the MPEG-TS stream. |
| PATCH | `/api/v1/channels/{channel_id}/enabled` | Enable or disable a channel. |
| PATCH | `/api/v1/channels/{channel_id}/name` | Set or remove the name override of a channel. |
| GET | `/api/v1/channels/{channel_id}/links` | List the linked channels of a channel. |
| PUT | `/api/v1/channels/{channel_id}/links/{linked_channel_id}` | Link, unlink, or move a linked channel. |
| GET | `/api/v1/channels/{channel_id}/best-stream` | Return the best available stream. |
| POST | `/api/v1/channels/{channel_id}/stream-profile` | Assign a stream profile. |
| DELETE | `/api/v1/channels/{channel_id}/stream-profile` | Remove a stream profile assignment. |
| PATCH | `/api/v1/channels/{channel_id}/epg-mapping` | Set a manual EPG mapping. |
| DELETE | `/api/v1/channels/{channel_id}/epg-mapping` | Remove an EPG mapping. |
| GET | `/api/v1/groups` | List groups with channel counts. |
| PATCH | `/api/v1/groups/{group_name}/enabled` | Enable or disable a group. |
| PATCH | `/api/v1/groups/enabled` | Enable or disable all groups. |

## List channels

```bash
curl "http://localhost:8080/api/v1/channels?limit=50&offset=0&search=news" \
  -H "Authorization: Bearer $IPTV_ADMIN_BOOTSTRAP_TOKEN"
```

The response returns `total`, `limit`, `offset`, and `items`. Each item includes an `enabled` field.

Each item has these name fields:

| Field | Description |
|-------|-------------|
| `providerName` | The name that the provider sends. |
| `outputName` | The name in the playlist, guide, and tuner lineup. |
| `nameOverride` | The operator override. The value is `null` when no override is set. |

The output name is the first available value of these: the override, the alias, the stable event name, the provider name.

## Enable or disable a channel

```bash
curl -X PATCH http://localhost:8080/api/v1/channels/{channel_id}/enabled \
  -H "Authorization: Bearer $IPTV_ADMIN_BOOTSTRAP_TOKEN" \
  -H "Content-Type: application/json" \
  -d '{"enabled": false}'
```

## Rename a channel

```bash
curl -X PATCH http://localhost:8080/api/v1/channels/{channel_id}/name \
  -H "Authorization: Bearer $IPTV_ADMIN_BOOTSTRAP_TOKEN" \
  -H "Content-Type: application/json" \
  -d '{"nameOverride": "Local News"}'
```

The endpoint trims the value. The endpoint returns the updated channel.

To remove the override, send `{"nameOverride": null}` or an empty string.

The endpoint returns `404` when the channel does not exist. The endpoint returns `422` when the name has more than 200 characters.

## Channel links

A channel link lets a channel use the streams of a channel from another provider. Refer to [channel links](../configuration/channels-groups.md#channel-links).

List the links of a channel:

```bash
curl http://localhost:8080/api/v1/channels/{channel_id}/links \
  -H "Authorization: Bearer $IPTV_ADMIN_BOOTSTRAP_TOKEN"
```

Each item has these fields:

| Field | Description |
|-------|-------------|
| `linkedChannelId` | The ID of the linked channel. |
| `linkedChannelName` | The name of the linked channel. |
| `linkedChannelEnabled` | `true` when the linked channel is in the lineup. |
| `providerAccountId` | The provider of the linked channel, or `null`. |
| `providerName` | The provider name, or `null`. |
| `streamHealth` | The best health of the linked streams: `alive`, `unknown`, `checking`, or `dead`. The value is `null` when the channel has no streams. |
| `method` | The method that made the link, for example `exact_name` or `manual`. |
| `confidence` | The match confidence, from 0 to 1. |
| `reviewStatus` | `applied`, `manual`, `review`, or `rejected`. |
| `position` | The link order. A lower value comes first. |

Link a channel, or move a linked channel:

```bash
curl -X PUT http://localhost:8080/api/v1/channels/{channel_id}/links/{linked_channel_id} \
  -H "Authorization: Bearer $IPTV_ADMIN_BOOTSTRAP_TOKEN" \
  -H "Content-Type: application/json" \
  -d '{"decision": "link", "position": 1}'
```

The `link` decision sets the review status to `manual`. The `unlink` decision sets the review status to `rejected`. Automatic linking does not change either status. The `position` value is from 0 to 10000. The default is 0.

The endpoint returns the updated list of links. The endpoint returns `404` when a channel does not exist. The endpoint returns `422` when the two IDs are the same or when the position is not valid.

## List groups

```bash
curl http://localhost:8080/api/v1/groups \
  -H "Authorization: Bearer $IPTV_ADMIN_BOOTSTRAP_TOKEN"
```

The response includes `channelCount` and `enabledCount` for each group.

## Enable or disable a group

```bash
curl -X PATCH http://localhost:8080/api/v1/groups/{group_name}/enabled \
  -H "Authorization: Bearer $IPTV_ADMIN_BOOTSTRAP_TOKEN" \
  -H "Content-Type: application/json" \
  -d '{"enabled": true}'
```

## Enable or disable all groups

```bash
curl -X PATCH http://localhost:8080/api/v1/groups/enabled \
  -H "Authorization: Bearer $IPTV_ADMIN_BOOTSTRAP_TOKEN" \
  -H "Content-Type: application/json" \
  -d '{"enabled": true}'
```

## Stream preview

```bash
curl http://localhost:8080/api/v1/channels/{channel_id}/preview \
  -H "Authorization: Bearer $IPTV_ADMIN_BOOTSTRAP_TOKEN"
```

The endpoint returns the stream URL and the content type. The URL contains no credential. The endpoint returns `503` when the channel has no active provider stream.

The stream endpoint sends only live provider media. It does not send slates. A provider failure gives an HTTP error, for example `502`, `503`, or `504`.

## Best stream

```bash
curl http://localhost:8080/api/v1/channels/{channel_id}/best-stream \
  -H "Authorization: Bearer $IPTV_ADMIN_BOOTSTRAP_TOKEN"
```

The endpoint returns the stream ordered by health then quality.
