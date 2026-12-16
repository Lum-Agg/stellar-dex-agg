#!/usr/bin/env python3
"""Read-only AXIS/AMM round-trip quotes. No signing, transaction building or submission."""
import argparse
from collections import Counter
from datetime import datetime, timezone
from decimal import Decimal, localcontext
import json
import sys
import time
from urllib.parse import urlencode, urlsplit
from urllib.request import Request, urlopen


def raw_int(value, positive=False):
    text = str(value)
    if not text.isascii() or not text.isdecimal():
        raise ValueError("expected unsigned integer base units")
    result = int(text)
    if positive and result == 0:
        raise ValueError("zero quote amount")
    return result


def to_units(text, decimals):
    with localcontext() as ctx:
        ctx.prec = 100
        amount = Decimal(text) * (Decimal(10) ** decimals)
        if not amount.is_finite() or amount <= 0 or amount != amount.to_integral_value():
            raise ValueError("amount must be positive and exactly representable in base units")
        return int(amount)


class Client:
    def __init__(self, axis, lumagg, timeout):
        for url in (axis, lumagg):
            parsed = urlsplit(url)
            if parsed.scheme not in ("http", "https") or not parsed.netloc or parsed.query or parsed.fragment:
                raise ValueError("API base must be an HTTP(S) URL without query/fragment")
        self.urls = {"axis": axis.rstrip("/"), "lumagg": lumagg.rstrip("/")}
        self.timeout = timeout

    def get(self, venue, path, params=None):
        # All available operations are GETs on public read-only endpoints.
        url = self.urls[venue] + path + ("?" + urlencode(params) if params else "")
        request = Request(url, method="GET", headers={"User-Agent": "LumAgg-readonly-axis-probe/1"})
        with urlopen(request, timeout=self.timeout) as response:
            data = response.read(2_000_001)
            if len(data) > 2_000_000:
                raise ValueError("API response exceeds size limit")
            return json.loads(data)

    def quote(self, venue, selling, buying, amount):
        started = time.monotonic()
        if venue == "axis":
            payload = self.get(venue, "/quote", {
                "sellingAsset": selling, "buyingAsset": buying,
                "amount": str(amount), "direction": "strict_send",
            })
        else:
            payload = self.get(venue, "/api/v1/quote", {
                "token_in": selling, "token_out": buying, "amount_in": str(amount),
                "prefer_soroban": 1, "on_chain_validate": 0,
            })
        quote = normalize(venue, payload, selling, buying, amount)
        quote["elapsed_ms"] = int((time.monotonic() - started) * 1000)
        return quote


def normalize(venue, payload, selling, buying, amount):
    if venue == "axis":
        if payload.get("status") != "success" or not payload.get("paths"):
            raise ValueError("AXIS: " + str(payload.get("error", payload.get("status"))))
        if (payload.get("sellingAsset"), payload.get("buyingAsset")) != (selling, buying):
            raise ValueError("AXIS asset mismatch")
        route = payload["paths"][0]
        sold, bought = raw_int(route["sold"], True), raw_int(route["bought"], True)
        path = route["path"]
        current = selling
        for hop in path:
            if hop["selling"] != current or not hop["orders"]:
                raise ValueError("AXIS disconnected path or missing order IDs")
            current = hop["buying"]
            for order in hop["orders"]:
                if raw_int(order) >= 2**128:
                    raise ValueError("AXIS order ID exceeds u128")
        if not path or current != buying:
            raise ValueError("AXIS wrong destination")
        metadata = {"ledger": raw_int(payload["ledger"], True), "path": path}
    else:
        if not payload.get("success") or not payload.get("data"):
            raise ValueError("LumAgg: " + str(payload.get("error", "missing quote")))
        data = payload["data"]
        sold, bought = raw_int(data["amount_in"], True), raw_int(data["expected_output"], True)
        routes = data["sub_routes"]
        if not routes or sum(raw_int(r["amount_in"], True) for r in routes) != sold:
            raise ValueError("LumAgg split input mismatch")
        for route in routes:
            if route["path"][0] != selling or route["path"][-1] != buying:
                raise ValueError("LumAgg asset mismatch")
            if not route["dex_types"] or any(d not in {"aquarius", "aquarius_clmm", "soroswap", "phoenix", "sushi", "comet"} for d in route["dex_types"]):
                raise ValueError("non-AMM or unknown LumAgg source")
        if sold != amount:
            raise ValueError("LumAgg input differs from request")
        metadata = {k: data.get(k) for k in (
            "snapshot_version", "snapshot_age_ms", "pool_state_age_ms", "on_chain_validated")}
        metadata["routes"] = routes
    if sold > amount:
        raise ValueError("quote spends more than requested")
    return {"venue": venue, "sold_raw": str(sold), "bought_raw": str(bought), **metadata}


