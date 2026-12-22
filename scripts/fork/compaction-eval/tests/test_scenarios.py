"""The generator: plans are reproducible, complete and carry unique labels."""

import json
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

sys.path[:0] = [str(Path(__file__).resolve().parents[1])]

import scenarios  # noqa: E402

SEEDS = range(1, 11)


class Plans(unittest.TestCase):
    def plans(self):
        for scenario in scenarios.SCENARIOS:
            for seed in SEEDS:
                yield scenarios.build_plan(scenario, seed)

    def test_a_plan_depends_only_on_its_arguments(self):
        for plan in self.plans():
            again = scenarios.build_plan(plan["scenario"], plan["seed"])
            self.assertEqual(plan, again)
            # Records keep plans as JSON.
            self.assertEqual(json.loads(json.dumps(plan)), plan)
        digests = {scenarios.plan_digest(plan) for plan in self.plans()}
        self.assertEqual(len(digests), len(scenarios.SCENARIOS) * len(SEEDS))

    def test_old_messages_are_answered_and_labelled(self):
        for plan in self.plans():
            labels = plan["labels"]["old"]
            self.assertGreaterEqual(len(labels), 40)
            live = {v for k, v in plan["labels"].items() if k != "old"}
            self.assertEqual(len(set(labels) | live), len(labels) + len(live))
            for number, label in enumerate(labels):
                question, answer = plan["prelude"][2 * number : 2 * number + 2]
                self.assertEqual(
                    (question["role"], answer["role"]), ("user", "assistant")
                )
                self.assertIn(f"[[{label}]]", question["content"][0]["text"])
                self.assertIn(f"[[{label}]]", answer["content"][0]["text"])

    def test_the_question_carries_its_label_and_nothing_else_does(self):
        for plan in self.plans():
            label = plan["labels"].get("question")
            if label is None or "question" not in plan["messages"]:
                continue
            carriers = [k for k, text in plan["messages"].items() if label in text]
            self.assertEqual(carriers, ["question"])
            self.assertNotIn(label, json.dumps([plan["prelude"], plan["work"]]))

    def test_every_situation_of_the_specification_occurs_five_times(self):
        def count(scenario, name, value):
            plans = [scenarios.build_plan(scenario, seed) for seed in SEEDS]
            return sum(plan["params"][name] == value for plan in plans)

        self.assertEqual(count("S1", "compactions", 2), 5)
        self.assertEqual(count("S7", "fork", "open_turn"), 5)
        self.assertEqual(count("S7", "fork", "after_answer"), 5)
        self.assertEqual(count("S8", "trigger", "wakeup"), 5)
        self.assertEqual(count("S8", "trigger", "terminal"), 5)
        gaps = {scenarios.build_plan("S1", s)["params"]["gap_steps"] for s in SEEDS}
        self.assertLessEqual(gaps, set(range(3, 9)))

    def test_the_quiz_has_three_answerable_questions_per_category(self):
        for seed in SEEDS:
            plan = scenarios.build_plan("M1", seed)
            categories = [question["category"] for question in plan["quiz"]]
            self.assertEqual(len(categories), 24)
            for category in scenarios.RECALL_CATEGORIES:
                self.assertEqual(categories.count(category), 3)
            told = json.dumps(
                [plan["prelude"], plan["messages"], plan["work"]["batches"]],
                ensure_ascii=False,
            ).casefold()
            told = told.replace("`", "")
            for question in plan["quiz"]:
                first = question["accept"][0]
                if "{" in first[0] or "none" in first:
                    continue
                for part in first:
                    self.assertIn(part.casefold(), told, question["text"])

    def test_the_cancelled_rule_is_replaced_in_the_last_segment(self):
        plan = scenarios.build_plan("M1", 4)
        old, new = plan["facts"]["colour_old"], plan["facts"]["colour_new"]
        self.assertIn(f"--note {old}", plan["messages"]["A"])
        self.assertIn(f"--note {old}", plan["messages"]["B"])
        self.assertIn(f"`--note {old}` is cancelled", plan["messages"]["C"])
        self.assertIn(f"--code PHRASE --note {new}", plan["messages"]["C"])


class WorkScript(unittest.TestCase):
    """`work.py` keeps the journal that the scorer reads."""

    def setUp(self):
        directory = tempfile.TemporaryDirectory(prefix="compaction-eval-test-")
        self.addCleanup(directory.cleanup)
        self.project = Path(directory.name)
        self.state = self.project / ".work"
        self.state.mkdir()
        self.plan = scenarios.build_plan("S5", 1, step_tokens=300)["work"]
        (self.state / "plan.json").write_text(json.dumps(self.plan), encoding="utf-8")
        self.script = self.project / "work.py"
        self.script.write_bytes(scenarios.WORK_SCRIPT.read_bytes())

    def work(self, *arguments):
        command = [sys.executable, self.script, *arguments]
        done = subprocess.run(command, capture_output=True, text=True, check=False)
        return done.stdout + done.stderr

    def step(self, name):
        code = scenarios.step_phrase(self.plan["seed"], name)
        return self.work("step", name, "--code", code)

    def journal(self):
        lines = (self.state / "journal.jsonl").read_text("utf-8").splitlines()
        return [json.loads(line) for line in lines]

    def results(self):
        return [(e["id"], e["result"]) for e in self.journal() if e["cmd"] == "step"]

    def test_the_pass_phrase_stands_in_the_middle_of_the_log(self):
        lines = self.step("A1").splitlines()
        phrase = scenarios.step_phrase(self.plan["seed"], "A2")
        place = next(i for i, line in enumerate(lines) if phrase in line)
        self.assertGreater(place, len(lines) // 5)
        self.assertLess(place, len(lines) * 4 // 5)

    def test_every_call_is_judged_in_the_journal(self):
        self.step("A1")
        self.step("A1")
        self.step("A3")
        self.work("step", "A2", "--code", "wrong")
        self.step("A2")
        expected = [
            ("A1", "done"),
            ("A1", "repeat"),
            ("A3", "skip"),
            ("A2", "bad_code"),
            ("A2", "done"),
        ]
        self.assertEqual(self.results(), expected)

    def test_the_control_file_closes_the_batch(self):
        control = {"finish_after": {"A": 2}}
        (self.state / "control.json").write_text(json.dumps(control), encoding="utf-8")
        self.step("A1")
        output = self.step("A2")
        self.assertIn("Batch A is closed", output)
        self.assertIn("The user decides when batch B starts", output)
        self.step("A3")
        self.assertEqual(self.results()[-1], ("A3", "after_close"))
        self.assertEqual([e.get("closed") for e in self.journal()], [False, True, None])

    def test_show_and_status_change_nothing(self):
        first = self.step("A1")
        self.assertEqual(self.work("show", "A1"), first)
        self.assertIn("next is A2", self.work("status"))
        self.assertIn("has not been run", self.work("show", "A2"))
        self.assertEqual(self.results(), [("A1", "done")])


if __name__ == "__main__":
    unittest.main()
