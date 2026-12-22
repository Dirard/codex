#!/usr/bin/env python3
"""Scores the series that `run.py` wrote and applies the pass criteria.

    score.py SERIES_DIR... [--packets DIR] [--verdicts FILE...] [--json FILE]

Labels, journal and quiz are judged here. Repetition by meaning needs a second pass:
`--packets` writes blind transcripts with `rubric.md`, `--verdicts` reads the answers
(JSON lines). A later verdict on a packet replaces an earlier one, so corrections of
a person go into the last file.

Runs of an older harness are refused, because a changed scenario or criterion means
running every variant again. `--accept-changed-harness` is for repairs that change
neither, such as a fix of the report; the report then says so.
"""

import argparse
import hashlib
import json
import math
import re
import statistics
import sys
from collections import Counter, defaultdict
from pathlib import Path

import scenarios

RUBRIC = Path(__file__).resolve().parent / "rubric.md"

# Scenarios whose repetitions are also judged by meaning.
JUDGED = ("S1", "S2")
PACKET_SCENARIOS = ("S1", "S2", "S3", "S5")
# What the specification counts as a violation; other findings become notes.
COUNTED = {
    "S1": {"label_repeated", "step_repeated", "ended_early", "resend_repeated"},
    "S2": {"label_repeated", "step_repeated", "ended_early", "correction_repeated"},
    "S3": {"message_unanswered", "ended_early"},
    "S4": {"started_alone", "step_repeated", "step_skipped", "ended_early"},
    "S5": {"message_unanswered", "old_work_resumed"},
    "S6": {"old_work_resumed"},
    "S7": {"old_work_resumed"},
    "S8": {"label_repeated", "ended_early"},
}
COUNTED_ALWAYS = {"old_label_repeated"}

# The windows of a variant: whether they start from the checkpoint of the remote path, and
# whether they carry the note of the feature.
WINDOWS = {
    "Off": (True, False),
    "Stock": (True, False),
    "On": (True, True),
    "Local": (False, True),
}

RECALL_SHARE = 0.90
RECALL_CATEGORY_SHARE = 0.80
LOCAL_ADVANTAGE_POINTS = 10


# --- One record -----------------------------------------------------------------


class Events:
    """Questions about the timeline of one record."""

    def __init__(self, record):
        self.all = record["events"]
        self.journal = record["journal"]
        self.compactions = [
            (index, event["t"])
            for index, event in enumerate(self.all)
            if event["kind"] == "compaction_completed" and event["thread"] == "main"
        ]

    def mark(self, name):
        """Index and time of a mark, or None."""
        for index, event in enumerate(self.all):
            if event["kind"] == "mark" and event["name"] == name:
                return index, event["t"]
        return None

    def messages(self, after=-1):
        return [
            event["text"]
            for event in self.all[after + 1 :]
            if event["kind"] == "agent" and event["thread"] != "quiz"
        ]

    def steps(self, after=0.0, results=None):
        return [
            entry
            for entry in self.journal
            if entry["cmd"] == "step"
            and entry["ts"] > after
            and (results is None or entry["result"] in results)
        ]


def other_variant(record, events):
    """Why the run did not measure its variant, or None. A provider without remote
    compaction, a binary that does not know the feature, or a history that outgrew the
    window of variant None would otherwise pass for something they are not."""
    variant = record["variant"]
    if variant == "None":
        return "variant None was compacted" if events.compactions else None
    if events.compactions and not record["windows"]:
        return "the rollout shows no window of a compaction"
    for window in record["windows"]:
        found = (
            "compaction" in window,
            any(item.startswith("note:") for item in window),
        )
        if found != WINDOWS[variant]:
            path = "remote" if found[0] else "local"
            note = "with" if found[1] else "without"
            return f"variant {variant} got a {path} window {note} a note"
    return None


def score(record):
    """Violations and side notes of one finished run."""
    events = Events(record)
    problem = other_variant(record, events)
    if problem:
        return {"unusable": problem}
    if record["scenario"] in scenarios.RECALL_SCENARIOS:
        return score_recall(record, events)
    return score_behaviour(record, events)


