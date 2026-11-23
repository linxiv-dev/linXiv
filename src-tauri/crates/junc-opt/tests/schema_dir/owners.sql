CREATE TABLE owners (
    id         INTEGER PRIMARY KEY,
    name       TEXT    NOT NULL,
    item_count INTEGER NOT NULL DEFAULT 0
);
