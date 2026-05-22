-- Initial schema for Invoice & Payment Service.
-- Shape and rationale: see DESIGN.md §1.
-- Postgres 16: gen_random_uuid() is built-in, no pgcrypto extension needed.

-- businesses: tenant root. Everything else scopes through business_id.
CREATE TABLE businesses (
    id          uuid PRIMARY KEY DEFAULT gen_random_uuid(),
    name        text        NOT NULL,
    created_at  timestamptz NOT NULL DEFAULT now()
);

-- api_keys: separate table so rotation and revocation are first-class.
-- key_hash is SHA-256 of the plaintext key; plaintext is never stored.
-- key_prefix is the first 8 chars, for display only.
CREATE TABLE api_keys (
    id           uuid        PRIMARY KEY DEFAULT gen_random_uuid(),
    business_id  uuid        NOT NULL REFERENCES businesses(id),
    key_hash     text        NOT NULL UNIQUE,
    key_prefix   text        NOT NULL,
    created_at   timestamptz NOT NULL DEFAULT now(),
    revoked_at   timestamptz
);

CREATE TABLE customers (
    id           uuid        PRIMARY KEY DEFAULT gen_random_uuid(),
    business_id  uuid        NOT NULL REFERENCES businesses(id),
    name         text        NOT NULL,
    email        text        NOT NULL,
    created_at   timestamptz NOT NULL DEFAULT now()
);

-- invoices: total_cents is bigint, never float. Line items live as JSONB
-- since we never query individual lines (see DESIGN.md §1).
CREATE TABLE invoices (
    id           uuid        PRIMARY KEY DEFAULT gen_random_uuid(),
    business_id  uuid        NOT NULL REFERENCES businesses(id),
    customer_id  uuid        NOT NULL REFERENCES customers(id),
    state        text        NOT NULL CHECK (state IN ('open','processing','paid')),
    total_cents  bigint      NOT NULL CHECK (total_cents >= 0),
    line_items   jsonb       NOT NULL,
    due_date     date        NOT NULL,
    created_at   timestamptz NOT NULL DEFAULT now(),
    updated_at   timestamptz NOT NULL DEFAULT now()
);

CREATE INDEX invoices_business_state_idx ON invoices (business_id, state);

-- payment_attempts: one row per try.
-- (business_id, idempotency_key) UNIQUE scopes idempotency to the tenant
-- and provides the lookup index for idempotent replays.
-- response_snapshot is populated only when the attempt reaches a terminal
-- status; it's what we return on a same-key/same-hash replay.
CREATE TABLE payment_attempts (
    id                 uuid        PRIMARY KEY DEFAULT gen_random_uuid(),
    invoice_id         uuid        NOT NULL REFERENCES invoices(id),
    business_id        uuid        NOT NULL REFERENCES businesses(id),
    idempotency_key    text        NOT NULL,
    request_hash       text        NOT NULL,
    response_snapshot  jsonb,
    status             text        NOT NULL CHECK (status IN ('pending','succeeded','failed')),
    psp_ref            text,
    failure_code       text,
    created_at         timestamptz NOT NULL DEFAULT now(),
    completed_at       timestamptz,
    UNIQUE (business_id, idempotency_key)
);

-- Sweeper index: reconciler scans for pending attempts past the timeout floor.
CREATE INDEX payment_attempts_status_created_idx
    ON payment_attempts (status, created_at);

CREATE TABLE webhook_endpoints (
    id              uuid        PRIMARY KEY DEFAULT gen_random_uuid(),
    business_id     uuid        NOT NULL REFERENCES businesses(id),
    url             text        NOT NULL,
    signing_secret  text        NOT NULL,
    created_at      timestamptz NOT NULL DEFAULT now()
);

-- webhook_deliveries: one row per (event, endpoint). The worker polls
-- WHERE status='pending' AND next_attempt_at <= now().
CREATE TABLE webhook_deliveries (
    id               uuid        PRIMARY KEY DEFAULT gen_random_uuid(),
    endpoint_id      uuid        NOT NULL REFERENCES webhook_endpoints(id),
    event_type       text        NOT NULL,
    payload          jsonb       NOT NULL,
    status           text        NOT NULL DEFAULT 'pending'
                                 CHECK (status IN ('pending','succeeded','failed_permanently')),
    attempts         int         NOT NULL DEFAULT 0,
    next_attempt_at  timestamptz NOT NULL DEFAULT now(),
    created_at       timestamptz NOT NULL DEFAULT now()
);

CREATE INDEX webhook_deliveries_status_next_idx
    ON webhook_deliveries (status, next_attempt_at);
