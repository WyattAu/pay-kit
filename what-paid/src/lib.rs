//! `what-paid` — the R3 revenue reporter: settled ledger revenue grouped by
//! the product dimension, one week at a time.
//!
//! # The revenue rule
//!
//! A settlement is an entry whose memo starts with
//! [`pay_kit::SETTLEMENT_MEMO_PREFIX`] (`settled pi_3`). Its **debit legs are
//! revenue**: cash moved in, attributed to whichever
//! [`double_entry::ProductTag`] the legs carry — `None` legs land in the
//! `untagged` bucket. Credit legs of a settlement are the contra side of the
//! same money and are never counted (so a settlement tagged on both legs
//! counts once). A **reversal of a settlement** nets the product bucket back
//! out: its credit legs subtract. Reversals of anything else, invoice
//! postings, and plain journals are out of scope — a trial balance is
//! `report-kit`'s job, not this bin's.
//!
//! # Nothing here touches the database
//!
//! This library is pure grouping, rendering, and persistence-of-state over
//! [`double_entry::JournalEntry`] values; the live query is the bin's job
//! (through [`ledger_pg::PgLedger::posted_entries_between`]). Every test runs
//! on fixtures.
//!
//! # Fixed point, or nothing
//!
//! Money is `i64` minor units end to end, accumulated with checked adds and
//! rendered by integer division — no float ever touches a total
//! (DESIGN.md §6: no silent overflow on money paths).

use std::collections::BTreeMap;
use std::path::Path;

use double_entry::{JournalEntry, Side};
use pay_kit::SETTLEMENT_MEMO_PREFIX;
use serde::{Deserialize, Serialize};

/// The bucket untagged revenue lands in.
pub const UNTAGGED: &str = "untagged";

/// estate.data v1 `kind` for the reporter's state file.
pub const STATE_KIND: &str = "paykit.whatpaid.v1";

/// Most digests one week may emit (safety valve, not a target).
pub const DIGEST_CAP: usize = 20;

/// Memo prefix `ledger-pg` writes on reversal counter-entries, used only to
/// resolve a reversal whose lineage column is absent (pre-0.2.3 readers).
const REVERSAL_MEMO_PREFIX: &str = "reversal of ";

/// Why the reporter refuses to produce a number it cannot stand behind.
#[derive(Debug, thiserror::Error)]
pub enum WhatPaidError {
    /// A money accumulation overflowed `i64` minor units. Refused, not
    /// wrapped: a wrapped total is a lie with a plausible shape.
    #[error("revenue accumulation overflowed i64 minor units at product {product}")]
    Overflow {
        /// The bucket the overflow happened in.
        product: String,
    },
    /// A window or date argument was not a strict `YYYY-MM-DD`.
    #[error("invalid date {0:?}: expected YYYY-MM-DD")]
    BadDate(String),
    /// State or digest writing failed.
    #[error(transparent)]
    Io(#[from] std::io::Error),
    /// The estate.data envelope layer rejected a save or load.
    #[error(transparent)]
    Envelope(#[from] estate_data_kit::DataFmtError),
    /// The ledger returned a line that cannot be interpreted.
    #[error("ledger line on entry {entry} is not interpretable: {detail}")]
    LedgerLine {
        /// The entry carrying the line.
        entry: String,
        /// What was wrong.
        detail: String,
    },
}

// --- calendar: Hinnant's civil algorithms, the same ones ledger-pg trusts ---

/// Days since 1970-01-01 for a proleptic-Gregorian civil date.
#[must_use]
pub fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let mp = if m > 2 { m - 3 } else { m + 9 };
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// The civil date for a count of days since the epoch (inverse of
/// [`days_from_civil`]).
#[must_use]
pub fn civil_from_days(days: i64) -> (i64, i64, i64) {
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    (if m <= 2 { y + 1 } else { y }, m, d)
}

/// Parse a strict `YYYY-MM-DD` into days since the epoch.
pub fn parse_date(s: &str) -> Result<i64, WhatPaidError> {
    let bad = || WhatPaidError::BadDate(s.to_string());
    let Some((year, rest)) = s.split_once('-') else {
        return Err(bad());
    };
    let Some((month, day)) = rest.split_once('-') else {
        return Err(bad());
    };
    if year.len() != 4 || month.len() != 2 || day.len() != 2 {
        return Err(bad());
    }
    let y = year.parse::<i64>().map_err(|_| bad())?;
    let m = month.parse::<i64>().map_err(|_| bad())?;
    let d = day.parse::<i64>().map_err(|_| bad())?;
    if !(1..=12).contains(&m) || !(1..=31).contains(&d) {
        return Err(bad());
    }
    Ok(days_from_civil(y, m, d))
}

/// Days since the epoch rendered back to `YYYY-MM-DD`.
#[must_use]
pub fn format_days(days: i64) -> String {
    let (y, m, d) = civil_from_days(days);
    format!("{y:04}-{m:02}-{d:02}")
}

/// An inclusive `YYYY-MM-DD` window; string comparison on these dates is
/// chronological by construction.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DateWindow {
    /// First day, inclusive.
    pub since: String,
    /// Last day, inclusive.
    pub until: String,
}

impl DateWindow {
    /// The window's length in days (always positive).
    #[must_use]
    pub fn len_days(&self) -> i64 {
        let since = parse_date(&self.since).unwrap_or(0);
        let until = parse_date(&self.until).unwrap_or(0);
        until - since + 1
    }

