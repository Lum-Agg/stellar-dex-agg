# AXIS read-only spread probe

This standalone Python 3 script observes quotes, not executable trades. It is not
part of the running bot. No keys, RPC simulation, transaction building, approvals,
signing, broadcast, contract upgrade or production configuration changes occur.
Only public HTTP GET requests are made.

```sh
python3 -m unittest discover -s scripts -p 'test_probe_axis_spreads.py'
python3 scripts/probe-axis-spreads.py > /tmp/axis-spreads.jsonl
# Short, explicitly bounded sampling; amounts are base tokens, not raw units.
python3 scripts/probe-axis-spreads.py --base USDC --bridges XLM,AQUA,EURC \
  --amounts 1,5,10 --rounds 3 --interval 30 > /tmp/axis-usdc-spreads.jsonl
```

The default is one round, with 10/50/100 XLM and seven bridge assets, testing
AXIS-to-AMM and AMM-to-AXIS round trips. Token contracts and decimals come from
AXIS `/contract`; ambiguous symbols and unknown decimals fail closed. LumAgg is
queried with `prefer_soroban=1` and without on-chain validation. Returned paths
are checked for matching endpoints and AMM sources; they are not simulated.

Each JSON line records a sample (including failed quotes), token decimals,
raw integer amounts as strings, AXIS ledger and order IDs, LumAgg snapshot/pool
ages, and elapsed time. The second leg is quoted using the first leg's output.
AXIS input rounding can leave base tokens unspent: these are retained in base
balance accounting, not discarded. Bridge-token residue is shown separately and
never silently converted into base profit.

`base_only_gross_raw` is the change in base tokens before gas, ignoring any
bridge-token residue. It is NOT net profit. `net_after_gas_raw` is always null.
Positive observations with both AMM ages present and, conservatively adding the
whole request-pair duration to each age, within `--max-age-ms`, and
the pair of requests within `--max-span-ms` are `candidate_unverified`, never
"profitable trades". Defaults are 20 seconds and 10 seconds, respectively.

The two quotes are not simultaneous and can refer to different states. AXIS
ledger freshness is not checked against an independent RPC. The return-leg
quote does not model the first leg's impact on any shared pool/order; thus
shared liquidity can make the combined quote misleading. External API errors,
missing liquidity and malformed responses remain errors, never zero prices.
Requests have a timeout; no background tasks or unbounded retry loop is started.

Before enabling execution, a separate integration must carry maker order IDs,
handle allowances and nested auth, complete order footprints, and simulate the
ENTIRE combined route with an on-chain profit floor and actual resource-fee
estimate. This probe cannot establish executable profitability or recommend an
automatic investment amount.

API schema: <https://axis.markets/docs/developers/api/rest/>.
