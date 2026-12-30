//! `what-paid` — the weekly revenue reporter CLI.
//!
//! ```console
//! cargo run -p what-paid -- --since 2026-12-21 --until 2026-12-27
//! ```
//!
//! Reads the settled ledger through `ledger-pg`, groups revenue by the
//! product dimension, and emits three artifacts: the estate.data v1 state
//! file, the markdown weekly report, and one need-radar intel digest per
//! revenue-bearing product. All the logic lives in the library; this binary
//! is argument parsing, one pair of queries, and file output.

#![deny(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]

use std::collections::HashMap;
use std::path::PathBuf;
use std::process::ExitCode;
use std::time::{SystemTime, UNIX_EPOCH};

use ledger_pg::{PgLedger, ensure_schema};
use sqlx::postgres::PgPoolOptions;
use what_paid::{
    DateWindow, WhatPaidError, WhatPaidState, delta_against, digest_file_name, digest_markdown,
    format_days, group_revenue, parse_date, report_markdown, save_state, select_digests,
    utc_week_window,
};

/// Why the bin refuses to run.
#[derive(Debug, thiserror::Error)]
enum CliError {
    /// Missing or contradictory arguments.
    #[error("{0}")]
    Usage(String),
    /// The reporter logic refused something.
    #[error(transparent)]
    Reporter(#[from] WhatPaidError),
    /// File output failed.
    #[error(transparent)]
    Io(#[from] std::io::Error),
    /// The database layer failed.
    #[error(transparent)]
    Database(#[from] ledger_pg::PgLedgerError),
    /// The pool could not be created.
    #[error(transparent)]
    Pool(#[from] sqlx::Error),
}

struct Config {
    window: DateWindow,
    database_url: Option<String>,
    tenant: String,
    state_path: PathBuf,
    report_path: PathBuf,
    intel_dir: PathBuf,
}

/// Seconds per day, sourced from `units-kit`'s `units::time::SECS_PER_DAY`
/// (a `u64` const). The civil-day math in this binary is `i64` (day offsets
/// may be negative), so the constant is widened once here instead of at
/// every use site.
#[allow(clippy::cast_possible_wrap)] // u64 -> i64: the value is 86_400, always representable
const SECS_PER_DAY: i64 = units::time::SECS_PER_DAY as i64;

fn parse_args(args: &[String]) -> Result<Config, CliError> {
    let mut cfg = Config {
        window: DateWindow {
            since: String::new(),
            until: String::new(),
        },
        database_url: None,
        tenant: "default".to_string(),
        state_path: PathBuf::from("state/what-paid.json"),
        report_path: PathBuf::from(String::new()),
        intel_dir: PathBuf::from("intel"),
    };
    let mut iter = args.iter().map(String::as_str);
    while let Some(arg) = iter.next() {
        let mut value_of = || {
            iter.next()
                .ok_or_else(|| CliError::Usage(format!("{arg:?} needs a value")))
        };
        match arg {
            "--since" => cfg.window.since = value_of()?.to_string(),
            "--until" => cfg.window.until = value_of()?.to_string(),
            "--tenant" => cfg.tenant = value_of()?.to_string(),
            "--database-url" => cfg.database_url = Some(value_of()?.to_string()),
            "--state" => cfg.state_path = PathBuf::from(value_of()?),
            "--report" => cfg.report_path = PathBuf::from(value_of()?),
            "--intel" => cfg.intel_dir = PathBuf::from(value_of()?),
            other => return Err(CliError::Usage(format!("unknown argument {other:?}"))),
        }
    }

    // Defaults: the current UTC week. The clock is read once; an explicit
    // `--since` or `--until` alone widens to a seven-day window.
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|e| CliError::Usage(format!("system clock before the epoch: {e}")))?
        .as_secs() as i64;
    let today_days = secs.div_euclid(SECS_PER_DAY);
    if cfg.window.since.is_empty() && cfg.window.until.is_empty() {
        let week = utc_week_window(today_days);
        cfg.window.since = week.since;
        cfg.window.until = week.until;
    } else if cfg.window.since.is_empty() {
        cfg.window.since = format_days(parse_date(&cfg.window.until)? - 6);
    } else if cfg.window.until.is_empty() {
        cfg.window.until = format_days(parse_date(&cfg.window.since)? + 6);
    }
    parse_date(&cfg.window.since)?;
    parse_date(&cfg.window.until)?;
    if cfg.window.until < cfg.window.since {
        return Err(CliError::Usage(format!(
            "--until {} is before --since {}",
            cfg.window.until, cfg.window.since
        )));
    }
    if cfg.report_path.as_os_str().is_empty() {
        cfg.report_path = PathBuf::from(format!(
            "reports/what-paid-{}_{}.md",
            cfg.window.since, cfg.window.until
        ));
    }
    if cfg.database_url.is_none() {
        cfg.database_url = std::env::var("DATABASE_URL").ok();
    }
    Ok(cfg)
}

/// RFC3339 UTC stamp for the state envelope, from the same one clock read.
fn now_rfc3339(secs: i64) -> String {
    let days = secs.div_euclid(SECS_PER_DAY);
    let (y, m, d) = what_paid::civil_from_days(days);
    let rem = secs.rem_euclid(SECS_PER_DAY);
    format!(
        "{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}Z",
        rem / 3600,
        (rem % 3600) / 60,
        rem % 60
    )
}

fn run(cfg: &Config) -> Result<String, CliError> {
    let database_url = cfg.database_url.as_deref().ok_or_else(|| {
        CliError::Usage("no database: pass --database-url or set DATABASE_URL".to_string())
    })?;

    let rt = tokio::runtime::Runtime::new()?;
    rt.block_on(async {
        let pool = PgPoolOptions::new()
            .max_connections(2)
            .acquire_timeout(std::time::Duration::from_secs(15))
            .connect(database_url)
            .await?;
        // Idempotent and additive: on a pre-0.2.3 database this adds the
        // nullable product column and nothing else.
        ensure_schema(&pool).await?;
        let ledger = PgLedger::connect(pool, cfg.tenant.clone()).await?;

        let entries = ledger
            .posted_entries_between(Some(&cfg.window.since), Some(&cfg.window.until))
            .await?;
        // Resolve reversal counter-entries to their originals so the
        // grouping can tell a settlement reversal from any other.
        let mut originals: HashMap<String, double_entry::JournalEntry> = HashMap::new();
        for entry in &entries {
            let Some(target) = entry.reverses.as_deref() else {
                continue;
            };
            if !originals.contains_key(target) {
                if let Some(original) = ledger.posted_entry(target).await? {
                    originals.insert(target.to_string(), original);
                }
            }
        }
        let current = group_revenue(&entries, &cfg.window, |id| originals.get(id).cloned())?;

        let prior_window = cfg.window.prior_window();
        let prior_entries = ledger
            .posted_entries_between(Some(&prior_window.since), Some(&prior_window.until))
            .await?;
        // Prior-window reversals resolve against the same original map.
        for entry in &prior_entries {
            let Some(target) = entry.reverses.as_deref() else {
                continue;
            };
            if !originals.contains_key(target) {
                if let Some(original) = ledger.posted_entry(target).await? {
                    originals.insert(target.to_string(), original);
                }
            }
        }
        let prior = group_revenue(&prior_entries, &prior_window, |id| originals.get(id).cloned())?;

        let secs = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_err(|e| CliError::Usage(format!("system clock before the epoch: {e}")))?
            .as_secs() as i64;
        let stamp = now_rfc3339(secs);
        let generated_date = stamp.get(0..10).unwrap_or("").to_string();

        let delta = delta_against(&current, &prior);
        let report = report_markdown(&cfg.window, &cfg.tenant, &generated_date, &current, &delta);

        // Digests: one per revenue-bearing product, into the intel dir. The
        // set is reconciled — digests for products that stopped bearing
        // revenue are removed, so absence stays truthful.
        let selected = select_digests(&current);
        std::fs::create_dir_all(&cfg.intel_dir)?;
        let mut digest_paths = std::collections::BTreeMap::new();
        let mut written = 0_usize;
        for (product, per_ccy) in &selected {
            let pointer = current.pointers.get(product).map(String::as_str);
            let content =
                digest_markdown(product, per_ccy, pointer, &cfg.window, &generated_date);
            let name = digest_file_name(product);
            std::fs::write(cfg.intel_dir.join(&name), content)?;
            digest_paths.insert(product.clone(), name);
            written += 1;
        }
        for entry in std::fs::read_dir(&cfg.intel_dir)? {
            let path = entry?.path();
            let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            let is_ours = name.starts_with("whatpaid-") && name.ends_with(".md");
            let still_bearing = selected.iter().any(|(p, _)| digest_file_name(p) == name);
            if is_ours && !still_bearing {
                std::fs::remove_file(&path)?;
            }
        }

        if let Some(parent) = cfg.state_path.parent()
            && !parent.as_os_str().is_empty()
        {
            std::fs::create_dir_all(parent)?;
        }
        let state = WhatPaidState {
            tenant: cfg.tenant.clone(),
            since: cfg.window.since.clone(),
            until: cfg.window.until.clone(),
            generated_at: stamp.clone(),
            table: current.table.clone(),
            digests: digest_paths,
        };
        save_state(&cfg.state_path, &state, &stamp)?;

        if let Some(parent) = cfg.report_path.parent()
            && !parent.as_os_str().is_empty()
        {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(&cfg.report_path, report)?;

        Ok(format!(
            "what-paid: window {}..{}, tenant {}, products bearing revenue: {}, digests written: {}, state: {}, report: {}",
            cfg.window.since,
            cfg.window.until,
            cfg.tenant,
            selected.len(),
            written,
            cfg.state_path.display(),
            cfg.report_path.display(),
        ))
    })
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let outcome = parse_args(&args).and_then(|cfg| run(&cfg));
    match outcome {
        Ok(summary) => {
            println!("{summary}");
            ExitCode::SUCCESS
        }
        Err(CliError::Usage(detail)) => {
            eprintln!("what-paid: {detail}");
            eprintln!(
                "usage: what-paid [--since YYYY-MM-DD] [--until YYYY-MM-DD] [--tenant T] \
                 [--database-url URL] [--state PATH] [--report PATH] [--intel DIR]\n       \
                 defaults: current UTC week, tenant default, DATABASE_URL env"
            );
            ExitCode::from(2)
        }
        Err(e) => {
            eprintln!("what-paid: {e}");
            ExitCode::FAILURE
        }
    }
}
