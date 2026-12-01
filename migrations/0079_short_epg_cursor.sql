ALTER TABLE provider_accounts
    ADD COLUMN IF NOT EXISTS short_epg_cursor_tier smallint,
    ADD COLUMN IF NOT EXISTS short_epg_cursor_stream_id bigint;
