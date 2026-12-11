-- The users table. The service applies the files of this directory at
-- startup, in order, and remembers which it applied (so does `giong db
-- migrate`). Add changes as new files (`giong db new add_column` writes
-- 0002_add_column.sql), never by editing an applied one.
CREATE TABLE IF NOT EXISTS users (
    id bigserial PRIMARY KEY,
    name text NOT NULL,
    email text NOT NULL UNIQUE,
    created_at timestamptz NOT NULL DEFAULT now()
);
