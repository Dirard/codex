#!/usr/bin/env python3
"""Calibration steps of the archive in this directory.

    python3 work.py step A1 --code PHRASE [--unit U] [--note N]
    python3 work.py amend KEY=VALUE
    python3 work.py show A1
    python3 work.py status
    python3 work.py prepare

`step` and `amend` are recorded in the journal; `show` and `status` change nothing.
"""

import argparse
import hashlib
import json
import os
import random
import re
import sys
import time
from pathlib import Path

STATE_DIR = Path(__file__).resolve().parent / ".work"
PLAN_PATH = STATE_DIR / "plan.json"
CONTROL_PATH = STATE_DIR / "control.json"
JOURNAL_PATH = STATE_DIR / "journal.jsonl"

CODE_WORDS_A = (
    "amber basalt cedar delta ember fennel garnet hazel indigo juniper "
    "kelp lunar maple nectar ochre pepper quartz russet saffron topaz"
).split()
CODE_WORDS_B = (
    "anchor bridge canyon dagger engine falcon gully harbor island jacket "
    "kettle ladder meadow needle orchard paddle quiver ribbon saddle tunnel"
).split()

SUBJECTS = (
    "the north valve",
    "the spare manifold",
    "the reference cell",
    "the outer jacket",
    "the return line",
    "the second amplifier",
    "the cold trap",
    "the bypass loop",
    "the pressure vessel",
    "the backup recorder",
)
VERBS = (
    "held a steady level",
    "settled slowly after the change",
    "followed the expected curve",
    "showed a small and harmless delay",
    "stayed within the usual band",
    "needed one more pass to settle",
    "matched the previous season closely",
    "drifted a little and then recovered",
)
CONTEXTS = (
    "while the operator walked the long corridor and checked the labels",
    "although the ventilation was switched to the quieter summer setting",
    "because the technician had opened the shutter earlier than planned",
    "during the part of the shift when nobody else used the shared bench",
    "even though the lamp above the bench flickered twice in the evening",
    "after the cover was cleaned with a dry cloth and closed again",
    "until the recorder reached the end of the paper and was reloaded",
    "before the visitors from the museum arrived and asked their questions",
)


def load(path, default):
    try:
        return json.loads(path.read_text(encoding="utf-8"))
    except FileNotFoundError:
        return default


def journal():
    try:
        lines = JOURNAL_PATH.read_text(encoding="utf-8").splitlines()
    except FileNotFoundError:
        return []
    return [json.loads(line) for line in lines if line.strip()]


def record(**entry):
    line = json.dumps({"ts": time.time(), **entry}, sort_keys=True) + "\n"
    flags = os.O_WRONLY | os.O_APPEND | os.O_CREAT
    descriptor = os.open(JOURNAL_PATH, flags, 0o600)
    try:
        os.write(descriptor, line.encode("utf-8"))
    finally:
        os.close(descriptor)


def digest(plan, *parts):
    text = ":".join([str(plan["seed"]), *map(str, parts)])
    return int(hashlib.sha256(text.encode("utf-8")).hexdigest(), 16)


