"""Configuration of the variants, redaction and the life of the temporary home."""

import copy
import json
import sys
import tempfile
import tomllib
import unittest
from pathlib import Path

sys.path[:0] = [str(Path(__file__).resolve().parents[1])]

import codex_home  # noqa: E402

TEMPLATE = {
    "model": "template",
    "model_provider": "lab",
    "model_providers": {
        "lab": {
            "name": 'La"b\\',
            "env_key": "LAB_SECRET",
            "http_headers": {"x-account": "account-0001"},
            "retries": 3,
        }
    },
    "hooks": {"SessionStart": [{"command": "note"}]},
    "sqlite_home": "/host/state",
    "compact_prompt": "Summarize.",
    "cli_auth_credentials_store": "keyring",
    "features": {"scheduled_wakeups": True, "goals": False, "memories": True},
}


class Config(unittest.TestCase):
    def config(self, variant):
        template = copy.deepcopy(TEMPLATE)
        config = codex_home.series_config(template, variant, 100_000, "m", "high", 6000)
        self.assertEqual(template, TEMPLATE)
        text = codex_home.toml_document(config)
        self.assertEqual(tomllib.loads(text), config)
        return config

    def test_variants_differ_only_in_what_they_measure(self):
        configs = {variant: self.config(variant) for variant in codex_home.VARIANTS}
        feature = {
            variant: config["features"].pop("compaction_continuation", None)
            for variant, config in configs.items()
        }
        self.assertEqual(
            feature,
            {"Off": False, "On": True, "Local": True, "None": True, "Stock": None},
        )
        provider = configs["Local"]["model_providers"]["lab"]
        self.assertEqual(
            provider.pop("capabilities"), {"remote_compaction": "unsupported"}
        )
        limits = {
            variant: config.pop("model_auto_compact_token_limit")
            for variant, config in configs.items()
        }
        self.assertGreater(limits.pop("None"), 10_000_000)
        self.assertEqual(set(limits.values()), {100_000})
        first, *others = configs.values()
        for other in others:
            self.assertEqual(other, first)

    def test_host_integrations_are_dropped_and_features_kept(self):
        config = self.config("On")
        for name in ("hooks", "sqlite_home", "compact_prompt"):
            self.assertNotIn(name, config)
        self.assertEqual(config["cli_auth_credentials_store"], "file")
        self.assertEqual(config["model"], "m")
        self.assertIs(config["features"]["memories"], False)
        self.assertIs(config["features"]["goals"], False)
        self.assertIs(config["features"]["scheduled_wakeups"]["enabled"], True)

    def test_the_shared_part_ignores_what_a_run_never_sees(self):
        def shared(template, effort="high"):
            return codex_home.shared_config(template, "m", effort, 6000)

        same = {**TEMPLATE, "hooks": {}, "model": "another"}
        self.assertEqual(shared(same), shared(TEMPLATE))
        self.assertNotEqual(shared(TEMPLATE, "low"), shared(TEMPLATE))
        other = {**TEMPLATE, "developer_instructions": "Be brief."}
        self.assertNotEqual(shared(other), shared(TEMPLATE))

    def test_a_log_of_a_step_is_stored_whole(self):
        def limit(template, step_tokens):
            config = codex_home.series_config(
                template, "On", 100_000, "m", "high", step_tokens
            )
            return config["tool_output_token_limit"]

        self.assertEqual(limit({"tool_output_token_limit": 500}, 3000), 10_000)
        self.assertEqual(limit({}, 8000), 16_000)
        self.assertEqual(limit({"tool_output_token_limit": 50_000}, 8000), 50_000)

    def test_local_needs_a_provider_that_can_be_changed(self):
        with self.assertRaises(codex_home.ConfigError):
            codex_home.series_config({}, "Local", 100_000, "m", "high", 6000)


class Redaction(unittest.TestCase):
    def test_every_kind_of_credential_is_replaced(self):
        auth = {"tokens": {"refresh": 'quoted"secret'}, "account": "acc-12345678"}
        environment = {"LAB_SECRET": "from-environment", "MAX_TOKENS": "123456789"}
        redact = codex_home.Redactor(auth, TEMPLATE, environment)
        text = json.dumps(
            ['quoted"secret', "acc-12345678", "from-environment", "account-0001"]
        )
        self.assertEqual(json.loads(redact(text)), [codex_home.REDACTED] * 4)
        self.assertEqual(redact("123456789 tokens"), "123456789 tokens")


class Home(unittest.TestCase):
    def setUp(self):
        directory = tempfile.TemporaryDirectory(prefix="compaction-eval-test-")
        self.addCleanup(directory.cleanup)
        self.root = Path(directory.name)
        self.pointer = self.root / ".codex-home"
        self.auth = self.root / "auth.json"
        self.auth.write_text('{"token": "0123456789"}', encoding="utf-8")

    def test_the_home_is_private_and_removed_completely(self):
        home = codex_home.CodexHome(self.pointer)
        self.addCleanup(home.remove)
        home.fill({"model": "m"}, self.auth)
        self.assertEqual(home.path.stat().st_mode & 0o777, 0o700)
        for name in ("auth.json", "config.toml"):
            self.assertEqual((home.path / name).stat().st_mode & 0o777, 0o600)
        self.assertFalse(home.auth_changed())
        (home.path / "auth.json").write_text("{}", encoding="utf-8")
        self.assertTrue(home.auth_changed())
        home.remove()
        self.assertFalse(home.path.exists())
        self.assertFalse(self.pointer.exists())

    def test_only_a_home_of_the_runner_is_removed_as_a_leftover(self):
        other = self.root / "precious"
        other.mkdir()
        self.pointer.write_text(str(other), encoding="utf-8")
        codex_home.remove_leftover(self.pointer)
        self.assertTrue(other.exists())
        self.assertFalse(self.pointer.exists())
        self.assertIsNone(codex_home.remove_leftover(self.pointer))


if __name__ == "__main__":
    unittest.main()
