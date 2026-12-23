-- Let the cleanup find old rows without reading the whole tables.
CREATE INDEX outbox_delivered ON outbox (delivered_at) WHERE status = 'delivered';
CREATE INDEX outbox_failed ON outbox (next_attempt_at) WHERE status = 'failed';
CREATE INDEX store_events_received ON store_events (received_at);
