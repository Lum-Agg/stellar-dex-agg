//! Build + optionally submit `aggregator.round_trip_swap` transactions.

use {
    crate::{
        bridge::{quote_round_trip, quote_round_trip_with_validation, RoundTripQuote},
        callers::{CallerPool, DEFAULT_CALLER_COOLDOWN_MS},
        config::ArbConfig,
        context::ArbContext,
        diagnostics::SimOutcome,
        funnel::{Outcome, Stage},
        invoke::{
            build_execute_round_trip_op, build_raw_envelope_xdr, build_round_trip_swap_op, min_amount_out_break_even,
        },
        prepare::{
            fetch_account_sequence, parse_base_received_from_sim_error, prepare_transaction_xdr,
            vault_allowance_expiration_cached,
        },
        scanner::ArbOpportunity,
        stats::ArbStats,
        vault::resolve_max_amount_in,
    },
    anyhow::{Context, Result},
    std::sync::Arc,
    stellar_xdr::curr as sxdr,
    tracing::{debug, info, warn},
};

#[derive(Debug, Clone)]
pub struct PreparedArbTx {
    pub base_token: String,
    pub route_label: String,
    pub venue_route_label: String,
    pub pool_route_label: String,
    pub caller_public_key: String,
    pub amount_in: u128,
    /// Off-chain quoted output (quote-api).
    pub quoted_amount_out: u128,
    /// On-chain simulated output (`base_total` from contract return).
    pub simulated_amount_out: u128,
    /// Fee used for profit gates / accounting (stroops): simulated
    /// `min_resource_fee` only (declared inclusion bid is ignored here).
    pub estimated_fee_stroops: u128,
    /// Estimated fee converted into the base token's smallest units.
    pub fee_in_base: u128,
    pub xlm_price_e7: u128,
    pub profit_bps: i64,
    pub unsigned_tx_xdr: String,
    pub simulated: bool,
}

/// Reuse scanner quote (already sized/optimized). Cap by config/vault max.
async fn quote_for_execute<'a>(ctx: &ArbContext, opp: &'a ArbOpportunity) -> Option<&'a RoundTripQuote> {
    let max_in = resolve_max_amount_in(ctx, &opp.quote.base.canonical()).await;
    if opp.quote.amount_in < ctx.config.min_amount_in || opp.quote.amount_in > max_in {
        return None;
    }
    let min_profit = ctx.config.min_profit_for(&opp.quote.base.canonical());
    if opp.quote.profit() < min_profit {
        return None;
    }
    Some(&opp.quote)
}

fn build_op_for_quote(
    ctx: &ArbContext,
    aggregator: &str,
    caller_public_key: &str,
    quote: &RoundTripQuote,
    min_amount_out: i128,
    allowance_expiration_ledger: u32,
) -> Result<sxdr::Operation> {
    let amount_in_i128 = i128::try_from(quote.amount_in).context("amount_in exceeds i128")?;
    if let Some(vault) = ctx.config.vault_contract.as_deref() {
        build_execute_round_trip_op(
            vault,
            aggregator,
            caller_public_key,
            &quote.base.canonical(),
            &quote.bridge.canonical(),
            amount_in_i128,
            &quote.leg_out,
            &quote.leg_back,
            min_amount_out,
            allowance_expiration_ledger,
        )
    } else {
        build_round_trip_swap_op(
            aggregator,
            caller_public_key,
            &quote.base.canonical(),
            &quote.bridge.canonical(),
            amount_in_i128,
            &quote.leg_out,
            &quote.leg_back,
            min_amount_out,
        )
    }
}

