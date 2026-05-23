# DESIGN

Invoice & Payment Service. Sections numbered per the spec.

---

## 1. Data Model

Seven tables. Tenant root is `businesses`; everything scopes through it.

### Relationships

```mermaid
erDiagram
    businesses ||--o{ api_keys : has
    businesses ||--o{ customers : has
    businesses ||--o{ invoices : has
    businesses ||--o{ webhook_endpoints : has
    customers  ||--o{ invoices : owes
    invoices   ||--o{ payment_attempts : has
    webhook_endpoints ||--o{ webhook_deliveries : has
```

Column schemas live in `api/migrations/`. PKs are `uuid` with `gen_random_uuid()` defaults; tenant scoping via `business_id`.

### Table notes

- **api_keys** — separate table; rotation/revocation first-class. SHA-256 `key_hash` + 8-char `key_prefix`; plaintext never persisted.
- **invoices** — `total_cents` is `bigint` (no floats in money path). `line_items` JSONB (never queried per-line). `state` as `text + CHECK`, not PG enum.
- **payment_attempts** — one row per try, idempotency inline (`idempotency_key`, `request_hash`, `response_snapshot`). `business_id` denormalized for uniqueness; `card_token` stored so reconciler replays faithfully.
- **webhook_endpoints / webhook_deliveries** — split so delivery state is per-event.

### Constraints & indexes

`UNIQUE (business_id, idempotency_key)` on `payment_attempts` — tenant-scoped idempotency. `request_hash = sha256(canonical(body))`; behaviour in §3(d). `response_snapshot` is the first response, written only on terminal status. Indexes: `invoices(business_id, state)`, `api_keys(key_hash)`, `payment_attempts(status, created_at)`, `webhook_deliveries(status, next_attempt_at)`.

Not modeled: separate `line_items` table, separate idempotency table, soft deletes, audit log (§7).

### At 100× scale

`line_items` becomes a real table; `webhook_deliveries` moves to a queue (SQS / Redis Streams); `api_keys` gets a short-TTL cache; `payment_attempts` partitioned by `created_at`.

---

## 2. Invoice State Machine

### States

- **open** — payable, no payment in flight.
- **processing** — payment in flight to PSP.
- **paid** — terminal.

### Diagram

```mermaid
stateDiagram-v2
    [*] --> open : POST /invoices
    open --> processing : POST /invoices/{id}/pay
    processing --> paid : PSP success
    processing --> open : PSP definitive failure
    paid --> [*]
```

### Transitions

| From → To | Trigger | Reversible? |
|---|---|---|
| `[*] → open` | `POST /invoices` | birth |
| `open → processing` | `POST /pay` | yes (via failure) |
| `processing → paid` | PSP `succeeded` | no (terminal) |
| `processing → open` | PSP definitive failure | yes (retry possible) |

Invalid transitions are rejected at the API: `POST /pay` on `processing` or `paid` returns 409 with `current_state` (and `attempt_id` if applicable). Detail in §3(a)/(e).

### Sync timeout & reconciler

PSP call has a ~5 s timeout. Definitive answer in time → resolve synchronously. No answer → invoice stays `processing`, API returns `202`, an in-process reconciler replays every 10 s with the same `Idempotency-Key`. **We never flip `processing → open` on timeout/network error** — the PSP may have charged the card. Only definitive PSP outcomes exit `processing`.

### PSP extension

The mock-PSP spec doesn't mention idempotency; we require it. The reconciler depends on the PSP returning the original result on replay. While in-flight → `409 + Retry-After`. Replay and retry are the same `POST /charge`.

PSP's `Idempotency-Key` is **`payment_attempt.id`**, not the client's header. Ours is tenant-scoped (`UNIQUE business_id, idempotency_key`); the PSP's keyspace is global (we look like one merchant to it). Forwarding the client key verbatim would let two tenants reusing `"foo"` collide — the second would get the first's cached charge. `attempt_id` decouples the keyspaces while preserving replay safety.

---

## 3. Payment Correctness & Failure Modes

### Concurrency mechanism

**Status-conditional UPDATE.** Every state transition is:

```sql
UPDATE invoices SET state = $next, updated_at = now()
WHERE id = $id AND state = $expected_prev
RETURNING ...
```

Postgres serializes the row update — exactly one of N racing transactions affects the row, the rest see 0 rows and return 409. The state machine itself is the lock.

Passed on `SELECT … FOR UPDATE` (holds row through 5s PSP call), advisory locks (crash orphans), version columns (equivalent semantics, more bookkeeping), `SERIALIZABLE` (retries for single-row contention).

The same pattern guards the attempt row (`WHERE status='pending'`) so sync path and reconciler can't both apply a terminal update.

### (a) Concurrent `POST /pay` on the same invoice

**Different keys**: gating UPDATE serializes — one wins, the loser sees 0 rows and returns `409 { current_state: "processing" }` *before* any `payment_attempt` is inserted. UPDATE precedes INSERT, so losers leave no garbage.

**Same key**: `UNIQUE (business_id, idempotency_key)` permits one attempt; the second request's idempotency lookup sees the pending row → `409` with the existing `attempt_id`.

### (b) PSP times out (`tok_timeout`, 30 s)

reqwest times out at 5 s. Attempt stays `pending`, invoice stays `processing`, response is `202 { attempt_id, invoice_state: "processing" }`. Caller learns the outcome via `GET /invoices/{id}` or the webhook. The reconciler replays with the same `Idempotency-Key`.

