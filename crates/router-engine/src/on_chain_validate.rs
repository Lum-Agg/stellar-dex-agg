//! Re-quote selected routes hop-by-hop using on-chain pool math.

use {
    crate::{quote_engine::QuoteEngine, types::OptimalRoute},
    dex_adapters::{on_chain_quote, rpc::SorobanRpc},
    tracing::{debug, warn},
};

const SPLIT_MIN_OUTPUT_EXTRA_BPS: u32 = 150;

fn apply_slippage(amount: u128, slippage_bps: u32) -> u128 {
    amount * (10_000 - slippage_bps as u128) / 10_000
}

fn apply_minimum_out(amount: u128, slippage_bps: u32, is_split: bool) -> u128 {
    if is_split {
        let extra = SPLIT_MIN_OUTPUT_EXTRA_BPS.min(10_000u32.saturating_sub(slippage_bps));
        apply_slippage(amount, slippage_bps.saturating_add(extra))
    } else {
        apply_slippage(amount, slippage_bps)
    }
}

/// Replace local hop amounts with on-chain `estimate_swap` / fresh Soroswap
/// reserves. The boolean is true only when every sub-route was validated.
pub async fn apply_on_chain_hop_validation(
    rpc: &SorobanRpc,
    engine: &QuoteEngine,
    mut route: OptimalRoute,
    slippage_bps: u32,
) -> (OptimalRoute, bool) {
    if route.sub_orders.is_empty() {
        return (route, false);
    }

    let mut total_out = 0u128;
    let mut adjusted = false;
    let mut any_validated = false;
    let mut all_validated = true;

    for sub in &mut route.sub_orders {
        let local_out = sub.expected_amount_out;
        let mut in_indices = Vec::with_capacity(sub.path.hops);
        let mut out_indices = Vec::with_capacity(sub.path.hops);
        let mut indices_ok = true;

        for i in 0..sub.path.hops {
            let token_in = &sub.path.tokens[i];
            let token_out = &sub.path.tokens[i + 1];
            let pool = &sub.path.pool_addresses[i];
            match engine.get_pool_indices(pool, token_in, token_out).await {
                Some((in_idx, out_idx)) => {
                    in_indices.push(in_idx);
                    out_indices.push(out_idx);
                }
                None => {
                    warn!(
                        pool,
                        token_in = %token_in.canonical(),
                        token_out = %token_out.canonical(),
                        "on-chain validate: missing pool indices"
                    );
                    indices_ok = false;
                    break;
                }
            }
        }

        if !indices_ok {
            all_validated = false;
            total_out = total_out.saturating_add(local_out);
            continue;
        }

        let tokens: Vec<String> = sub.path.tokens.iter().map(|t| t.canonical()).collect();
        match on_chain_quote::path_amount_out_on_chain(
            rpc,
            &sub.path.sources,
            &sub.path.pool_addresses,
            &tokens,
            &in_indices,
            &out_indices,
            sub.amount_in,
        )
        .await
        {
            Ok(Some(chain_out)) if chain_out > 0 => {
                any_validated = true;
                if chain_out != local_out {
                    warn!(
                        source = %sub.path.sources.join("+"),
                        local_out,
                        chain_out,
                        delta = local_out as i128 - chain_out as i128,
                        "on-chain hop validation adjusted sub-order output"
                    );
                    adjusted = true;
                }
                sub.expected_amount_out = chain_out;
                total_out = total_out.saturating_add(chain_out);
            }
            Ok(_) => {
                all_validated = false;
                debug!(
                    source = %sub.path.sources.join("+"),
                    amount_in = sub.amount_in,
                    "on-chain hop validation failed; keeping local quote"
                );
                total_out = total_out.saturating_add(local_out);
            }
            Err(e) => {
                all_validated = false;
                warn!(
                    source = %sub.path.sources.join("+"),
                    error = %e,
                    "on-chain hop validation error; keeping local quote"
                );
                total_out = total_out.saturating_add(local_out);
            }
        }
    }

    if any_validated && adjusted {
        route.total_expected_out = total_out;
        route.minimum_out = apply_minimum_out(total_out, slippage_bps, route.is_split);
        if let Some(debug) = route.debug.as_mut() {
            debug.split_total_out = Some(total_out);
        }
    }

    (route, all_validated)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        path_finder::PathFinderConfig,
        split_optimizer::SplitConfig,
        types::{Path, SubOrder, TokenId, TradingPair},
    };
    use stellar_xdr::curr::{Limits, ScVal, UInt128Parts, WriteXdr};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    const POOL: &str = "CCCPRQ475IAG3SETBL5VTQDH7OPKW7PJMPDXN745QIPTQ2GDML34WFRS";

    async fn fake_rpc(outputs: Vec<Option<u128>>) -> (SorobanRpc, tokio::task::JoinHandle<()>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let task = tokio::spawn(async move {
            for output in outputs {
                let (mut socket, _) = listener.accept().await.unwrap();
                let mut bytes = Vec::new();
                loop {
                    let mut buf = [0; 4096];
                    let n = socket.read(&mut buf).await.unwrap();
                    assert!(n > 0);
                    bytes.extend_from_slice(&buf[..n]);
                    if let Some(end) = bytes.windows(4).position(|x| x == b"\r\n\r\n") {
                        let headers = String::from_utf8_lossy(&bytes[..end]).to_ascii_lowercase();
                        let len: usize = headers
                            .lines()
                            .find_map(|s| s.strip_prefix("content-length:").map(str::trim))
                            .unwrap()
                            .parse()
                            .unwrap();
                        if bytes.len() >= end + 4 + len {
                            break;
                        }
                    }
                }
                let result = match output {
                    Some(value) => serde_json::json!({"results": [{"xdr": ScVal::U128(UInt128Parts {
                        hi: (value >> 64) as u64, lo: value as u64,
                    }).to_xdr_base64(Limits::none()).unwrap()}]}),
                    None => serde_json::json!({"error": "HostError: Error(Contract, #209)"}),
                };
                let body = serde_json::json!({"jsonrpc": "2.0", "id": 1, "result": result}).to_string();
                let response = format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}", body.len(), body);
                socket.write_all(response.as_bytes()).await.unwrap();
            }
        });
        (
            SorobanRpc::new(&url, "Public Global Stellar Network ; September 2015"),
            task,
        )
    }

    async fn fixture(source: &str, with_indices: bool, split: bool) -> (QuoteEngine, OptimalRoute) {
        let engine = QuoteEngine::new(PathFinderConfig::default(), SplitConfig::default());
        let a = TokenId::from_str_auto("A");
        let b = TokenId::from_str_auto("B");
        if with_indices {
            engine
                .update_pairs_from_cache(
                    source,
                    &[TradingPair {
                        token_a: a.clone(),
                        token_b: b.clone(),
                        source: source.into(),
                        pool_address: POOL.into(),
                        fee_bps: 10,
                        reserve_a: Some(1000),
                        reserve_b: Some(1000),
                    }],
                )
                .await;
        }
        let sub = SubOrder {
            path: Path {
                tokens: vec![a, b],
                sources: vec![source.into()],
                pool_addresses: vec![POOL.into()],
                hops: 1,
            },
            amount_in: 100,
            expected_amount_out: 100,
            fraction: 1.0,
        };
        let subs = if split { vec![sub.clone(), sub] } else { vec![sub] };
        let total = if split { 200 } else { 100 };
        (
            engine,
            OptimalRoute {
                sub_orders: subs,
                total_amount_in: total,
                total_expected_out: total,
                price_impact_bps: 0,
                is_split: split,
                improvement_bps: 0,
                minimum_out: total,
                compute_time_ms: 0,
                debug: None,
            },
        )
    }

    #[tokio::test]
    async fn success_is_reported_even_when_output_is_unchanged() {
        for value in [100, 105] {
            let (rpc, task) = fake_rpc(vec![Some(value)]).await;
            let (engine, route) = fixture("aquarius", true, false).await;
            let (route, complete) = apply_on_chain_hop_validation(&rpc, &engine, route, 50).await;
            assert!(complete);
            assert_eq!(route.total_expected_out, value);
            task.await.unwrap();
        }
    }

    #[tokio::test]
    async fn failed_pool_estimate_keeps_fallback_but_never_claims_validation() {
        let (rpc, task) = fake_rpc(vec![None]).await;
        let (engine, route) = fixture("aquarius", true, false).await;
        let (route, complete) = apply_on_chain_hop_validation(&rpc, &engine, route, 50).await;
        assert!(!complete);
        assert_eq!(route.total_expected_out, 100);
        task.await.unwrap();
    }

    #[tokio::test]
    async fn partial_split_validation_does_not_claim_full_success() {
        let (rpc, task) = fake_rpc(vec![Some(105), None]).await;
        let (engine, route) = fixture("aquarius", true, true).await;
        let (route, complete) = apply_on_chain_hop_validation(&rpc, &engine, route, 50).await;
        assert!(!complete);
        assert_eq!(route.total_expected_out, 205);
        assert_eq!(route.minimum_out, apply_minimum_out(205, 50, true));
        task.await.unwrap();
    }

    #[tokio::test]
    async fn unsupported_missing_indices_and_empty_routes_are_not_validated() {
        let rpc = SorobanRpc::new("http://127.0.0.1:1", "unused");
        for (source, indices, empty) in [
            ("phoenix", true, false),
            ("aquarius", false, false),
            ("aquarius", true, true),
        ] {
            let (engine, mut route) = fixture(source, indices, false).await;
            if empty {
                route.sub_orders.clear();
            }
            assert!(!apply_on_chain_hop_validation(&rpc, &engine, route, 50).await.1);
        }
    }
}
