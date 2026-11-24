-- Ids in src to ids here, once the roots, authors, tags and projects are in.
CREATE TEMP TABLE root_map AS
    SELECT s.SOURCE_FK AS src_fk, d.SOURCE_FK AS dst_fk
    FROM src.PAPER_ROOTS s JOIN main.PAPER_ROOTS d ON d.SOURCE_ID = s.SOURCE_ID;
CREATE TEMP TABLE author_map AS
    SELECT s.AUTHOR_FK AS src_id,
           (SELECT MIN(d.AUTHOR_FK) FROM main.AUTHOR d
             WHERE d.AUTHOR_FULL_NAME = s.AUTHOR_FULL_NAME COLLATE NOCASE) AS dst_id
    FROM src.AUTHOR s WHERE s.AUTHOR_FULL_NAME IS NOT NULL;
CREATE TEMP TABLE tag_map AS
    SELECT s.TAG_FK AS src_id, d.TAG_FK AS dst_id
    FROM src.TAG s JOIN main.TAG d ON d.TAG = s.TAG COLLATE NOCASE;
CREATE TEMP TABLE project_map AS SELECT * FROM (
    SELECT s.PROJECT_FK AS src_id,
           COALESCE(
             CASE WHEN s.IS_READING_LIST = 1 THEN
               (SELECT MIN(d.PROJECT_FK) FROM main.PROJECT d
                 WHERE d.IS_READING_LIST = 1 AND d.STATUS != 'deleted') END,
             (SELECT MIN(d.PROJECT_FK) FROM main.PROJECT d
               WHERE d.NAME = s.NAME COLLATE NOCASE
                 AND d.STATUS != 'deleted'
                 AND d.IS_READING_LIST = s.IS_READING_LIST)
           ) AS dst_id
    FROM src.PROJECT s WHERE s.STATUS != 'deleted') WHERE dst_id IS NOT NULL;