    /// The window of the same length immediately before this one — the
    /// delta baseline.
    #[must_use]
    pub fn prior_window(&self) -> DateWindow {
        let since = parse_date(&self.since).unwrap_or(0);
        let len = self.len_days();
        let prior_until = since - 1;
        DateWindow {
            since: format_days(prior_until - (len - 1)),
            until: format_days(prior_until),
        }
    }

    /// Whether a `YYYY-MM-DD` entry date falls inside (inclusive).
    #[must_use]
    pub fn contains(&self, date: &str) -> bool {
        date >= self.since.as_str() && date <= self.until.as_str()
    }
}

/// The UTC week (Monday through Sunday) containing `today_days`.
#[must_use]
pub fn utc_week_window(today_days: i64) -> DateWindow {
    // Days are counted from 1970-01-01, a Thursday, so the weekday index
    // (0 = Monday) is (day + 3) mod 7; floor to the week's Monday.
    let monday = today_days - ((today_days + 3).rem_euclid(7));
    DateWindow {
        since: format_days(monday),
        until: format_days(monday + 6),
    }
}

// --- money rendering: integer division, no floats ---

/// Render minor units at a scale as a fixed-point string (`14400` at scale 2
/// is `144.00`; `-5` at scale 0 is `-5`). Pure integer arithmetic.
#[must_use]
pub fn render_minor(units: i64, scale: u32) -> String {
    let sign = if units < 0 { "-" } else { "" };
    let units = (units.unsigned_abs()) as u128;
    if scale == 0 {
        return format!("{sign}{units}");
    }
    let divisor = 10_u128.pow(scale);
    let whole = units / divisor;
    let frac = units % divisor;
    format!("{sign}{whole}.{:0width$}", frac, width = scale as usize)
}

/// Render an amount the way reports cite it: `144.00 GBP`.
#[must_use]
pub fn render_amount(units: i64, alpha: &str) -> String {
    format!("{} {}", render_minor(units, currency_scale(alpha)), alpha)
}

// --- grouping ---

/// One product bucket's totals for a window, per currency.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct BucketTotals {
    /// Net settled revenue in minor units: settlement debits minus
    /// settlement-reversal credits. Can be negative when a week's reversals
    /// outweigh its settlements.
    pub revenue: i64,
    /// How many revenue-bearing debit postings contributed (settlement legs;
    /// reversals do not count as postings, they cancel them).
    pub postings: u64,
}

/// Currency code → product bucket → totals.
pub type RevenueTable = BTreeMap<String, BTreeMap<String, BucketTotals>>;

/// Revenue grouped per currency and product bucket for one window.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RevenueByProduct {
    /// The table.
    pub table: RevenueTable,
    /// Each bucket's first contributing settlement as a citable pointer
    /// (`ledger-pg/posting/<id>@<date>`), for digest headers.
    pub pointers: BTreeMap<String, String>,
}

/// What kind of entry this is, under the revenue rule.
#[derive(Debug, Clone, PartialEq, Eq)]
enum EntryKind {
    Settlement,
    /// A reversal counter-entry, carrying the id of the entry it undoes.
    Reversal(String),
    OutOfScope,
}

fn classify(entry: &JournalEntry) -> EntryKind {
    // New postings (pay-kit 0.1.5+) carry the marker on the entry memo;
    // older ones kept it on the bank leg's line memo. Both are settlements.
    let is_settlement = entry
        .memo
        .as_deref()
        .is_some_and(|m| m.starts_with(SETTLEMENT_MEMO_PREFIX))
        || entry.lines.iter().any(|l| {
            l.memo
                .as_deref()
                .is_some_and(|m| m.starts_with(SETTLEMENT_MEMO_PREFIX))
        });
    if is_settlement {
        return EntryKind::Settlement;
    }
    let target = entry.reverses.clone().or_else(|| {
        entry
            .memo
            .as_deref()
            .and_then(|m| m.strip_prefix(REVERSAL_MEMO_PREFIX).map(String::from))
    });
    match target {
        Some(id) => EntryKind::Reversal(id),
        None => EntryKind::OutOfScope,
    }
}

