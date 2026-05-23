# Invoice & Payment Service

Backend take-home for Dodo Payments. A minimal billing surface — businesses
create invoices for their customers, customers pay, the business hears about
state changes via signed webhooks.

The interesting work is in **`DESIGN.md`** (the primary deliverable);
this README covers how to run it.

## Demo Video
https://www.loom.com/share/87c57ff8444542e68c8cdf05449cbe6e

## What's in the box

Two binaries in one Cargo workspace:

| Crate | Role | Port |
|---|---|---|
| `api` | The Invoice & Payment Service. Axum + sqlx + PostgreSQL. | `3000` |
| `mock-psp` | Mock Payment Service Provider. Token-driven outcomes per the spec. | `4000` (internal only by default) |

Both run as a single `docker compose up` alongside a Postgres 16 container.

## Quick start

```bash
docker compose up --build      # api + mock-psp + postgres
# api is now listening on http://localhost:3000
```

Migrations apply on api startup via `sqlx::migrate!` — no manual step.

Health check:

```bash
curl -s http://localhost:3000/health
# {"db":"ok","status":"ok"}
```

## End-to-end walkthrough (4 curls)

The full happy path: create a business, create a customer, create an invoice,
pay it. We also show one failure case.

### 1. Bootstrap a business (gets a plaintext API key, shown once)

```bash
KEY=$(curl -s -X POST http://localhost:3000/businesses \
  -H 'content-type: application/json' \
  -d '{"name": "Acme Corp"}' \
  | python3 -c "import sys, json; print(json.load(sys.stdin)['api_key']['key'])")
echo "key: $KEY"
```

### 2. Create a customer

```bash
CID=$(curl -s -X POST http://localhost:3000/customers \
  -H "Authorization: Bearer $KEY" \
  -H 'content-type: application/json' \
  -d '{"name": "Jane Doe", "email": "jane@example.com"}' \
  | python3 -c "import sys, json; print(json.load(sys.stdin)['id'])")
echo "customer: $CID"
```

### 3. Create an invoice (server computes `total_cents`)

```bash
IID=$(curl -s -X POST http://localhost:3000/invoices \
  -H "Authorization: Bearer $KEY" \
  -H 'content-type: application/json' \
  -d "{
    \"customer_id\": \"$CID\",
    \"line_items\": [
      {\"description\": \"widget\",   \"quantity\": 2, \"unit_amount_cents\": 1500},
      {\"description\": \"setup fee\",\"quantity\": 1, \"unit_amount_cents\": 750}
    ],
    \"due_date\": \"2026-06-15\"
  }" | python3 -c "import sys, json; print(json.load(sys.stdin)['id'])")
echo "invoice: $IID  (total = 3750 cents, computed server-side)"
```

### 4a. Pay it — success (`tok_success`)

```bash
curl -s -X POST "http://localhost:3000/invoices/$IID/pay" \
  -H "Authorization: Bearer $KEY" \
  -H 'idempotency-key: example-1' \
  -H 'content-type: application/json' \
  -d '{"card_token": "tok_success"}' | python3 -m json.tool
# { "attempt": { ..., "status": "succeeded", "psp_ref": "..." },
#   "invoice_state": "paid" }
```

### 4b. Pay it — failure (`tok_card_declined`)

Create a fresh invoice (the previous one is now `paid`) and try a declined card:

```bash
IID2=$(curl -s -X POST http://localhost:3000/invoices \
  -H "Authorization: Bearer $KEY" \
  -H 'content-type: application/json' \
  -d "{\"customer_id\":\"$CID\",\"line_items\":[{\"description\":\"x\",\"quantity\":1,\"unit_amount_cents\":500}],\"due_date\":\"2026-06-15\"}" \
  | python3 -c "import sys, json; print(json.load(sys.stdin)['id'])")

curl -s -X POST "http://localhost:3000/invoices/$IID2/pay" \
  -H "Authorization: Bearer $KEY" \
  -H 'idempotency-key: example-2' \
  -H 'content-type: application/json' \
  -d '{"card_token": "tok_card_declined"}' | python3 -m json.tool
# { "attempt": { ..., "status": "failed", "failure_code": "card_declined" },
#   "invoice_state": "open" }   # ← invoice rolled back to open, retry allowed
```