/// Select and refresh an execution candidate without consuming a caller slot.
///
/// This stage can perform several quote calls. Keeping it outside the caller
/// guard prevents slow market-data or validation requests from starving all
/// accounts in the pool.
async fn select_execution_quote(
    ctx: &ArbContext,
    opp: &ArbOpportunity,
    stats: &ArbStats,
) -> Result<Option<RoundTripQuote>> {
    let base = opp.quote.base.canonical();
    let bridge = opp.quote.bridge.canonical();
    let eligible = stats.funnel.start(Stage::Eligibility, &base, &bridge);
    let Some(initial) = quote_for_execute(ctx, opp).await else {
        eligible.finish(Outcome::Rejected);
        return Ok(None);
    };
    eligible.finish(Outcome::Passed);
    let mut quote = initial.clone();

    if ctx.config.optimize_amount {
        let timer = stats.funnel.start(Stage::Refresh, &base, &bridge);
        let refreshed = match quote_round_trip(ctx, &quote.base, &quote.bridge, quote.amount_in).await {
            Ok(q) => q,
            Err(error) => {
                timer.finish(Outcome::QuoteError);
                return Err(error);
            }
        };
        if refreshed.profit() < ctx.config.min_profit_for(&quote.base.canonical()) {
            timer.finish(Outcome::BelowProfit);
            return Ok(None);
        }
        timer.finish(Outcome::Passed);
        quote = refreshed;
    }

    if !ctx.config.on_chain_validate {
        let timer = stats.funnel.start(Stage::HopValidation, &base, &bridge);
        let validated =
            match quote_round_trip_with_validation(ctx, &quote.base, &quote.bridge, quote.amount_in, true).await {
                Ok(q) => q,
                Err(error) => {
                    timer.finish(Outcome::QuoteError);
                    return Err(error);
                }
            };
        if validated.profit() < ctx.config.min_profit_for(&quote.base.canonical()) {
            timer.finish(Outcome::BelowProfit);
            return Ok(None);
        }
        timer.finish(Outcome::Passed);
        quote = validated;
    }

    // The route snapshot (topology) refreshes less often than live pool state.
    // Prefer pool-state age so a fresh price is not rejected just because the
    // static route graph is older.
    let pool_state_age_ms = quote.pool_state_age_ms();
    let route_snapshot_age_ms = quote.quote_snapshot_age_ms();
    let freshness_age_ms = quote_freshness_age_ms(pool_state_age_ms, route_snapshot_age_ms);
    let freshness = stats.funnel.start(Stage::Freshness, &base, &bridge);
    if let Some(age_ms) = freshness_age_ms {
        if age_ms > ctx.config.max_quote_age_ms {
            freshness.finish(Outcome::Stale);
            warn!(
                route = %quote.route_label(),
                freshness_age_ms = age_ms,
                max_quote_age_ms = ctx.config.max_quote_age_ms,
                pool_state_age_ms,
                route_snapshot_age_ms,
                "quote state too old for execution — discard"
            );
            return Ok(None);
        }
    }
    freshness.finish(if freshness_age_ms.is_some() {
        Outcome::Passed
    } else {
        Outcome::AgeUnknown
    });

    Ok(Some(quote))
}

