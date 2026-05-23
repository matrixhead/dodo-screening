# AI_USAGE

## Tools used

- **Claude Code (Opus 4.7)** — primary collaborator throughout. Drove the
  implementation from skeleton → migrations → mock PSP → auth → customers /
  invoices → `/pay` handler → reconciler → webhook worker, with me reviewing
  and steering at each step. Also drafted DESIGN.md §3, §6, §7 from the
  scaffolding I had pre-written in §1, §2, §4, §5.
- **Claude (claude.ai) — design partner for DESIGN.md. Worked through the state machine, data model, concurrency options, failure modes (a–e in §3), and webhook delivery pattern. I drove cuts and structure; Claude drafted prose I then trimmed.
## What I authored before Claude joined the loop

This isn't strictly part of "AI usage," but it frames the rest of the document.

- **DESIGN.md §1, §2, §4, §5.** Drafted by me prior to any code. The data
  model, the three-state machine (`open` / `processing` / `paid` — and the
  deliberate decision *not* to model `draft` / `void` / `uncollectible`), the
  webhook signing scheme, and the API key model were committed in writing
  before I asked Claude to start implementing. Claude executed against this
  design; it did not invent it.

## Two decisions I made against / independent of AI suggestions

1. **Three-state machine.** Claude's initial sketch had the full Stripe-style
   lifecycle (`draft` / `open` / `paid` / `void` / `uncollectible`). I cut
   `draft`, `void`, and `uncollectible` — the spec doesn't ask for the
   endpoints or the lifecycle they imply. Modeling them would have been
   modeling Stripe, not this spec. See DESIGN.md §6.

2. **Simpler schema than the AI wanted.** Claude's default tendency was to
   normalise everything — a separate `line_items` table, a dedicated
   `idempotency_keys` table, an `events` audit log. I kept all three folded
   in: line items as JSONB on `invoices` (never queried per-line),
   idempotency inline on `payment_attempts` (one endpoint needs it), and the
   audit log deferred to §7. Each cut removes a table + a join for zero
   functional loss at this scope. The doc spells out what we'd revisit at
   100× scale — but normalising upfront would have been complexity I'd then
   have to defend in the design doc.