### 5. Read back an invoice

`GET /invoices/{id}` returns the full record — useful for confirming a
terminal state after a `202` (when the reconciler is still settling).

```bash
curl -s "http://localhost:3000/invoices/$IID" \
  -H "Authorization: Bearer $KEY" | python3 -m json.tool
```

List variants:

```bash
# All invoices for this business
curl -s "http://localhost:3000/invoices" \
  -H "Authorization: Bearer $KEY" | python3 -m json.tool


See **`API.md`** for the full endpoint reference and supported `card_token`
values (`tok_success`, `tok_insufficient_funds`, `tok_card_declined`,
`tok_timeout`, `tok_network_error`).

## Tests

```bash
# Postgres must be reachable on localhost:5433 (docker compose exposes it there).
DATABASE_URL=postgres://dodo:dodo@localhost:5433/dodo cargo test --workspace
```

Four tests in `api/` cover the three assignment-mandated cases (each gets an
isolated DB via `sqlx::test`) plus 9 in `mock-psp/`.

| Test | File |
|---|---|
| Concurrent `/pay` → at most one succeeds, no double charge | `api/src/tests.rs::concurrent_pays_at_most_one_succeeds_no_double_charge` |
| Same idempotency key returns cached response, no second PSP call | `api/src/tests.rs::same_idempotency_key_returns_cached_response_no_second_psp_call` |
| `tok_timeout` / `tok_network_error` leaves invoice not stuck | `api/src/tests.rs::psp_{timeout,network_error}_leaves_invoice_in_processing_not_paid` |

## Project layout

```
api/                        # Invoice service binary
  migrations/               # sqlx migrations (embedded at compile time)
  src/
    main.rs                 # bootstrap + router
    auth.rs                 # API key gen/hash + Bearer middleware
    error.rs                # ApiError → consistent JSON envelope
    handlers.rs             # all HTTP handlers + settle_terminal
    psp.rs                  # PSP HTTP client (5s timeout)
    reconciler.rs           # background task that retries stuck attempts
    webhook_worker.rs       # HMAC-signed delivery with exponential backoff
    tests.rs                # integration tests (FakePsp, FakeReceiver)
mock-psp/                   # Mock PSP binary
docker-compose.yml          # api + mock-psp + postgres, no manual steps
DESIGN.md                   # Primary deliverable — read this first
API.md                      # HTTP API reference
AI_USAGE.md                 # How AI tools were used (required deliverable)
```

## Architecture in 60 seconds

```
client ──► api (3000) ──► postgres (5433 host / 5432 internal)
                │
                ├──► mock-psp (4000, internal)
                │
                ├──► reconciler   (in-process, 10s tick) ─┐
                └──► webhook_worker (in-process, 5s tick) │
                                                          │
                                                          ▼
                                                external receiver
                                                (HMAC-verified)
```

- The sync `/pay` path has a tight 5s PSP timeout; on no answer it returns
  `202 Accepted` and the in-process reconciler replays the PSP call later
  using the same `Idempotency-Key`.
- Webhook delivery is decoupled from the request path: the payment handler
  inserts a `webhook_deliveries` row in the *same transaction* as the state
  change, and the webhook worker drains the table with exponential-backoff
  retries.
- Concurrency primitive throughout is status-conditional UPDATE — see
  `DESIGN.md` §3.

## Environment variables

| Var | Required by | Default | Notes |
|---|---|---|---|
| `DATABASE_URL` | `api` | (must be set) | `postgres://dodo:dodo@postgres:5432/dodo` in compose |
| `PSP_URL` | `api` | (must be set) | `http://mock-psp:4000` in compose |
| `PORT` | both | `3000` (api), `4000` (mock-psp) | |
| `RUST_LOG` | both | `info` for crate, `warn` for sqlx | Standard `tracing_subscriber` filter |

## Disclosure

This service depends on one **extension to the assignment's mock-PSP spec**:
the PSP must honor `Idempotency-Key` headers and replay the cached response
on retry with the same key. This is what makes the reconciler safe — without
it the reconciler could double-charge. See `DESIGN.md` §2 ("PSP extension")
for the reasoning, and `mock-psp/src/main.rs` for the implementation.
