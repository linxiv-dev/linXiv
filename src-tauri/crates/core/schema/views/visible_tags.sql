DROP VIEW IF EXISTS visible_tags;

-- The tags listings show: all but the marker of reading lists
-- (`READING_LIST_TAG` in storage/queries/tag.rs).
CREATE VIEW visible_tags AS
SELECT
    t.TAG_FK AS tag_fk,
    t.TAG    AS label
FROM TAG t
WHERE t.TAG IS NOT NULL AND t.TAG <> 'reading-list' COLLATE NOCASE;
