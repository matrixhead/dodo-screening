# HTTP API Reference

All endpoints are JSON over HTTP. Base URL: `http://localhost:3000` (in
`docker compose`).

## Authentication

All endpoints except `POST /businesses` and `GET /health` require a Bearer
token tied to a business:

```
Authorization: Bearer <plaintext_api_key>
```

The plaintext key is shown exactly once — on the response that mints it
(`POST /businesses` or `POST /api-keys`). Never log it. Lose it → mint a new
one and revoke the old one.

## Consistent error envelope

Every error response (`4xx` or `5xx`) is shaped:

```json
{
  "error": {
    "code": "bad_request",
    "message": "human-readable reason"
  }
}
```

`code` values: `bad_request`, `unauthorized`, `not_found`,
`unprocessable_entity`, `conflict`, `in_flight`, `internal_error`.

Some responses add extra fields to the `error` object — e.g. `current_state`
when an invoice rejects `/pay`, `attempt_id` when an idempotent retry is
already in flight.

---

## `GET /health`

Liveness + DB connectivity check. No auth.

`200 OK`
```json
{ "status": "ok", "db": "ok" }
```

`503 Service Unavailable` if the DB is unreachable.

---

## Businesses

### `POST /businesses`

Bootstrap a new tenant. Unauthenticated by design (see DESIGN.md §7 for the
production gap — admin/signup flow).

Request:
```json
{ "name": "Acme Corp" }
```

`201 Created`:
```json
{
  "business": {
    "id": "uuid",
    "name": "Acme Corp",
    "created_at": "2026-05-22T20:00:00Z"
  },
  "api_key": {
    "id": "uuid",
    "key": "<44-char plaintext, shown ONCE>",
    "key_prefix": "<first 8 chars>",
    "created_at": "2026-05-22T20:00:00Z"
  }
}
```

Errors: `400 bad_request` if `name` is empty/whitespace.

---

## API keys

### `POST /api-keys`

Mint a new key for the authenticated business. Old keys keep working until
explicitly revoked — additive rotation, not in-place. Auth required.

Request: empty / `{}`.

`201 Created`:
```json
{
  "id": "uuid",
  "key": "<44-char plaintext, shown ONCE>",
  "key_prefix": "<first 8 chars>",
  "created_at": "..."
}
```

### `POST /api-keys/{id}/revoke`

Idempotent revoke. `revoked_at` is set to `now()` on first call, preserved on
subsequent calls.

`200 OK`:
```json
{ "id": "uuid", "revoked_at": "2026-05-22T20:00:00Z" }
```

