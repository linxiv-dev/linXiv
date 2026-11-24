-- Rebuild papers_fts keyed by rowid == PAPER_ID, one row per version with text
-- (see tables/papers_fts.sql). Replaces both legacy shapes in one step: the
-- v0.2.0 shape (INDEXED paper_id, so every keyed delete was a full FTS scan)
-- and the short-lived dev-only rowid == SOURCE_FK shape (one row per lineage,
-- newest body wins — older versions' text was unsearchable). The caller
-- repopulates it.
DROP TABLE papers_fts;
CREATE VIRTUAL TABLE papers_fts USING fts5(source_id UNINDEXED, version UNINDEXED, full_text);
