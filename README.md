# pay-kit

Payment webhooks in, settled ledger entries out. Stripe and GoCardless
signature verification via
[`webhookkit`](https://crates.io/crates/webhookkit)'s constant-time HMAC;
settlements posted through
[`double-entry`](https://crates.io/crates/double-entry); allocations applied
via [`invoice-kit`](https://crates.io/crates/invoice-kit).

## The two halves, and why they are one crate

**Verification** is constant-time HMAC-SHA256 applied to two providers'
schemes: Stripe's timestamped `t=…,v1=…` header (replay-tolerance window,
key-rotation support) and GoCardless's plain body signature. **Settlement**
is an accounting act; bank debited, debtor credited, allocation applied to
the invoice. One crate because the seam between them is where payment fraud
actually lands: a webhook that verifies but does not reconcile is a
notification; one that reconciles without verifying is a remote posting API.

## The ordering rule

**Verify first, parse second, post last.** The signature covers the raw
bytes, so any parse-before-verify hands an attacker a parse gadget that runs
on unauthenticated input. A settlement is posted only from a *verified,
parsed* event; never from the raw body.

## Caller notes

- Stripe redelivers on failure: key your deduplication on the **event id**,
  not the payment id; the same payment id legitimately appears in
  redeliveries.
- The signature covers the body **as received**: no re-serialisation between
  the wire and this crate, or verification breaks (which is the point).
- `post_settlement` and `allocate` are deliberately separate: the posting is
  a *cash* act, the allocation a *documents* act, and a caller doing only one
  has either a paid invoice with no cash or cash with no paid invoice; the
  split makes the half-done state nameable.
- Settlements can carry a **product dimension** (`Settlement.product`, a
  validated `double_entry::ProductTag` such as `x402.digest.weekly`). When
  set, both legs are tagged and the entry memo records the
  `settled <reference>` marker, so revenue is attributable at entry level.
  `None` is fine: the revenue still posts, it just lands in the `untagged`
  bucket of the weekly report.

## The what-paid reporter (R3)

`what-paid` is the weekly revenue report that closes the monetization loop:
demand signal → solution → invoice → ranking weight. It reads the settled
ledger through [`ledger-pg`](https://crates.io/crates/ledger-pg)'s windowed
query, groups settled revenue by the product dimension, and emits three
artifacts:

- an **estate.data v1 state file** (`paykit.whatpaid.v1`, deterministic bytes,
  atomic write) for downstream tooling;
- a **markdown weekly report** (product | revenue | postings | delta vs prior
  week, per currency, fixed-point minor units only);
- **one need-radar intel digest per revenue-bearing product** in `intel/`
  (`evidence: 1.0`, `time_to_money: 1.0`, `risk: 0.0` — revenue already
  happened). Zero-revenue products emit nothing, and digests for products
  that stopped bearing revenue are removed on the next run.

```console
# current UTC week, DATABASE_URL from the environment
cargo run -p what-paid -- --tenant default

# explicit window and targets
cargo run -p what-paid -- --since 2026-12-21 --until 2026-12-27 \
    --database-url postgres://... --tenant default \
    --state state/what-paid.json --report reports/what-paid.md --intel intel/
```

The revenue rule: a settlement is an entry whose memo starts with
[`SETTLEMENT_MEMO_PREFIX`] (`settled …`); its **debit legs are revenue**,
credit legs are contra (so a both-legs-tagged settlement counts once), and a
reversal of a settlement nets the product bucket back out. Invoice postings,
journals, and reversals of anything else are out of scope. Money is `i64`
minor units end to end — no floats touch a total.

## Licence

MIT OR Apache-2.0.