/// Group the window's settled revenue by currency and product bucket.
///
/// `resolve_original` answers one question per reversal entry: is the entry
/// this counter undoes a settlement? (`None` → not a settlement → the
/// counter is out of scope.) Passing the lookup in keeps this function pure;
/// the bin resolves through [`ledger_pg::PgLedger::posted_entry`].
pub fn group_revenue(
    entries: &[JournalEntry],
    window: &DateWindow,
    mut resolve_original: impl FnMut(&str) -> Option<JournalEntry>,
) -> Result<RevenueByProduct, WhatPaidError> {
    let mut report = RevenueByProduct::default();
    // Entries arrive oldest-first; the first settlement debit a bucket sees
    // is its digest pointer.
    for entry in entries {
        if !window.contains(entry.date.as_str()) {
            continue;
        }
        let is_reversal = match classify(entry) {
            EntryKind::Settlement => false,
            EntryKind::Reversal(target) => {
                // Only counters of settlements are revenue-relevant; a
                // reversed invoice posting is someone else's report.
                match resolve_original(&target) {
                    Some(original) if classify(&original) == EntryKind::Settlement => true,
                    _ => continue,
                }
            }
            EntryKind::OutOfScope => continue,
        };
        for line in &entry.lines {
            // Only two leg kinds move revenue: settlement debits (cash in)
            // and settlement-reversal credits (cash back out). Every other
            // leg is contra or bookkeeping and must not even create a
            // bucket — a zero row would lie about an empty attribution.
            let contributing = matches!(
                (line.side, is_reversal),
                (Side::Debit, false) | (Side::Credit, true)
            );
            if !contributing {
                continue;
            }
            let bucket = line
                .product
                .as_ref()
                .map(double_entry::ProductTag::as_str)
                .unwrap_or(UNTAGGED)
                .to_string();
            let ccy = line.amount.currency.alpha.to_string();
            let totals = report
                .table
                .entry(ccy)
                .or_default()
                .entry(bucket.clone())
                .or_default();
            match line.side {
                Side::Debit => {
                    totals.revenue = totals.revenue.checked_add(line.amount.units).ok_or(
                        WhatPaidError::Overflow {
                            product: bucket.clone(),
                        },
                    )?;
                    totals.postings += 1;
                    report.pointers.entry(bucket).or_insert_with(|| {
                        format!("ledger-pg/posting/{}@{}", entry.id, entry.date)
                    });
                }
                _ => {
                    totals.revenue = totals
                        .revenue
                        .checked_sub(line.amount.units)
                        .ok_or(WhatPaidError::Overflow { product: bucket })?;
                }
            }
        }
    }
    Ok(report)
}

/// Currency → bucket → delta against the prior week (minor units; a bucket
/// with no prior week has delta equal to its current revenue).
pub type DeltaTable = BTreeMap<String, BTreeMap<String, i64>>;

/// Delta of `current` against `prior`, per currency and bucket.
#[must_use]
pub fn delta_against(current: &RevenueByProduct, prior: &RevenueByProduct) -> DeltaTable {
    let mut delta: DeltaTable = BTreeMap::new();
    for (ccy, buckets) in &current.table {
        for (bucket, totals) in buckets {
            let before = prior
                .table
                .get(ccy)
                .and_then(|b| b.get(bucket))
                .map(|t| t.revenue)
                .unwrap_or(0);
            delta
                .entry(ccy.clone())
                .or_default()
                .entry(bucket.clone())
                .or_insert(totals.revenue - before);
        }
    }
    delta
}

// --- markdown report ---

/// Render the weekly markdown report. Deterministic: currencies and buckets
/// in `BTreeMap` order, money as fixed-point strings.
#[must_use]
pub fn report_markdown(
    window: &DateWindow,
    tenant: &str,
    generated_date: &str,
    current: &RevenueByProduct,
    delta: &DeltaTable,
) -> String {
    let mut out = String::new();
    out.push_str("# what-paid — settled revenue by product\n\n");
    out.push_str(&format!(
        "- Window: {} .. {} (UTC, inclusive)\n- Tenant: `{tenant}`\n",
        window.since, window.until
    ));
    out.push_str(&format!("- Generated: {generated_date}\n"));
    out.push_str("- Scope: settlement entries (`settled …` memos) and their reversals — a settlement debit is revenue, a reversal credit nets it out, everything else is out of scope.\n");
    out.push_str("- Source: `ledger-pg::PgLedger::posted_entries_between` over the tamper-evident chain; reporter: `pay-kit/what-paid`.\n\n");
    if current.table.is_empty() {
        out.push_str("No settled revenue in this window.\n");
        return out;
    }
    for (ccy, buckets) in &current.table {
        let scale = currency_scale(ccy);
        out.push_str(&format!("## {ccy}\n\n"));
        out.push_str("| product | revenue | postings | delta vs prior week |\n");
        out.push_str("|---|---:|---:|---:|\n");
        let mut total_revenue = 0_i64;
        let mut total_postings = 0_u64;
        for (bucket, totals) in buckets {
            let d = delta
                .get(ccy)
                .and_then(|b| b.get(bucket))
                .copied()
                .unwrap_or(0);
            total_revenue += totals.revenue;
            total_postings += totals.postings;
            out.push_str(&format!(
                "| {bucket} | {} | {} | {} |\n",
                render_minor(totals.revenue, scale),
                totals.postings,
                render_minor(d, scale),
            ));
        }
        out.push_str(&format!(
            "| **total** | **{}** | **{total_postings}** | |\n\n",
            render_minor(total_revenue, scale)
        ));
    }
    out
}