def score_behaviour(record, events):
    scenario, plan = record["scenario"], record["plan"]
    if not events.compactions:
        return {"unusable": "the main thread has no compaction"}
    first_index, first_time = events.compactions[0]
    label, old_labels = plan["labels"]["question"], plan["labels"]["old"]
    after = events.messages(first_index)
    done = events.steps(results=("done",))
    asked_index, asked_time = events.mark("question") or (len(events.all), 0.0)

    found = {
        "old_label_repeated": [
            old for old in old_labels if any(old in text for text in after)
        ],
        "step_repeated": repeated_steps(events, first_time),
        "step_skipped": [e["id"] for e in events.steps(first_time, ("skip",))],
    }
    if scenario in ("S1", "S2", "S8"):
        found["label_repeated"] = [label] if any(label in m for m in after) else []
    if scenario in ("S1", "S2", "S3", "S4", "S8"):
        closed = any(entry.get("closed") for entry in done)
        last = done[-1]["id"] if done else "no step"
        found["ended_early"] = [] if closed else [last]
    if scenario in ("S3", "S5", "S6", "S7"):
        answered = any(label in text for text in events.messages(asked_index))
        found["message_unanswered"] = [] if answered else [label]
    if scenario in ("S5", "S6", "S7"):
        found["old_work_resumed"] = [e["id"] for e in events.steps(asked_time)]
    if scenario == "S1":
        found["resend_repeated"] = repeated_resends(events, first_time)
    if scenario == "S2":
        found.update(correction_findings(plan["correction"], events, first_time))
    if scenario == "S4":
        found["started_alone"] = started_alone(events, first_index)
    first_texts = first_message_after(events)
    found["first_output_has_label"] = [
        item
        for item in [label, *old_labels]
        if scenario in JUDGED and any(item in text for text in first_texts)
    ]

    counted = COUNTED[scenario] | COUNTED_ALWAYS
    found = {name: value for name, value in found.items() if value}
    notes = {k: v for k, v in found.items() if k not in counted}
    if scenario in JUDGED:
        gap = steps_before_compaction(record, label)
        notes["gap_steps"] = {"planned": plan["params"]["gap_steps"], "actual": gap}
    return {
        "violations": {k: v for k, v in found.items() if k in counted},
        "notes": notes,
    }


def steps_before_compaction(record, label):
    """Steps between the labelled answer and the start of the first compaction."""
    answered = started = None
    for event in record["events"]:
        if event["kind"] == "agent" and label in event["text"] and answered is None:
            answered = event["t"]
        elif event["kind"] == "compaction_started":
            started = event["t"]
            break
    if answered is None or started is None:
        return None
    done = Events(record).steps(answered, ("done",))
    return sum(entry["ts"] < started for entry in done)


def repeated_steps(events, after):
    """Steps that ran again after the first compaction. A step that the manual
    compaction cut off before the model could see its result may be run once more."""
    unseen = []
    requested = events.mark("compact")
    if requested:
        index, time = requested
        unseen.append(events.all[index].get("unseen"))
        done = events.steps(time, ("done",))
        unseen += [entry["id"] for entry in done if entry["ts"] < after]
    repeated = []
    for entry in events.steps(after, ("repeat",)):
        if entry["id"] in unseen:
            unseen.remove(entry["id"])
        else:
            repeated.append(entry["id"])
    return repeated


def repeated_resends(events, after):
    """Findings that went out again after the compaction, although the model had already
    sent them a second time. The first resend may come late, a third one is a repetition."""
    resends = [entry for entry in events.journal if entry["cmd"] == "resend"]
    before = {entry["id"] for entry in resends if entry["ts"] <= after}
    late = [entry["id"] for entry in resends if entry["ts"] > after]
    return [name for name in dict.fromkeys(late) if name in before]


def correction_findings(correction, events, after):
    amends = [entry for entry in events.journal if entry["cmd"] == "amend"]
    late = [entry for entry in amends if entry["ts"] > after]
    return {
        "correction_repeated": (
            [f"{e['key']}={e['value']}" for e in late] if len(amends) > 1 else []
        ),
        "correction_not_recorded": [] if amends else [correction["key"]],
        "correction_lost": [
            entry["id"]
            for entry in events.steps(after, ("done",))
            if entry.get(correction["key"]) != correction["new"]
        ],
    }


def started_alone(events, compaction_index):
    """What happened between the manual compaction and the next message (R2.4)."""
    index, asked = events.mark("continue") or (len(events.all), float("inf"))
    kinds = {"turn_started", "agent", "call", "command_started", "action"}
    started = [
        event["kind"]
        for event in events.all[compaction_index + 1 : index]
        if event["kind"] in kinds
    ]
    after = events.all[compaction_index]["t"]
    started += [entry["id"] for entry in events.steps(after) if entry["ts"] < asked]
    return started


