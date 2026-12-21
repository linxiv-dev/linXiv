ATTACH ':memory:' AS other;
CREATE TABLE other.ITEMS AS SELECT * FROM ITEMS WHERE false;
CREATE TEMP TABLE owner_map AS SELECT id AS theirs, id AS ours FROM owners WHERE false;
