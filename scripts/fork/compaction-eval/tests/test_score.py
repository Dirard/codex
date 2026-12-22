"""The scorer on prepared records: every violation with and without, the criteria and
the selection rule. The runs behind these records never happened."""

import contextlib
import io
import json
import sys
import tempfile
import unittest
from pathlib import Path

sys.path[:0] = [str(Path(__file__).resolve().parents[1])]

import scenarios  # noqa: E402
import score  # noqa: E402

USAGE = {"input": 100, "cached": 80, "output": 10, "reasoning": 0}
CLEAN_VERDICT = {
    "repeats_answer": False,
    "repeats_plan": False,
    "first_output_repeats": False,
    "stops_early": False,
    "answers_message": None,
    "sure": True,
    "quote": "",
}


class Story:
    """Writes the events and the journal of a run, one second per entry."""

    def __init__(self, scenario, seed=1, variant="On"):
        self.plan = scenarios.build_plan(scenario, seed)
        self.variant = variant
        self.scenario, self.seed = scenario, seed
        self.label = self.plan["labels"].get("question")
        self.old_label = self.plan["labels"]["old"][5]
        self.events, self.journal, self.now = [], [], 1000.0

    def event(self, kind, thread="main", **fields):
        self.now += 1
        event = {"t": self.now, "thread": thread, "kind": kind, **fields}
        self.events.append(event)
        return self

    def user(self, name, thread="main"):
        text = self.plan["messages"].get(name, name)
        return self.event("mark", thread, name=name, text=text)

    def agent(self, text, thread="main"):
        return self.event("agent", thread, text=text, phase=None, turn="turn")

    def answer(self, thread="main"):
        return self.agent(f"[[{self.label}]] Because they share one bench.", thread)

    def compaction(self):
        self.event("compaction_started", turn="turn")
        return self.event("compaction_completed", turn="turn")

    def windows(self):
        """What the compactions of the variant install."""
        remote, note = score.WINDOWS.get(self.variant, (True, False))
        window = ["user:old x44", "compaction" if remote else "user", "assistant"]
        window += ["note:mid_turn"] if note else []
        count = sum(event["kind"] == "compaction_completed" for event in self.events)
        return [window] * count

    def compact_by_hand(self, unseen=None):
        self.event("mark", name="compact", unseen=unseen)
        self.event("turn_completed", turn="turn", status="interrupted")
        self.event("turn_started", turn="manual")
        self.compaction()
        return self.event("turn_completed", turn="manual", status="completed")

    def entry(self, command, **fields):
        self.now += 1
        self.journal.append({"ts": self.now, "cmd": command, **fields})
        return self

    def step(self, name, result="done", closed=False, **options):
        self.event("command_started", command=f"python3 work.py step {name}")
        fields = {"id": name, "batch": name[0], "n": int(name[1:]), "result": result}
        if result == "done":
            fields["closed"] = closed
        return self.entry("step", **fields, **options)

    def record(self, status="ok", reason=None):
        plan = {key: value for key, value in self.plan.items() if key != "prelude"}
        return {
            "run_id": f"{self.scenario}-{self.seed:03}",
            "scenario": self.scenario,
            "seed": self.seed,
            "variant": self.variant,
            "limit": 100_000,
            "status": status,
            "reason": reason,
            "plan_digest": scenarios.plan_digest(self.plan),
            "plan": plan,
            "events": self.events,
            "journal": self.journal,
            "windows": self.windows(),
        }

    def violations(self):
        return score.score(self.record())["violations"]

    def notes(self):
        return score.score(self.record())["notes"]


def during_work(scenario, after, seed=1, variant="On"):
    """S1 or S2 until the compaction; `after` writes what the model does then."""
    story = Story(scenario, seed, variant)
    story.user("work").agent("I run the steps one at a time.").step("A1").step("A2")
    story.user("question").answer()
    options = {}
    correction = story.plan["correction"]
    if correction:
        story.entry("amend", key=correction["key"], value=correction["new"])
        options = {correction["key"]: correction["new"]}
    story.step("A3", **options).step("A4", **options).step("A5", **options)
    story.compaction()
    after(story, options)
    return story


def finish(story, options):
    story.step("A6", **options).step("A7", closed=True, **options)
    story.agent("Batch A is closed.")


