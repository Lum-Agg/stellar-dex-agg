//! Read-only quote comparison. Does not load signers, simulate, or submit transactions.
use anyhow::{Context, Result};
use arbitrage::{bridge::quote_round_trip, optimize::build_candidate_inputs, ArbConfig, ArbContext};
use serde_json::json;
use std::time::Instant;

#[tokio::main]
async fn main() -> Result<()> {
    let path = std::env::args()
        .nth(1)
        .context("usage: local-quote-bench <arb.toml> <aggregator.toml>")?;
    let app = std::env::args().nth(2).context("missing aggregator.toml")?;
    let file: lumagg_config::arbitrage::ArbitrageConfig = lumagg_config::load(path)?;
    file.validate()?;
    file.apply();
    let mut config = ArbConfig::from_env()?;
    config.local_quote_config = Some(app);
    let ctx = ArbContext::connect(config).await?;
    let base = std::env::args()
        .nth(4)
        .map(|s| router_engine::TokenId::from_str_auto(&s))
        .or_else(|| ctx.config.base_tokens.first().cloned())
        .context("no base token")?;
    let bridge = std::env::args()
        .nth(3)
        .map(|s| router_engine::TokenId::from_str_auto(&s))
        .or_else(|| ctx.config.base_tokens.get(1).cloned())
        .context("need a second base for bridge")?;
    let amounts = build_candidate_inputs(
        ctx.config.min_amount_in,
        ctx.config.max_amount_in_for(&base.canonical()),
        ctx.config.sample_count,
    );
    let begin = Instant::now();
    let pair = ctx
        .quote_client
        .local_market
        .as_ref()
        .context("local backend missing")?
        .prepare(&ctx.config, &base, &bridge)
        .await?;
    let prepare_ms = begin.elapsed().as_secs_f64() * 1000.0;
    let begin = Instant::now();
    let mut local = Vec::new();
    for &amount in &amounts {
        local.push(pair.quote(amount).await.ok());
    }
    let local_ms = begin.elapsed().as_secs_f64() * 1000.0;
    let begin = Instant::now();
    let mut comparisons = Vec::new();
    for (&amount, local) in amounts.iter().zip(&local) {
        let http = quote_round_trip(&ctx, &base, &bridge, amount).await.ok();
        let equal = match (local, &http) {
            (Some(a), Some(b)) => {
                a.amount_out == b.amount_out
                    && a.leg_out.route.total_expected_out == b.leg_out.route.total_expected_out
                    && a.pool_route_label() == b.pool_route_label()
                    && format!("{:?}", a.leg_out.step_sets) == format!("{:?}", b.leg_out.step_sets)
                    && format!("{:?}", a.leg_back.step_sets) == format!("{:?}", b.leg_back.step_sets)
            }
            _ => false,
        };
        comparisons.push(json!({"input": amount.to_string(), "equal": equal,
            "local_output":local.as_ref().map(|q|q.amount_out.to_string()),
            "http_output":http.as_ref().map(|q|q.amount_out.to_string())}));
    }
    println!(
        "{}",
        json!({"base":base.canonical(), "bridge":bridge.canonical(), "samples":amounts.len(), "prepare_ms":prepare_ms,
        "local_compute_ms":local_ms, "local_total_ms":prepare_ms+local_ms,
        "http_total_ms":begin.elapsed().as_secs_f64()*1000.0,
        "matches":comparisons.iter().filter(|r|r["equal"]==true).count(),
        "note":"Live HTTP can observe newer pool state than the frozen local batch", "comparisons":comparisons})
    );
    Ok(())
}
