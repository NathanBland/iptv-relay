-- Cross-provider channel links.
--
-- A link says that linked_channel_id carries the same programming as
-- channel_id. The playback plan of channel_id appends the streams of each
-- linked channel after its own streams. The links stay outside
-- channel_streams, so per-provider reconciliation cannot delete them.
--
-- review_status:
--   applied  - an automatic match that the playback plan uses.
--   review   - an ambiguous automatic match. The playback plan ignores it.
--   rejected - an operator unlink. Automatic linking must not restore it.
--   manual   - an operator link. Automatic linking must not change it.

CREATE TABLE IF NOT EXISTS channel_links (
    channel_id uuid NOT NULL REFERENCES channels (id) ON DELETE CASCADE,
    linked_channel_id uuid NOT NULL REFERENCES channels (id) ON DELETE CASCADE,
    method text NOT NULL
        CHECK (method IN ('manual', 'tvg_id', 'alias', 'name')),
    confidence real NOT NULL DEFAULT 1
        CHECK (confidence >= 0 AND confidence <= 1),
    review_status text NOT NULL DEFAULT 'applied'
        CHECK (review_status IN ('applied', 'review', 'rejected', 'manual')),
    position integer NOT NULL DEFAULT 0 CHECK (position >= 0),
    created_at timestamptz NOT NULL DEFAULT now(),
    updated_at timestamptz NOT NULL DEFAULT now(),
    PRIMARY KEY (channel_id, linked_channel_id),
    CHECK (channel_id <> linked_channel_id)
);

CREATE INDEX IF NOT EXISTS channel_links_linked_channel_idx
    ON channel_links (linked_channel_id);

CREATE INDEX IF NOT EXISTS channel_links_review_status_idx
    ON channel_links (review_status);