pub async fn prepare_opportunity_tx(
    ctx: &ArbContext,
    opp: &ArbOpportunity,
    quote: &RoundTripQuote,
    caller_public_key: &str,
    stats: &ArbStats,
) -> Result<Option<PreparedArbTx>> {
    let Some(aggregator) = ctx.config.aggregator_contract.as_deref() else {
        return Ok(None);
    };

    let mut quote = quote.clone();

    let seq = fetch_account_sequence(&ctx.config.rpc_url, caller_public_key).await?;
    // Vault reclaim approve expiry: fixed op arg (not vault-side sequence()+N).
    // Cached getLatestLedger — cushion is ~100k ledgers, so a 60s-stale value is
    // fine.
    let allowance_expiration = if ctx.config.vault_contract.is_some() {
        vault_allowance_expiration_cached(&ctx.latest_ledger, &ctx.config.rpc_url).await?
    } else {
        0
    };
    // Declared inclusion bid (priority under surge). Not what we charge in the
    // profit gate — actual inclusion is ~100 stroops and dominated by resource fee.
    let fee = 100_000u32;
    let mut unsigned_tx_xdr = String::new();
    let mut simulated = false;
    let mut simulated_amount_out = 0u128;
    let mut estimated_fee_stroops = 0u128;
    let mut tried_probe_fallback = false;
    let mut simulation_ms = 0;

    // Up to 2 sims: sized quote → optional probe-size fallback on phantom profit.
    for _attempt in 0..2 {
        let min_amount_out = min_amount_out_break_even(quote.amount_in);
        let op = build_op_for_quote(
            ctx,
            aggregator,
            caller_public_key,
            &quote,
            min_amount_out,
            allowance_expiration,
        )?;

        let simulation_started = std::time::Instant::now();
        let preparation = prepare_transaction_xdr(
            &ctx.config.rpc_url,
            caller_public_key,
            seq as u64,
            std::slice::from_ref(&op),
            fee,
        )
        .await;
        simulation_ms = simulation_started.elapsed().as_millis().min(u64::MAX as u128) as u64;
        match preparation {
            Ok(prepared) => {
                unsigned_tx_xdr = prepared.unsigned_tx_xdr;
                simulated = true;
                simulated_amount_out = prepared.amount_out;
                // Profit gate: resource fee only (ignore ~100 stroop inclusion).
                estimated_fee_stroops = prepared.resource_fee_stroops;
                break;
            }
            Err(err) => {
                let err_str = err.to_string();
                let recovered_base_out = parse_base_received_from_sim_error(
                    &err_str,
                    &quote.base.canonical(),
                    aggregator,
                    caller_public_key,
                );
                let outcome = if recovered_base_out.is_some() {
                    SimOutcome::EconomicFailure
                } else if is_structural_sim_failure(&err_str) {
                    SimOutcome::StructuralFailure
                } else {
                    SimOutcome::PrepareError
                };
                stats.record_simulation(&quote, outcome, recovered_base_out, simulation_ms);

                // Legs ran but break-even assert failed → quote-api phantom profit.
                // Fall back to probe size so small real opportunities are not skipped.
                if !tried_probe_fallback && quote.amount_in > ctx.config.min_amount_in {
                    if let Some(base_out) = recovered_base_out {
                        let on_chain_profit = base_out.saturating_sub(quote.amount_in);
                        let gap_bps = crate::stats::quote_sim_gap_bps(quote.amount_in, quote.amount_out, base_out);
                        stats
                            .discard_size_unprofitable
                            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                        warn!(
                            route = %quote.route_label(),
                            amount_in = quote.amount_in,
                            quoted_amount_out = quote.amount_out,
                            on_chain_base_out = base_out,
                            on_chain_profit,
                            gap_bps,
                            "optimized size unprofitable on-chain — retry at probe size"
                        );
                        tried_probe_fallback = true;
                        let fallback = stats.funnel.start(
                            Stage::FallbackQuote,
                            &quote.base.canonical(),
                            &quote.bridge.canonical(),
                        );
                        match quote_round_trip(ctx, &quote.base, &quote.bridge, ctx.config.min_amount_in).await {
                            Ok(probe) if probe.profit() >= ctx.config.min_profit_for(&quote.base.canonical()) => {
                                fallback.finish(Outcome::Passed);
                                quote = probe;
                                continue;
                            }
                            Ok(_) => {
                                fallback.finish(Outcome::BelowProfit);
                                stats
                                    .txs_sim_profit_rejected
                                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                                stats
                                    .discard_probe_unprofitable
                                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                                return Ok(None);
                            }
                            Err(e) => {
                                fallback.finish(Outcome::QuoteError);
                                warn!(error = %e, "probe-size re-quote failed");
                            }
                        }
                    }
                }

                // Some HostError/InvalidAction cases are still economic failures:
                // the route executed and returned base token, but the final
                // break-even/min_out assert trapped. Treat those as phantom
                // profit, not structural path breakage.
                if let Some(base_out) = recovered_base_out {
                    let on_chain_profit = base_out.saturating_sub(quote.amount_in);
                    let gap_bps = crate::stats::quote_sim_gap_bps(quote.amount_in, quote.amount_out, base_out);
                    stats
                        .txs_sim_profit_rejected
                        .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    stats
                        .discard_below_quoted
                        .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    warn!(
                        route = %quote.route_label(),
                        caller = %caller_public_key,
                        amount_in = quote.amount_in,
                        quoted_amount_out = quote.amount_out,
                        on_chain_base_out = base_out,
                        on_chain_profit,
                        gap_bps,
                        quote_snapshot_age_ms = quote.quote_snapshot_age_ms(),
                        pool_state_age_ms = quote.pool_state_age_ms(),
                        tried_probe_fallback,
                        "simulated route below quoted profit — discard"
                    );
                    return Ok(None);
                }

                // Structural host traps (InvalidAction / footprint) only count
                // as dead-path failures when we cannot recover a meaningful
                // base-token output from the event log.
                if is_structural_sim_failure(&err_str) {
                    stats.record_sim_failure(&err_str);
                    // Soroban errors may include a full diagnostic event log.
                    // Keep the normal production log bounded; the complete
                    // payload remains available at debug level when needed.
                    let summary = summarize_sim_error(&err_str);
                    warn!(
                        error = %summary,
                        route = %opp.route_label,
                        caller = %caller_public_key,
                        "structural sim failure — discard"
                    );
                    debug!(
                        error = %err_str,
                        route = %opp.route_label,
                        caller = %caller_public_key,
                        "structural sim failure details"
                    );
                    stats
                        .txs_sim_rejected
                        .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    return Ok(None);
                }

                warn!(
                    error = %err,
                    route = %opp.route_label,
                    caller = %caller_public_key,
                    "Soroban prepare failed"
                );
                unsigned_tx_xdr = build_raw_envelope_xdr(caller_public_key, seq as u64, op)?;
                break;
            }
        }
    }

    if simulated {
        let sim_profit = simulated_amount_out.saturating_sub(quote.amount_in);
        let base = quote.base.canonical();
        let fee_base = ctx.fee_in_base(estimated_fee_stroops, &base);
        let min_profit = ctx.config.min_profit_for(&base);
        // Gas covered by fee_base (XLM fee converted when base is USDC);
        // ARB_MIN_PROFIT_* is a post-fee race/slippage buffer in base units.
        let net_profit = sim_profit.saturating_sub(fee_base);
        stats.record_simulation(
            &quote,
            if net_profit < min_profit {
                SimOutcome::FeeRejected
            } else {
                SimOutcome::Ready
            },
            Some(simulated_amount_out),
            simulation_ms,
        );
        if net_profit < min_profit {
            warn!(
                route = %quote.route_label(),
                venue_route = %quote.venue_route_label(),
                pool_route = %quote.pool_route_label(),
                caller = %caller_public_key,
                amount_in = quote.amount_in,
                quoted_amount_out = quote.amount_out,
                simulated_amount_out,
                simulated_profit = sim_profit,
                estimated_fee_stroops,
                fee_in_base = fee_base,
                net_profit,
                min_profit,
                quote_snapshot_age_ms = quote.quote_snapshot_age_ms(),
                pool_state_age_ms = quote.pool_state_age_ms(),
                "simulated net profit below min_profit after fees — discard"
            );
            stats
                .txs_sim_profit_rejected
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            stats
                .discard_fee_gate
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            return Ok(None);
        }
    }

    let profit_bps = crate::scanner::compute_profit_bps(quote.amount_in, simulated_amount_out);
    let simulated_profit = simulated_amount_out.saturating_sub(quote.amount_in);
    let base = quote.base.canonical();
    let fee_base = ctx.fee_in_base(estimated_fee_stroops, &base);
    let min_profit = ctx.config.min_profit_for(&base);
    let net_profit = simulated_profit.saturating_sub(fee_base);
    let min_amount_out = min_amount_out_break_even(quote.amount_in);

    let tx_kind = if ctx.config.vault_contract.is_some() {
        "vault.execute_round_trip"
    } else {
        "aggregator.round_trip_swap"
    };
    info!(
        route = %quote.route_label(),
        caller = %caller_public_key,
        amount_in = quote.amount_in,
        quoted_amount_out = quote.amount_out,
        quoted_minimum_out = quote.minimum_out,
        simulated_amount_out,
        simulated_profit,
        estimated_fee_stroops,
        fee_in_base = fee_base,
        net_profit,
        profit_bps,
        simulated,
        min_profit,
        min_amount_out,
        leg_out_splits = quote.leg_out.route.sub_orders.len(),
        leg_back_splits = quote.leg_back.route.sub_orders.len(),
        tx_kind,
        "prepared arb tx"
    );

    Ok(Some(PreparedArbTx {
        base_token: base,
        route_label: quote.route_label(),
        venue_route_label: quote.venue_route_label(),
        pool_route_label: quote.pool_route_label(),
        caller_public_key: caller_public_key.to_string(),
        amount_in: quote.amount_in,
        quoted_amount_out: quote.amount_out,
        simulated_amount_out,
        estimated_fee_stroops,
        fee_in_base: fee_base,
        xlm_price_e7: ctx.xlm_usdc_price.get(),
        profit_bps,
        unsigned_tx_xdr,
        simulated,
    }))
}

