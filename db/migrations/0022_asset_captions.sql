-- Local VLM scene & document intelligence caption storage and multilingual search indexes.

CREATE EXTENSION IF NOT EXISTS pg_trgm;

CREATE TABLE IF NOT EXISTS asset_captions (
    asset_id   TEXT PRIMARY KEY REFERENCES assets(id) ON DELETE CASCADE,
    caption    TEXT NOT NULL,
    scene_type TEXT NOT NULL DEFAULT '',
    tags       TEXT[] NOT NULL DEFAULT '{}',
    entities   JSONB NOT NULL DEFAULT '{}'::jsonb,
    model      TEXT NOT NULL,
    created_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    updated_at TIMESTAMPTZ NOT NULL DEFAULT now()
);

-- Immutable helper for indexing caption + tags together with PostgreSQL FTS
-- (array_to_string is marked STABLE in Postgres, so an IMMUTABLE wrapper is
-- required for expression indexes over TEXT[]).
CREATE OR REPLACE FUNCTION asset_captions_fts_text(caption TEXT, tags TEXT[])
RETURNS TEXT
LANGUAGE sql
IMMUTABLE
PARALLEL SAFE
AS $$
    SELECT coalesce(caption, '') || ' ' || coalesce(array_to_string(tags, ' '), '');
$$;

-- Multilingual (German + English) full-text search over captions and tags.
CREATE INDEX IF NOT EXISTS asset_captions_fts_idx
    ON asset_captions USING gin (to_tsvector('simple', asset_captions_fts_text(caption, tags)));

-- Trigram index for substring, compound-word, and fuzzy caption matching.
CREATE INDEX IF NOT EXISTS asset_captions_trgm_idx
    ON asset_captions USING gin (caption gin_trgm_ops);

-- GIN index for exact tag filtering.
CREATE INDEX IF NOT EXISTS asset_captions_tags_idx
    ON asset_captions USING gin (tags);
