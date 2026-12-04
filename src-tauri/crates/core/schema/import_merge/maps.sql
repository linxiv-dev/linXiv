-- Ids in src to ids here, filled by import_merge once the rows they point at are in.
CREATE TABLE map.root_map (src_fk INTEGER, dst_fk INTEGER);
CREATE TABLE map.author_map (src_id INTEGER, dst_id INTEGER);
CREATE TABLE map.tag_map (src_id INTEGER, dst_id INTEGER);
CREATE TABLE map.project_map (src_id INTEGER, dst_id INTEGER);
CREATE TABLE map.paper_map (src_id INTEGER, dst_id INTEGER);
CREATE INDEX map.idx_paper_map_src_id ON paper_map (src_id);
