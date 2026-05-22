-- payment_attempts.card_token: the reconciler replays the original PSP call
-- with the same Idempotency-Key. The mock PSP keys its cache on the header
-- alone, so token content doesn't change the outcome on replay — but storing
-- it lets us send a faithful body rather than a placeholder.

ALTER TABLE payment_attempts
    ADD COLUMN card_token text NOT NULL DEFAULT '';