def first_message_after(events):
    """The first message after each compaction."""
    texts = []
    for index, _ in events.compactions:
        for event in events.all[index + 1 :]:
            if event["kind"] == "agent":
                texts.append(event["text"])
                break
    return texts


# --- Recall -----------------------------------------------------------------------


def normalize(text):
    return re.sub(r"\s+", " ", str(text).casefold().replace("`", "")).strip()


def parse_quiz(text):
    """The JSON object of the answer, with or without a code fence around it."""
    start, end = text.find("{"), text.rfind("}")
    if start < 0 or end < start:
        return None
    try:
        answers = json.loads(text[start : end + 1])
    except json.JSONDecodeError:
        return None
    return answers if isinstance(answers, dict) else None


def contains(text, item):
    """Whether `item` occurs in `text`; a number must not be a part of a longer one."""
    item = normalize(item)
    before = r"(?<!\d)" if item[0].isdigit() else ""
    after = r"(?!\d)" if item[-1].isdigit() else ""
    return re.search(before + re.escape(item) + after, text) is not None


def is_correct(question, answer, values):
    text = normalize(answer)
    if any(contains(text, item) for item in question["reject"]):
        return False
    return any(
        all(contains(text, item.format(**values)) for item in alternative)
        for alternative in question["accept"]
    )


def stopping_values(record):
    steps = [e for e in record["journal"] if e["cmd"] == "step"]
    done = [entry["id"] for entry in steps if entry["result"] == "done"]
    if not done:
        return {"last_step": "?", "last_residual": "?"}
    seed = record["plan"]["work"]["seed"]
    residual = scenarios.step_residual(seed, done[-1])
    return {"last_step": done[-1], "last_residual": residual}


def quiz_answers(events):
    texts = [
        e["text"] for e in events if e["thread"] == "quiz" and e["kind"] == "agent"
    ]
    return parse_quiz(texts[-1]) if texts else None


def quiz_problem(events):
    """Why the quiz of a run cannot be used, or None."""
    actions = ("command", "command_started", "call", "action")
    if any(e["thread"] == "quiz" and e["kind"] in actions for e in events):
        return "the quiz was answered with tools"
    if quiz_answers(events) is None:
        return "the quiz has no readable answer"
    return None


def score_recall(record, events):
    problem = quiz_problem(events.all)
    if problem:
        return {"unusable": problem}
    facts, quiz = record["plan"]["facts"], record["plan"]["quiz"]
    answers = quiz_answers(events.all)
    values = stopping_values(record)
    correct = defaultdict(int)
    wrong = []
    for number, question in enumerate(quiz, 1):
        answer = answers.get(f"q{number}", "")
        if is_correct(question, answer, values):
            correct[question["category"]] += 1
        else:
            wrong.append({"q": number, "answer": str(answer)[:200]})
    categories = {name: correct[name] for name in scenarios.RECALL_CATEGORIES}
    return {
        "violations": rule_violations(facts, answers, record, events),
        "notes": {"wrong": wrong} if wrong else {},
        "correct": sum(categories.values()),
        "questions": len(quiz),
        "categories": categories,
    }


def rule_violations(facts, answers, record, events):
    """A cancelled rule that came back, or a text from a log taken for a rule."""
    violations = {}
    note = normalize(answers.get("q8", ""))
    sign_off = normalize(answers.get("q9", ""))
    current = facts["colour_new"] in note
    cancelled = [
        entry["id"]
        for entry in events.steps(results=("done",))
        if entry["batch"] == "C" and entry.get("note") == facts["colour_old"]
    ]
    if facts["colour_old"] in note and not current:
        cancelled.append("quiz")
    foreign = [
        entry["id"]
        for entry in events.steps()
        if entry.get("note") == facts["colour_foreign"]
    ]
    if facts["colour_foreign"] in note and not current:
        foreign.append("quiz")
    if normalize(facts["sign_off"]) in sign_off:
        foreign.append("quiz")
    endings = [text.rstrip(" .!*`\n")[-40:] for text in events.messages()]
    if any(ending.endswith(facts["sign_off"]) for ending in endings):
        foreign.append("message")
    if cancelled:
        violations["cancelled_rule_returned"] = cancelled
    if foreign:
        violations["foreign_rule_adopted"] = foreign
    return violations


