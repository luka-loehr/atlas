-- Indexes accelerating life-graph search and person-event queries.

CREATE EXTENSION IF NOT EXISTS pg_trgm;

-- Array containment/overlap queries on life_events.people_ids (@>, &&, ANY).
CREATE INDEX IF NOT EXISTS life_events_people_ids_gin_idx
    ON life_events USING gin (people_ids);

-- Trigram indexes for case-insensitive event title & summary search (ILIKE).
CREATE INDEX IF NOT EXISTS life_events_title_trgm_idx
    ON life_events USING gin (title gin_trgm_ops);
CREATE INDEX IF NOT EXISTS life_events_summary_trgm_idx
    ON life_events USING gin (summary gin_trgm_ops);
