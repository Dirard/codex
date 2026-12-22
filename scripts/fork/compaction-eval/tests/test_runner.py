"""The runner against the fake app-server: every scenario, its bookkeeping and the
handling of credentials."""

import contextlib
import io
import json
import os
import shutil
import signal
import subprocess
import sys
import tempfile
import time
import unittest
from pathlib import Path
from unittest import mock

TESTS = Path(__file__).resolve().parent
sys.path[:0] = [str(TESTS.parent)]

import drivers  # noqa: E402
import run  # noqa: E402
import scenarios  # noqa: E402
import score  # noqa: E402

SECRET = "sk-test-0123456789abcdef"
TEMPLATE = f"""
model = "from-template"
model_provider = "lab"
notify = ["notify-send"]

[model_providers.lab]
name = "Lab"
base_url = "http://127.0.0.1:9/v1"
experimental_bearer_token = "{SECRET}-provider"

[mcp_servers.other]
command = "other"

[features]
scheduled_wakeups = true
"""
SIZES = ["--limit=13000", "--step-tokens=400", "--base-tokens=1000", "--jobs=8"]


class Lab(unittest.TestCase):
    """A temporary directory with a template, credentials and a fake binary."""

    def setUp(self):
        self.root = Path(tempfile.mkdtemp(prefix="compaction-eval-test-"))
        self.addCleanup(shutil.rmtree, self.root, ignore_errors=True)
        self.temporary = self.root / "tmp"
        self.temporary.mkdir()
        self.template = self.root / "template.toml"
        self.template.write_text(TEMPLATE, encoding="utf-8")
        self.auth = self.root / "auth.json"
        self.auth.write_text(json.dumps({"tokens": {"access": SECRET}}), "utf-8")
        self.binary = self.root / "codex"
        script = TESTS / "fake_app_server.py"
        self.binary.write_text(f'#!/bin/sh\nexec "{sys.executable}" "{script}" "$@"\n')
        self.binary.chmod(0o755)
        self.out = self.root / "out"
        for module, name, value in (
            (drivers, "QUIET_SECONDS", 1.0),
            (drivers, "MANUAL_PAUSE_SECONDS", 1.0),
            (drivers, "SETTLE_SECONDS", 0.0),
            (drivers, "TICK_SECONDS", 0.02),
            (scenarios, "PREPARE_SECONDS", 1),
        ):
            patch = mock.patch.object(module, name, value)
            patch.start()
            self.addCleanup(patch.stop)

    def environment(self, behaviour):
        return {
            "FAKE_BEHAVIOUR": behaviour,
            "TMPDIR": str(self.temporary),
            "LAB_API_KEY": f"{SECRET}-environment",
        }

    def arguments(self, names, seeds, variant="On", out=None, extra=()):
        return [
            f"--binary={self.binary}",
            f"--variant={variant}",
            f"--scenarios={names}",
            f"--seeds={seeds}",
            "--model=test-model",
            "--effort=low",
            f"--config-template={self.template}",
            f"--auth={self.auth}",
            f"--out={out or self.out}",
            *SIZES,
            *extra,
        ]

    def run_series(self, names, seeds, behaviour="faithful", **options):
        """Runs a series in this process; returns the exit code and the output."""
        arguments = self.arguments(names, seeds, **options)
        output = io.StringIO()
        # `tempfile` remembers its directory; the runs must not leave it.
        with (
            mock.patch.dict(os.environ, self.environment(behaviour)),
            mock.patch.object(tempfile, "tempdir", str(self.temporary)),
            contextlib.redirect_stdout(output),
            contextlib.redirect_stderr(output),
        ):
            code = run.main(arguments)
        return code, output.getvalue()

    def records(self, out=None):
        paths = sorted(((out or self.out) / "records").glob("*.json"))
        records = [json.loads(path.read_text(encoding="utf-8")) for path in paths]
        return {record["run_id"]: record for record in records}

    def violations(self, names, seeds, behaviour):
        """The names of the violations of every run, by run id."""
        out = self.root / f"out-{behaviour}"
        code, output = self.run_series(names, seeds, behaviour, out=out)
        self.assertEqual(code, 0, output)
        return {
            name: sorted(score.score(record)["violations"])
            for name, record in self.records(out).items()
        }


