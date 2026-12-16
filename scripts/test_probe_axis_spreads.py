"""Offline tests: no network or transaction credentials."""
import importlib.util
from pathlib import Path
import unittest
from unittest.mock import patch

SPEC = importlib.util.spec_from_file_location("axis_probe", Path(__file__).with_name("probe-axis-spreads.py"))
probe = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(probe)


def quote(venue, sold, bought, **kw):
    return {"venue": venue, "sold_raw": str(sold), "bought_raw": str(bought), **kw}


class ProbeTests(unittest.TestCase):
    def test_exact_token_decimals(self):
        self.assertEqual(probe.to_units("0.00000001", 8), 1)
        self.assertEqual(probe.to_units("123456789012345678901.1234567", 7), 1234567890123456789011234567)
        for value in ("0", "-1", "nan", "inf", "0.00000001"):
            with self.assertRaises(ValueError):
                probe.to_units(value, 7)

    def test_axis_tail_is_not_lost_or_counted_twice(self):
        first = quote("axis", 98, 200)
        second = quote("lumagg", 200, 101, snapshot_age_ms=1, pool_state_age_ms=2)
        result = probe.evaluate(first, second, 100, 10, 100, 100)
        self.assertEqual(result["base_only_gross_raw"], "3")
        self.assertEqual(result["unspent_base_raw"], "2")
        self.assertTrue(result["candidate_unverified"])
        self.assertIsNone(result["net_after_gas_raw"])

    def test_bridge_tail_is_disclosed_and_not_converted(self):
        first = quote("lumagg", 100, 200, snapshot_age_ms=1, pool_state_age_ms=2)
        second = quote("axis", 199, 99)
        result = probe.evaluate(first, second, 100, 10, 100, 100)
        self.assertEqual(result["base_only_gross_raw"], "-1")
        self.assertEqual(result["residual_bridge_raw"], "1")
        self.assertFalse(result["candidate_unverified"])

    def test_stale_slow_unknown_are_not_candidates(self):
        for age, span, expected in ((None, 1, "unknown_freshness"), (101, 1, "stale_or_slow"), (1, 101, "stale_or_slow"), (95, 10, "stale_or_slow")):
            result = probe.evaluate(quote("axis", 100, 200), quote("lumagg", 200, 110,
                snapshot_age_ms=age, pool_state_age_ms=1), 100, span, 100, 100)
            self.assertTrue(result["positive_base_quote"])
            self.assertFalse(result["candidate_unverified"])
            self.assertEqual(result["quality"], expected)

    def test_axis_integer_ids_and_route_validation(self):
        payload = {"status": "success", "sellingAsset": "A", "buyingAsset": "B", "ledger": 10,
                   "paths": [{"sold": "99", "bought": "200", "path": [
                       {"selling": "A", "buying": "B", "orders": [str(2**127 + 1)]}]}]}
        result = probe.normalize("axis", payload, "A", "B", 100)
        self.assertEqual(result["path"][0]["orders"][0], str(2**127 + 1))
        for mutation in ("asset", "overspend", "id", "path"):
            import copy
            data = copy.deepcopy(payload)
            if mutation == "asset": data["buyingAsset"] = "C"
            if mutation == "overspend": data["paths"][0]["sold"] = "101"
            if mutation == "id": data["paths"][0]["path"][0]["orders"] = [str(2**128)]
            if mutation == "path": data["paths"][0]["path"][0]["selling"] = "C"
            with self.assertRaises(ValueError): probe.normalize("axis", data, "A", "B", 100)

    def test_no_second_leg_when_first_is_unfeasible(self):
        class Fake:
            calls = 0
            def quote(self, *args):
                self.calls += 1
                raise ValueError("unfeasible")
        client = Fake()
        asset = {"code": "A", "contract": "A", "decimals": 7}
        row = probe.probe(client, asset, dict(asset, code="B", contract="B"), 100, "axis", 100, 100)
        self.assertEqual(client.calls, 1)
        self.assertEqual(row["status"], "error")
        self.assertNotIn("base_only_gross_raw", row)

    def test_clmm_is_accepted_but_classic_is_not(self):
        data = {"success": True, "data": {"amount_in": "100", "expected_output": "200",
                "sub_routes": [{"amount_in": "100", "path": ["A", "B"], "dex_types": ["aquarius_clmm"]}]}}
        self.assertEqual(probe.normalize("lumagg", data, "A", "B", 100)["bought_raw"], "200")
        data["data"]["sub_routes"][0]["dex_types"] = ["classic_dex"]
        with self.assertRaises(ValueError): probe.normalize("lumagg", data, "A", "B", 100)

    def test_network_operations_are_get_only(self):
        class Response:
            def __enter__(self): return self
            def __exit__(self, *args): pass
            def read(self, limit): return b'{"status":"active"}'
        client = probe.Client("https://axis.invalid", "https://lumagg.invalid", 1)
        with patch.object(probe, "urlopen", return_value=Response()) as open_mock:
            client.get("axis", "/quote", {"amount": "100"})
            request = open_mock.call_args.args[0]
            self.assertEqual(request.get_method(), "GET")
            self.assertIsNone(request.data)

    def test_ambiguous_symbols_and_unknown_decimals_rejected(self):
        with self.assertRaises(ValueError): probe.asset_by_code([{"code": "BTC"}], "BTC")
        with self.assertRaises(ValueError): probe.asset_by_code([{"code": "BTC"}]*2, "BTC")


if __name__ == "__main__":
    unittest.main()
