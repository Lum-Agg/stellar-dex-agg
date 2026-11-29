# Arbitrage execution funnel diagnostics

The bot records stage observations without changing quote selection, trading
limits, profit checks, retries, or transaction submission. No additional RPC or
HTTP requests are made to collect these metrics.

## Read a report

```sh
lumagg-arbitrage-bot --diagnostics-db /path/to/arb-submissions.sqlite
```

Use the configured submission-ledger SQLite path. This standalone command opens
the database read-only; it does not initialize the bot, load signing credentials,
create missing tables, or contact the network. The JSON report includes the
existing simulation diagnostics and a new `funnel` object.

`funnel.rows` groups observations by base asset, bridge asset, stage and outcome.
Each row reports `count`, `timed_samples`, weighted `avg_ms`, and `max_ms`.
An absent latency is not a zero-duration measurement. `available: false` means
the database predates this instrumentation, not that no trading activity occurred.

## Stages

| Stage | Observation |
| --- | --- |
| `scan_and_size` | One base/bridge evaluation, including balance/cap lookup and size search, not one record per sampled size. |
| `dispatch` | Execution disabled, duplicate path, context error, or dispatched successfully. Does not measure queue waiting time. |
| `execution_eligibility` | Existing execution-quote eligibility check passed or rejected. |
| `quote_refresh` | Refresh of the selected size, when enabled. |
| `hop_validation` | Existing validated quote request, when that branch is used. |
| `freshness` | Fresh, stale, or missing quote age. Missing age retains the existing acceptance policy. |
| `caller_acquisition` | Caller acquired or all callers busy. |
| `prepare_candidate` | Entire preparation phase, including simulation and fallback attempts. |
| `simulation_and_fee_check` | Each completed simulation/preparation attempt and its existing profit/fee classification. |
| `fallback_quote` | Probe-size re-quote following an economic simulation failure. |
| `broadcast` | Accepted, unknown transport outcome, rejected, RPC backpressure, local error, disabled, or dry-run. Includes signing and ledger persistence time when attempted. |
| `confirmation_window` | Short-window background poll observed success/failure, ended unknown, or encountered a local error. Only present when polling is enabled. |
| `settlement` | Final result applied by the poller or recovery worker; duplicate ledger finalization is not counted again. |

Scan rejection `size_cap_or_balance_unavailable` includes both an insufficient
resolved cap and a failed balance lookup: the existing resolver does not separate
these cases. `cancelled_or_incomplete` means a started timer was dropped before
an explicit outcome, including cancellation; it is not a chain failure.

## Interpretation and retention

- Counts describe stage observations, not unique opportunities or transactions.
  Simulations include retries, and stages have different denominators. Do not sum
  stage counts or treat their ratios as exact cohort conversion rates.
- Durations overlap: preparation contains simulation, for example. Do not sum
  stage latencies. Settlement latency runs from submission to reconciliation,
  not ledger confirmation time; recovered transactions can predate monitoring.
- A confirmation-window `unknown` can later settle successfully. It is not a
  failure and does not imply any fee was paid. Missing settlement amounts/fees
  produce `success_accounting_missing`, not estimated actual accounting.
- Missing stages/rows are not proof of zero activity. There is no historical
  backfill. Observations are bucketed by their completion hour in UTC; the
  report covers the current UTC day and preceding six days.
- Persistence requires the existing submission ledger. Bounded in-memory
  aggregates are flushed every five seconds by a blocking worker. Failed writes
  restore the batch for retry; crashes can lose unflushed observations. The
  pending buffer holds at most 4,096 dimensions; overflow is reported as
  `funnel_dropped_events` in the existing bot stats log.
- The metrics table retains seven days plus the current hour, with a 100,000-row
  cap. Pruning only touches metrics, never submission records. Retention caps
  can shorten report coverage.