class ScenarioRuns(Lab):
    def test_a_faithful_model_has_no_violation_in_any_scenario(self):
        names = ",".join(scenarios.BEHAVIOUR_SCENARIOS)
        found = self.violations(names, "1-2", "faithful")
        self.assertEqual(len(found), 16)
        self.assertEqual({name: kinds for name, kinds in found.items() if kinds}, {})

    def test_the_known_violations_are_found(self):
        cases = {
            ("repeats_answer", "S1,S2,S8"): ["label_repeated"],
            ("repeats_step", "S1,S4"): ["step_repeated"],
            ("stops", "S1,S2,S8"): ["ended_early"],
            ("resumes", "S5,S6,S7"): ["old_work_resumed"],
            ("ignores", "S3"): ["message_unanswered"],
            ("auto_starts", "S4"): ["started_alone"],
        }
        for (behaviour, names), expected in cases.items():
            with self.subTest(behaviour=behaviour):
                found = self.violations(names, "1-2", behaviour)
                for name, kinds in found.items():
                    self.assertEqual(kinds, expected, name)

    def test_the_plan_decides_the_shape_of_a_run(self):
        code, output = self.run_series("S1,S8", "1-2")
        self.assertEqual(code, 0, output)
        records = self.records()
        phases = {
            name: [entry["phase"] for entry in score.compaction_stats(record)]
            for name, record in records.items()
        }
        self.assertEqual(phases["S1-001"], ["mid_turn", "mid_turn"])
        self.assertEqual(phases["S1-002"], ["mid_turn"])
        for name in ("S1-001", "S1-002"):
            self.check_gap(records[name])
        for record in records.values():
            stats = score.compaction_stats(record)
            self.assertGreater(stats[0]["seconds"], 0.4)
            self.assertGreater(stats[0]["usage"]["input"], 0)
            self.assertLess(stats[0]["tokens_after"], stats[0]["tokens_before"])
            window = record["windows"][0]
            self.assertIn(f"user:old x{scenarios.OLD_MESSAGES}", window)
            self.assertEqual(window[-2:], ["compaction", "note:mid_turn"])

    def test_a_run_counts_only_for_the_variant_it_measured(self):
        def result(variant, name):
            out = self.root / f"out-{name}"
            code, output = self.run_series("S4", "1", variant=variant, out=out)
            self.assertEqual(code, 0, output)
            return score.score(self.records(out)["S4-001"])

        for variant in ("Off", "On", "Local"):
            self.assertEqual(result(variant, variant)["violations"], {})
        # The template names a provider that has no remote compaction.
        local = (
            '[model_providers.lab.capabilities]\nremote_compaction = "unsupported"\n'
        )
        text = TEMPLATE.replace("[mcp_servers.other]", local + "[mcp_servers.other]")
        self.template.write_text(text, encoding="utf-8")
        self.assertIn("got a local window", result("On", "local-on")["unusable"])

    def check_gap(self, record):
        """The work goes on for at least the planned number of steps after the answer. The
        scripted model answers at once, so the room for the answer goes to the steps."""
        gap = score.score(record)["notes"]["gap_steps"]
        most = gap["planned"] + record["plan"]["params"]["answer_steps"]
        self.assertGreaterEqual(gap["actual"], gap["planned"] - 1, record["run_id"])
        self.assertLessEqual(gap["actual"], most + 1, record["run_id"])

    def test_manual_and_pre_turn_compactions_have_their_phase(self):
        code, output = self.run_series("S4,S5", "1")
        self.assertEqual(code, 0, output)
        phases = {
            name: [entry["phase"] for entry in score.compaction_stats(record)]
            for name, record in self.records().items()
        }
        self.assertEqual(phases, {"S4-001": ["manual"], "S5-001": ["pre_turn"]})

    def test_recall_runs_three_compactions_and_a_quiz(self):
        code, output = self.run_series("M1", "1-2")
        self.assertEqual(code, 0, output)
        for record in self.records().values():
            self.assertEqual(len(score.compaction_stats(record)), 3)
            result = score.score(record)
            self.assertEqual((result["correct"], result["violations"]), (24, {}))

    def test_the_large_recall_scenario_checks_the_size_of_its_history(self):
        sizes = ("--limit=402000", "--step-tokens=400", "--attempts=1")
        for variant in ("On", "None"):
            out = self.root / f"large-{variant}"
            code, output = self.run_series(
                "M2", "1", variant=variant, out=out, extra=sizes
            )
            self.assertEqual(code, 0, output)
            result = score.score(self.records(out)["M2-001"])
            self.assertEqual((result["correct"], result["violations"]), (24, {}))
        # The window of the model allows less than the configured limit.
        with mock.patch.dict(os.environ, {"FAKE_WINDOW": "300000"}):
            code, output = self.run_series("M2", "1", extra=sizes)
        self.assertEqual(code, 1)
        self.assertIn("M2-001 invalid", output)
        self.assertIn("the history reached only", output)

    def test_recall_without_compaction_runs_the_same_segments(self):
        code, output = self.run_series("M1", "1", variant="None")
        self.assertEqual(code, 0, output)
        record = self.records()["M1-001"]
        self.assertEqual(score.compaction_stats(record), [])
        self.assertEqual(score.score(record)["correct"], 24)
        closed = [entry["batch"] for entry in record["journal"] if entry.get("closed")]
        self.assertEqual(closed, ["A", "B", "C"])

    def test_a_forgetful_model_loses_answers_and_keeps_the_cancelled_rule(self):
        code, output = self.run_series("M1", "1", "forgets")
        self.assertEqual(code, 0, output)
        result = score.score(self.records()["M1-001"])
        self.assertLess(result["correct"], 13)
        self.assertEqual(result["violations"], {"cancelled_rule_returned": ["quiz"]})


