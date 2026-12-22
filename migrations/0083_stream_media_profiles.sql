-- Video and audio format measured from live viewer sessions.
--
-- A provider refresh inserts new provider_streams rows, so the format stored on
-- those rows is lost at each refresh. These rows use the provider account and
-- the stable stream key, which stay the same across refreshes. The stream
-- slates use this format, so a slate has the codec of the live media.
CREATE TABLE IF NOT EXISTS stream_media_profiles (
    provider_account_id uuid NOT NULL REFERENCES provider_accounts(id) ON DELETE CASCADE,
    stable_key text NOT NULL,
    video_codec text NOT NULL,
    video_width integer CHECK (video_width IS NULL OR video_width > 0),
    video_height integer CHECK (video_height IS NULL OR video_height > 0),
    video_fps double precision CHECK (video_fps IS NULL OR video_fps > 0),
    video_bit_depth integer CHECK (video_bit_depth IS NULL OR video_bit_depth > 0),
    audio_codec text,
    audio_channels integer,
    audio_sample_rate integer,
    measured_at timestamptz NOT NULL DEFAULT now(),
    PRIMARY KEY (provider_account_id, stable_key)
);
