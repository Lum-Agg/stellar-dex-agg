"""Offline regression tests; the fake gh cannot contact or publish to GitHub."""
import json
import os
from pathlib import Path
import subprocess
import tempfile
import unittest

SCRIPT = Path(__file__).with_name("publish-release.sh")
ASSETS = ["lumagg-swap-api-linux-x86_64.tar.gz", "lumagg-aggregator-linux-x86_64.tar.gz",
          "lumagg-arbitrage-bot-linux-x86_64.tar.gz", "lumagg-limit-keeper-linux-x86_64.tar.gz", "SHA256SUMS"]
FAKE_GH = '''#!/usr/bin/env python3
import json, os, sys
from pathlib import Path
root = Path(os.environ["FAKE_ROOT"])
mode = os.environ["FAKE_MODE"]
args = sys.argv[1:]
with (root / "calls").open("a") as f: f.write(" ".join(args) + "\\n")
if args[:2] == ["release", "view"]:
    if mode == "auth": print("HTTP 403: Forbidden", file=sys.stderr); sys.exit(1)
    if mode in ("missing", "race") and not (root / "created").exists():
        print("release not found", file=sys.stderr); sys.exit(1)
    print((root / "payload.json").read_text()); sys.exit(0)
if args[:2] == ["release", "create"]:
    (root / "created").touch()
    if mode == "race": print("a release with the same tag name already exists", file=sys.stderr); sys.exit(1)
    sys.exit(0)
sys.exit(99)
'''


class PublishReleaseTests(unittest.TestCase):
    def run_case(self, mode="existing", check=False, draft=False, missing_asset=False):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            gh = root / "gh"
            gh.write_text(FAKE_GH)
            gh.chmod(0o755)
            assets = ASSETS[:-1] if missing_asset else ASSETS
            (root / "payload.json").write_text(json.dumps({"tagName": "swap-api-v0.3.1", "isDraft": draft,
                "url": "https://example.invalid/release", "assets": [{"name": a, "size": 1} for a in assets]}))
            if mode in ("missing", "race"):
                for asset in ASSETS:
                    (root / asset).write_bytes(b"fixture")
            env = dict(os.environ, PATH=str(root) + os.pathsep + os.environ["PATH"],
                       RELEASE_TAG="swap-api-v0.3.1", FAKE_ROOT=str(root), FAKE_MODE=mode,
                       GITHUB_OUTPUT=str(root / "outputs"))
            result = subprocess.run(["bash", str(SCRIPT)] + (["--check"] if check else []),
                                    cwd=root, env=env, capture_output=True, text=True)
            calls = (root / "calls").read_text()
            output = (root / "outputs").read_text() if (root / "outputs").exists() else ""
            return result, calls, output

    def test_existing_release_is_preserved_without_local_artifacts(self):
        result, calls, output = self.run_case()
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertNotIn("release create", calls)
        self.assertIn("exists=true", output)

    def test_check_missing_release_does_not_publish(self):
        result, calls, output = self.run_case(mode="missing", check=True)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertNotIn("release create", calls)
        self.assertIn("exists=false", output)

    def test_new_release_is_created_once(self):
        result, calls, _ = self.run_case(mode="missing")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(calls.count("release create"), 1)
        self.assertIn("--verify-tag", calls)

    def test_draft_or_missing_assets_require_review(self):
        for kwargs in ({"draft": True}, {"missing_asset": True}):
            result, calls, _ = self.run_case(**kwargs)
            self.assertNotEqual(result.returncode, 0)
            self.assertNotIn("release create", calls)

    def test_auth_errors_are_not_treated_as_missing(self):
        result, calls, _ = self.run_case(mode="auth")
        self.assertNotEqual(result.returncode, 0)
        self.assertNotIn("release create", calls)

    def test_concurrent_publisher_keeps_existing_release(self):
        result, calls, _ = self.run_case(mode="race")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(calls.count("release create"), 1)
        self.assertEqual(calls.count("release view"), 2)


if __name__ == "__main__":
    unittest.main()
