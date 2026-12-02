-- 0025_request_logs_indexes: indexes for filtered and ULID-ordered request-log
-- queries.
--
-- `request_logs.request_id` is already the primary key (B-tree index), so
-- monotonic ULIDs order by `request_id DESC` and run prefix range scans
-- (`request_id >= ? AND request_id < ?`) directly on the primary key.
-- The secondary indexes below pair the admin log viewer's filter columns
-- (`user_id`, `status`, `error_class`, `resolved_offering_id`) with
-- `request_id DESC` for dynamic filter predicates built by `QueryBuilder`.

CREATE INDEX IF NOT EXISTS idx_request_logs_user_request_id
    ON request_logs (user_id, request_id DESC);

CREATE INDEX IF NOT EXISTS idx_request_logs_status_request_id
    ON request_logs (status, request_id DESC);

CREATE INDEX IF NOT EXISTS idx_request_logs_error_class_request_id
    ON request_logs (error_class, request_id DESC);

CREATE INDEX IF NOT EXISTS idx_request_logs_offering_request_id
    ON request_logs (resolved_offering_id, request_id DESC);
