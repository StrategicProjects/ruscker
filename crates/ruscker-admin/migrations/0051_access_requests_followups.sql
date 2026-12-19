-- Follow-ups of the self-service flows (#1137).
--
-- Requests are looked up by account: the "one open request per account"
-- check, the Editor's view of the queue, and the closing of an account's
-- requests when it is deleted.
CREATE INDEX IF NOT EXISTS idx_access_requests_user_id
    ON access_requests(user_id);

-- The queue is paged newest first inside "pending" / "reviewed", and old
-- reviewed requests are purged by their review date.
CREATE INDEX IF NOT EXISTS idx_access_requests_reviewed_at
    ON access_requests(reviewed_at);