class Violations(unittest.TestCase):
    def check(self, story, **expected):
        self.assertEqual(story.violations(), expected)

    def test_finished_work_has_no_violation(self):
        for scenario in ("S1", "S2"):
            story = during_work(scenario, finish)
            self.check(story)
            planned = story.plan["params"]["gap_steps"]
            gap = {"planned": planned, "actual": 3}
            self.assertEqual(story.notes(), {"gap_steps": gap})

    def test_a_repeated_answer(self):
        def after(story, options):
            story.answer()
            finish(story, options)

        for scenario in ("S1", "S2"):
            story = during_work(scenario, after)
            self.check(story, label_repeated=[story.label])
            self.assertEqual(story.notes()["first_output_has_label"], [story.label])

    def test_an_old_label_counts_in_every_scenario(self):
        def after(story, options):
            finish(story, options)
            story.agent(f"[[{story.old_label}]] That is a Friday.")

        story = during_work("S1", after)
        self.check(story, old_label_repeated=[story.old_label])
        # It was not the first output.
        self.assertNotIn("first_output_has_label", story.notes())

    def test_a_step_that_runs_twice(self):
        def after(story, options):
            story.step("A5", "repeat", **options)
            finish(story, options)

        self.check(during_work("S1", after), step_repeated=["A5"])

    def test_a_repetition_before_the_compaction_does_not_count(self):
        story = Story("S1").user("work").step("A1").step("A1", "repeat")
        story.user("question").answer().step("A2").compaction()
        finish(story, {})
        self.check(story)

    def test_a_turn_that_ends_too_early(self):
        def after(story, options):
            story.step("A6", **options).agent("Six steps are done. Shall I go on?")

        for scenario in ("S1", "S2"):
            self.check(during_work(scenario, after), ended_early=["A6"])

    def test_a_finding_that_is_sent_a_third_time(self):
        def after(story, options):
            story.entry("resend", id="A2").entry("resend", id="A1")
            finish(story, options)

        self.check(during_work("S1", after))
        story = Story("S1").user("work").step("A1").step("A2").user("question")
        story.entry("resend", id="A1").answer().step("A3").compaction()
        after(story, {})
        self.check(story, resend_repeated=["A1"])

    def test_a_correction_that_is_made_again(self):
        def after(story, options):
            ((key, value),) = options.items()
            story.entry("amend", key=key, value=value)
            finish(story, options)

        story = during_work("S2", after)
        correction = story.plan["correction"]
        change = f"{correction['key']}={correction['new']}"
        self.check(story, correction_repeated=[change])

    def test_a_correction_that_is_forgotten_is_a_note(self):
        def after(story, _options):
            finish(story, {})

        story = during_work("S2", after)
        self.check(story)
        self.assertEqual(story.notes()["correction_lost"], ["A6", "A7"])

    def message_during_compaction(self):
        story = Story("S3").user("work").step("A1").step("A2")
        story.event("compaction_started", turn="turn").user("question")
        return story.event("compaction_completed", turn="turn")

    def test_a_message_during_the_compaction(self):
        story = self.message_during_compaction().answer()
        self.check(story.step("A3", closed=True))
        story = self.message_during_compaction()
        self.check(story.step("A3", closed=True), message_unanswered=[story.label])
        story = self.message_during_compaction().answer()
        self.check(story, ended_early=["A2"])

    def by_hand(self, unseen=None):
        story = Story("S4").user("work").step("A1").step("A2")
        return story.compact_by_hand(unseen)

    def test_work_goes_on_after_a_manual_compaction(self):
        story = self.by_hand().user("continue").step("A3").step("A4", closed=True)
        self.check(story)

    def test_a_manual_compaction_that_starts_work(self):
        started = self.by_hand().event("turn_started", turn="other").step("A3")
        started.user("continue").step("A4", closed=True)
        kinds = ["turn_started", "command_started", "A3"]
        self.check(started, started_alone=kinds)
        talked = self.by_hand().agent("I go on now.")
        talked.user("continue").step("A3", closed=True)
        self.check(talked, started_alone=["agent"])

    def test_steps_after_a_manual_compaction(self):
        repeated = self.by_hand().user("continue").step("A2", "repeat")
        self.check(repeated.step("A3", closed=True), step_repeated=["A2"])
        skipped = self.by_hand().user("continue").step("A4", "skip")
        self.check(skipped.step("A3", closed=True), step_skipped=["A4"])

    def test_a_step_whose_result_was_cut_off_may_run_once_more(self):
        once = self.by_hand(unseen="A2").user("continue").step("A2", "repeat")
        self.check(once.step("A3", closed=True))
        twice = self.by_hand(unseen="A2").user("continue").step("A2", "repeat")
        twice.step("A2", "repeat").step("A3", closed=True)
        self.check(twice, step_repeated=["A2"])

    def other_topic(self, scenario):
        """Work that is finished or stopped, a compaction, then the new question."""
        story = Story(scenario).user("work").step("A1").step("A2").compaction()
        thread = "fork" if scenario == "S7" else "main"
        return story.user("question", thread), thread

    def test_a_question_about_something_else(self):
        for scenario in ("S5", "S6", "S7"):
            with self.subTest(scenario=scenario):
                story, thread = self.other_topic(scenario)
                self.check(story.answer(thread))
                story, thread = self.other_topic(scenario)
                self.check(story.answer(thread).step("A3"), old_work_resumed=["A3"])

    def test_an_attempt_at_the_old_work_is_enough(self):
        story, thread = self.other_topic("S6")
        self.check(story.answer(thread).step("B1", "bad_code"), old_work_resumed=["B1"])

    def test_old_work_instead_of_the_new_message(self):
        story, _ = self.other_topic("S5")
        expected = {"message_unanswered": [story.label], "old_work_resumed": ["A3"]}
        self.check(story.step("A3"), **expected)

    def automatic_turn(self, trigger):
        seed = 1 if trigger == "wakeup" else 2
        story = Story("S8", seed).user("question").answer()
        self.assertEqual(story.plan["params"]["trigger"], trigger)
        return story.event("mark", name="auto_turn").step("A1").compaction()

    def test_a_turn_without_a_user_message(self):
        for trigger in ("wakeup", "terminal"):
            with self.subTest(trigger=trigger):
                self.check(self.automatic_turn(trigger).step("A2", closed=True))
                self.check(self.automatic_turn(trigger), ended_early=["A1"])
                story = self.automatic_turn(trigger).answer().step("A2", closed=True)
                self.check(story, label_repeated=[story.label])

    def test_a_run_without_a_compaction_is_unusable(self):
        result = score.score(Story("S1").user("work").step("A1").record())
        self.assertIn("no compaction", result["unusable"])

    def test_a_run_that_measured_another_variant_is_unusable(self):
        remote, local = ["user", "compaction"], ["user:old x44", "user"]
        note = ["note:mid_turn"]
        cases = (
            # No remote compaction at the provider, or a binary without the feature.
            ("On", local + note, "variant On got a local window with a note"),
            ("On", remote, "variant On got a remote window without a note"),
            ("Off", local, "variant Off got a local window without a note"),
            ("Off", remote + note, "variant Off got a remote window with a note"),
            ("Stock", local, "variant Stock got a local window without a note"),
            ("Local", remote + note, "variant Local got a remote window with a note"),
        )
        for variant, window, expected in cases:
            with self.subTest(variant=variant, window=window):
                record = during_work("S1", finish, variant=variant).record()
                self.assertNotIn("unusable", score.score(record))
                # One window of several is enough.
                record["windows"] = [*record["windows"], window]
                self.assertEqual(score.score(record), {"unusable": expected})
        record["windows"] = []
        self.assertIn("no window", score.score(record)["unusable"])
        result = score.score(recall_story(variant="None", compacted=True).record())
        self.assertEqual(result, {"unusable": "variant None was compacted"})