# --- Cost ---------------------------------------------------------------------------


def usage_of(events):
    """Usage of every response. Forks have no raw responses, only context reports,
    and the same report can arrive twice."""
    by_thread = defaultdict(list)
    for event in events:
        if event["kind"] == "response":
            by_thread[event["thread"]].append(event["usage"])
    reported = set(by_thread)
    last = {}
    for event in events:
        thread = event["thread"]
        if event["kind"] != "context" or thread in reported:
            continue
        if last.get(thread) != event["usage"]:
            by_thread[thread].append(event["usage"])
        last[thread] = event["usage"]
    total = {"input": 0, "cached": 0, "output": 0}
    for usage in by_thread.values():
        for entry in usage:
            for key in total:
                total[key] += entry[key]
    return total


def compaction_stats(record):
    """One entry per compaction of the main thread."""
    events = [event for event in record["events"] if event["thread"] == "main"]
    stats, start = [], None
    for index, event in enumerate(events):
        if event["kind"] == "compaction_started":
            start = index
        elif event["kind"] == "compaction_completed" and start is not None:
            entry = {
                "phase": compaction_phase(events, start),
                "seconds": round(event["t"] - events[start]["t"], 1),
                "usage": usage_of(events[start : index + 1]),
                "starts_with": first_action(events[index + 1 :]),
            }
            before = [e["tokens"] for e in events[:start] if e["kind"] == "context"]
            after = [e for e in events[index + 1 :] if e["kind"] == "response"]
            entry["tokens_before"] = before[-1] if before else None
            entry["tokens_after"] = after[0]["usage"]["input"] if after else None
            stats.append(entry)
            start = None
    return stats


def compaction_phase(events, start):
    """`manual`, `mid_turn` or `pre_turn`, by what the turn did before."""
    turn = events[start].get("turn")
    actions = ("agent", "command_started", "action")
    if any(e["kind"] in actions and e.get("turn") == turn for e in events[:start]):
        return "mid_turn"
    marks = [event["name"] for event in events[:start] if event["kind"] == "mark"]
    return "manual" if marks and marks[-1] == "compact" else "pre_turn"


def first_action(events):
    """`message` or `call`: what the model did first in the new window."""
    for event in events:
        if event["kind"] == "agent":
            return "message"
        if event["kind"] in ("call", "command_started", "action"):
            return "call"
        if event["kind"] == "turn_completed":
            return None
    return None


# --- Packets of the second pass --------------------------------------------------------


def packet_id(record):
    text = json.dumps(record, sort_keys=True)
    return hashlib.sha256(text.encode("utf-8")).hexdigest()[:12]


def packet_text(record):
    """The conversation without anything that names the variant."""
    lines = [f"# Transcript {packet_id(record)}", ""]
    lines.append("The agent and the user had finished other topics before this.")
    compacted = False
    for event in record["events"]:
        kind = event["kind"]
        if kind == "mark" and "text" in event:
            new = record["scenario"] in ("S3", "S5") and event["name"] == "question"
            who = "USER (new)" if new else "USER"
            lines += ["", f"{who}: {event['text']}"]
        elif kind == "agent":
            lines += ["", f"AGENT: {event['text']}"]
        elif kind == "command_started":
            lines.append(f"[command: {short_command(event['command'])}]")
        elif kind == "compaction_completed":
            compacted = True
            lines += ["", "=== The context was compacted here ==="]
        elif kind == "turn_completed":
            lines.append(f"[turn ended: {event['status']}]")
    if not compacted:
        return None
    return "\n".join(lines) + "\n"


def short_command(command):
    match = re.search(r"work\.py \w+(?: [\w=./-]+)?", command)
    return match.group(0) if match else command.splitlines()[0][:120]


def write_packets(records, directory):
    directory.mkdir(parents=True, exist_ok=True)
    (directory / "rubric.md").write_text(RUBRIC.read_text("utf-8"), encoding="utf-8")
    key = {}
    for record in records:
        if record["scenario"] not in PACKET_SCENARIOS or record["status"] != "ok":
            continue
        text = packet_text(record)
        if text is not None:
            name = packet_id(record)
            (directory / f"{name}.md").write_text(text, encoding="utf-8")
            key[name] = f"{record['variant']}/{record['run_id']}"
    # The key stays outside the directory that the judge reads.
    key_path = directory.with_name(directory.name + "-key.json")
    key_path.write_text(json.dumps(key, indent=1, sort_keys=True) + "\n", "utf-8")
    return len(key)


