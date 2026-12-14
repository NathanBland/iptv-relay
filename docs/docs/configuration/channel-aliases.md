# Channel Aliases

The channel alias system standardizes channel names against an alias table. The `0015_channel_aliases.sql` migration creates the empty `channel_aliases` table.

## Alias fields

| Field | Description |
|-------|-------------|
| `canonicalName` | The standardized channel name. |
| `alias` | The alternate name that maps to the canonical name. |
| `country` | Country code for the alias. |
| `category` | Category label for the alias. |

## Import aliases

The repository does not contain alias data. Keep your alias data in a separate private location.

To load many aliases, send them to the import endpoint:

```bash
curl -X POST "http://localhost:8080/api/v1/channel-aliases/import" \
  -H "Authorization: Bearer $IPTV_ADMIN_BOOTSTRAP_TOKEN" \
  -H "Content-Type: application/json" \
  -d '{"aliases": [{"canonicalName": "Network One", "alias": "Network One HD", "country": "US", "category": "news"}]}'
```

The endpoint adds each alias that does not exist. It does not change or delete an existing alias. Thus, you can send the same file again.

The response gives the number of aliases in the request (`received`) and the number of new aliases (`created`).

Send at most 10000 aliases in one request.

## Resolve a name

Resolve a name to its canonical form:

```bash
curl "http://localhost:8080/api/v1/channel-aliases/resolve?name=Brand%20HD" \
  -H "Authorization: Bearer $IPTV_ADMIN_BOOTSTRAP_TOKEN"
```

The endpoint returns the canonical name for the given input.

## List aliases

```bash
curl "http://localhost:8080/api/v1/channel-aliases?country=US" \
  -H "Authorization: Bearer $IPTV_ADMIN_BOOTSTRAP_TOKEN"
```

The endpoint accepts an optional country filter with pagination.

## Create an alias

```bash
curl -X POST http://localhost:8080/api/v1/channel-aliases \
  -H "Authorization: Bearer $IPTV_ADMIN_BOOTSTRAP_TOKEN" \
  -H "Content-Type: application/json" \
  -d '{
    "canonicalName": "Brand",
    "alias": "Brand 4K",
    "country": "US",
    "category": "sports"
  }'
```

The endpoint rejects duplicate aliases.

## Delete an alias

```bash
curl -X DELETE http://localhost:8080/api/v1/channel-aliases/{alias_id} \
  -H "Authorization: Bearer $IPTV_ADMIN_BOOTSTRAP_TOKEN"
```

## Alias match

The relay compares an alias and a channel name with a match key. The key ignores these parts of a name:

- A country prefix, for example `USA:`.
- Text in brackets, for example `[720p]`.
- Quality words, for example `HD` and `FHD`.
- Case and punctuation.

The key keeps a plus sign as the word `plus`. Thus, `Brand+` does not match an alias for `Brand`.

The key removes a space between a letter and a digit. Thus, `Brand 1` matches the alias `Brand1`.

## Name precedence

The relay chooses the output name of a channel in this order:

1. The name override that an operator sets on the channel.
2. The canonical name of a matching alias.
3. The stable event name of a dynamic event channel.
4. The provider name.

The playlist, the guide, and the tuner lineup use the output name.

## Rename a channel

To change the output name of one channel, set a name override. A name override has precedence over an alias.

1. Open the **Channels** page.
2. Select the pencil icon next to the channel name.
3. Enter the new name.
4. Select **Save**.

The **Channels** page shows the output name first. It shows the provider name on a second line when the two names are different.

To remove a name override, select **Reset**. The channel then uses the alias, the stable event name, or the provider name.

Use the API to set a name override:

```bash
curl -X PATCH http://localhost:8080/api/v1/channels/{channel_id}/name \
  -H "Authorization: Bearer $IPTV_ADMIN_BOOTSTRAP_TOKEN" \
  -H "Content-Type: application/json" \
  -d '{"nameOverride": "Local News"}'
```

A name override has a maximum of 200 characters. A provider refresh does not change a name override.

## Channel aliases page

The `/channel-aliases` page provides:

- A name resolver that shows the canonical name for a given input.
- A form to add new aliases.
- A list of all aliases with country and category badges.
- Delete buttons for each alias.
