# Changelog

All notable changes to this project are documented here. Format: [Keep a
Changelog](https://keepachangelog.com/); versions follow [semver](https://semver.org).

## [Unreleased]

## [0.1.5] - 2026-12-24

### Added

- **The product dimension** (`double-entry` 0.1.2's `Line.product`):
  `Settlement.product` is an optional `ProductTag`; `post_settlement` tags
  both legs when set, so revenue is attributable from either side. The entry
  memo now records `settled <reference>` (previously the marker lived only
  on the bank leg's line memo; both remain, and `what-paid` reads both
  shapes).
- `SETTLEMENT_MEMO_PREFIX`: the settlement marker as a named constant, the
  seam the revenue reporter keys on.
- **`what-paid`**: the R3 weekly revenue reporter (new workspace member,
  `cargo run -p what-paid`). Groups settled revenue by the product dimension
  via `ledger-pg` 0.2.3's windowed query, writes the estate.data v1 state
  file (`paykit.whatpaid.v1`), the markdown weekly report, and one
  need-radar intel digest per revenue-bearing product into `intel/`.
  Fixed-point money math only.

### Changed

- Tracks `invoice-kit 2.0.1` (double-entry 0.1.2 pin) and `double-entry
  0.1.2`. No behavioural change to verification or posting beyond the new
  entry memo noted above.

## [0.1.3] - 2026-10-29

### Changed

- Tracks `invoice-kit 1.2.0` (BR-AE-02 enforcement and the ReverseCharge rate fix). No behavioural change to this crate.


## [0.1.2] - 2026-10-27

### Changed

- Tracks `invoice-kit 1.1.1` (BR-CO coverage constants). No behavioural change.


## [0.1.1] - 2026-10-27

### Changed

- Tracks `invoice-kit 1.1.0` (VAT-inclusive pricing) and `double-entry 0.1.1`; the estate graph's convergence pins. No behavioural change.


## [0.1.0] - 2026-10-25

Initial release.

### Added

- `verify_stripe`; `t=…,v1=…` header parsing, replay-tolerance window,
  key-rotation via multiple `v1` entries, verification through `webhookkit`'s
  constant-time HMAC. Parse happens only after verification.
- `verify_gocardless`; plain body HMAC, event-list extraction.
- `post_settlement` + `SettlementAccounts`; the bank/debtor pair generated
  atomically.
- `allocate`; the documents-side allocation via `invoice-kit`'s allocator,
  deliberately separate from the cash posting.
