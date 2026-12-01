-- 0022_request_logs_indexes: indexes for filtered and ULID-ordered request-log
-- queries.
--
-- `request_logs.request_id` is already the primary key (B-tree index), so
-- monotonic ULIDs order by `request_id DESC` directly on the primary key.
-- The secondary indexes below cover the admin log viewer's filter predicates
-- (`user_id`, `status`, `error_class`, `resolved_offering_id`) paired with
-- `request_id DESC` so filtered pages and prefix lookups avoid full table
-- scans.

CREATE INDEX IF NOT EXISTS idx_request_logs_user_request_id
    ON request_logs (user_id, request_id DESC);

CREATE INDEX IF NOT EXISTS idx_request_logs_status_request_id
    ON request_logs (status, request_id DESC);

CREATE INDEX IF NOT EXISTS idx_request_logs_error_class_request_id
    ON request_logs (error_class, request_id DESC);

CREATE INDEX IF NOT EXISTS idx_request_logs_offering_request_id
    ON request_logs (resolved_offering_id, request_id DESC);
