# Aquarius mixed-precision quote investigation

## Read-only evidence (2026-12-16)

A quote for 10 XLM selected Soroswap XLM/USDC followed by Aquarius
USDC/yUSDT and yUSDT/USDT0. The API predicted about 3.117 USDT0. An independent
AXIS quote then suggested about 26.38 XLM returned. This was an indicative
cross-venue quote, never a successful trade or a gas-adjusted opportunity.

Independent mainnet RPC calls found:

- The first hop returned about 1.1662506 USDC at the observed state.
- Pool `CCCPRQ475IAG3SETBL5VTQDH7OPKW7PJMPDXN745QIPTQ2GDML34WFRS`
  has yUSDT first and USDC second. yUSDT reports 6 decimals, USDC 7.
- Its reported reserves were `[25964818888, 18744]`, amplification `1500`,
  fee `10` basis points. `estimate_swap(1, 0, 11662506)` failed with contract
  error 209. Inputs 100 and 18744 failed too.
- Aquarius stableswap source defines error 209 as `MaxIterationsReached`.
  Normalizing the fixture with `[6, 7]` decimals reproduces non-convergence
  locally. Treating both tokens as seven-decimal instead produces a quote.

The original API returned `on_chain_validated: true` even when the second hop's
estimate failed and the implementation fell back to the local quote. It was
reporting the requested mode, not successful validation.

## Local changes

1. Aquarius discovery reads and caches stable-pool token decimals. They are
   carried through all worker publication paths, the shared pool-state store,
   and quote hydration. Volatile raw-reserve math needs no decimal scaling.
2. Stable quotes use the actual decimals. Unknown/legacy precision metadata
   does not default to seven; it produces no stable quote.
3. StableSwap invariant and output iterations must converge within 255 steps.
   Non-convergence, invalid inputs or checked-u128 arithmetic overflow produce
   no quote. This implementation can conservatively reject states requiring
   wider intermediate arithmetic; it never substitutes saturated values.
4. On-chain validation reports a completeness boolean. The API returns true
   only when every selected sub-route has a positive chain quote; missing
   indices, unsupported venues, errors and partial success do not qualify.
   Existing local fallback behavior is retained but marked false, not validated.

Passing hop validation is still not an atomic simulation of the entire route.
In particular, consumers needing verified execution must reject a false flag
and still simulate the complete transaction before submission.

## Verification and rollout

Offline regressions cover the live pool fixture, mixed 6/7-decimal pricing,
missing metadata, arithmetic failures, unchanged successful validation, RPC
failure, unsupported routes and partially validated splits. No transactions
were signed or broadcast during the investigation.

No production deployment is part of this investigation. A later rollout needs
the worker to publish the new precision metadata before API/bot consumers are
restarted. Check the Redis records for nonempty correctly ordered `decimals`;
old records remain readable but stable routes using unknown precision are
excluded until refreshed. The API and local-mode arb bot both need the updated
quote implementation. No Soroban contract upgrade is required for these fixes.
