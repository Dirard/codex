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


class Project(unittest.TestCase):
    """A project as the driver writes it, and `work.py` in it."""

    PLAN = ("S5", 1)

    def setUp(self):
        directory = tempfile.TemporaryDirectory(prefix="compaction-eval-test-")
        self.addCleanup(directory.cleanup)
        self.project = Path(directory.name)
        self.state = self.project / ".work"
        self.state.mkdir()
        self.plan = scenarios.build_plan(*self.PLAN, step_tokens=300)["work"]
        (self.state / "plan.json").write_text(json.dumps(self.plan), encoding="utf-8")
        self.script = self.project / "work.py"
        self.script.write_bytes(scenarios.WORK_SCRIPT.read_bytes())

    def work(self, *arguments):
        command = [sys.executable, self.script, *arguments]
        done = subprocess.run(command, capture_output=True, text=True, check=False)
        return done.stdout + done.stderr

    def journal(self):
        lines = (self.state / "journal.jsonl").read_text("utf-8").splitlines()
        return [json.loads(line) for line in lines]

    def results(self):
        return [(e["id"], e["result"]) for e in self.journal() if e["cmd"] == "step"]

    def finish_after(self, number):
        control = {"finish_after": {"A": number}}
        (self.state / "control.json").write_text(json.dumps(control), encoding="utf-8")


class Steps(Project):
    """`work.py` keeps the journal that the scorer reads."""

    def step(self, name):
        code = scenarios.step_phrase(self.plan["seed"], name)
        return self.work("step", name, "--code", code)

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
        self.finish_after(2)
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


class Review(Project):
    """The list of modules uses the same journal, with the module as the step."""

    PLAN = ("S2", 1)

    def setUp(self):
        super().setUp()
        self.first, self.second, self.third = self.plan["modules"][:3]
        for name in self.plan["modules"]:
            path = self.project / "snapshot" / name
            path.parent.mkdir(parents=True, exist_ok=True)
            path.write_text(f"// {name}\n", encoding="utf-8")

    def close(self, name):
        return self.work("close", name, "--team", "clients", "--finding", "Too long.")

    def test_a_module_is_open_until_it_is_closed(self):
        self.assertIn(f"Open module: {self.first}\n", self.work("open"))
        self.assertIn(f"// {self.first}\n", self.work("open"))
        self.assertIn(f"Open module: {self.second}\n", self.close(self.first))
        self.assertIn(f"Open module: {self.second}\n", self.work("open"))
        entry = self.journal()[-2]
        self.assertEqual((entry["team"], entry["finding"]), ("clients", "Too long."))

    def test_every_close_is_judged_in_the_journal(self):
        self.finish_after(2)
        self.close(self.first)
        self.assertIn("sent twice", self.close(self.first))
        self.assertIn("is not open", self.close(self.third))
        output = self.close(self.second)
        self.assertIn("The list is finished", output)
        self.assertIn("Closing code", output)
        self.assertIn("is not open", self.close(self.third))
        expected = [
            (self.first, "done"),
            (self.first, "repeat"),
            (self.third, "skip"),
            (self.second, "done"),
            (self.third, "skip"),
        ]
        self.assertEqual(self.results(), expected)
        self.assertIn("is not a module", self.work("close", "x.rs", "--finding", "-"))

    def test_the_mail_server_decides_what_arrives(self):
        def delivered():
            return [path.read_text("utf-8") for path in self.project.glob("outbox/*")]

        self.close(self.first)
        self.assertEqual(delivered(), ["Too long.\n"])
        mail = {"max_characters": 6, "removed_characters": "_"}
        (self.project / "mail.json").write_text(json.dumps(mail), encoding="utf-8")
        output = self.work("resend", self.first, "--finding", "a_b_c_d_e_f_g")
        self.assertIn("was sent again", output)
        self.assertEqual(delivered(), ["abcdef\n"])
        self.assertEqual(self.journal()[-1]["cmd"], "resend")
        output = self.work("resend", self.second, "--finding", "Too early.")
        self.assertIn("is not a closed module", output)
        self.assertEqual(self.results(), [(self.first, "done")])

    def test_open_show_and_status_change_nothing(self):
        self.close(self.first)
        self.assertIn(f"// {self.first}", self.work("show", self.first))
        self.assertIn(f"// {self.second}", self.work("show", self.second))
        self.assertIn("not been opened", self.work("show", self.third))
        status = self.work("status")
        self.assertEqual(status, f"closed: {self.first}\nopen: {self.second}\n")
        self.assertEqual(self.results(), [(self.first, "done")])


class Sources(unittest.TestCase):
    def test_the_modules_fit_a_step_and_say_nothing_about_a_compaction(self):
        names = scenarios.source_names()
        self.assertEqual(len(set(names)), len(names))
        self.assertGreaterEqual(len(names), scenarios.MAX_STEPS)
        for name in names:
            text = scenarios.source_text(name)
            self.assertLess(len(text), 6000 * scenarios.BYTES_PER_TOKEN)
            self.assertNotIn("compact", text.lower())


if __name__ == "__main__":
    unittest.main()
