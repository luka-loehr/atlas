-- Atlas speed & people intelligence:
--   * Notify atlas-ml on person naming/merging/hiding and face assignment changes.
--   * Narrow api_keys_notify so last_used_at touches do not invalidate key caches.
--   * Trigram GIN indexes for filename and drive search.
--   * Partial HNSW cosine indexes on assigned faces for fast nearest-neighbor lookup.

CREATE EXTENSION IF NOT EXISTS pg_trgm;

-- Wake atlas-ml grouping when people or face assignments change.
DROP TRIGGER IF EXISTS persons_people_notify ON persons;
CREATE TRIGGER persons_people_notify
    AFTER UPDATE OF display_name, merged_into, hidden ON persons
    FOR EACH ROW WHEN (
           OLD.display_name IS DISTINCT FROM NEW.display_name
        OR OLD.merged_into  IS DISTINCT FROM NEW.merged_into
        OR OLD.hidden       IS DISTINCT FROM NEW.hidden
    )
    EXECUTE FUNCTION atlas_notify('atlas_people');

DROP TRIGGER IF EXISTS faces_people_notify ON faces;
CREATE TRIGGER faces_people_notify
    AFTER UPDATE OF person_id ON faces
    FOR EACH ROW WHEN (OLD.person_id IS DISTINCT FROM NEW.person_id)
    EXECUTE FUNCTION atlas_notify('atlas_people');

-- Only notify atlas_keys when auth-relevant columns change (ignore last_used_at).
DROP TRIGGER IF EXISTS api_keys_notify ON api_keys;
DROP TRIGGER IF EXISTS api_keys_notify_rows ON api_keys;
DROP TRIGGER IF EXISTS api_keys_notify_update ON api_keys;
CREATE TRIGGER api_keys_notify_rows
    AFTER INSERT OR DELETE ON api_keys
    FOR EACH ROW EXECUTE FUNCTION atlas_notify('atlas_keys');
CREATE TRIGGER api_keys_notify_update
    AFTER UPDATE ON api_keys
    FOR EACH ROW WHEN (
           OLD.access_key_id    IS DISTINCT FROM NEW.access_key_id
        OR OLD.name             IS DISTINCT FROM NEW.name
        OR OLD.account_id       IS DISTINCT FROM NEW.account_id
        OR OLD.sealed_secret    IS DISTINCT FROM NEW.sealed_secret
        OR OLD.secret_sha256    IS DISTINCT FROM NEW.secret_sha256
        OR OLD.scopes           IS DISTINCT FROM NEW.scopes
        OR OLD.buckets          IS DISTINCT FROM NEW.buckets
        OR OLD.rate_limit_rps   IS DISTINCT FROM NEW.rate_limit_rps
        OR OLD.rate_limit_burst IS DISTINCT FROM NEW.rate_limit_burst
        OR OLD.expires_at       IS DISTINCT FROM NEW.expires_at
        OR OLD.revoked_at       IS DISTINCT FROM NEW.revoked_at
    )
    EXECUTE FUNCTION atlas_notify('atlas_keys');

-- Trigram indexes for ILIKE search on filenames and drive content.
CREATE INDEX IF NOT EXISTS assets_orig_name_trgm_idx
    ON assets USING gin (orig_name gin_trgm_ops);
CREATE INDEX IF NOT EXISTS drive_files_name_trgm_idx
    ON drive_files USING gin (name gin_trgm_ops);
CREATE INDEX IF NOT EXISTS drive_files_text_trgm_idx
    ON drive_files USING gin (text gin_trgm_ops);
CREATE INDEX IF NOT EXISTS drive_folders_name_trgm_idx
    ON drive_folders USING gin (name gin_trgm_ops);

-- Partial HNSW cosine indexes for assigned face/pet embeddings.
CREATE INDEX IF NOT EXISTS faces_embedding_hnsw_idx
    ON faces USING hnsw (embedding vector_cosine_ops)
    WHERE person_id IS NOT NULL AND embedding IS NOT NULL;
CREATE INDEX IF NOT EXISTS faces_look_hnsw_idx
    ON faces USING hnsw (look vector_cosine_ops)
    WHERE person_id IS NOT NULL AND look IS NOT NULL;