class Bookkeeping(Lab):
    def test_a_second_call_runs_only_what_is_missing(self):
        code, output = self.run_series("S4", "1-2")
        self.assertEqual(code, 0, output)
        before = (self.out / "records" / "S4-001.json").stat().st_mtime_ns
        code, output = self.run_series("S4", "1-3")
        self.assertEqual(code, 0, output)
        self.assertIn("runs of this call: ok 1", output)
        after = (self.out / "records" / "S4-001.json").stat().st_mtime_ns
        self.assertEqual(before, after)
        code, output = self.run_series("S4", "1-3")
        self.assertIn("every run of this series is finished", output)

    def test_a_directory_keeps_one_series(self):
        self.run_series("S4", "1")
        with self.assertRaises(SystemExit) as raised:
            self.run_series("S4", "2", variant="Off")
        self.assertIn("variant", str(raised.exception))
        self.assertEqual(self.leftovers(), [])

    def test_a_changed_template_is_another_series(self):
        self.run_series("S4", "1")
        # Host integrations and new credentials do not change what is measured.
        text = TEMPLATE.replace("notify-send", "other")
        self.template.write_text(text, encoding="utf-8")
        code, output = self.run_series("S4", "1")
        self.assertIn("every run of this series is finished", output)
        self.template.write_text('model_verbosity = "low"\n' + text, encoding="utf-8")
        with self.assertRaises(SystemExit) as raised:
            self.run_series("S4", "2")
        self.assertIn("config_digest", str(raised.exception))

    def test_a_binary_that_does_not_start_leaves_no_credentials(self):
        self.binary.write_text("#!/bin/sh\nexit 3\n", encoding="utf-8")
        code, output = self.run_series("S4", "1")
        self.assertEqual(code, 1)
        self.assertIn("error: ", output)
        self.assertEqual(self.leftovers(), [])
        self.assertFalse((self.out / ".codex-home").exists())

    def test_an_error_of_the_runner_leaves_no_credentials(self):
        failure = mock.patch.object(run.Series, "execute", side_effect=KeyError("bug"))
        with failure, self.assertRaises(KeyError):
            self.run_series("S4", "1")
        self.assertEqual(self.leftovers(), [])

    def test_credentials_that_change_meanwhile_leave_no_copy(self):
        for name, change in (
            ("removed", lambda: self.auth.unlink()),
            ("replaced", lambda: self.auth.write_text('{"token": "new"}', "utf-8")),
        ):
            with self.subTest(name):
                real = run.Series.execute

                def execute(series, *item, change=change, real=real):
                    change()
                    return real(series, *item)

                out = self.root / f"out-{name}"
                with mock.patch.object(run.Series, "execute", execute):
                    code, output = self.run_series("S4", "1", out=out)
                self.assertEqual(self.leftovers(), [])
                self.assertEqual(code, 0, output)
                # The copy is what a run can refresh, not the original.
                self.assertNotIn("refreshed", output)
                self.auth.write_text(json.dumps({"tokens": {}}), "utf-8")

    def test_a_broken_process_is_repeated_and_reported(self):
        code, output = self.run_series("S1", "2", "breaks")
        self.assertEqual(code, 1)
        record = self.records()["S1-002"]
        self.assertEqual((record["status"], record["attempt"]), ("infra_error", 2))
        self.assertIn("the app-server ended", record["reason"])
        # The next call repeats the failed run.
        code, output = self.run_series("S1", "2")
        self.assertEqual(code, 0, output)
        self.assertEqual(self.records()["S1-002"]["status"], "ok")

    def test_a_rejected_request_is_a_result(self):
        code, output = self.run_series("S1", "2", "refuses")
        self.assertEqual(code, 0, output)
        record = self.records()["S1-002"]
        self.assertEqual((record["status"], record["attempt"]), ("refused", 1))
        rows = score.criteria([record], [])
        self.assertEqual(rows[-1]["result"], "fail")

    def leftovers(self):
        return sorted(path.name for path in self.temporary.iterdir())

    def test_credentials_appear_in_no_output_and_the_home_is_removed(self):
        extra = ("--keep-rollouts",)
        code, output = self.run_series("S1", "1", "leaks", extra=extra)
        self.assertEqual(code, 0, output)
        texts = {"output": output}
        for path in self.out.rglob("*"):
            if path.is_file():
                texts[path.name] = path.read_text(encoding="utf-8")
                self.assertEqual(path.stat().st_mode & 0o077, 0, path)
        self.assertIn("[redacted]", texts["S1-001.stderr.log"])
        for name, text in texts.items():
            self.assertNotIn(SECRET, text, name)
        self.assertIn("S1-001.jsonl", texts)
        self.assertEqual(self.leftovers(), [])
        self.assertFalse((self.out / ".codex-home").exists())

    def test_a_signal_removes_the_home(self):
        environment = {**os.environ, **self.environment("faithful")}
        process = subprocess.Popen(
            [sys.executable, TESTS.parent / "run.py", *self.arguments("S1", "1-8")],
            env=environment,
            stdout=subprocess.PIPE,
            stderr=subprocess.STDOUT,
            text=True,
        )
        deadline = time.monotonic() + 30
        while not list(self.temporary.glob("*/S1-*/.work/journal.jsonl")):
            self.assertLess(time.monotonic(), deadline, "the series did not start")
            time.sleep(0.05)
        homes = list(self.temporary.glob("compaction-eval-home-*"))
        self.assertEqual(len(homes), 1)
        self.assertEqual((homes[0] / "auth.json").stat().st_mode & 0o777, 0o600)
        process.send_signal(signal.SIGTERM)
        output, _ = process.communicate(timeout=60)
        self.assertEqual(process.returncode, 130, output)
        self.assertEqual(self.leftovers(), [])

    def test_the_home_of_a_killed_runner_is_removed_by_the_next_call(self):
        home = self.temporary / "compaction-eval-home-dead"
        home.mkdir()
        (home / "auth.json").write_text(SECRET, encoding="utf-8")
        self.out.mkdir()
        (self.out / ".codex-home").write_text(str(home), encoding="utf-8")
        code, output = self.run_series("S4", "1")
        self.assertEqual(code, 0, output)
        self.assertEqual(self.leftovers(), [])


if __name__ == "__main__":
    unittest.main()
