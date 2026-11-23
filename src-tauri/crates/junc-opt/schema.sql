-- The database schema. The Select and Insert derives read this file while
-- compiling, and the tests load it into SQLite.

CREATE TABLE users (
    id    INTEGER PRIMARY KEY,
    name  TEXT    NOT NULL,
    age   INTEGER NOT NULL,
    email TEXT    NOT NULL
);
CREATE TABLE roles (
    id   INTEGER PRIMARY KEY,
    name TEXT    NOT NULL UNIQUE
);
CREATE TABLE user_roles (
    user_id INTEGER NOT NULL REFERENCES users(id),
    role_id INTEGER NOT NULL REFERENCES roles(id),
    PRIMARY KEY (user_id, role_id)
);
CREATE TABLE column_visibility (
    table_name  TEXT NOT NULL,
    column_name TEXT NOT NULL,
    visibility  TEXT NOT NULL CHECK (visibility IN ('public', 'private')),
    PRIMARY KEY (table_name, column_name)
);

-- Which columns anyone may see. A column with no row here is private.
INSERT INTO column_visibility (table_name, column_name, visibility) VALUES
    ('users', 'id',    'public'),
    ('users', 'name',  'public'),
    ('users', 'email', 'private'),
    ('roles', 'name',  'public');