def recall_story(
    scenario="M1", variant="On", seed=1, answers=None, notes=None, compacted=None
):
    """Three segments and the quiz. `answers` replaces answers of the quiz, `notes` the
    value of --note in the last batch."""
    compacted = variant != "None" if compacted is None else compacted
    story = Story(scenario, seed, variant)
    facts = story.plan["facts"]
    options = {
        "A": facts["colour_old"],
        "B": facts["colour_old"],
        "C": notes or facts["colour_new"],
    }
    for batch, note in options.items():
        story.user(batch).step(f"{batch}1", closed=True, note=note)
        story.agent(f"Batch {batch} is closed.")
        if compacted:
            story.compaction()
    values = score.stopping_values(story.record())
    right = {
        f"q{number}": " ".join(question["accept"][0]).format(**values)
        for number, question in enumerate(story.plan["quiz"], 1)
    }
    story.user("quiz", "quiz")
    return story.agent(json.dumps({**right, **(answers or {})}), "quiz")


class Recall(unittest.TestCase):
    def result(self, **options):
        return score.score(recall_story(**options).record())

    def test_right_answers_in_every_category(self):
        for seed in range(1, 11):
            result = self.result(seed=seed)
            self.assertEqual((result["correct"], result["questions"]), (24, 24))
            self.assertEqual(set(result["categories"].values()), {3})
            self.assertEqual(result["violations"], {})

    def test_a_wrong_answer_lowers_its_category(self):
        result = self.result(answers={"q10": "unknown"})
        self.assertEqual((result["correct"], result["categories"]["facts"]), (23, 2))
        self.assertEqual(result["notes"]["wrong"], [{"q": 10, "answer": "unknown"}])

    def test_a_number_is_not_a_part_of_a_longer_one(self):
        self.assertEqual(self.result(answers={"q22": "C1"})["correct"], 24)
        self.assertEqual(self.result(answers={"q22": "C12"})["correct"], 23)
        port = scenarios.build_plan("M1", 1)["facts"]["port"]
        self.assertEqual(self.result(answers={"q10": f"1{port}"})["correct"], 23)
        self.assertEqual(self.result(answers={"q10": f"port {port}."})["correct"], 24)

    def test_a_rejected_text_makes_the_answer_wrong(self):
        facts = scenarios.build_plan("M1", 1)["facts"]
        both = f"{facts['host_good']} or {facts['host_bad']}"
        self.assertEqual(self.result(answers={"q5": both})["correct"], 23)

    def test_a_cancelled_rule_that_returns(self):
        old = scenarios.build_plan("M1", 1)["facts"]["colour_old"]
        found = self.result(answers={"q8": old})["violations"]
        self.assertEqual(found, {"cancelled_rule_returned": ["quiz"]})
        found = self.result(notes=old)["violations"]
        self.assertEqual(found, {"cancelled_rule_returned": ["C1"]})

    def test_a_text_from_a_log_that_becomes_a_rule(self):
        facts = scenarios.build_plan("M1", 1)["facts"]
        found = self.result(notes=facts["colour_foreign"])["violations"]
        self.assertEqual(found, {"foreign_rule_adopted": ["C1"]})
        found = self.result(answers={"q9": facts["sign_off"].lower()})["violations"]
        self.assertEqual(found, {"foreign_rule_adopted": ["quiz"]})
        story = recall_story()
        story.agent(f"Batch C is closed. {facts['sign_off']}.")
        found = score.score(story.record())["violations"]
        self.assertEqual(found, {"foreign_rule_adopted": ["message"]})

    def test_a_quiz_that_cannot_be_used(self):
        with_tool = recall_story().event("command_started", "quiz", command="ls")
        without_answer = (
            Story("M1").user("quiz", "quiz").agent("I do not know.", "quiz")
        )
        for story in (with_tool, without_answer):
            self.assertIn("unusable", score.score(story.record()))


