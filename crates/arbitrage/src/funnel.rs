//! Bounded, best-effort stage diagnostics; never consulted by trading logic.
use crate::submission_ledger::{unix_seconds, SubmissionLedger};
use anyhow::Result;
use rusqlite::{params, Connection, OptionalExtension};
use serde::Serialize;
use std::{
    collections::BTreeMap,
    sync::{
        atomic::{AtomicU64, Ordering},
        Mutex,
    },
    time::Instant,
};

const MAX_PENDING: usize = 4096;
const MAX_ROWS: i64 = 100_000;
const HOUR: i64 = 3600;

pub(crate) fn bridge_from_route(route: &str) -> &str {
    route.split(" \u{2192} ").nth(1).unwrap_or("unknown")
}

#[derive(Debug, Clone, Copy)]
pub enum Stage {
    Scan,
    Dispatch,
    Eligibility,
    Refresh,
    HopValidation,
    Freshness,
    Caller,
    Prepare,
    Simulation,
    FallbackQuote,
    Submit,
    ConfirmationWindow,
    Settlement,
}
impl Stage {
    fn name(self) -> &'static str {
        match self {
            Self::Scan => "scan_and_size",
            Self::Dispatch => "dispatch",
            Self::Eligibility => "execution_eligibility",
            Self::Refresh => "quote_refresh",
            Self::HopValidation => "hop_validation",
            Self::Freshness => "freshness",
            Self::Caller => "caller_acquisition",
            Self::Prepare => "prepare_candidate",
            Self::Simulation => "simulation_and_fee_check",
            Self::FallbackQuote => "fallback_quote",
            Self::Submit => "broadcast",
            Self::ConfirmationWindow => "confirmation_window",
            Self::Settlement => "settlement",
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub enum Outcome {
    Passed,
    BelowProfit,
    SizeCap,
    QuoteError,
    Error,
    Rejected,
    Stale,
    AgeUnknown,
    Busy,
    Duplicate,
    Disabled,
    Cancelled,
    FeeRejected,
    EconomicFailure,
    StructuralFailure,
    PrepareError,
    DryRun,
    Accepted,
    Backpressure,
    Unknown,
    Success,
    Failed,
    AccountingMissing,
}
impl Outcome {
    fn name(self) -> &'static str {
        match self {
            Self::Passed => "passed",
            Self::BelowProfit => "below_profit",
            Self::SizeCap => "size_cap_or_balance_unavailable",
            Self::QuoteError => "quote_error",
            Self::Error => "error",
            Self::Rejected => "rejected",
            Self::Stale => "stale",
            Self::AgeUnknown => "missing_age",
            Self::Busy => "busy",
            Self::Duplicate => "duplicate",
            Self::Disabled => "disabled",
            Self::Cancelled => "cancelled_or_incomplete",
            Self::FeeRejected => "fee_rejected",
            Self::EconomicFailure => "economic_failure",
            Self::StructuralFailure => "structural_failure",
            Self::PrepareError => "prepare_error",
            Self::DryRun => "dry_run",
            Self::Accepted => "accepted",
            Self::Backpressure => "rpc_backpressure",
            Self::Unknown => "unknown",
            Self::Success => "success",
            Self::Failed => "failed",
            Self::AccountingMissing => "success_accounting_missing",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct Key {
    hour: i64,
    base: String,
    bridge: String,
    stage: String,
    outcome: String,
}
#[derive(Debug, Clone, Default)]
pub(crate) struct Aggregate {
    count: i64,
    timed: i64,
    total_ms: i64,
    max_ms: i64,
}
impl Aggregate {
    fn merge(&mut self, other: &Self) {
        self.count = self.count.saturating_add(other.count);
        self.timed = self.timed.saturating_add(other.timed);
        self.total_ms = self.total_ms.saturating_add(other.total_ms);
        self.max_ms = self.max_ms.max(other.max_ms);
    }
}

#[derive(Debug, Default)]
pub struct FunnelBook {
    pending: Mutex<BTreeMap<Key, Aggregate>>,
    pub dropped_events: AtomicU64,
}
impl FunnelBook {
    #[cfg(test)]
    pub(crate) fn test_report(&self) -> serde_json::Value {
        let mut c = Connection::open_in_memory().unwrap();
        initialize(&c).unwrap();
        persist(&mut c, &self.take(), unix_seconds()).unwrap();
        serde_json::to_value(read(&c, 0).unwrap()).unwrap()
    }

    pub fn start(&self, stage: Stage, base: &str, bridge: &str) -> Timer<'_> {
        Timer {
            book: self,
            stage,
            base: base.to_owned(),
            bridge: bridge.to_owned(),
            started: Instant::now(),
            done: false,
        }
    }
    pub fn record(&self, stage: Stage, base: &str, bridge: &str, outcome: Outcome, elapsed_ms: Option<u64>) {
        let key = Key {
            hour: unix_seconds() / HOUR * HOUR,
            base: base.to_owned(),
            bridge: bridge.to_owned(),
            stage: stage.name().into(),
            outcome: outcome.name().into(),
        };
        let mut row = Aggregate {
            count: 1,
            ..Default::default()
        };
        if let Some(ms) = elapsed_ms {
            row.timed = 1;
            row.total_ms = ms.min(i64::MAX as u64) as i64;
            row.max_ms = row.total_ms;
        }
        self.restore(vec![(key, row)]);
    }
    fn restore(&self, rows: Vec<(Key, Aggregate)>) {
        let Ok(mut pending) = self.pending.lock() else {
            self.dropped_events
                .fetch_add(rows.iter().map(|(_, r)| r.count as u64).sum(), Ordering::Relaxed);
            return;
        };
        for (key, row) in rows {
            if let Some(old) = pending.get_mut(&key) {
                old.merge(&row);
            } else if pending.len() < MAX_PENDING {
                pending.insert(key, row);
            } else {
                self.dropped_events.fetch_add(row.count as u64, Ordering::Relaxed);
            }
        }
    }
    fn take(&self) -> Vec<(Key, Aggregate)> {
        self.pending
            .lock()
            .map(|mut p| std::mem::take(&mut *p).into_iter().collect())
            .unwrap_or_default()
    }
}

pub struct Timer<'a> {
    book: &'a FunnelBook,
    stage: Stage,
    base: String,
    bridge: String,
    started: Instant,
    done: bool,
}
impl Timer<'_> {
    pub fn finish(mut self, outcome: Outcome) {
        self.done = true;
        self.book.record(
            self.stage,
            &self.base,
            &self.bridge,
            outcome,
            Some(self.started.elapsed().as_millis().min(u64::MAX as u128) as u64),
        );
    }
}
impl Drop for Timer<'_> {
    fn drop(&mut self) {
        if !self.done {
            self.book.record(
                self.stage,
                &self.base,
                &self.bridge,
                Outcome::Cancelled,
                Some(self.started.elapsed().as_millis().min(u64::MAX as u128) as u64),
            );
        }
    }
}

