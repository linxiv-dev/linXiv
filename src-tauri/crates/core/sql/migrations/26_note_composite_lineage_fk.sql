-- SQLite cannot ADD a FK to an existing table: rebuild NOTE with the composite
-- same-lineage FK (see tables/NOTE.sql). A pre-existing cross-lineage pin is
-- nulled by the copy (KeptNotes) -- the repair ON DELETE SET NULL would produce
-- -- so no note row is ever dropped. The DROP takes NOTE's indexes and the
-- notes_fts triggers with it; indexes are recreated here, triggers by the
-- caller re-running tables/notes_fts.sql (apply_tables already ran this open).
 DROP TABLE NOTE;
 ALTER TABLE NOTE_NEW RENAME TO NOTE;
 CREATE INDEX IF NOT EXISTS idx_note_source_fk ON NOTE (SOURCE_FK);
 CREATE INDEX IF NOT EXISTS idx_note_project_fk ON NOTE (PROJECT_FK);
 CREATE INDEX IF NOT EXISTS idx_note_paper_id_fk ON NOTE (PAPER_ID_FK);
 CREATE UNIQUE INDEX IF NOT EXISTS idx_note_uuid_unique ON NOTE (NOTE_UUID);
