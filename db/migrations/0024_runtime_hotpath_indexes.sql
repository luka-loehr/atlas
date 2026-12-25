-- Hot-path partial and covering indexes for runtime queue claims, S3/bucket
-- quota checks, and place/person photo aggregation.

-- Let queue::claim walk pending jobs directly in (priority, id) order without
-- scanning and sorting the entire pending backlog across kinds.
CREATE INDEX IF NOT EXISTS ingest_jobs_claim_ready_idx
    ON ingest_jobs (priority, id) INCLUDE (kind, run_after)
    WHERE status = 'pending';

CREATE INDEX IF NOT EXISTS ingest_jobs_claim_kind_idx
    ON ingest_jobs (kind, priority, id) INCLUDE (run_after)
    WHERE status = 'pending';

-- Turn enforce_quotas() and /v1/buckets size totals into index-only scans
-- (eliminating full-table scans on objects.owner_account_id during S3 uploads).
CREATE INDEX IF NOT EXISTS objects_active_bucket_size_idx
    ON objects (bucket) INCLUDE (size_bytes)
    WHERE trashed_at IS NULL;

CREATE INDEX IF NOT EXISTS objects_active_owner_size_idx
    ON objects (owner_account_id) INCLUDE (size_bytes)
    WHERE trashed_at IS NULL;

-- Covering partial indexes for place and person visible-asset joins.
CREATE INDEX IF NOT EXISTS edges_place_taken_at_idx
    ON edges (dst_id, src_id)
    WHERE dst_type = 'place' AND rel = 'taken_at' AND src_type = 'asset';

CREATE INDEX IF NOT EXISTS faces_assigned_person_asset_idx
    ON faces (person_id, asset_id)
    WHERE person_id IS NOT NULL;
