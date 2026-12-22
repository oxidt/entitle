-- When the server last asked the store about a subscription whose period ended
-- without a renewal notification.
ALTER TABLE purchases ADD COLUMN checked_at timestamptz;
CREATE INDEX purchases_lapsed ON purchases (expires_at)
    WHERE kind = 'subscription' AND status NOT IN ('refunded', 'revoked');
