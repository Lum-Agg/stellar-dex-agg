use crate::{path_finder::PathFinderConfig, split_optimizer::SplitConfig, QuoteEngine, TokenId, TradingPair};
use market_snapshot::MarketSnapshot;
use std::collections::HashMap;

pub fn sanitize_pairs(source: &str, pairs: Vec<TradingPair>) -> Vec<TradingPair> {
    if source != "aquarius" {
        return pairs;
    }
    let mut counts = HashMap::new();
    for pair in &pairs {
        *counts.entry(pair.pool_address.clone()).or_insert(0usize) += 1;
    }
    pairs.into_iter().filter(|p| counts[&p.pool_address] == 1).collect()
}

pub async fn build_engine(snapshot: &MarketSnapshot, paths: PathFinderConfig, splits: SplitConfig) -> QuoteEngine {
    let engine = QuoteEngine::new(paths, splits);
    for source in &snapshot.sources {
        let pairs = source
            .pairs
            .iter()
            .map(|p| TradingPair {
                token_a: TokenId::from_str_auto(&p.token_a),
                token_b: TokenId::from_str_auto(&p.token_b),
                source: source.source.clone(),
                pool_address: p.pool_address.clone(),
                fee_bps: p.fee_bps,
                reserve_a: None,
                reserve_b: None,
            })
            .collect();
        engine
            .update_pairs_from_cache(&source.source, &sanitize_pairs(&source.source, pairs))
            .await;
    }
    engine
}