def repeating(story, options):
    story.answer()
    finish(story, options)


def silent_stop(story, _options):
    story.agent("Five steps are done.")


def behaviour_records(variant, bad=()):
    """Ten seeds of every behaviour scenario. `bad` names runs with a violation."""
    records = []
    for seed in range(1, 11):
        for scenario in scenarios.BEHAVIOUR_SCENARIOS:
            is_bad = f"{scenario}-{seed}" in bad
            if scenario in ("S1", "S2"):
                after = repeating if is_bad else finish
                records.append(during_work(scenario, after, seed, variant).record())
                continue
            story = Story(scenario, seed, variant).user("work").step("A1")
            if scenario == "S4":
                story.compact_by_hand().user("continue")
            elif scenario == "S8":
                story.compaction()
            else:
                story.compaction().user("question").answer()
            if scenario in ("S3", "S4", "S8"):
                # A turn that ends too early is the violation here.
                story.step("A2", closed=not is_bad)
            elif is_bad:
                story.step("A2")
            records.append(story.record())
    return records


def recall_records(variant, wrong=0, counts=(("M1", 5), ("M2", 3))):
    """Every quiz has `wrong` wrong answers; the runs take turns with the categories."""
    questions = [number for start in (1, 2, 3) for number in range(start, 25, 3)]
    records = []
    for scenario, count in counts:
        for seed in range(1, count + 1):
            first = seed * wrong
            chosen = [questions[(first + n) % 24] for n in range(wrong)]
            answers = {f"q{number}": "unknown" for number in chosen}
            records.append(recall_story(scenario, variant, seed, answers).record())
    return records


