# Submission validity and unresolved results

New arbitrage envelopes expire 120 seconds after construction, including time
spent simulating and assembling them. This bounds stale signed transactions;
it does not change an already signed envelope or cancel an old transaction.

Foreground confirmation still polls for up to 30 seconds. A timeout or RPC
`NOT_FOUND` is not an on-chain failure. Unresolved records retain unknown actual
outputs and fees. Recovery retries after 30, 60, 120, 240, 480, and 960 seconds,
then at most once every 1800 seconds per record. History gaps retain the existing
3600-second retry. Final chain results remain the only source of actual fees.

The ledger currently does not persist the signed envelope, its time bounds, or
its sequence. Consequently neither elapsed wall time nor a Horizon 404 alone
can safely finalize historical unknown records as expired or fee-free. A future
history recovery mechanism needs explicit inclusion/non-inclusion evidence.