### (c) PSP succeeded but our service crashed

Pre-crash: attempt `pending`, invoice `processing`, PSP holds the `succeeded` response. Post-restart: reconciler replays; PSP returns the cached response — **it does not re-charge**. We settle as if first time (attempt + invoice + webhook in one tx). **No double-charge** — PSP is source of truth for whether money moved.

### (d) Idempotency key reused with a different body

`request_hash = sha256(canonical(body))` includes the invoice_id, so reusing a key across invoices counts as different. On a key hit: same hash + terminal → return stored `response_snapshot`; same hash + pending → `409` with `attempt_id`; different hash → **`422 Unprocessable Entity`**.

`422` (not `409`) because the request is syntactically valid but semantically incompatible — a caller bug, not a transient conflict.

### (e) `POST /pay` on a `paid` invoice

Gating UPDATE matches 0 rows. Response: `409 { current_state: "paid" }`. No `payment_attempt` is created — UPDATE precedes INSERT. Same shape for `processing` (with `current_state: "processing"`).

---

## 4. Webhook Design

### Events

`invoice.created`, `invoice.paid`, `invoice.payment_failed`. Each event fans out to every registered endpoint for the business — one `webhook_deliveries` row per (event, endpoint).

### Decoupling

Handlers `INSERT INTO webhook_deliveries` in the same transaction as the state change; a background worker drains. Commit ⇒ delivery guaranteed-eventually, rollback ⇒ no ghost notification — receiver latency/downtime stays out of our API path.

### Signing

HMAC-SHA256 with the endpoint's `signing_secret`. The secret is generated server-side and disclosed exactly once on endpoint creation. Headers `Webhook-Timestamp`, `Webhook-Signature: hex(HMAC_SHA256(secret, "{ts}.{raw_body}"))`, `Webhook-Event-Id`. Receivers reject if `|now - ts| > 5 min` (replay protection); `Webhook-Event-Id` (the `webhook_deliveries.id`) lets them dedupe — at-least-once delivery means some events arrive twice.

### Retry policy

Exponential backoff with full jitter; max 8 attempts over ~24 h; 10 s per-attempt timeout. 2xx → `succeeded`. Non-2xx / connection error / timeout → bump `attempts`, schedule `next_attempt_at`, stay `pending`. After 8 attempts → `failed_permanently`, WARN log. **No paging** — the invoice state is the source of truth, and the business reconciles via the API.

Worker shape: in-process tokio task, same pattern as the reconciler.

---

## 5. API Key Model

**Format & storage.** 32 bytes from `OsRng` (256 bits), base62-encoded. Store `key_hash` (SHA-256, unique), `key_prefix` (first 8 chars, display only), `revoked_at`. Plaintext returned **once**, never logged. Transmitted as `Authorization: Bearer <key>`.

**Rotation.** Additive — `POST /api-keys` mints a new key; old and new both authenticate until `POST /api-keys/{old_id}/revoke`. Two-step is the only zero-downtime path.

**Revocation.** Sets `revoked_at = COALESCE(revoked_at, now())` — idempotent. POST-with-action (not DELETE) so the row stays for audit. Scoped by `business_id`; cross-tenant revoke returns `404`.

**Blast radius if leaked.** Scoped to one business — read data, create bogus invoices (no money moves). Worst case: **registering an attacker-controlled webhook endpoint** — future `invoice.paid` events would leak customer emails, amounts, timing. Strongest case for the audit log in §7: a revoked key's owner must enumerate what was added.

---

## 6. What We Cut and Why

- **Invoice states `draft`, `void`, `uncollectible`.** Create is atomic with line items. No cancellation lifecycle, no bad-debt write-off — businesses ignore unwanted invoices.
- **Refunds and partial payments.** Non-goals. Would add a `refund_attempts` table and new states (`refunded`, `partially_paid`).
- **Dunning / auto-retry of failed payments.** A `failed` attempt returns the invoice to `open`; the business decides when to retry. Auto-retry needs scheduling, cadence, dunning rules — a feature, not a bug fix.
- **Per-event webhook subscriptions, endpoint listing/deletion.** All endpoints receive all event types — cleaner than a `(endpoint, event_type)` table for v1.
- **Test-mode / scoped API keys, IP allowlists, key expiry.** Production-grade affordances; not load-bearing for the assignment.

---

## 7. Production Readiness Gap

If this shipped tomorrow, the top three things missing:

1. **Audit log / `events` table.** Every state change — invoice transitions, key mints + revocations, webhook endpoint registrations — needs an immutable record with `business_id`, `actor` (key id), `before`/`after`, timestamp. Without it, a business that revokes a leaked key can't enumerate what the attacker added. §5 hinges on this.
2. **Observability.** `tracing` logs exist; dashboards don't. Need `/pay` p99 + error rate, `payment_attempts` pending-age, `webhook_deliveries` failed-permanently rate, reconciler tick duration — plus alerts on attempts pending > 10 min and webhook backlog growth. Today's only feedback channel is WARN logs.
3. **Rate limiting.** Nothing throttles `/pay` per business or IP. A leaked key can hammer the PSP; a misbehaving client can saturate the reconciler. Per-business token bucket on `/pay` plus IP gate on `POST /businesses` is the minimum.