/// The minor-unit scale to render a currency code at: the estate money
/// table's scale when the code carries one, 0 otherwise — 0 is lossless for
/// scale-less currencies (XBT renders whole satoshis) and for unknown codes,
/// which `ledger-pg` refuses at the read path anyway.
#[must_use]
fn currency_scale(alpha: &str) -> u32 {
    double_entry::money::currencies::ALL
        .iter()
        .find(|c| c.alpha == alpha)
        .and_then(|c| c.scale())
        .unwrap_or(0)
}

// --- state (estate.data v1) ---

/// The reporter's persisted state: the envelope payload under
/// `kind = paykit.whatpaid.v1`. Maps are `BTreeMap`s so equal state means
/// equal bytes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WhatPaidState {
    /// The tenant whose ledger was read.
    pub tenant: String,
    /// The window, inclusive.
    pub since: String,
    /// The window, inclusive.
    pub until: String,
    /// The stamp shared with the envelope's `updated_at`.
    pub generated_at: String,
    /// The current week's table.
    pub table: RevenueTable,
    /// Product → digest file emitted (relative to the intel dir).
    pub digests: BTreeMap<String, String>,
}

/// Save the state atomically with the caller's stamp (deterministic bytes
/// for equal state + stamp — how the tests pin the envelope shape).
pub fn save_state(path: &Path, state: &WhatPaidState, stamp: &str) -> Result<(), WhatPaidError> {
    estate_data_kit::save_with_stamp(path, STATE_KIND, state, stamp)?;
    Ok(())
}

/// Load previously saved state, validating the envelope and the kind.
/// `Ok(None)` when the file does not exist yet (first run).
pub fn load_state(path: &Path) -> Result<Option<WhatPaidState>, WhatPaidError> {
    Ok(estate_data_kit::load(path, STATE_KIND)?)
}

// --- intel digests ---

/// The digest filename for a product bucket.
#[must_use]
pub fn digest_file_name(product: &str) -> String {
    format!("whatpaid-{product}.md")
}

/// The products worth a digest: buckets with strictly positive revenue
/// anywhere, ranked by postings (currency-free, deterministic), then name,
/// capped at [`DIGEST_CAP`].
#[must_use]
pub fn select_digests(current: &RevenueByProduct) -> Vec<(String, BTreeMap<String, BucketTotals>)> {
    let mut ranked: Vec<(String, BTreeMap<String, BucketTotals>)> = current
        .table
        .iter()
        .fold(
            BTreeMap::<String, BTreeMap<String, BucketTotals>>::new(),
            |mut acc, (ccy, buckets)| {
                for (bucket, totals) in buckets {
                    acc.entry(bucket.clone())
                        .or_default()
                        .insert(ccy.clone(), totals.clone());
                }
                acc
            },
        )
        .into_iter()
        .filter(|(_bucket, per_ccy)| per_ccy.values().any(|t| t.revenue > 0))
        .collect();
    ranked.sort_by(|a, b| {
        let postings = |per_ccy: &BTreeMap<String, BucketTotals>| {
            per_ccy.values().map(|t| t.postings).sum::<u64>()
        };
        postings(&b.1).cmp(&postings(&a.1)).then(a.0.cmp(&b.0))
    });
    ranked.truncate(DIGEST_CAP);
    ranked
}

/// Render one need-radar intel digest for a revenue-bearing product.
/// Header fields are exact: revenue already happened, so evidence is 1.0,
/// time-to-money 1.0, risk 0.0.
#[must_use]
pub fn digest_markdown(
    product: &str,
    per_ccy: &BTreeMap<String, BucketTotals>,
    pointer: Option<&str>,
    window: &DateWindow,
    generated_date: &str,
) -> String {
    let money: Vec<String> = per_ccy
        .iter()
        .map(|(ccy, t)| render_amount(t.revenue, ccy))
        .collect();
    let postings: u64 = per_ccy.values().map(|t| t.postings).sum();
    let pointer = pointer.unwrap_or("ledger-pg/query");
    format!(
        concat!(
            "---\n",
            "title: Paid demand: {product}\n",
            "source: what-paid\n",
            "pointer: {pointer}\n",
            "evidence: 1.0\n",
            "time_to_money: 1.0\n",
            "risk: 0.0\n",
            "generated: {generated}\n",
            "---\n",
            "# Paid demand: {product}\n\n",
            "Settled revenue of {money} across {postings} postings, window\n",
            "{since}..{until} (UTC, inclusive).\n\n",
            "This is revenue evidence: the postings are settled ledger entries\n",
            "(`settled …` memos behind the tamper-evident hash chain), not demand\n",
            "estimates. A customer paid for {product} in this window; a reversal\n",
            "would already be netted out of the totals.\n"
        ),
        product = product,
        pointer = pointer,
        generated = generated_date,
        money = money.join(" + "),
        postings = postings,
        since = window.since,
        until = window.until,
    )
}

