# In-process arbitrage sizing

The default scanner uses the HTTP quote API. To opt into in-process sizing:

```toml
[network]
local_quote_config = "/opt/stellar-dex-aggregator/deploy/aggregator.toml"
```

The equivalent environment variable is `ARB_LOCAL_QUOTE_CONFIG`. The referenced
aggregator TOML supplies Redis, routing exclusions, and path/split limits. It is
read at startup. Restart after changing it. Local sizing currently requires
`max_splits = 1`, `optimize_amount = true`, and `on_chain_validate = false`.

Each base/bridge batch reuses one topology, both sets of candidate paths, and one
hydration overlay for every sample. Pool state is fetched again for the next
batch. Topology is checked at most every 500 ms. Missing snapshots skip the pair;
there is no silent HTTP fallback. The local scanner never uses RPC hydration,
even when the public API enables that fallback. Missing Redis pools are skipped.
Freshness includes elapsed batch time; vault caps and execution fee/profit gates
remain unchanged. Final transaction simulation is still mandatory in the normal
production execution path. This feature removes HTTP from *size sampling*, not
all bot network traffic:

- A selected candidate is refreshed through the quote API before execution. In
  the current configuration it is then quoted again with on-chain hop validation
  enabled. With one split, these are normally two round trips / four HTTP quote
  calls, not another 40-point search. Either check can reject the candidate early.
- Transaction preparation separately calls Stellar RPC `simulateTransaction`,
  followed by the existing actual-output and post-fee net-profit gates.
- If an optimized amount fails simulated break-even, the existing fallback can
  fetch a probe-size round-trip quote over HTTP before retrying simulation.
- The periodic XLM fee-conversion price refresh uses an external HTTP price
  reference first, falling back to a single XLM-to-USDC quote API request.
- Vault balances, account sequences, submission, and confirmation still need
  Stellar RPC. Local sizing itself still reads Redis; it is not offline mode.

Read-only benchmark (does not load signers or submit transactions):

```sh
local-quote-bench deploy/arbitrage.toml deploy/aggregator.toml
# Optional bridge and base contract IDs can follow the two file paths.
```

It compares the first two configured base assets over the configured samples,
including the preparation cost in `local_total_ms`. Live HTTP requests may see
newer pools than the frozen local batch. Differences are reported, not ignored.
Do not enable production local sizing until the comparisons and simulation
results are understood. Removing `local_quote_config` restores HTTP sizing.