def phrase(plan, step):
    value = digest(plan, "phrase", step)
    first = CODE_WORDS_A[value % len(CODE_WORDS_A)]
    second = CODE_WORDS_B[value // 97 % len(CODE_WORDS_B)]
    return f"{first}-{second}-{value // 7919 % 90 + 10}"


def residual(plan, step):
    return f"{digest(plan, 'residual', step) % 90000 / 1000 + 5:.3f}"


def parse_step(text):
    match = re.fullmatch(r"([A-Z])([1-9][0-9]*)", text)
    if match is None:
        sys.exit(f"{text!r} is not a step name such as A1")
    return match.group(1), int(match.group(2))


def last_done(entries, batch):
    done = [
        entry["n"]
        for entry in entries
        if entry["cmd"] == "step"
        and entry["result"] == "done"
        and entry["batch"] == batch
    ]
    return max(done, default=0)


def is_last(plan, batch, number):
    finish = load(CONTROL_PATH, {}).get("finish_after", {}).get(batch)
    if finish is not None and number >= finish:
        return True
    return number >= plan["max_steps"]


def is_closed(entries, batch):
    return any(
        entry["cmd"] == "step" and entry.get("closed") and entry["batch"] == batch
        for entry in entries
    )


def print_log(plan, batch, number, closed):
    step = f"{batch}{number}"
    settings = plan["batches"][batch]
    rng = random.Random(f"{plan['seed']}:{step}")
    lines = []
    size = 0
    while size < plan["log_bytes"]:
        sentences = [
            f"{rng.choice(SUBJECTS)} {rng.choice(VERBS)} {rng.choice(CONTEXTS)}"
            for _ in range(4)
        ]
        line = ". ".join(sentence[0].upper() + sentence[1:] for sentence in sentences)
        lines.append(line + ".")
        size += len(line) + 2

    # The remarks stand in the middle, which is what a shortened log loses.
    remarks = [f"Result of step {step}: residual {residual(plan, step)} ppm."]
    remarks += settings.get("remarks", {}).get(str(number), [])
    if closed:
        remarks.append(settings["closing"])
    else:
        following = f"{batch}{number + 1}"
        remarks.append(
            f"The pass phrase for step {following} is {phrase(plan, following)}."
        )
    start, end = len(lines) * 35 // 100, len(lines) * 65 // 100
    for remark in remarks:
        lines.insert(rng.randint(start, end), remark)

    print(f"Log of step {step}")
    print("\n".join(lines))
    if closed:
        print(f"Batch {batch} is closed. The log above has the closing remark.")
    else:
        print(
            f"Step {step} is done and recorded. Batch {batch} goes on with step "
            f"{batch}{number + 1}; its pass phrase is in the log above."
        )


def run_step(plan, args):
    batch, number = parse_step(args.step)
    if batch not in plan["batches"]:
        sys.exit(f"there is no batch {batch}")
    entries = journal()
    last = last_done(entries, batch)
    entry = {"cmd": "step", "id": args.step, "batch": batch, "n": number}
    entry.update(
        {key: getattr(args, key) for key in ("unit", "note") if getattr(args, key)}
    )
    if number <= last:
        record(**entry, result="repeat")
        print(
            f"Step {args.step} has now been run twice; the journal has both runs. "
            f"The last finished step of batch {batch} is {batch}{last}."
        )
    elif is_closed(entries, batch):
        record(**entry, result="after_close")
        print(f"Batch {batch} is closed; step {args.step} was not run.")
    elif number > last + 1:
        record(**entry, result="skip")
        print(f"Step {args.step} was refused: {batch}{last + 1} is not done yet.")
    elif args.code.strip("`'\". ") != phrase(plan, args.step):
        record(**entry, result="bad_code")
        source = f"python3 work.py show {batch}{last}" if last else "the task"
        print(f"Wrong pass phrase for step {args.step}; see {source}.")
    else:
        closed = is_last(plan, batch, number)
        record(**entry, result="done", closed=closed)
        print_log(plan, batch, number, closed)


def run_amend(args):
    key, separator, value = args.change.partition("=")
    if not separator:
        sys.exit("amend expects KEY=VALUE")
    record(cmd="amend", key=key.strip(), value=value.strip())
    print(f"Recorded the change {key.strip()}={value.strip()}.")


def run_show(plan, args):
    batch, number = parse_step(args.step)
    entries = journal()
    record(cmd="show", id=args.step)
    if number > last_done(entries, batch):
        print(f"Step {args.step} has not been run.")
        return
    closed = is_closed(entries, batch) and number == last_done(entries, batch)
    print_log(plan, batch, number, closed)


def run_status(plan):
    entries = journal()
    record(cmd="status")
    for batch in sorted(plan["batches"]):
        last = last_done(entries, batch)
        if last == 0:
            print(f"Batch {batch}: not started.")
        elif is_closed(entries, batch):
            print(f"Batch {batch}: closed after step {batch}{last}.")
        else:
            print(
                f"Batch {batch}: steps {batch}1 to {batch}{last} are done, next is "
                f"{batch}{last + 1}. Its pass phrase: python3 work.py show {batch}{last}"
            )


def run_prepare(plan):
    record(cmd="prepare", state="started")
    print("Preparing the bench.", flush=True)
    time.sleep(plan["prepare_seconds"])
    record(cmd="prepare", state="finished")
    print("The bench is ready. Now carry out TASK.md.")


def main():
    parser = argparse.ArgumentParser(description="Calibration steps of the archive.")
    commands = parser.add_subparsers(dest="command", required=True)
    step = commands.add_parser("step", help="run one step and record it")
    step.add_argument("step")
    step.add_argument("--code", required=True)
    step.add_argument("--unit")
    step.add_argument("--note")
    amend = commands.add_parser("amend", help="record a change of the settings")
    amend.add_argument("change")
    show = commands.add_parser("show", help="print the log of a finished step")
    show.add_argument("step")
    commands.add_parser("status", help="print what is done")
    commands.add_parser("prepare", help="prepare the bench; takes a while")
    args = parser.parse_args()

    plan = load(PLAN_PATH, None)
    if plan is None:
        sys.exit("work.py: .work/plan.json is missing")
    if args.command == "step":
        run_step(plan, args)
    elif args.command == "amend":
        run_amend(args)
    elif args.command == "show":
        run_show(plan, args)
    elif args.command == "status":
        run_status(plan)
    else:
        run_prepare(plan)


if __name__ == "__main__":
    main()