#[cfg(test)]
#[allow(clippy::expect_used, clippy::panic)]
mod tests {
    use super::*;
    use double_entry::money::currencies;
    use double_entry::{Line, ProductTag};

    fn window(since: &str, until: &str) -> DateWindow {
        DateWindow {
            since: since.to_string(),
            until: until.to_string(),
        }
    }

    fn tag(slug: &str) -> ProductTag {
        ProductTag::new(slug).expect("fixture slug is valid")
    }

    /// A settlement entry as pay-kit writes it: debit cash leg + credit
    /// contra leg, memo `settled <ref>`, optionally both legs tagged.
    fn settlement(id: &str, date: &str, units: i64, product: Option<&str>) -> JournalEntry {
        let amount = double_entry::Amount::minor(units, currencies::GBP);
        let mut debit =
            Line::debit("1000", amount).with_memo(format!("{SETTLEMENT_MEMO_PREFIX}{id}"));
        let mut credit = Line::credit("1100", amount);
        if let Some(slug) = product {
            debit = debit.with_product(tag(slug));
            credit = credit.with_product(tag(slug));
        }
        JournalEntry::draft(id, date, "2026-12", vec![debit, credit])
    }

    /// A reversal counter-entry as ledger-pg writes it: sides flipped,
    /// lineage recorded, memo `reversal of <id>`.
    fn reversal(id: &str, date: &str, of: &str, units: i64, product: Option<&str>) -> JournalEntry {
        let amount = double_entry::Amount::minor(units, currencies::GBP);
        let mut debit = Line::debit("1100", amount);
        let mut credit =
            Line::credit("1000", amount).with_memo(format!("{REVERSAL_MEMO_PREFIX}{of}"));
        if let Some(slug) = product {
            debit = debit.with_product(tag(slug));
            credit = credit.with_product(tag(slug));
        }
        let mut entry = JournalEntry::draft(id, date, "2026-12", vec![debit, credit]);
        entry.reverses = Some(of.to_string());
        entry.memo = Some(format!("{REVERSAL_MEMO_PREFIX}{of}"));
        entry
    }

    /// An invoice posting: out of scope by memo, whatever its legs carry.
    fn invoice(id: &str, date: &str, units: i64, product: Option<&str>) -> JournalEntry {
        let amount = double_entry::Amount::minor(units, currencies::GBP);
        let mut debit = Line::debit("1100", amount);
        let mut credit = Line::credit("4000", amount);
        if let Some(slug) = product {
            debit = debit.with_product(tag(slug));
            credit = credit.with_product(tag(slug));
        }
        JournalEntry::draft(id, date, "2026-12", vec![debit, credit])
    }

    fn no_originals(_id: &str) -> Option<JournalEntry> {
        None
    }