def evaluate(first, second, amount, elapsed_ms, max_age_ms, max_span_ms):
    first_sold, middle = raw_int(first["sold_raw"]), raw_int(first["bought_raw"])
    second_sold, final = raw_int(second["sold_raw"]), raw_int(second["bought_raw"])
    if first_sold > amount or second_sold > middle:
        raise ValueError("overspent round-trip input")
    leftover_base = amount - first_sold
    residual_bridge = middle - second_sold
    gross = final + leftover_base - amount
    amm = first if first["venue"] == "lumagg" else second
    ages = [amm.get("snapshot_age_ms"), amm.get("pool_state_age_ms")]
    for age in ages:
        if age is not None and (isinstance(age, bool) or not isinstance(age, int) or age < 0):
            raise ValueError("invalid AMM freshness metadata")
    # Conservatively age both venue observations through the entire request pair.
    if elapsed_ms > max_span_ms or any(a is not None and a + elapsed_ms > max_age_ms for a in ages):
        quality = "stale_or_slow"
    elif any(a is None for a in ages):
        quality = "unknown_freshness"
    else:
        quality = "within_local_age_bounds"
    with localcontext() as ctx:
        ctx.prec = 100
        bps = str(Decimal(gross) * 10_000 / Decimal(amount))
    return {
        "base_only_gross_raw": str(gross), "base_only_gross_bps": bps,
        "unspent_base_raw": str(leftover_base), "residual_bridge_raw": str(residual_bridge),
        "quality": quality, "positive_base_quote": gross > 0,
        "candidate_unverified": gross > 0 and quality == "within_local_age_bounds",
        "net_after_gas_raw": None, "elapsed_ms": elapsed_ms,
    }


def probe(client, base, bridge, amount, first_venue, max_age_ms, max_span_ms):
    started = time.monotonic()
    row = {"observed_at": datetime.now(timezone.utc).isoformat(),
           "base": base["code"], "base_contract": base["contract"], "base_decimals": base["decimals"],
           "bridge": bridge["code"], "bridge_contract": bridge["contract"],
           "bridge_decimals": bridge["decimals"], "amount_in_raw": str(amount),
           "direction": first_venue + "_then_" + ("lumagg" if first_venue == "axis" else "axis"),
           "quotes": [], "status": "error"}
    try:
        first = client.quote(first_venue, base["contract"], bridge["contract"], amount)
        row["quotes"].append(first)
        second = client.quote("lumagg" if first_venue == "axis" else "axis",
                              bridge["contract"], base["contract"], raw_int(first["bought_raw"], True))
        row["quotes"].append(second)
        row.update(evaluate(first, second, amount, int((time.monotonic()-started)*1000), max_age_ms, max_span_ms))
        row["status"] = "quoted_not_simulated"
    except Exception as error:
        row["error"] = str(error)
    return row


def asset_by_code(assets, code):
    matches = [a for a in assets if a.get("code") == code]
    if len(matches) != 1:
        raise ValueError("missing or ambiguous asset symbol: " + code)
    asset = matches[0]
    if not isinstance(asset.get("decimals"), int) or not 0 <= asset["decimals"] <= 37:
        raise ValueError("unknown asset decimals: " + code)
    return asset


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--axis-api", default="https://api.axis.markets")
    parser.add_argument("--lumagg-api", default="https://api.lumagg.xyz")
    parser.add_argument("--base", choices=("XLM", "USDC"), default="XLM")
    parser.add_argument("--bridges", default="USDC,AQUA,EURC,PYUSD,USDT0,XRF,SolvBTC")
    parser.add_argument("--amounts", default="10,50,100", help="base token units, not raw units")
    parser.add_argument("--rounds", type=int, default=1)
    parser.add_argument("--interval", type=float, default=30, help="seconds between rounds")
    parser.add_argument("--timeout", type=float, default=15)
    parser.add_argument("--max-age-ms", type=int, default=20_000)
    parser.add_argument("--max-span-ms", type=int, default=10_000)
    args = parser.parse_args()
    if args.rounds < 1 or args.interval < 0 or args.timeout <= 0 or args.max_age_ms < 0 or args.max_span_ms < 0:
        parser.error("invalid bounds")
    client = Client(args.axis_api, args.lumagg_api, args.timeout)
    contract = client.get("axis", "/contract")
    if contract.get("network") != "mainnet" or contract.get("frozen") is not False:
        raise ValueError("AXIS must report active mainnet deployment")
    base = asset_by_code(contract["assets"], args.base)
    bridges = [asset_by_code(contract["assets"], c.strip()) for c in args.bridges.split(",") if c.strip() != args.base]
    amounts = [to_units(a.strip(), base["decimals"]) for a in args.amounts.split(",")]
    if not bridges:
        raise ValueError("no distinct bridge assets")
    counts = Counter()
    print("Read-only quotes; no simulation, gas estimate, signing or submission. AXIS ledger is not independently checked against RPC.", file=sys.stderr)
    for round_no in range(args.rounds):
        if round_no:
            time.sleep(args.interval)
        for bridge in bridges:
            for amount in amounts:
                for venue in ("axis", "lumagg"):
                    row = probe(client, base, bridge, amount, venue, args.max_age_ms, args.max_span_ms)
                    row["round"] = round_no + 1
                    print(json.dumps(row, separators=(",", ":")), flush=True)
                    counts[row["status"]] += 1
                    counts["positive_base_quotes"] += bool(row.get("positive_base_quote"))
                    counts["candidates_unverified"] += bool(row.get("candidate_unverified"))
    print(json.dumps(dict(counts)), file=sys.stderr)


if __name__ == "__main__":
    main()
