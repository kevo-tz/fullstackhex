-- Each of these costs time on every write and serves no query:
-- users.email already has an index through its UNIQUE constraint,
-- idx_notes_user_created starts with user_id, and no query reads notes of all
-- users by date.
DROP INDEX IF EXISTS idx_users_email;
DROP INDEX IF EXISTS idx_notes_user_id;
DROP INDEX IF EXISTS idx_notes_created_at;