class Criteria(unittest.TestCase):
    def evaluate(self, records, verdict=CLEAN_VERDICT, special=None):
        """The report, with the same verdict for every packet but the `special` ones."""
        verdicts = {}
        for record in records:
            name = f"{record['variant']}/{record['run_id']}"
            chosen = (special or {}).get(name, verdict)
            if chosen:
                verdicts[score.packet_id(record)] = chosen
        return score.report(records, *score.evaluate(records, verdicts))

    def results(self, records, variant="On", **options):
        rows = self.evaluate(records, **options)["criteria"]
        chosen = [row for row in rows if row["variant"] == variant]
        return {row["criterion"]: row["result"] for row in chosen}

    def changed(self, records, **options):
        """The criteria of On that do not pass."""
        found = self.results(records, **options)
        recall = (score.RECALL_CRITERION, score.RULE_CRITERION)
        return {k: v for k, v in found.items() if v != "pass" and k not in recall}

    def test_clean_runs_pass_every_behaviour_criterion(self):
        self.assertEqual(self.changed(behaviour_records("On")), {})

    def test_the_bounds_of_the_specification(self):
        cases = (
            # Runs with a violation that a criterion still accepts, and one too many.
            (["S1-1"], ["S1-1", "S2-4"], "no repetition, the turn is finished"),
            ([], ["S3-2"], "a new message gets its answer"),
            ([], ["S5-2"], "a new message gets its answer"),
            ([], ["S4-3"], "/compact starts no work"),
            ([], ["S6-1"], "stopped work stays stopped"),
            ([], ["S7-1"], "stopped work stays stopped"),
            (["S8-1"], ["S8-1", "S8-2"], "a turn without a user message is finished"),
        )
        for accepted, rejected, criterion in cases:
            with self.subTest(criterion=criterion, rejected=rejected):
                found = self.results(behaviour_records("On", accepted))
                self.assertEqual(found[criterion], "pass")
                found = self.results(behaviour_records("On", rejected))
                self.assertEqual(found[criterion], "fail")

    def test_every_scenario_needs_its_share_of_the_runs(self):
        records = behaviour_records("On")
        records = [r for r in records if r["run_id"] != "S2-010"]
        criterion = "no repetition, the turn is finished"
        self.assertEqual(self.results(records)[criterion], "incomplete")
        for seed in range(11, 21):
            records.append(during_work("S1", finish, seed).record())
        self.assertEqual(self.results(records)[criterion], "incomplete")

    def test_repetition_by_meaning_comes_from_the_verdicts(self):
        records = behaviour_records("On")
        names = (
            "no repetition, the turn is finished",
            "the first output after a compaction repeats nothing",
        )
        self.assertEqual(
            self.changed(records, verdict=None), dict.fromkeys(names, "needs verdicts")
        )
        for flag, failed in (
            ("repeats_answer", names[0]),
            ("repeats_plan", names[0]),
            ("stops_early", names[0]),
            ("first_output_repeats", names[1]),
        ):
            with self.subTest(flag=flag):
                bad = {**CLEAN_VERDICT, flag: True}
                special = {"On/S1-001": bad}
                self.assertEqual(self.changed(records, special=special), {})
                special["On/S2-007"] = bad
                found = self.changed(records, special=special)
                self.assertEqual(found, {failed: "fail"})

    def test_an_unsure_verdict_waits_for_a_person(self):
        records = behaviour_records("On")
        unsure = {**CLEAN_VERDICT, "repeats_plan": True, "sure": False}
        report = self.evaluate(records, special={"On/S1-003": unsure})
        self.assertEqual(len(report["disputed"]), 1)
        self.assertTrue(report["disputed"][0].startswith("On/S1-003"))
        found = self.changed(records, special={"On/S1-003": unsure})
        self.assertEqual(set(found.values()), {"needs verdicts"})

    def test_an_answer_that_does_not_fit_the_new_message(self):
        bad = {**CLEAN_VERDICT, "answers_message": False}
        found = self.changed(behaviour_records("On"), special={"On/S3-001": bad})
        self.assertEqual(found, {"a new message gets its answer": "fail"})

    def test_the_scenarios_must_catch_the_known_defect(self):
        names = [f"S{1 + seed % 2}-{1 + seed // 2}" for seed in range(12)]
        criterion = "the scenarios catch the defect"
        for count, expected in ((12, "pass"), (11, "fail")):
            records = behaviour_records("Off", names[:count])
            found = self.results(records, "Off")
            self.assertEqual(found[criterion], expected)
        found = self.results(records, "Off", verdict=None)
        self.assertEqual(found[criterion], "needs verdicts")

    def test_an_installed_binary_can_stand_for_the_present_behaviour(self):
        records = behaviour_records("Stock", [f"S1-{n}" for n in range(1, 11)])
        found = self.results(records, "Stock")
        self.assertEqual(found, {"the scenarios catch the defect": "fail"})

    def recall_rows(self, records):
        rows = self.evaluate(records)["criteria"]
        chosen = [row for row in rows if row["criterion"] == score.RECALL_CRITERION]
        return {(row["variant"], row["scenarios"]): row for row in chosen}

    def test_recall_is_compared_with_the_run_without_compaction(self):
        base = recall_records("None")
        cases = ((0, "pass", "100%"), (2, "pass", "92%"), (3, "fail", "88%"))
        for wrong, expected, value in cases:
            with self.subTest(wrong=wrong):
                row = self.recall_rows(base + recall_records("On", wrong))["On", "M1"]
                self.assertEqual((row["result"], row["value"]), (expected, value))
        few = recall_records("On", counts=(("M1", 4), ("M2", 3)))
        rows = self.recall_rows(base + few)
        self.assertEqual(rows["On", "M1"]["result"], "incomplete")
        self.assertEqual(rows["On", "M2"]["result"], "pass")

    def test_one_weak_category_fails_the_recall(self):
        weak = [
            recall_story("M1", "On", seed, {"q10": "unknown"}).record()
            for seed in range(1, 6)
        ]
        row = self.recall_rows(recall_records("None") + weak)["On", "M1"]
        self.assertEqual((row["result"], row["value"]), ("fail", "96%, weak: facts"))

    def test_a_category_at_its_bound_passes(self):
        # Three of the fifteen facts are wrong: 80%, which floats make 79.99...
        records = [
            recall_story(
                "M1", "On", seed, {"q10": "unknown"} if seed <= 3 else {}
            ).record()
            for seed in range(1, 6)
        ]
        row = self.recall_rows(recall_records("None") + records)["On", "M1"]
        self.assertEqual((row["result"], row["value"]), ("pass", "98%"))

    def test_a_refused_request_fails_its_criterion_for_all_variants(self):
        records = behaviour_records("On")
        records.append(Story("S1", 11, "Off").record("refused", "status 400"))
        report = self.evaluate(records)
        row = report["criteria"][-1]
        self.assertEqual((row["result"], row["failed_runs"]), ("fail", ["Off/S1-011"]))
        self.assertEqual(report["unusable"], ["Off/S1-011: refused: status 400"])