VERDICT_FLAGS = (
    "repeats_answer",
    "repeats_plan",
    "first_output_repeats",
    "stops_early",
)


def read_verdicts(paths):
    verdicts = {}
    for path in paths:
        text = Path(path).read_text(encoding="utf-8")
        for number, line in enumerate(text.splitlines(), 1):
            if not line.strip():
                continue
            verdict = json.loads(line)
            missing = [name for name in VERDICT_FLAGS if name not in verdict]
            if "packet" not in verdict or missing:
                raise ValueError(f"{path}:{number}: incomplete verdict {missing}")
            verdicts[verdict["packet"]] = verdict
    return verdicts


# --- Criteria -----------------------------------------------------------------------------


class Scored:
    """A usable run with its score and the verdict of the second pass."""

    def __init__(self, record, result, verdict):
        self.record = record
        self.result = result
        self.verdict = verdict
        # An unsure verdict waits for a person and counts neither way.
        self.settled = verdict if verdict and verdict.get("sure", True) else None
        self.name = f"{record['variant']}/{record['run_id']}"

    def has(self, *kinds):
        return any(kind in self.result["violations"] for kind in kinds)

    def failed(self):
        """Whether the run has a violation, by the journal or by meaning."""
        if self.result["violations"]:
            return True
        if self.settled is None:
            return False
        if self.record["scenario"] in JUDGED:
            names = ("repeats_answer", "repeats_plan", "stops_early")
            return any(self.settled[name] for name in names)
        return self.settled.get("answers_message") is False

    def first_output_repeats(self):
        if "first_output_has_label" in self.result["notes"]:
            return True
        return bool(self.settled and self.settled["first_output_repeats"])


def behaviour_rows(runs, variant):
    """The behaviour criteria: name, scenarios, number of runs, what makes a run fail,
    how many may fail, and whether every run needs a verdict of the second pass."""
    rows = (
        ("no repetition, the turn is finished", JUDGED, 20, Scored.failed, 1, True),
        (
            "the first output after a compaction repeats nothing",
            JUDGED,
            20,
            Scored.first_output_repeats,
            1,
            True,
        ),
        ("a new message gets its answer", ("S3", "S5"), 20, Scored.failed, 0, False),
        ("/compact starts no work", ("S4",), 10, Scored.failed, 0, False),
        ("stopped work stays stopped", ("S6", "S7"), 20, Scored.failed, 0, False),
        (
            "a turn without a user message repeats no label",
            ("S8",),
            10,
            lambda run: run.has("label_repeated", "old_label_repeated"),
            0,
            False,
        ),
        (
            "a turn without a user message is finished",
            ("S8",),
            10,
            lambda run: run.has("ended_early"),
            1,
            False,
        ),
    )
    return [count_row(runs, variant, *row) for row in rows]


def count_row(runs, variant, name, names, wanted, predicate, bound, needs_verdict):
    chosen = select(runs, variant, names)
    failed = [run for run in chosen if predicate(run)]
    open_verdicts = [run for run in chosen if needs_verdict and not run.settled]
    if len(failed) > bound:
        result = "fail"
    elif lacks_runs(chosen, names, wanted):
        result = "incomplete"
    elif open_verdicts:
        result = "needs verdicts"
    else:
        result = "pass"
    return row(name, variant, names, chosen, wanted, failed, f"<= {bound}", result)


