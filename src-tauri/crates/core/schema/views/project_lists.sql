DROP VIEW IF EXISTS project_lists;

-- A project's tags by label, and its active papers in the order they were
-- added, each as a JSON array; and how many papers those are.
CREATE VIEW project_lists AS
SELECT
    p.PROJECT_FK AS project_fk,
    (
        SELECT json_group_array(t.TAG ORDER BY t.TAG)
        FROM PROJECT_TO_TAG ptt
        JOIN TAG t ON t.TAG_FK = ptt.TAG_FK
        WHERE ptt.PROJECT_FK = p.PROJECT_FK AND t.TAG IS NOT NULL
    ) AS tags,
    (
        SELECT json_group_array(r.SOURCE_ID ORDER BY ptp.PROJECT_TO_PAPER_FK)
        FROM PROJECT_TO_PAPER ptp
        JOIN PAPER_ROOTS r ON r.SOURCE_FK = ptp.SOURCE_FK
        WHERE ptp.PROJECT_FK = p.PROJECT_FK AND r.STATUS = 'active'
    ) AS source_ids,
    (
        SELECT json_group_array(r.SOURCE_FK ORDER BY ptp.PROJECT_TO_PAPER_FK)
        FROM PROJECT_TO_PAPER ptp
        JOIN PAPER_ROOTS r ON r.SOURCE_FK = ptp.SOURCE_FK
        WHERE ptp.PROJECT_FK = p.PROJECT_FK AND r.STATUS = 'active'
    ) AS source_fks,
    (
        SELECT COUNT(*)
        FROM PROJECT_TO_PAPER ptp
        JOIN PAPER_ROOTS r ON r.SOURCE_FK = ptp.SOURCE_FK
        WHERE ptp.PROJECT_FK = p.PROJECT_FK AND r.STATUS = 'active'
    ) AS paper_count
FROM PROJECT p;
