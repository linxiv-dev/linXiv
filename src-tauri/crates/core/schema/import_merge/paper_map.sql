-- Paper ids in src to ids here, once the papers are in.
CREATE TEMP TABLE paper_map AS
    SELECT s.PAPER_ID AS src_id, d.PAPER_ID AS dst_id
    FROM src.PAPER s
    JOIN main.PAPER d ON d.SOURCE_ID = s.SOURCE_ID AND d.VERSION = s.VERSION;
CREATE INDEX temp.idx_paper_map_src_id ON paper_map (src_id);
