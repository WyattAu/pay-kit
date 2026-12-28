# AGENTS.md — pay-kit

<!-- gen-agents-md v1 managed: begin (regenerate with scripts/gen-agents-md.py) -->
Generated 2026-12-09 from engineering-standards/estate.yml.

**What this is**: Payment webhooks in, settled ledger entries out: Stripe and GoCardless adapters feeding the double-entry ledger. Registered 2026-10-26; graduates to core when a consumer composes it.

| Registry | |
|---|---|
| area | money |
| status | support |
| crates.io | `pay-kit` |
| site | https://pay-kit.wyattau.com/ |
| docs tier | k |

**Canon**: validation ladder and invariants live in engineering-standards/
AGENTS.md; fleet rules in ~/.config/opencode/instructions/; key pattern
in the estate-keys skill. Dogfood before writing: `gh search code --owner WyattAu`.
<!-- gen-agents-md v1 managed: end -->

<!-- hand-authored: preserved on regeneration -->
## Hard rules

- (repo-specific rules; what would break if an agent ignored them?)

## Known traps

- (lessons that cost real debugging time)
<!-- end hand-authored -->

## Where the truth lives

| Concern | File |
|---|---|
| Crate manifest and policy scope | `Cargo.toml` |
| CI gates for this repo | `.github/workflows/` |
| Supply-chain policy | `supply-chain/` |
| Advisory audit and license policy | `deny.toml` |
| Registry entry (tier, area, status) | `../engineering-standards/estate.yml` |