pub async fn try_execute_opportunity(
    ctx: &ArbContext,
    opp: &ArbOpportunity,
    caller_pool: &CallerPool,
    stats: Arc<ArbStats>,
    profit: Arc<crate::profit::ProfitBook>,
    submission_ledger: Option<Arc<crate::submission_ledger::SubmissionLedger>>,
    dry_run: bool,
) -> Result<bool> {
    let Some(quote) = select_execution_quote(ctx, opp, stats.as_ref()).await? else {
        return Ok(false);
    };

    let base = quote.base.canonical();
    let bridge = quote.bridge.canonical();
    let caller = stats.funnel.start(Stage::Caller, &base, &bridge);
    let Some(guard) = caller_pool.try_acquire().await else {
        caller.finish(Outcome::Busy);
        stats.caller_busy.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        warn!(route = %opp.route_label, "all callers busy, dropping opportunity");
        return Ok(false);
    };
    caller.finish(Outcome::Passed);

    let preparing = stats.funnel.start(Stage::Prepare, &base, &bridge);
    let result = prepare_opportunity_tx(ctx, opp, &quote, &guard.public_key(), stats.as_ref()).await;
    let prepared = match result {
        Ok(p) => {
            preparing.finish(if p.is_some() {
                Outcome::Passed
            } else {
                Outcome::Rejected
            });
            p
        }
        Err(error) => {
            preparing.finish(Outcome::Error);
            return Err(error);
        }
    };
    let Some(prepared) = prepared else {
        return Ok(false);
    };

    stats.txs_prepared.fetch_add(1, std::sync::atomic::Ordering::Relaxed);

    if !prepared.simulated {
        stats
            .funnel
            .record(Stage::Submit, &base, &bridge, Outcome::Disabled, None);
        stats
            .txs_sim_rejected
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        warn!(route = %prepared.route_label, "simulation missing — skip submit");
        return Ok(false);
    }

    if dry_run {
        stats
            .funnel
            .record(Stage::Submit, &base, &bridge, Outcome::DryRun, None);
        stats.txs_dry_run.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let simulated_profit = prepared.simulated_amount_out.saturating_sub(prepared.amount_in);
        info!(
            route = %prepared.route_label,
            caller = %prepared.caller_public_key,
            simulated_amount_out = prepared.simulated_amount_out,
            simulated_profit,
            estimated_fee_stroops = prepared.estimated_fee_stroops,
            net_profit = simulated_profit.saturating_sub(prepared.estimated_fee_stroops),
            profit_bps = prepared.profit_bps,
            "DRY_RUN: would submit round_trip_swap"
        );
        return Ok(false);
    }

    let cooldown_ms = std::env::var("ARB_CALLER_COOLDOWN_MS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(DEFAULT_CALLER_COOLDOWN_MS);

    let submit_result = crate::submit::submit_prepared(
        &ctx.config.rpc_url,
        guard.keypair(),
        &prepared,
        stats.clone(),
        profit,
        submission_ledger,
        ctx.config.poll_tx,
    )
    .await;

    // A send transport error may happen after acceptance. Preserve the caller
    // cooldown and route reservation while reconciliation checks its hash.
    let uncertain = submit_result
        .as_ref()
        .err()
        .is_some_and(|e| e.is::<crate::submit::BroadcastUncertain>());
    let should_cooldown = submit_result.is_ok()
        || uncertain
        || submit_result
            .as_ref()
            .err()
            .is_some_and(|e| e.to_string().contains("TRY_AGAIN_LATER"));
    if should_cooldown {
        guard.mark_in_flight(cooldown_ms);
    }

    if uncertain {
        warn!(route = %prepared.route_label, "broadcast uncertain; retaining route reservation, do not resubmit");
        return Ok(true);
    }

    submit_result?;

    Ok(true)
}

/// Host traps that will not produce a usable assembled tx (retrying the same
/// quote envelope is wasted work).
fn is_structural_sim_failure(err: &str) -> bool {
    let e = err.to_ascii_lowercase();
    e.contains("invalidaction")
        || e.contains("unreachablecodereached")
        || (e.contains("vm call trapped") && e.contains("hosterror"))
        || e.contains("outside of the footprint")
        || e.contains("exceededlimit")
        || (e.contains("footprint") && (e.contains("hosterror") || e.contains("trapped")))
}

const SIM_ERROR_SUMMARY_LIMIT: usize = 256;

fn summarize_sim_error(err: &str) -> String {
    let without_event_log = err.split("Event log").next().unwrap_or(err);
    let compact = without_event_log.split_whitespace().collect::<Vec<_>>().join(" ");
    if compact.len() <= SIM_ERROR_SUMMARY_LIMIT {
        return compact;
    }

    let mut end = SIM_ERROR_SUMMARY_LIMIT.saturating_sub(3);
    while end > 0 && !compact.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}...", &compact[..end])
}