pub(crate) fn initialize(c: &Connection) -> Result<()> {
    c.execute_batch(
        "CREATE TABLE IF NOT EXISTS execution_funnel_metrics (
        hour INTEGER NOT NULL, base TEXT NOT NULL, bridge TEXT NOT NULL, stage TEXT NOT NULL, outcome TEXT NOT NULL,
        count INTEGER NOT NULL, timed_samples INTEGER NOT NULL, total_ms INTEGER NOT NULL, max_ms INTEGER NOT NULL,
        PRIMARY KEY(hour,base,bridge,stage,outcome));",
    )?;
    Ok(())
}
pub(crate) fn persist(c: &mut Connection, rows: &[(Key, Aggregate)], now: i64) -> Result<()> {
    let tx = c.transaction()?;
    {
        let mut stmt=tx.prepare_cached("INSERT INTO execution_funnel_metrics VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9)
            ON CONFLICT(hour,base,bridge,stage,outcome) DO UPDATE SET count=count+excluded.count,
            timed_samples=timed_samples+excluded.timed_samples,total_ms=total_ms+excluded.total_ms,max_ms=MAX(max_ms,excluded.max_ms)")?;
        for (k, r) in rows {
            stmt.execute(params![
                k.hour, k.base, k.bridge, k.stage, k.outcome, r.count, r.timed, r.total_ms, r.max_ms
            ])?;
        }
    }
    tx.execute(
        "DELETE FROM execution_funnel_metrics WHERE hour < ?1",
        [now / HOUR * HOUR - 7 * 24 * HOUR],
    )?;
    tx.execute("DELETE FROM execution_funnel_metrics WHERE rowid IN (SELECT rowid FROM execution_funnel_metrics ORDER BY hour,rowid LIMIT MAX(0,(SELECT COUNT(*) FROM execution_funnel_metrics)-?1))",[MAX_ROWS])?;
    tx.commit()?;
    Ok(())
}
pub(crate) fn flush(book: &FunnelBook, ledger: &SubmissionLedger) {
    let batch = book.take();
    if batch.is_empty() {
        return;
    }
    if let Err(error) = ledger.persist_funnel_metrics(&batch, unix_seconds()) {
        book.restore(batch);
        tracing::warn!(%error,"funnel diagnostics flush failed; retaining bounded aggregates");
    }
}

#[derive(Debug, Serialize)]
pub struct Row {
    base: String,
    bridge: String,
    stage: String,
    outcome: String,
    count: i64,
    timed_samples: i64,
    avg_ms: Option<f64>,
    max_ms: i64,
}
#[derive(Debug, Serialize)]
pub struct Report {
    available: bool,
    since_unix: i64,
    earliest_retained_hour: Option<i64>,
    rows: Vec<Row>,
    notes: &'static str,
}
pub(crate) fn read(c: &Connection, since: i64) -> Result<Report> {
    let exists = c
        .query_row(
            "SELECT 1 FROM sqlite_master WHERE type='table' AND name='execution_funnel_metrics'",
            [],
            |r| r.get::<_, i64>(0),
        )
        .optional()?
        .is_some();
    let mut report=Report {available:exists,since_unix:since,earliest_retained_hour:None,rows:Vec::new(),notes:"Completed stage observations, not unique opportunities or transactions. Different stages have different denominators; simulations include retries. Latencies overlap and must not be summed. Settlement latency is submission-to-reconciliation, not block time. Confirmation-window unknown may reconcile later; recovered settlements may predate monitoring. Missing stages are not proof of zero activity. No historical backfill; best-effort writes every 5 seconds may lose unflushed events on crash. Retention: seven days plus current hour, at most 100000 rows."};
    if !exists {
        return Ok(report);
    }
    report.earliest_retained_hour = c.query_row("SELECT MIN(hour) FROM execution_funnel_metrics", [], |r| r.get(0))?;
    let mut stmt=c.prepare("SELECT base,bridge,stage,outcome,SUM(count),SUM(timed_samples),1.0*SUM(total_ms)/NULLIF(SUM(timed_samples),0),MAX(max_ms) FROM execution_funnel_metrics WHERE hour>=?1 GROUP BY base,bridge,stage,outcome ORDER BY stage,base,bridge,outcome")?;
    report.rows = stmt
        .query_map([since], |r| {
            Ok(Row {
                base: r.get(0)?,
                bridge: r.get(1)?,
                stage: r.get(2)?,
                outcome: r.get(3)?,
                count: r.get(4)?,
                timed_samples: r.get(5)?,
                avg_ms: r.get(6)?,
                max_ms: r.get(7)?,
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn timers_and_dropped_futures_are_counted_once() {
        let book = FunnelBook::default();
        book.start(Stage::Refresh, "X", "U").finish(Outcome::Passed);
        drop(book.start(Stage::HopValidation, "X", "U"));
        let rows = book.take();
        assert_eq!(rows.len(), 2);
        assert!(rows.iter().all(|(_, r)| r.count == 1 && r.timed == 1));
        assert!(rows.iter().any(|(k, _)| k.outcome == "cancelled_or_incomplete"));
    }
    #[test]
    fn report_is_read_only_and_legacy_absence_is_not_zero() {
        let mut c = Connection::open_in_memory().unwrap();
        assert!(!read(&c, 0).unwrap().available);
        initialize(&c).unwrap();
        let b = FunnelBook::default();
        b.record(Stage::Refresh, "X", "U", Outcome::BelowProfit, Some(12));
        b.record(Stage::Refresh, "X", "U", Outcome::BelowProfit, Some(18));
        b.record(Stage::Settlement, "X", "U", Outcome::Unknown, None);
        persist(&mut c, &b.take(), unix_seconds()).unwrap();
        let r = read(&c, 0).unwrap();
        assert!(r.available);
        let q = r.rows.iter().find(|r| r.stage == "quote_refresh").unwrap();
        assert_eq!((q.count, q.avg_ms, q.max_ms), (2, Some(15.0), 18));
        assert_eq!(r.rows.iter().find(|r| r.stage == "settlement").unwrap().avg_ms, None);
    }
    #[test]
    fn failed_persistence_can_restore_and_capacity_is_bounded() {
        let b = FunnelBook::default();
        b.record(Stage::Scan, "X", "U", Outcome::Passed, Some(1));
        let batch = b.take();
        b.restore(batch);
        assert_eq!(b.take()[0].1.count, 1);
        for i in 0..MAX_PENDING + 1 {
            b.record(Stage::Scan, "X", &i.to_string(), Outcome::Passed, Some(1));
        }
        assert_eq!(b.take().len(), MAX_PENDING);
        assert_eq!(b.dropped_events.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn failed_flush_is_restored_and_retried_exactly_once() {
        let path = std::env::temp_dir().join(format!(
            "lumagg-funnel-{}-{}.sqlite",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let ledger = SubmissionLedger::open(&path).unwrap();
        let c = Connection::open(&path).unwrap();
        c.execute_batch("CREATE TRIGGER reject_metrics BEFORE INSERT ON execution_funnel_metrics BEGIN SELECT RAISE(ABORT, 'test write failure'); END;").unwrap();
        let b = FunnelBook::default();
        b.record(Stage::Scan, "X", "U", Outcome::Passed, Some(12));
        flush(&b, &ledger);
        assert!(read(&c, 0).unwrap().rows.is_empty());
        c.execute_batch("DROP TRIGGER reject_metrics").unwrap();
        b.record(Stage::Scan, "X", "U", Outcome::Passed, Some(18));
        flush(&b, &ledger);
        flush(&b, &ledger);
        drop(c);
        drop(ledger);
        let c = Connection::open_with_flags(&path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
        let report = read(&c, 0).unwrap();
        assert_eq!(report.rows.len(), 1);
        assert_eq!((report.rows[0].count, report.rows[0].avg_ms), (2, Some(15.0)));
        drop(c);
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn retention_only_removes_old_metrics() {
        let mut c = Connection::open_in_memory().unwrap();
        initialize(&c).unwrap();
        c.execute_batch("CREATE TABLE submissions (hash TEXT); INSERT INTO submissions VALUES ('keep');")
            .unwrap();
        let now = 1000 * HOUR;
        let old = Key {
            hour: now - 8 * 24 * HOUR,
            base: "X".into(),
            bridge: "U".into(),
            stage: "scan_and_size".into(),
            outcome: "passed".into(),
        };
        let mut recent = old.clone();
        recent.hour = now;
        let row = Aggregate {
            count: 1,
            ..Default::default()
        };
        persist(&mut c, &[(old, row.clone()), (recent, row)], now).unwrap();
        assert_eq!(read(&c, 0).unwrap().rows[0].count, 1);
        assert_eq!(
            c.query_row("SELECT COUNT(*) FROM submissions", [], |r| r.get::<_, i64>(0))
                .unwrap(),
            1
        );
    }
}
