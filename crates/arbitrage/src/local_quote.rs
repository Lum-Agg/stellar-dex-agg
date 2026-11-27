//! One topology and one Redis hydration per base/bridge sizing batch.
use crate::{bridge::RoundTripQuote, config::ArbConfig, invoke::path_to_steps, quote_client::LegQuote};
use anyhow::{ensure, Context, Result};
use dex_adapters::rpc::SorobanRpc;
use lumagg_config::aggregator::AggregatorConfig;
use market_snapshot::{
    pool_state_store::{build_pool_state_store, PoolStateStore},
    store::{RedisSnapshotStore, SnapshotStore},
    MarketSnapshot,
};
use router_engine::{
    path_finder::PathFinderConfig,
    pool_hydrate::{hydrate_paths, PoolHydrateConfig},
    split_optimizer::SplitConfig,
    Path, QuoteEngine, QuoteHydration, RouteRequest, TokenId,
};
use std::{
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::sync::Mutex;

struct Topology {
    snapshot: Arc<MarketSnapshot>,
    engine: Arc<QuoteEngine>,
    checked: Instant,
}

pub struct LocalMarket {
    snapshots: Arc<dyn SnapshotStore>,
    pools: Arc<dyn PoolStateStore>,
    rpc: SorobanRpc,
    paths: PathFinderConfig,
    splits: SplitConfig,
    topology: Mutex<Option<Topology>>,
}

impl LocalMarket {
    pub fn from_config(config: &ArbConfig) -> Result<Self> {
        ensure!(
            config.max_splits == 1 && !config.on_chain_validate && config.optimize_amount,
            "local sizing requires max_splits=1, on_chain_validate=false, optimize_amount=true"
        );
        let app: AggregatorConfig =
            lumagg_config::load(config.local_quote_config.as_ref().context("local config missing")?)?;
        app.validate_cluster()?;
        let redis = app.redis.as_ref().context("local sizing requires Redis")?;
        let r = &app.routing;
        // Sizing never uses the API's optional RPC fallback. Missing Redis pools
        // are excluded by the shared engine rather than causing per-sample RPC.
        ensure!(
            config.max_hops <= r.max_hops.unwrap_or(3),
            "local max_hops exceeds API routing limit"
        );
        let paths = PathFinderConfig {
            max_hops: r.max_hops.unwrap_or(3),
            max_multi_hop_paths: r.max_multi_hop_paths.unwrap_or(50),
            max_direct_paths: r.max_direct_paths.unwrap_or(0),
            excluded_tokens: r
                .excluded_tokens
                .clone()
                .unwrap_or_default()
                .iter()
                .map(|s| TokenId::from_str_auto(s.trim()))
                .collect(),
            ..PathFinderConfig::default()
        };
        let splits = SplitConfig {
            split_threshold_bps: r.split_threshold_bps.unwrap_or(5),
            split_competitive_delta_bps: r.split_competitive_delta_bps.unwrap_or(50),
            min_split_fraction_bps: r.min_split_fraction_bps.unwrap_or(5),
            max_splits: r.max_splits.unwrap_or(3),
            ..SplitConfig::default()
        };
        Ok(Self {
            snapshots: Arc::new(RedisSnapshotStore::new(&redis.url)),
            pools: Arc::new(build_pool_state_store(&redis.url)?),
            rpc: SorobanRpc::new(&app.network.rpc_url, &app.network.passphrase),
            paths,
            splits,
            topology: Mutex::new(None),
        })
    }

    async fn topology(&self) -> Result<(Arc<MarketSnapshot>, Arc<QuoteEngine>)> {
        let mut current = self.topology.lock().await;
        if current
            .as_ref()
            .map_or(true, |t| t.checked.elapsed() >= Duration::from_millis(500))
        {
            // Failure never extends an old topology's freshness or silently switches to HTTP.
            let snapshot = self.snapshots.load_current_snapshot().await?;
            if current
                .as_ref()
                .map_or(true, |t| t.snapshot.version != snapshot.version)
            {
                let engine =
                    router_engine::snapshot::build_engine(&snapshot, self.paths.clone(), self.splits.clone()).await;
                *current = Some(Topology {
                    snapshot: Arc::new(snapshot),
                    engine: Arc::new(engine),
                    checked: Instant::now(),
                });
            } else if let Some(t) = current.as_mut() {
                t.checked = Instant::now();
            }
        }
        let t = current.as_ref().context("no local topology")?;
        Ok((t.snapshot.clone(), t.engine.clone()))
    }

    pub async fn prepare(&self, config: &ArbConfig, base: &TokenId, bridge: &TokenId) -> Result<LocalPair> {
        let request = request(config, base, bridge, config.min_amount_in);
        self.prepare_request(request).await
    }

    async fn prepare_request(&self, request: RouteRequest) -> Result<LocalPair> {
        let (snapshot, engine) = self.topology().await?;
        let out_paths = engine.find_candidate_paths(&request).await;
        let back_paths = engine.find_candidate_paths(&request_for_reverse(&request)).await;
        let paths: Vec<_> = out_paths.iter().chain(&back_paths).cloned().collect();
        let (hydration, _, _, age) = hydrate_paths(
            &engine,
            &paths,
            self.pools.as_ref(),
            &self.rpc,
            &PoolHydrateConfig {
                rpc_hydrate_enabled: false,
                max_rpc_pools: 0,
            },
        )
        .await;
        Ok(LocalPair {
            snapshot,
            engine,
            hydration,
            out_paths,
            back_paths,
            request,
            started: Instant::now(),
            pool_age_ms: age,
        })
    }
}

fn request(config: &ArbConfig, base: &TokenId, bridge: &TokenId, amount: u128) -> RouteRequest {
    RouteRequest {
        token_in: base.clone(),
        token_out: bridge.clone(),
        amount_in: amount,
        slippage_bps: Some(config.slippage_bps),
        max_hops: Some(config.max_hops),
        max_splits: Some(1),
        prefer_soroban: Some(true),
    }
}

fn request_for_reverse(request: &RouteRequest) -> RouteRequest {
    RouteRequest {
        token_in: request.token_out.clone(),
        token_out: request.token_in.clone(),
        ..request.clone()
    }
}

pub struct LocalPair {
    snapshot: Arc<MarketSnapshot>,
    engine: Arc<QuoteEngine>,
    hydration: QuoteHydration,
    out_paths: Vec<Path>,
    back_paths: Vec<Path>,
    request: RouteRequest,
    started: Instant,
    pool_age_ms: Option<u64>,
}

impl LocalPair {
    pub fn refresh_freshness(&self, quote: &mut RoundTripQuote) {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis() as u64;
        for leg in [&mut quote.leg_out, &mut quote.leg_back] {
            leg.snapshot_age_ms = Some(now.saturating_sub(self.snapshot.generated_at_ms));
            leg.pool_state_age_ms = self
                .pool_age_ms
                .map(|a| a.saturating_add(self.started.elapsed().as_millis() as u64));
        }
    }

    async fn leg(&self, request: &RouteRequest, paths: &[Path]) -> Result<LegQuote> {
        let route = self
            .engine
            .get_route_with_paths(request, paths, Some(&self.hydration))
            .await;
        ensure!(route.sub_orders.len() == 1, "local sizing found no single route");
        let steps = path_to_steps(&route.sub_orders[0].path, &self.snapshot, &self.hydration)?;
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)?
            .as_millis() as u64;
        Ok(LegQuote {
            minimum_out: route.minimum_out,
            route,
            step_sets: vec![steps],
            snapshot_age_ms: Some(now.saturating_sub(self.snapshot.generated_at_ms)),
            pool_state_age_ms: self
                .pool_age_ms
                .map(|a| a.saturating_add(self.started.elapsed().as_millis() as u64)),
        })
    }

    pub async fn quote(&self, amount_in: u128) -> Result<RoundTripQuote> {
        ensure!(amount_in > 0, "amount_in must be positive");
        let out = RouteRequest {
            amount_in,
            ..self.request.clone()
        };
        let leg_out = self.leg(&out, &self.out_paths).await?;
        let back = RouteRequest {
            amount_in: leg_out.route.total_expected_out,
            ..request_for_reverse(&out)
        };
        ensure!(back.amount_in > 0, "zero bridge output");
        let leg_back = self.leg(&back, &self.back_paths).await?;
        Ok(RoundTripQuote {
            base: out.token_in,
            bridge: out.token_out,
            amount_in,
            amount_out: leg_back.route.total_expected_out,
            minimum_out: leg_back.minimum_out,
            leg_out,
            leg_back,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use market_snapshot::{pool_state_store::XykPoolStateValue, SourceSnapshot, TradingPairSnapshot};
    use std::collections::HashMap;

    async fn fixture() -> LocalPair {
        let base = TokenId::from_str_auto(crate::economics::XLM_SAC);
        let bridge = TokenId::from_str_auto(crate::economics::USDC_SAC);
        let snapshot = MarketSnapshot::from_sources(
            "test",
            1,
            "mainnet",
            vec![SourceSnapshot {
                source: "soroswap".into(),
                pairs: vec![TradingPairSnapshot {
                    token_a: base.canonical(),
                    token_b: bridge.canonical(),
                    pool_address: "pool".into(),
                    fee_bps: 30,
                }],
            }],
        );
        let engine = Arc::new(
            router_engine::snapshot::build_engine(&snapshot, PathFinderConfig::default(), SplitConfig::default()).await,
        );
        let request = RouteRequest {
            token_in: base.clone(),
            token_out: bridge.clone(),
            amount_in: 100_000_000,
            slippage_bps: Some(0),
            max_hops: Some(2),
            max_splits: Some(1),
            prefer_soroban: Some(true),
        };
        let out_paths = engine.find_candidate_paths(&request).await;
        let back_paths = engine.find_candidate_paths(&request_for_reverse(&request)).await;
        let pool = XykPoolStateValue::new(
            "soroswap",
            "pool",
            &base.canonical(),
            &bridge.canonical(),
            30,
            100_000_000_000,
            20_000_000_000,
        );
        let hydration = QuoteHydration {
            xyk_pools: HashMap::from([(QuoteHydration::xyk_pool_key("soroswap", "pool"), pool)]),
            ..Default::default()
        };
        LocalPair {
            snapshot: Arc::new(snapshot),
            engine,
            hydration,
            out_paths,
            back_paths,
            request,
            started: Instant::now(),
            pool_age_ms: Some(25),
        }
    }

    #[tokio::test]
    async fn forty_samples_match_shared_engine_and_preserve_metadata() {
        let pair = fixture().await;
        for amount in crate::optimize::build_candidate_inputs(100_000_000, 20_000_000_000, 40) {
            let q = pair.quote(amount).await.unwrap();
            let req = RouteRequest {
                amount_in: amount,
                ..pair.request.clone()
            };
            let out = pair
                .engine
                .get_route_with_paths(&req, &pair.out_paths, Some(&pair.hydration))
                .await;
            let back = pair
                .engine
                .get_route_with_paths(
                    &RouteRequest {
                        amount_in: out.total_expected_out,
                        ..request_for_reverse(&req)
                    },
                    &pair.back_paths,
                    Some(&pair.hydration),
                )
                .await;
            assert_eq!(q.amount_out, back.total_expected_out);
            assert_eq!(q.leg_out.route.total_expected_out, out.total_expected_out);
            assert_eq!(q.leg_back.route.total_amount_in, q.leg_out.route.total_expected_out);
            assert!(q.leg_out.pool_state_age_ms.unwrap() >= 25);
            assert_eq!(q.leg_out.step_sets[0][0].in_idx, 0);
            assert_eq!(q.leg_back.step_sets[0][0].in_idx, 1);
        }
    }

    #[tokio::test]
    async fn empty_or_zero_quotes_are_rejected() {
        let mut pair = fixture().await;
        assert!(pair.quote(0).await.is_err());
        pair.hydration = QuoteHydration::default();
        assert!(pair.quote(100_000_000).await.is_err());
    }

    #[tokio::test]
    async fn batch_freezes_pool_state_but_next_batch_sees_updates() {
        use market_snapshot::{pool_state_store::MemoryPoolStateStore, store::MemorySnapshotStore};
        let initial = fixture().await;
        let snapshots = MemorySnapshotStore::shared();
        snapshots.publish_snapshot(&initial.snapshot).await.unwrap();
        let pools = MemoryPoolStateStore::shared();
        let mut values: Vec<_> = initial.hydration.xyk_pools.values().cloned().collect();
        pools.set_xyk_batch(&values).await.unwrap();
        let market = LocalMarket {
            snapshots,
            pools: pools.clone(),
            rpc: SorobanRpc::new("http://127.0.0.1:1", "test"),
            paths: PathFinderConfig::default(),
            splits: SplitConfig::default(),
            topology: Mutex::new(None),
        };
        let batch = market.prepare_request(initial.request.clone()).await.unwrap();
        let before = batch.quote(100_000_000).await.unwrap();
        values[0].reserve_a *= 2;
        pools.set_xyk_batch(&values).await.unwrap();
        let same_batch = batch.quote(100_000_000).await.unwrap();
        assert_eq!(
            before.leg_out.route.total_expected_out,
            same_batch.leg_out.route.total_expected_out
        );
        let next = market.prepare_request(initial.request.clone()).await.unwrap();
        assert_ne!(
            before.leg_out.route.total_expected_out,
            next.quote(100_000_000).await.unwrap().leg_out.route.total_expected_out
        );
    }
}
