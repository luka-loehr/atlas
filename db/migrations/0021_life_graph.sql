-- Life graph: clustered life events, person-to-person relationship metrics,
-- and fast indexes for cross-domain graph queries.

CREATE TABLE IF NOT EXISTS life_events (
    id             TEXT PRIMARY KEY,
    title          TEXT NOT NULL,
    start_at       TIMESTAMPTZ NOT NULL,
    end_at         TIMESTAMPTZ NOT NULL,
    place_id       TEXT,
    cover_asset_id TEXT REFERENCES assets(id) ON DELETE SET NULL,
    asset_count    INT NOT NULL DEFAULT 0,
    people_ids     BIGINT[] NOT NULL DEFAULT '{}',
    summary        TEXT NOT NULL DEFAULT '',
    updated_at     TIMESTAMPTZ NOT NULL DEFAULT now()
);

CREATE TABLE IF NOT EXISTS person_connections (
    person_a      BIGINT NOT NULL REFERENCES persons(id) ON DELETE CASCADE,
    person_b      BIGINT NOT NULL REFERENCES persons(id) ON DELETE CASCADE,
    shared_assets INT NOT NULL DEFAULT 0,
    shared_events INT NOT NULL DEFAULT 0,
    first_seen    TIMESTAMPTZ,
    last_seen     TIMESTAMPTZ,
    top_places    TEXT[] NOT NULL DEFAULT '{}',
    score         REAL NOT NULL DEFAULT 0,
    updated_at    TIMESTAMPTZ NOT NULL DEFAULT now(),
    PRIMARY KEY (person_a, person_b),
    CHECK (person_a < person_b)
);

CREATE INDEX IF NOT EXISTS edges_rel_src_idx
    ON edges (rel, src_id);
CREATE INDEX IF NOT EXISTS edges_rel_dst_idx
    ON edges (rel, dst_id);
CREATE INDEX IF NOT EXISTS life_events_start_at_idx
    ON life_events (start_at DESC);
CREATE INDEX IF NOT EXISTS person_connections_a_score_idx
    ON person_connections (person_a, score DESC);
CREATE INDEX IF NOT EXISTS person_connections_b_score_idx
    ON person_connections (person_b, score DESC);
