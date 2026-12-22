-- The worker claims due deliveries per endpoint, so that one endpoint cannot hold up the others.
CREATE INDEX outbox_endpoint_due ON outbox (endpoint_id, next_attempt_at) WHERE status = 'pending';
DROP INDEX outbox_due;