pub fn execution_enabled(config: &ArbConfig) -> bool {
    config.build_tx && config.aggregator_contract.is_some()
}

fn quote_freshness_age_ms(pool_state_age_ms: Option<u64>, route_snapshot_age_ms: Option<u64>) -> Option<u64> {
    pool_state_age_ms.or(route_snapshot_age_ms)
}

#[cfg(test)]
mod tests {
    use {super::is_structural_sim_failure, crate::prepare::parse_base_received_from_sim_error};

    #[test]
    fn detects_invalid_action() {
        assert!(is_structural_sim_failure(
            "simulation missing i128 return value: HostError: Error(WasmVm, InvalidAction)"
        ));
    }

    #[test]
    fn freshness_prefers_live_pool_state_over_route_snapshot() {
        assert_eq!(super::quote_freshness_age_ms(Some(2_000), Some(600_000)), Some(2_000));
    }

    #[test]
    fn freshness_falls_back_to_route_snapshot_when_pool_state_is_missing() {
        assert_eq!(super::quote_freshness_age_ms(None, Some(600_000)), Some(600_000));
        assert_eq!(super::quote_freshness_age_ms(None, None), None);
    }

    #[test]
    fn detects_unreachable_code_trap() {
        assert!(is_structural_sim_failure(
            "simulation missing i128 return value: HostError: UnreachableCodeReached"
        ));
    }