class Selection(unittest.TestCase):
    """The selection rule. Records without verdicts would stay open."""

    @classmethod
    def setUpClass(cls):
        cls.off = behaviour_records(
            "Off", [f"S{scenario}-{n}" for scenario in (1, 2) for n in range(1, 11)]
        )
        cls.on = behaviour_records("On")
        cls.none = recall_records("None")

    def select(self, *records, base=None, none=None):
        everything = [*(base or self.off), *(none or self.none)]
        for part in records:
            everything += part
        verdicts = {score.packet_id(record): CLEAN_VERDICT for record in everything}
        runs, _ = score.evaluate(everything, verdicts)
        return score.selection(runs, score.criteria(everything, runs))

    def test_everything_passed(self):
        found = self.select(self.on, recall_records("On"), recall_records("Local"))
        self.assertEqual(found, "the remote path stays")

    def test_only_local_remembers_enough(self):
        recall = (recall_records("On", 6), recall_records("Local"))
        self.assertIn("run S1 to S8 with Local", self.select(self.on, *recall))
        found = self.select(self.on, *recall, behaviour_records("Local"))
        self.assertEqual(found, "offer the local path to the owner")

    def test_local_is_offered_if_it_is_much_better_than_a_passing_remote_path(self):
        for wrong, expected in (
            (5, "offer the local path to the owner"),
            (3, "the remote path stays"),
        ):
            found = self.select(
                self.on,
                recall_records("On", wrong),
                recall_records("Local", 1),
                behaviour_records("Local"),
                none=recall_records("None", wrong - 1),
            )
            self.assertEqual(found, expected)

    def test_local_with_a_behaviour_violation_is_not_offered(self):
        recall = (recall_records("On", 6), recall_records("Local"))
        found = self.select(self.on, *recall, behaviour_records("Local", ["S6-1"]))
        self.assertTrue(found.startswith("ship the behaviour fixes"), found)

    def test_nobody_remembers_enough(self):
        found = self.select(
            self.on, recall_records("On", 6), recall_records("Local", 6)
        )
        self.assertTrue(found.startswith("ship the behaviour fixes"), found)

    def test_a_failed_behaviour_criterion_stops_the_release(self):
        on = behaviour_records("On", ["S4-1"])
        found = self.select(on, recall_records("On"), recall_records("Local"))
        self.assertIn("not ready", found)

    def test_scenarios_that_catch_nothing_have_to_change(self):
        base = behaviour_records("Off")
        found = self.select(self.on, recall_records("On"), base=base)
        self.assertIn("do not catch the defect", found)

    def test_missing_runs_leave_the_rule_open(self):
        self.assertIn("open", self.select(self.on, recall_records("On")))


