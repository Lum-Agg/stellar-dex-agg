//! Fire-and-forget tx submit (stellar-arb TxExecutor pattern).

use {
    crate::{
        dedup::round_trip_dedup_key, execute::try_execute_opportunity, runtime::SharedRuntime, scanner::ArbOpportunity,
    },
    anyhow::Result,
    async_trait::async_trait,
    burberry::Executor,
    tracing::{debug, warn},
};

pub struct TxExecutor {
    runtime: SharedRuntime,
}

impl TxExecutor {
    pub fn new(runtime: SharedRuntime) -> Self {
        Self { runtime }
    }
}

#[async_trait]
impl Executor<ArbOpportunity> for TxExecutor {
    fn name(&self) -> &str {
        "TxExecutor"
    }

    async fn execute(&self, opp: ArbOpportunity) -> Result<()> {
        debug!(route = %opp.route_label, "executor received opportunity");
        let runtime = self.runtime.clone();

        tokio::spawn(async move {
            use crate::funnel::{Outcome, Stage};
            let dispatch = runtime.stats.funnel.start(
                Stage::Dispatch,
                &opp.quote.base.canonical(),
                &opp.quote.bridge.canonical(),
            );
            let Some(pool) = &runtime.caller_pool else {
                dispatch.finish(Outcome::Disabled);
                return;
            };

            let path_key = round_trip_dedup_key(&opp.quote);
            let reserved = if runtime.submit_enabled() {
                let mut cache = runtime.path_cache.lock().await;
                if !cache.try_reserve(path_key.clone()) {
                    dispatch.finish(Outcome::Duplicate);
                    runtime
                        .stats
                        .txs_dedup_skipped
                        .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    return;
                }
                true
            } else {
                false
            };

            let ctx = match runtime.connect().await {
                Ok(c) => c,
                Err(e) => {
                    dispatch.finish(Outcome::Error);
                    if reserved {
                        runtime.path_cache.lock().await.release(&path_key);
                    }
                    warn!(route = %opp.route_label, error = %e, "executor connect failed");
                    return;
                }
            };
            dispatch.finish(Outcome::Passed);

            match try_execute_opportunity(
                &ctx,
                &opp,
                pool,
                runtime.stats.clone(),
                runtime.profit.clone(),
                runtime.submission_ledger.clone(),
                runtime.dry_run(),
            )
            .await
            {
                Ok(true) if reserved => {
                    runtime.path_cache.lock().await.mark_submitted(path_key);
                }
                Ok(_) => {
                    if reserved {
                        runtime.path_cache.lock().await.release(&path_key);
                    }
                }
                Err(e) => {
                    if reserved {
                        runtime.path_cache.lock().await.release(&path_key);
                    }
                    warn!(route = %opp.route_label, error = %e, "round_trip_swap pipeline failed");
                }
            }
        });

        Ok(())
    }
}