    #[test]
    fn detects_wrapped_host_trap() {
        assert!(is_structural_sim_failure(
            "VM call trapped with HostError while preparing Aquarius swap"
        ));
    }

    #[test]
    fn detects_footprint() {
        assert!(is_structural_sim_failure(
            "trying to access contract data key outside of the footprint"
        ));
    }

    #[test]
    fn ignores_economic_failures() {
        assert!(!is_structural_sim_failure(
            "Error(Contract, #1) assert min_amount_out not met"
        ));
    }

    #[test]
    fn production_invalid_action_can_still_be_economic() {
        let log = r#"
   2: [Failed Diagnostic Event (not emitted)] contract:CC6QAV7JEG5MYRSPO5Z65E5G2M4ZB64BEG2ZXIZXL55TQT35JDI2LC6K, topics:[error, Error(WasmVm, InvalidAction)], data:["VM call trapped: UnreachableCodeReached", round_trip_swap]
   10: [Failed Contract Event (not emitted)] contract:CAS3J7GYLGXMF6TDJBBYYSE3HQ6BBSMLNUQ34T6TZMYMW2EVH34XOWMA, topics:[transfer, CBDRLPPJBF2LQNGEEGRBHNLFL5QCMKLKP5BUCQVX3HKRTXODHTXEQRZ6, CC6QAV7JEG5MYRSPO5Z65E5G2M4ZB64BEG2ZXIZXL55TQT35JDI2LC6K, "native"], data:99990273
   59: [Failed Contract Event (not emitted)] contract:CAS3J7GYLGXMF6TDJBBYYSE3HQ6BBSMLNUQ34T6TZMYMW2EVH34XOWMA, topics:[transfer, GCMDWFAHD6PYI5SI2N2M6XINZDITECUV4XN7LYQGOWKQSIMQPRNK2DLN, CC6QAV7JEG5MYRSPO5Z65E5G2M4ZB64BEG2ZXIZXL55TQT35JDI2LC6K, "native"], data:100000000
"#;
        let agg = "CC6QAV7JEG5MYRSPO5Z65E5G2M4ZB64BEG2ZXIZXL55TQT35JDI2LC6K";
        let base = "CAS3J7GYLGXMF6TDJBBYYSE3HQ6BBSMLNUQ34T6TZMYMW2EVH34XOWMA";
        let caller = "GCMDWFAHD6PYI5SI2N2M6XINZDITECUV4XN7LYQGOWKQSIMQPRNK2DLN";
        assert!(is_structural_sim_failure(log));
        assert_eq!(
            parse_base_received_from_sim_error(log, base, agg, caller),
            Some(99_990_273)
        );
    }

    #[test]
    fn summarizes_large_simulation_errors() {
        let input = format!("HostError: {}", "x".repeat(2_000));
        let summary = super::summarize_sim_error(&input);
        assert_eq!(summary.len(), super::SIM_ERROR_SUMMARY_LIMIT);
        assert!(summary.ends_with("..."));
    }

    #[test]
    fn compacts_multiline_simulation_errors() {
        assert_eq!(
            super::summarize_sim_error("HostError:\n  Error(Contract, #337)\n\nnext Event log (newest first): ..."),
            "HostError: Error(Contract, #337) next"
        );
    }
}
