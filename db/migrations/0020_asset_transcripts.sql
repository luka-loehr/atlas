-- Video speech transcription storage and multilingual search indexes.

CREATE EXTENSION IF NOT EXISTS pg_trgm;

CREATE TABLE IF NOT EXISTS asset_transcripts (
    asset_id   TEXT PRIMARY KEY REFERENCES assets(id) ON DELETE CASCADE,
    language   TEXT NOT NULL DEFAULT '',
    text       TEXT NOT NULL,
    segments   JSONB NOT NULL DEFAULT '[]'::jsonb,
    model      TEXT NOT NULL,
    duration_s REAL,
    created_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    updated_at TIMESTAMPTZ NOT NULL DEFAULT now()
);

-- Multilingual (German + English) full-text search over spoken words.
CREATE INDEX IF NOT EXISTS asset_transcripts_fts_idx
    ON asset_transcripts USING gin (to_tsvector('simple', text));

-- Trigram index for substring, compound-word, and fuzzy speech matching.
CREATE INDEX IF NOT EXISTS asset_transcripts_trgm_idx
    ON asset_transcripts USING gin (text gin_trgm_ops);
