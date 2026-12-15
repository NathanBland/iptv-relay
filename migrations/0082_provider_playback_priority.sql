-- Playback priority of a provider account. A lower value plays first.
-- The playback plan uses it to order streams from linked channels.
ALTER TABLE provider_accounts
    ADD COLUMN IF NOT EXISTS playback_priority integer NOT NULL DEFAULT 100;

ALTER TABLE provider_accounts
    DROP CONSTRAINT IF EXISTS provider_accounts_playback_priority_range;

ALTER TABLE provider_accounts
    ADD CONSTRAINT provider_accounts_playback_priority_range
    CHECK (playback_priority BETWEEN 0 AND 1000);
