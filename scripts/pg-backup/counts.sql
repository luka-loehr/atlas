-- Run with psql -XqAt -v ON_ERROR_STOP=1. Use the same public tables
-- and deterministic order on both sides, including the ingest queue.
SELECT format('SELECT %L, count(*) FROM public.%I', relname, relname)
FROM pg_class
WHERE relnamespace = 'public'::regnamespace AND relkind = 'r'
ORDER BY relname COLLATE "C"
\gexec