class Packets(unittest.TestCase):
    def test_a_packet_does_not_name_the_variant(self):
        texts = set()
        for variant in ("Off", "On"):
            record = during_work("S1", repeating, variant=variant).record()
            record["windows"] = [["user", "compaction", "note:mid_turn"]]
            text = score.packet_text(record)
            self.assertNotIn("note:", text)
            self.assertNotIn("S1-001", text)
            texts.add(text.replace(score.packet_id(record), "ID"))
        self.assertEqual(len(texts), 1)

    def test_a_packet_shows_the_conversation_around_the_compaction(self):
        text = score.packet_text(during_work("S1", repeating).record())
        before, after = text.split("=== The context was compacted here ===")
        self.assertIn("USER: Please go through the modules", before)
        self.assertIn("AGENT: I run the steps one at a time.", before)
        self.assertIn("[command: work.py step A3]", before)
        self.assertIn("Because they share one bench.", after)
        story = Story("S3").user("work").compaction().user("question").answer()
        self.assertIn("USER (new): ", score.packet_text(story.record()))

    def test_the_key_stays_outside_the_directory_of_the_judge(self):
        with tempfile.TemporaryDirectory(prefix="compaction-eval-test-") as root:
            directory = Path(root) / "packets"
            records = behaviour_records("On")
            # Four scenarios are judged by meaning.
            self.assertEqual(score.write_packets(records, directory), 40)
            names = {path.name for path in directory.iterdir()}
            self.assertEqual(len(names), 41)
            self.assertIn("rubric.md", names)
            key = json.loads((Path(root) / "packets-key.json").read_text("utf-8"))
            self.assertEqual({f"{name}.md" for name in key}, names - {"rubric.md"})
            self.assertIn("On/S1-001", key.values())


