"""The runner against a real codex binary with a scripted model behind it.

It needs a built binary and is skipped without one:

    COMPACTION_EVAL_CODEX=codex-rs/target/debug/codex python3 -m unittest ...
"""

import json
import os
import sys
import threading
import unittest
from pathlib import Path

sys.path[:0] = [str(Path(__file__).resolve().parent)]

from mock_provider import MockProvider  # noqa: E402
from test_runner import Lab  # noqa: E402

import scenarios  # noqa: E402
import score  # noqa: E402

BINARY = os.environ.get("COMPACTION_EVAL_CODEX")
PROVIDER = """
model_provider = "mock"

[model_providers.mock]
name = "Mock"
base_url = "{url}"
wire_api = "responses"
supports_websockets = false
request_max_retries = 0
stream_max_retries = 0

[model_providers.mock.capabilities]
remote_compaction = "v2"
"""
# Room for the instructions and tools of the binary. A log is longer than the 10,000
# bytes that codex keeps of a tool result of an unknown model.
SIZES = ("--limit=75000", "--step-tokens=3000", "--base-tokens=15000", "--jobs=4")


@unittest.skipUnless(BINARY, "COMPACTION_EVAL_CODEX names no codex binary")
class RealBinary(Lab):
    def setUp(self):
        super().setUp()
        self.binary = Path(BINARY).resolve()
        self.auth = None

    def project_of(self, window):
        """The project of a thread, found by the first pass phrase in its window."""
        for path in self.temporary.glob("compaction-eval-work-*/*/.work/plan.json"):
            seed = json.loads(path.read_text("utf-8"))["seed"]
            project = path.parent.parent
            if scenarios.step_phrase(seed, "A1") in window or project.name in window:
                return project
        return None

    def arguments(self, *args, **options):
        found = super().arguments(*args, **options)
        found = [item for item in found if not item.startswith("--auth=")]
        return [*found, *SIZES]

    def run_with(self, behaviour, names, seeds, variant="On"):
        self.out = self.root / f"out-{behaviour}-{variant}"
        provider = MockProvider(behaviour, self.project_of)
        threading.Thread(target=provider.serve_forever, daemon=True).start()
        self.addCleanup(provider.server_close)
        self.addCleanup(provider.shutdown)
        self.template.write_text(PROVIDER.format(url=provider.url), encoding="utf-8")
        code, output = self.run_series(names, seeds, variant=variant)
        self.assertEqual(code, 0, output)
        return self.records()

    def check(self, records, expected):
        for name, record in records.items():
            with self.subTest(run=name):
                found = sorted(score.score(record)["violations"])
                self.assertEqual(found, expected)

    def test_a_faithful_model_passes_on_every_path(self):
        names = ",".join((*scenarios.BEHAVIOUR_SCENARIOS, "M1"))
        for variant in ("On", "Local"):
            with self.subTest(variant=variant):
                records = self.run_with("faithful", names, "1-2", variant)
                self.assertEqual(len(records), 18)
                self.check(records, [])

    def test_repeated_answers_are_found(self):
        self.check(
            self.run_with("repeats_answer", "S1,S2,S8", "1-2", "Off"),
            ["label_repeated"],
        )

    def test_resumed_work_is_found(self):
        self.check(self.run_with("resumes", "S5,S6,S7", "1-2"), ["old_work_resumed"])


if __name__ == "__main__":
    unittest.main()