Errors:
- `404 not_found` — id doesn't exist, or it belongs to a different business
  (we don't leak existence across tenants).

---

## Customers

### `POST /customers`

Auth required. Scoped to the authenticated business.

Request:
```json
{ "name": "Jane Doe", "email": "jane@example.com" }
```

`201 Created`:
```json
{ "id": "uuid", "name": "Jane Doe", "email": "jane@example.com", "created_at": "..." }
```

Errors: `400 bad_request` if `name` or `email` is empty.

### `GET /customers/{id}`

`200 OK` with the same shape. `404 not_found` if id missing or cross-tenant.

### `GET /customers`

`200 OK`:
```json
{ "data": [ { "id": "...", "name": "...", "email": "...", "created_at": "..." } ] }
```

Ordered by `created_at DESC`. Scoped to the calling business.

---

## Invoices

### `POST /invoices`

Auth required. **Server computes `total_cents` from line items.** Any
client-supplied total is ignored.

Request:
```json
{
  "customer_id": "uuid",
  "line_items": [
    { "description": "widget",    "quantity": 2, "unit_amount_cents": 1500 },
    { "description": "setup fee", "quantity": 1, "unit_amount_cents": 750 }
  ],
  "due_date": "2026-06-15"
}
```

Validation:
- `customer_id` must belong to the authenticated business (else `400`,
  message "customer_id does not exist" — same shape as missing id, tenant
  isolation).
- `line_items` non-empty.
- Each item: `description` non-empty, `quantity >= 1`, `unit_amount_cents >= 0`.
- The product `quantity × unit_amount_cents` and the running total must fit
  in `i64` — overflow returns `400`.

`201 Created`:
```json
{
  "id": "uuid",
  "customer_id": "uuid",
  "state": "open",
  "total_cents": 3750,
  "line_items": [ { "description": "...", "quantity": 2, "unit_amount_cents": 1500 } ],
  "due_date": "2026-06-15",
  "created_at": "...",
  "updated_at": "..."
}
```

### `GET /invoices/{id}`

`200 OK` with the same shape. `404 not_found` if missing or cross-tenant.

### `GET /invoices?state={open|processing|paid}`

`?state=...` is optional. With it, results are filtered to that state; without,
all the business's invoices are returned.

`200 OK`:
```json
{ "data": [ ...invoices... ] }
```

Errors: `400 bad_request` if `state` is anything other than `open`,
`processing`, or `paid`.

---

## Payments

### `POST /invoices/{id}/pay`

Charge the invoice via the PSP. Auth required.

**Required header**: `Idempotency-Key: <string>` (any non-empty string the
caller controls). Missing/empty → `400`.

Request:
```json
{ "card_token": "tok_success" }
```

Supported card tokens (handled by the mock PSP):

| Token | PSP outcome |
|---|---|
| `tok_success` | 200 succeeded after ~100ms |
| `tok_insufficient_funds` | 200 failed, `code: "insufficient_funds"` |
| `tok_card_declined` | 200 failed, `code: "card_declined"` |
| `tok_timeout` | sleeps 30s then succeeds — sync handler times out at 5s |
| `tok_network_error` | returns 500 immediately |

### Response shapes

**`200 OK`** — terminal outcome (success or failure):
```json
{
  "attempt": {
    "id": "uuid",
    "invoice_id": "uuid",
    "status": "succeeded",          // or "failed"
    "psp_ref": "...",                // null on failure
    "failure_code": null,            // e.g. "card_declined" on failure
    "created_at": "...",
    "completed_at": "..."
  },
  "invoice_state": "paid"            // or "open" on failure (retry allowed)
}
```

**`202 Accepted`** — non-terminal (PSP timed out / errored / responded `409`):
```json
{
  "attempt": { "id": "uuid", "status": "pending", ... },
  "invoice_state": "processing",
  "message": "payment in flight; the reconciler will settle and a webhook will fire"
}
```

The caller can poll `GET /invoices/{id}` to watch for the eventual transition,
or subscribe to the `invoice.paid` / `invoice.payment_failed` webhook.

### Idempotent replay

A repeat call with the same `Idempotency-Key` returns:
- **Same body, attempt terminal** → byte-identical replay of the original
  `200` response. No second PSP call.
- **Same body, attempt still pending** → `409` with `attempt_id` so the
  caller polls instead of starting a parallel attempt.
- **Different body** → `422 Unprocessable Entity`. The request_hash includes
  the invoice_id, so reusing a key across invoices is also a 422.

### Errors

| Status | `code` | When |
|---|---|---|
| `400 Bad Request` | `bad_request` | Missing `idempotency-key`, empty `card_token` |
| `404 Not Found` | `not_found` | Invoice doesn't exist or is cross-tenant |
| `409 Conflict` | `conflict` | Invoice is `processing` or `paid` — error body has `current_state` |
| `409 Conflict` | `in_flight` | Same idempotency key, prior attempt still pending — error body has `attempt_id` |
| `422 Unprocessable Entity` | `unprocessable_entity` | Same idempotency key, different request body |

---

## Webhook endpoints

### `POST /webhook-endpoints`

Register a URL to receive signed webhook deliveries. Auth required.

Request:
```json
{ "url": "https://example.com/webhooks/dodo" }
```

`201 Created`:
```json
{
  "id": "uuid",
  "url": "...",
  "signing_secret": "<44-char plaintext, shown ONCE — used to verify HMAC>",
  "created_at": "..."
}
```

All registered endpoints for a business receive every event type
(`invoice.created`, `invoice.paid`, `invoice.payment_failed`). Per-event
subscription filtering is cut for v1 — see DESIGN.md §6.

### Delivery contract

Outbound POST to the registered URL with headers:

```
Content-Type: application/json
Webhook-Timestamp: 1716400000           # unix seconds
Webhook-Signature: <hex>                # HMAC-SHA256(secret, "{ts}.{raw_body}")
Webhook-Event-Id:  <uuid>               # webhook_deliveries.id, for dedup
```

Receivers MUST:
1. Verify `Webhook-Signature` against the raw bytes of `"{timestamp}.{body}"`
   using the shared `signing_secret`.
2. Reject deliveries where `|now - timestamp| > 5 minutes` (replay protection).
3. Dedupe on `Webhook-Event-Id` — at-least-once delivery means some events
   arrive twice.
4. Return any `2xx` to acknowledge. Non-`2xx`, connection error, or `>10s`
   silence → we retry with exponential-jittered backoff, capped at 8 attempts
   over ~24h. After 8 → `failed_permanently`, WARN log. The invoice state is
   the source of truth; the business reconciles via the API.

### Payload shape

```json
{
  "event": "invoice.paid",
  "invoice_id": "uuid",
  "attempt_id": "uuid",
  "psp_ref": "...",
  "failure_code": null
}
```

`psp_ref` is populated on `invoice.paid`; `failure_code` on
`invoice.payment_failed`. `invoice.created` events use the same envelope with
the relevant fields populated/null.
