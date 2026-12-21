CREATE VIEW owned AS
SELECT LABEL AS label, name AS owner FROM ITEMS JOIN owners ON owners.id = OWNER_ID;