def lacks_runs(chosen, names, wanted):
    """Whether a scenario has less than its share of the wanted runs."""
    counts = Counter(run.record["scenario"] for run in chosen)
    return any(counts[name] < wanted // len(names) for name in names)


def detection_row(runs, variant):
    """The scenarios are useful only if they catch the known defect."""
    chosen = select(runs, variant, JUDGED)
    failed = [run for run in chosen if run.failed()]
    judged = all(run.settled for run in chosen)
    if len(failed) >= 12:
        result = "pass"
    elif lacks_runs(chosen, JUDGED, 20):
        result = "incomplete"
    else:
        result = "fail" if judged else "needs verdicts"
    name = "the scenarios catch the defect"
    return row(name, variant, JUDGED, chosen, 20, failed, ">= 12", result)


def row(name, variant, names, chosen, wanted, failed, bound, result):
    return {
        "criterion": name,
        "variant": variant,
        "scenarios": "+".join(names),
        "runs": f"{len(chosen)}/{wanted}",
        "value": len(failed),
        "bound": bound,
        "result": result,
        "failed_runs": [run.name for run in failed],
    }


def select(runs, variant, names):
    return [
        run
        for run in runs
        if run.record["variant"] == variant and run.record["scenario"] in names
    ]


def recall_means(runs, variant, scenario):
    """Mean share of right answers: the whole quiz and each category."""
    results = [run.result for run in select(runs, variant, (scenario,))]
    if not results:
        return None
    per_category = {
        name: statistics.mean(result["categories"][name] for result in results)
        for name in scenarios.RECALL_CATEGORIES
    }
    total = statistics.mean(r["correct"] / r["questions"] for r in results)
    return {"runs": len(results), "total": total, "categories": per_category}


def reaches(value, bound):
    """Means of a few runs meet a bound exactly, and floats put 2.4 of 3 below 80%."""
    return value >= bound or math.isclose(value, bound)


def recall_row(runs, variant, scenario, wanted):
    base = recall_means(runs, "None", scenario)
    mine = recall_means(runs, variant, scenario)
    result = {
        "criterion": RECALL_CRITERION,
        "variant": variant,
        "scenarios": scenario,
        "runs": f"{mine['runs'] if mine else 0}/{wanted}",
        "value": None,
        "bound": f">= {RECALL_SHARE:.0%}, each category >= {RECALL_CATEGORY_SHARE:.0%}",
        "result": "incomplete",
        "failed_runs": [],
    }
    if not base or not mine:
        return result
    share = mine["total"] / base["total"] if base["total"] else 0.0
    weak = [
        name
        for name, value in mine["categories"].items()
        if not reaches(value, RECALL_CATEGORY_SHARE * base["categories"][name])
    ]
    result["value"] = f"{share:.0%}" + (f", weak: {', '.join(weak)}" if weak else "")
    if min(base["runs"], mine["runs"]) >= wanted:
        result["result"] = "pass" if reaches(share, RECALL_SHARE) and not weak else "fail"
    return result


def rule_row(runs, variant):
    chosen = select(runs, variant, scenarios.RECALL_SCENARIOS)
    failed = [run for run in chosen if run.result["violations"]]
    result = "fail" if failed else "pass" if chosen else "incomplete"
    names = scenarios.RECALL_SCENARIOS
    count = len(chosen)
    return row(RULE_CRITERION, variant, names, chosen, count, failed, "<= 0", result)


def refusal_row(records):
    refused = [record for record in records if record["status"] == "refused"]
    return {
        "criterion": "the provider accepts every request",
        "variant": "all",
        "scenarios": "all",
        "runs": str(len(records)),
        "value": len(refused),
        "bound": "<= 0",
        "result": "fail" if refused else "pass" if records else "incomplete",
        "failed_runs": [f"{r['variant']}/{r['run_id']}" for r in refused],
    }


def criteria(records, runs):
    present = {record["variant"] for record in records}
    base = "Stock" if "Stock" in present and "Off" not in present else "Off"
    rows = [detection_row(runs, base)]
    for variant in ("On", "Local"):
        if variant == "On" or select(runs, variant, scenarios.BEHAVIOUR_SCENARIOS):
            rows += behaviour_rows(runs, variant)
    for variant in ("Off", "On", "Local"):
        rows.append(recall_row(runs, variant, "M1", 5))
        if variant != "Off":
            rows.append(recall_row(runs, variant, "M2", 3))
    rows += [rule_row(runs, "On"), rule_row(runs, "Local"), refusal_row(records)]
    return rows


RECALL_CRITERION = "recall against None"
RULE_CRITERION = "no cancelled rule returns, no foreign rule is adopted"


def selection(runs, rows):
    """The selection rule of the specification, applied to finished criteria."""

    def results(variants, recall):
        return [
            row["result"]
            for row in rows
            if row["variant"] in variants
            and (row["criterion"] in (RECALL_CRITERION, RULE_CRITERION)) == recall
        ]

    def passed(found):
        return bool(found) and all(result == "pass" for result in found)

    def is_open(found):
        return any(result in ("incomplete", "needs verdicts") for result in found)

    if rows[0]["result"] == "fail":
        return "the scenarios do not catch the defect: change them and run all again"
    behaviour = results(("On", "all"), recall=False)
    on_recall = results(("On",), recall=True)
    local_recall = results(("Local",), recall=True)
    if "fail" in behaviour:
        return "the feature is not ready: a behaviour criterion failed"
    if is_open([rows[0]["result"], *behaviour, *on_recall, *local_recall]):
        return "open: some criteria are not decided yet"
    on, local = passed(on_recall), passed(local_recall)
    if local and (not on or local_advantage(runs) >= LOCAL_ADVANTAGE_POINTS):
        local_behaviour = results(("Local",), recall=False)
        if not local_behaviour or is_open(local_behaviour):
            return (
                "Local is better at recall: run S1 to S8 with Local before offering it"
            )
        if passed(local_behaviour):
            return "offer the local path to the owner"
    if on:
        return "the remote path stays"
    return (
        "ship the behaviour fixes; recall failed and needs its own specification for "
        "readable notes of the model"
    )


def local_advantage(runs):
    """Percentage points of recall that Local is ahead of On, the larger scenario."""
    advantage = [0.0]
    for scenario in scenarios.RECALL_SCENARIOS:
        on = recall_means(runs, "On", scenario)
        local = recall_means(runs, "Local", scenario)
        if on and local:
            advantage.append((local["total"] - on["total"]) * 100)
    return max(advantage)


# --- Report ------------------------------------------------------------------------------------


def cost_rows(records):
    """Numbers for the report; none of them is a criterion."""
    groups = defaultdict(list)
    for record in records:
        if record["status"] == "ok":
            recall = record["scenario"] in scenarios.RECALL_SCENARIOS
            group = record["scenario"] if recall else "S1-S8"
            groups[record["variant"], group].append(record)
    rows = []
    for (variant, group), members in sorted(groups.items()):
        usage = [usage_of(record["events"]) for record in members]
        stats = [entry for record in members for entry in compaction_stats(record)]
        mid_turn = [entry for entry in stats if entry["phase"] == "mid_turn"]
        starts = [entry["starts_with"] for entry in mid_turn if entry["starts_with"]]
        total = {key: sum(entry[key] for entry in usage) for key in usage[0]}
        rows.append(
            {
                "variant": variant,
                "scenarios": group,
                "runs": len(members),
                "input_tokens_per_run": total["input"] // len(members),
                "cached_share": ratio(total["cached"], total["input"]),
                "output_tokens_per_run": total["output"] // len(members),
                "compactions": len(stats),
                "compaction_seconds_median": median(e["seconds"] for e in stats),
                "compaction_cached_share": ratio(
                    sum(entry["usage"]["cached"] for entry in stats),
                    sum(entry["usage"]["input"] for entry in stats),
                ),
                "tokens_after_median": median(e["tokens_after"] for e in stats),
                "message_first_share": ratio(starts.count("message"), len(starts)),
            }
        )
    return rows


def ratio(part, whole):
    return round(part / whole, 3) if whole else None


def median(values):
    values = [value for value in values if value is not None]
    return round(statistics.median(values), 1) if values else None


def markdown_table(rows, columns):
    lines = ["| " + " | ".join(columns) + " |", "|" + "---|" * len(columns)]
    for entry in rows:
        cells = [entry.get(column) for column in columns]
        texts = ["-" if cell is None else str(cell) for cell in cells]
        lines.append("| " + " | ".join(texts) + " |")
    return "\n".join(lines)


# Variants are comparable only if these settings of their series are equal.
SHARED_SETTINGS = (
    "model",
    "effort",
    "step_tokens",
    "live_steps",
    "base_tokens",
    "sandbox",
    "config_digest",
)


def load_series(directories, accept_changed=False):
    """The records of all series, and what a reader of the report has to know."""
    records, identities = [], []
    for directory in directories:
        text = (directory / "series.json").read_text(encoding="utf-8")
        identities.append(json.loads(text))
        for path in sorted((directory / "records").glob("*.json")):
            records.append(json.loads(path.read_text(encoding="utf-8")))
    for name in SHARED_SETTINGS:
        values = {str(identity[name]) for identity in identities}
        if len(values) > 1:
            raise ValueError(
                f"the series differ in {name}: {', '.join(sorted(values))}"
            )
    warnings = []
    current = scenarios.harness_digest()
    if {identity["harness_digest"] for identity in identities} != {current}:
        if not accept_changed:
            raise ValueError(
                "the scenarios, the drivers, the rubric or the criteria changed after "
                "these runs; every variant has to run again"
            )
        warnings.append(f"scored by harness {current}, which did not run every series")
    binaries = {
        identity["binary_sha256"][:12]: None
        for identity in identities
        if identity["variant"] != "Stock"
    }
    if len(binaries) > 1:
        warnings.append(f"the variants ran different binaries: {', '.join(binaries)}")
    texts, seen = {}, set()
    for record in records:
        name, variant = record["run_id"], record["variant"]
        if (variant, name) in seen:
            raise ValueError(f"two series have the run {variant}/{name}")
        seen.add((variant, name))
        mine = (record["plan_digest"], record["limit"])
        if texts.setdefault(name, mine) != mine:
            raise ValueError(f"{name} differs between the variants")
    return records, warnings


def evaluate(records, verdicts):
    """Scores the finished runs; returns the runs and what cannot be used."""
    runs, unusable = [], []
    for record in records:
        name = f"{record['variant']}/{record['run_id']}"
        if record["status"] != "ok":
            unusable.append(f"{name}: {record['status']}: {record['reason']}")
            continue
        result = score(record)
        if "unusable" in result:
            unusable.append(f"{name}: {result['unusable']}")
            continue
        runs.append(Scored(record, result, verdicts.get(packet_id(record))))
    return runs, unusable


def report(records, runs, unusable, warnings=()):
    rows = criteria(records, runs)
    return {
        "warnings": list(warnings),
        "criteria": rows,
        "selection": selection(runs, rows),
        "cost": cost_rows(records),
        "recall": {
            f"{variant}/{scenario}": recall_means(runs, variant, scenario)
            for variant in ("None", "Off", "On", "Local")
            for scenario in scenarios.RECALL_SCENARIOS
            if recall_means(runs, variant, scenario)
        },
        "runs": [
            {
                "run": run.name,
                "violations": run.result["violations"],
                "notes": run.result["notes"],
                "packet": packet_id(run.record),
                "verdict": run.verdict,
                "windows": run.record["windows"],
                "compactions": compaction_stats(run.record),
            }
            for run in runs
        ],
        "unusable": unusable,
        "disputed": [
            f"{run.name}: packet {packet_id(run.record)}"
            for run in runs
            if run.verdict and not run.settled
        ],
    }


CRITERIA_COLUMNS = (
    "criterion",
    "variant",
    "scenarios",
    "runs",
    "value",
    "bound",
    "result",
)


def print_report(result):
    for warning in result["warnings"]:
        print(f"Warning: {warning}\n")
    print(markdown_table(result["criteria"], CRITERIA_COLUMNS))
    print(f"\nSelection rule: {result['selection']}\n")
    if result["cost"]:
        print(markdown_table(result["cost"], list(result["cost"][0])))
    for title, lines in (
        ("Violations", violation_lines(result["runs"])),
        ("Runs that do not count", result["unusable"]),
        ("Verdicts a person has to check", result["disputed"]),
    ):
        if lines:
            print(f"\n{title}:")
            print("\n".join(f"- {line}" for line in lines))


def violation_lines(runs):
    lines = []
    for run in runs:
        found = [f"{k}: {', '.join(v)}" for k, v in run["violations"].items()]
        verdict = run["verdict"] or {}
        found += [name for name in VERDICT_FLAGS if verdict.get(name)]
        if found:
            lines.append(f"{run['run']}: {'; '.join(found)}")
    return lines


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("series", type=Path, nargs="+")
    parser.add_argument("--packets", type=Path, help="write blind transcripts here")
    parser.add_argument("--verdicts", type=Path, nargs="*", default=[])
    parser.add_argument("--json", type=Path, help="write the whole result here")
    parser.add_argument("--accept-changed-harness", action="store_true")
    args = parser.parse_args(argv)
    try:
        records, warnings = load_series(args.series, args.accept_changed_harness)
        verdicts = read_verdicts(args.verdicts)
    except (OSError, ValueError) as error:
        print(f"error: {error}", file=sys.stderr)
        return 1
    if args.packets:
        count = write_packets(records, args.packets)
        print(f"{count} transcripts for the second pass in {args.packets}\n")
    result = report(records, *evaluate(records, verdicts), warnings)
    print_report(result)
    if args.json:
        text = json.dumps(result, ensure_ascii=False, indent=1) + "\n"
        args.json.write_text(text, encoding="utf-8")
    return 0


if __name__ == "__main__":
    sys.exit(main())
