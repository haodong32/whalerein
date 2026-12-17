-- Persist the managed enrollment generation captured with each durable
-- request's grant stamp so re-forwarding after a restart keeps the exact
-- authority metadata admitted at submission.
--
-- Nullable on purpose: rows admitted under earlier migrations remain valid
-- legacy rows and scan as enrollment generation zero.
ALTER TABLE requests ADD COLUMN enrollment_generation INTEGER;