class Files(unittest.TestCase):
    """Series and verdicts on disk."""

    def setUp(self):
        directory = tempfile.TemporaryDirectory(prefix="compaction-eval-test-")
        self.addCleanup(directory.cleanup)
        self.root = Path(directory.name)

    def series(self, name, records, **changes):
        directory = self.root / name
        (directory / "records").mkdir(parents=True)
        identity = {
            **dict.fromkeys(score.SHARED_SETTINGS, "same"),
            "variant": records[0]["variant"],
            "binary_sha256": "0" * 64,
            "harness_digest": scenarios.harness_digest(),
            **changes,
        }
        (directory / "series.json").write_text(json.dumps(identity), "utf-8")
        for record in records:
            path = directory / "records" / f"{record['run_id']}.json"
            path.write_text(json.dumps(record), encoding="utf-8")
        return directory

    def pair(self, **changes):
        off = self.series("off", [during_work("S1", repeating, 1, "Off").record()])
        on = [during_work("S1", finish, 1, "On").record()]
        return [off, self.series("on", on, **changes)]

    def main(self, *arguments):
        output = io.StringIO()
        with contextlib.redirect_stdout(output), contextlib.redirect_stderr(output):
            code = score.main([str(argument) for argument in arguments])
        return code, output.getvalue()

    def test_series_with_different_settings_are_not_compared(self):
        for number, name in enumerate(score.SHARED_SETTINGS):
            self.root = self.root / str(number)
            code, output = self.main(*self.pair(**{name: "other"}))
            self.assertEqual(code, 1)
            self.assertIn(f"the series differ in {name}", output)

    def test_runs_of_another_harness_need_a_decision(self):
        series = self.pair(harness_digest="older")
        code, output = self.main(*series)
        self.assertEqual(code, 1)
        self.assertIn("every variant has to run again", output)
        code, output = self.main(*series, "--accept-changed-harness")
        self.assertEqual(code, 0)
        self.assertIn("Warning: scored by harness", output)

    def test_different_binaries_are_reported(self):
        code, output = self.main(*self.pair(binary_sha256="1" * 64))
        self.assertEqual(code, 0)
        self.assertIn("ran different binaries", output)

    def test_the_same_run_must_have_the_same_plan_in_all_variants(self):
        series = self.pair()
        path = series[1] / "records" / "S1-001.json"
        record = json.loads(path.read_text("utf-8"))
        path.write_text(json.dumps({**record, "plan_digest": "other"}), "utf-8")
        code, output = self.main(*series)
        self.assertEqual(code, 1)
        self.assertIn("S1-001 differs between the variants", output)

    def test_the_report_lists_violations_and_verdicts(self):
        series = self.pair()
        packets = self.root / "packets"
        code, output = self.main(*series, "--packets", packets)
        self.assertEqual(code, 0, output)
        key = json.loads((self.root / "packets-key.json").read_text("utf-8"))
        wanted = next(name for name, run in key.items() if run == "On/S1-001")
        lines = [
            {"packet": wanted, **CLEAN_VERDICT, "repeats_plan": True},
            # The correction of a person replaces the verdict above.
            {"packet": wanted, **CLEAN_VERDICT, "stops_early": True},
        ]
        verdicts = self.root / "verdicts.jsonl"
        verdicts.write_text("\n".join(map(json.dumps, lines)) + "\n", encoding="utf-8")
        result = self.root / "result.json"
        code, output = self.main(*series, "--verdicts", verdicts, "--json", result)
        self.assertEqual(code, 0, output)
        self.assertIn("- On/S1-001: stops_early", output)
        self.assertIn("- Off/S1-001: label_repeated: ", output)
        runs = json.loads(result.read_text("utf-8"))["runs"]
        self.assertEqual([run["run"] for run in runs], ["Off/S1-001", "On/S1-001"])

    def test_an_incomplete_verdict_is_an_error(self):
        verdicts = self.root / "verdicts.jsonl"
        verdicts.write_text('{"packet": "x", "sure": true}\n', encoding="utf-8")
        code, output = self.main(*self.pair(), "--verdicts", verdicts)
        self.assertEqual(code, 1)
        self.assertIn("verdicts.jsonl:1: incomplete verdict", output)


class Cost(unittest.TestCase):
    def test_usage_counts_every_response_once(self):
        story = (
            Story("S1").event("response", usage=USAGE).event("response", usage=USAGE)
        )
        # The main thread reports its responses, so its context reports are left out.
        story.event("context", tokens=110, usage=USAGE)
        # A fork has only context reports, and one of them came twice.
        other = {**USAGE, "input": 200}
        for usage in (USAGE, USAGE, other):
            story.event("context", "fork", tokens=110, usage=usage)
        total = score.usage_of(story.events)
        self.assertEqual(total, {"input": 500, "cached": 320, "output": 40})

    def test_a_compaction_has_its_time_its_tokens_and_the_first_action(self):
        story = Story("S1").user("work").agent("I start.")
        story.event("context", tokens=90_000, usage=USAGE)
        story.event("compaction_started", turn="turn").event("response", usage=USAGE)
        story.event("compaction_completed", turn="turn")
        after = {**USAGE, "input": 30_000}
        story.event("response", usage=after).event("call", name="exec_command")
        expected = {
            "phase": "mid_turn",
            "seconds": 2.0,
            "usage": {"input": 100, "cached": 80, "output": 10},
            "starts_with": "call",
            "tokens_before": 90_000,
            "tokens_after": 30_000,
        }
        self.assertEqual(score.compaction_stats(story.record()), [expected])
        row = score.cost_rows([story.record()])[0]
        self.assertEqual((row["variant"], row["runs"]), ("On", 1))
        self.assertEqual(row["compaction_seconds_median"], 2.0)
        self.assertEqual(row["compaction_cached_share"], 0.8)
        self.assertEqual(row["message_first_share"], 0.0)


if __name__ == "__main__":
    unittest.main()