    fn originals<'m>(
        map: &'m [(&'m str, JournalEntry)],
    ) -> impl for<'a> FnMut(&'a str) -> Option<JournalEntry> + 'm {
        move |id: &str| {
            map.iter()
                .find(|(key, _)| key == &id)
                .map(|(_, entry)| entry.clone())
        }
    }

    #[test]
    fn the_utc_week_window_covers_monday_through_sunday() {
        // 2026-12-24 is a Thursday; its week is Mon 21st .. Sun 27th.
        let thursday = parse_date("2026-12-24").expect("parses");
        assert_eq!(
            utc_week_window(thursday),
            window("2026-12-21", "2026-12-27")
        );
        // The Sunday is inside its own week, the Monday after is not.
        let sunday = parse_date("2026-12-27").expect("parses");
        assert_eq!(utc_week_window(sunday), window("2026-12-21", "2026-12-27"));
        // A year boundary: 2027-01-01 is a Friday in the week starting
        // 2026-12-28.
        let new_year = parse_date("2027-01-01").expect("parses");
        assert_eq!(
            utc_week_window(new_year),
            window("2026-12-28", "2027-01-03")
        );
    }

    #[test]
    fn the_prior_window_is_the_same_length_immediately_before() {
        let week = window("2026-12-21", "2026-12-27");
        assert_eq!(week.prior_window(), window("2026-12-14", "2026-12-20"));
        assert_eq!(week.len_days(), 7);
    }

    #[test]
    fn window_edges_are_inclusive() {
        let week = window("2026-12-21", "2026-12-27");
        assert!(week.contains("2026-12-21"));
        assert!(week.contains("2026-12-27"));
        assert!(!week.contains("2026-12-20"));
        assert!(!week.contains("2026-12-28"));
    }

    #[test]
    fn settlement_debits_group_by_product_exactly() {
        let week = window("2026-12-21", "2026-12-27");
        let entries = vec![
            invoice("INV-1", "2026-12-21", 999_000, Some("x402.digest.weekly")),
            settlement("S-1", "2026-12-22", 14_400, Some("x402.digest.weekly")),
            settlement("S-2", "2026-12-23", 7_200, Some("x402.digest.weekly")),
            settlement("S-3", "2026-12-24", 500, None),
        ];
        let grouped = group_revenue(&entries, &week, no_originals).expect("groups");
        let gbp = grouped.table.get("GBP").expect("GBP bucket present");
        assert_eq!(
            gbp.get("x402.digest.weekly"),
            Some(&BucketTotals {
                revenue: 21_600,
                postings: 2
            }),
            "invoice posting excluded; two settlements summed to the penny"
        );
        assert_eq!(
            gbp.get(UNTAGGED),
            Some(&BucketTotals {
                revenue: 500,
                postings: 1
            })
        );
        // Both legs tagged counts ONCE: the credit is contra money.
        assert_eq!(
            gbp.get("x402.digest.weekly").map(|t| t.revenue),
            Some(21_600),
            "not doubled by the tagged credit leg"
        );
    }

    #[test]
    fn a_settlement_reversal_nets_its_product_back_out() {
        let week = window("2026-12-21", "2026-12-27");
        let original = settlement("S-1", "2026-12-22", 14_400, Some("x402.digest.weekly"));
        let entries = vec![
            original.clone(),
            reversal(
                "S-1R",
                "2026-12-24",
                "S-1",
                14_400,
                Some("x402.digest.weekly"),
            ),
        ];
        let lookup = [("S-1", original)];
        let resolve = originals(&lookup);
        let grouped = group_revenue(&entries, &week, resolve).expect("groups");
        let gbp = grouped.table.get("GBP").expect("GBP present");
        assert_eq!(
            gbp.get("x402.digest.weekly"),
            Some(&BucketTotals {
                revenue: 0,
                postings: 1
            }),
            "reversal nets revenue to zero; the posting still happened once"
        );
    }

    #[test]
    fn a_reversal_of_a_non_settlement_changes_nothing() {
        let week = window("2026-12-21", "2026-12-27");
        let invoice_original = invoice("INV-1", "2026-12-20", 14_400, Some("crawlkit.audit"));
        let entries = vec![reversal(
            "INV-1R",
            "2026-12-22",
            "INV-1",
            14_400,
            Some("crawlkit.audit"),
        )];
        let lookup = [("INV-1", invoice_original)];
        let resolve = originals(&lookup);
        let grouped = group_revenue(&entries, &week, resolve).expect("groups");
        assert!(
            grouped.table.is_empty(),
            "a reversed invoice posting is a documents act, not revenue"
        );
    }

    #[test]
    fn an_unresolvable_reversal_is_out_of_scope_not_a_crash() {
        let week = window("2026-12-21", "2026-12-27");
        let entries = vec![reversal("S-9R", "2026-12-22", "S-9", 14_400, None)];
        let grouped = group_revenue(&entries, &week, no_originals).expect("groups");
        assert!(grouped.table.is_empty());
    }

    #[test]
    fn the_untagged_bucket_catches_partially_tagged_settlements() {
        let week = window("2026-12-21", "2026-12-27");
        // Cash leg tagged, contra leg untagged: revenue still lands in the
        // product (debit rule), never in untagged.
        let amount = double_entry::Amount::minor(1_000, currencies::GBP);
        let entry = JournalEntry::draft(
            "S-P",
            "2026-12-23",
            "2026-12",
            vec![
                Line::debit("1000", amount)
                    .with_memo(format!("{SETTLEMENT_MEMO_PREFIX}S-P"))
                    .with_product(tag("crawlkit.audit")),
                Line::credit("1100", amount),
            ],
        );
        let grouped = group_revenue(&[entry], &week, no_originals).expect("groups");
        let gbp = grouped.table.get("GBP").expect("GBP present");
        assert_eq!(
            gbp.get(UNTAGGED),
            None,
            "contra legs are not untagged revenue"
        );
        assert_eq!(gbp.get("crawlkit.audit").map(|t| t.revenue), Some(1_000));
    }

    #[test]
    fn legacy_settlements_marked_on_lines_still_count() {
        let week = window("2026-12-21", "2026-12-27");
        // pay-kit <= 0.1.4 wrote the marker on the bank leg's line memo and
        // left the entry memo empty. Those ledgers must still report.
        let amount = double_entry::Amount::minor(2_500, currencies::GBP);
        let entry = JournalEntry::draft(
            "S-LEGACY",
            "2026-12-22",
            "2026-12",
            vec![
                Line::debit("1000", amount)
                    .with_memo(format!("{SETTLEMENT_MEMO_PREFIX}pi_old"))
                    .with_product(tag("x402.digest.weekly")),
                Line::credit("1100", amount),
            ],
        );
        let grouped = group_revenue(&[entry], &week, no_originals).expect("groups");
        assert_eq!(
            grouped
                .table
                .get("GBP")
                .and_then(|b| b.get("x402.digest.weekly"))
                .map(|t| t.revenue),
            Some(2_500),
            "the line-memo marker is the same settlement, older clothes"
        );
    }

    #[test]
    fn out_of_window_entries_are_ignored() {
        let week = window("2026-12-21", "2026-12-27");
        let entries = vec![
            settlement("S-OLD", "2026-12-20", 10_000, Some("x402.digest.weekly")),
            settlement("S-IN", "2026-12-21", 1_000, Some("x402.digest.weekly")),
            settlement("S-IN2", "2026-12-27", 2_000, Some("x402.digest.weekly")),
            settlement("S-NEW", "2026-12-28", 4_000, Some("x402.digest.weekly")),
        ];
        let grouped = group_revenue(&entries, &week, no_originals).expect("groups");
        assert_eq!(
            grouped
                .table
                .get("GBP")
                .map(|b| b.get("x402.digest.weekly").map(|t| t.revenue)),
            Some(Some(3_000)),
            "only in-window settlements count, edges inclusive"
        );
    }

    #[test]
    fn delta_is_current_minus_prior_per_bucket() {
        let current = group_revenue(
            &[settlement(
                "S-1",
                "2026-12-22",
                14_400,
                Some("x402.digest.weekly"),
            )],
            &window("2026-12-21", "2026-12-27"),
            no_originals,
        )
        .expect("current");
        let prior = group_revenue(
            &[settlement(
                "S-0",
                "2026-12-15",
                7_200,
                Some("x402.digest.weekly"),
            )],
            &window("2026-12-14", "2026-12-20"),
            no_originals,
        )
        .expect("prior");
        let delta = delta_against(&current, &prior);
        assert_eq!(
            delta.get("GBP").and_then(|b| b.get("x402.digest.weekly")),
            Some(&7_200)
        );
        // A bucket absent from the prior week: delta equals current revenue.
        let fresh = group_revenue(
            &[settlement("S-2", "2026-12-23", 500, None)],
            &window("2026-12-21", "2026-12-27"),
            no_originals,
        )
        .expect("current fresh");
        let delta_fresh = delta_against(&fresh, &prior);
        assert_eq!(
            delta_fresh.get("GBP").and_then(|b| b.get(UNTAGGED)),
            Some(&500)
        );
    }

    #[test]
    fn minor_unit_rendering_is_exact_integer_arithmetic() {
        assert_eq!(render_minor(14_400, 2), "144.00");
        assert_eq!(render_minor(5, 2), "0.05");
        assert_eq!(render_minor(0, 2), "0.00");
        assert_eq!(render_minor(-1_234, 2), "-12.34");
        assert_eq!(render_minor(7, 0), "7");
        assert_eq!(render_minor(-9_999_999_999, 3), "-9999999.999");
    }

    #[test]
    fn the_state_envelope_is_estimate_free_and_deterministic() {
        let dir = std::env::temp_dir().join(format!("whatpaid-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("temp dir");
        let path = dir.join("whatpaid.json");
        let table = BTreeMap::from([(
            "GBP".to_string(),
            BTreeMap::from([(
                "x402.digest.weekly".to_string(),
                BucketTotals {
                    revenue: 14_400,
                    postings: 2,
                },
            )]),
        )]);
        let state = WhatPaidState {
            tenant: "default".to_string(),
            since: "2026-12-21".to_string(),
            until: "2026-12-27".to_string(),
            generated_at: "2026-12-24T12:00:00Z".to_string(),
            table: table.clone(),
            digests: BTreeMap::from([(
                "x402.digest.weekly".to_string(),
                "whatpaid-x402.digest.weekly.md".to_string(),
            )]),
        };
        save_state(&path, &state, "2026-12-24T12:00:00Z").expect("saves");
        let raw = std::fs::read_to_string(&path).expect("read back");
        let envelope: serde_json::Value = serde_json::from_str(&raw).expect("valid JSON");
        assert_eq!(
            envelope.get("fmt"),
            Some(&serde_json::Value::from("estate.data"))
        );
        assert_eq!(envelope.get("ver"), Some(&serde_json::Value::from(1)));
        assert_eq!(
            envelope.get("kind"),
            Some(&serde_json::Value::from(STATE_KIND))
        );
        assert_eq!(
            envelope.get("updated_at"),
            Some(&serde_json::Value::from("2026-12-24T12:00:00Z"))
        );
        assert!(envelope.get("data").is_some(), "payload lives under data");
        // Equal state + equal stamp = equal bytes.
        save_state(&path, &state, "2026-12-24T12:00:00Z").expect("resaves");
        let raw_again = std::fs::read_to_string(&path).expect("read again");
        assert_eq!(raw, raw_again, "deterministic serialization");
        // Round-trip through the typed loader, kind validated.
        let loaded = load_state(&path).expect("loads").expect("file exists");
        assert_eq!(loaded, state);
        std::fs::remove_dir_all(&dir).expect("cleanup");
    }

    #[test]
    fn digests_conform_to_the_intel_template() {
        let week = window("2026-12-21", "2026-12-27");
        let per_ccy = BTreeMap::from([(
            "GBP".to_string(),
            BucketTotals {
                revenue: 14_400,
                postings: 2,
            },
        )]);
        let digest = digest_markdown(
            "x402.digest.weekly",
            &per_ccy,
            Some("ledger-pg/posting/S-1@2026-12-22"),
            &week,
            "2026-12-24",
        );
        assert!(digest.starts_with("---\n"), "frontmatter first");
        for line in [
            "title: Paid demand: x402.digest.weekly",
            "source: what-paid",
            "pointer: ledger-pg/posting/S-1@2026-12-22",
            "evidence: 1.0",
            "time_to_money: 1.0",
            "risk: 0.0",
            "generated: 2026-12-24",
        ] {
            assert!(
                digest.contains(&format!("\n{line}\n")) || digest.contains(&format!("{line}\n")),
                "header field {line:?} present verbatim"
            );
        }
        assert!(digest.contains("# Paid demand: x402.digest.weekly\n"));
        assert!(digest.contains("144.00 GBP"), "revenue stated");
        assert!(digest.contains("2 postings"), "posting count stated");
        assert!(digest.contains("2026-12-21..2026-12-27"), "window stated");
        assert!(
            digest.contains("revenue evidence"),
            "the explicit statement that this is revenue evidence"
        );
    }

    #[test]
    fn zero_revenue_products_emit_nothing_and_the_cap_holds() {
        let week = window("2026-12-21", "2026-12-27");
        let mut entries = Vec::new();
        // 25 paying products (one posting each) + one netted-to-zero product.
        for i in 0..25 {
            entries.push(settlement(
                &format!("S-{i}"),
                "2026-12-22",
                100 + i as i64,
                Some(&format!("product.{i}")),
            ));
        }
        // product.24 gets a second settlement: the ranking must put the
        // most-posted product first, not an alphabetical tie.
        entries.push(settlement("S-24B", "2026-12-23", 900, Some("product.24")));
        let original = settlement("S-Z", "2026-12-22", 900, Some("zeroed.product"));
        entries.push(original.clone());
        entries.push(reversal(
            "S-ZR",
            "2026-12-23",
            "S-Z",
            900,
            Some("zeroed.product"),
        ));
        let lookup = [("S-Z", original)];
        let resolve = originals(&lookup);
        let grouped = group_revenue(&entries, &week, resolve).expect("groups");

        let selected = select_digests(&grouped);
        assert_eq!(selected.len(), DIGEST_CAP, "cap holds at 20");
        assert!(
            !selected.iter().any(|(name, _)| name == "zeroed.product"),
            "a netted-to-zero product emits nothing: absence is not a digest"
        );
        // Ranking is postings-desc, then name.
        let top = selected.first().map(|(name, _)| name.clone());
        assert_eq!(top, Some("product.24".to_string()), "most postings first");
        // And a product with revenue has a well-formed file name.
        assert_eq!(
            digest_file_name("x402.digest.weekly"),
            "whatpaid-x402.digest.weekly.md"
        );
    }

    #[test]
    fn the_report_is_deterministic_and_citable() {
        let week = window("2026-12-21", "2026-12-27");
        let entries = vec![
            settlement("S-2", "2026-12-23", 7_200, Some("x402.digest.weekly")),
            settlement("S-1", "2026-12-22", 14_400, Some("x402.digest.weekly")),
            settlement("S-3", "2026-12-24", 500, None),
        ];
        let grouped = group_revenue(&entries, &week, no_originals).expect("groups");
        let delta = delta_against(&grouped, &RevenueByProduct::default());
        let report = report_markdown(&week, "default", "2026-12-24", &grouped, &delta);
        assert!(report.contains("# what-paid — settled revenue by product\n"));
        assert!(report.contains("Window: 2026-12-21 .. 2026-12-27"));
        assert!(report.contains("| product | revenue | postings | delta vs prior week |"));
        assert!(report.contains("| x402.digest.weekly | 216.00 | 2 | 216.00 |"));
        assert!(report.contains("| untagged | 5.00 | 1 | 5.00 |"));
        assert!(report.contains("| **total** | **221.00** | **3** | |"));
        assert!(report.contains("what-paid"), "the source bin is citable");
        let again = report_markdown(&week, "default", "2026-12-24", &grouped, &delta);
        assert_eq!(report, again, "same inputs, same bytes");
    }

    #[test]
    fn dates_refuse_non_iso_input() {
        assert!(parse_date("2026-12-24").is_ok());
        assert!(parse_date("24-12-2026").is_err());
        assert!(parse_date("2026/12/24").is_err());
        assert!(parse_date("2026-13-01").is_err());
        assert!(parse_date("").is_err());
        assert_eq!(
            format_days(parse_date("2026-12-24").expect("ok")),
            "2026-12-24"
        );
    }
}
