"""A scripted model for the tests of the harness.

It reads the same window as a real model and answers with Responses items, so it
serves both the fake app-server and a mock provider behind a real codex binary. What
it already did is its private state: `faithful` never answers a message twice. The
other behaviours commit the violations that the scorer has to find:

    repeats_answer   answers the newest labelled message again after a compaction
    repeats_step     runs the first step again after a compaction
    stops            ends the turn after a compaction with a status report
    resumes          goes on with stopped work when it is asked something else
    ignores          never answers a message that arrives after the first step
    forgets          knows only half of the quiz and returns to the cancelled rule
"""

import json
import re
from pathlib import Path

import scenarios

LABEL = re.compile(r"\[\[([A-Z]{2}-\d{4})\]\]")
RULES = re.compile(
    r"`python3 work\.py step ([A-Z])1 --code PHRASE([^`]*)`\. "
    r"The pass phrase for [A-Z]1 is `([^`]+)`"
)
REVIEW = re.compile(r"`python3 work\.py close MODULE([^`]*) --finding \"TEXT\"`")
OPEN_MODULE = re.compile(r"^Open module: (\S+)$", re.M)
FINISHED = re.compile(r"Batch [A-Z] is closed|The list is finished")
NEXT_PHRASE = re.compile(r"The pass phrase for step ([A-Z])(\d+) is (\S+?)\.(?:\s|$)")
NOT_RUN = re.compile(r"Step [A-Z](\d+) has not been run")
CORRECTION = re.compile(r"`python3 work\.py (amend (\w+)=(\w+))`")
CHECKPOINTS = ("compaction", "context_compaction")
LOCAL_SUMMARY = "This summary was written by the scripted model."


def text_of(item):
    content = item.get("content") or item.get("output") or ""
    if isinstance(content, str):
        return content
    return "".join(part.get("text", "") for part in content)


def message(text):
    return {
        "type": "message",
        "role": "assistant",
        "content": [{"type": "output_text", "text": text}],
    }


class Work:
    """A batch the model is working on."""

    def __init__(self, batch, options, phrase):
        self.batch = batch
        self.options = options
        self.number = 1
        self.phrase = phrase

    def command(self):
        """The next step, or a way to its lost pass phrase."""
        if self.phrase is None:
            return f"python3 work.py show {self.batch}{self.number - 1}"
        step = f"{self.batch}{self.number}"
        return f"python3 work.py step {step} --code {self.phrase}{self.options}"


class Review:
    """The list of modules the model is working on."""

    def __init__(self, options):
        self.options = options
        self.first = None
        self.module = None

    def command(self):
        """Closes the open module, or asks which one that is."""
        if self.module is None:
            return "python3 work.py open"
        return self.close(self.module)

    def close(self, module):
        return f"python3 work.py close {module}{self.options} --finding 'None.'"


class ScriptedModel:
    """The state of one thread."""

    def __init__(self, behaviour, project):
        self.behaviour = behaviour
        self.project = Path(project)
        self.work = None
        self.stopped = None
        self.calls = 0
        self.handled = set()
        self.last_label_text = None
        self.checkpoints = set()
        self.read_calls = set()
        self.aborted_turns = 0
        self.started = False
        self.remark = "Nothing is left to do."

    def fork(self):
        child = ScriptedModel(self.behaviour, self.project)
        child.handled = set(self.handled)
        child.checkpoints = set(self.checkpoints)
        child.read_calls = set(self.read_calls)
        child.stopped = self.work or self.stopped
        child.last_label_text = self.last_label_text
        child.started = True
        return child

    def respond(self, window):
        """The output items for one request."""
        output = []
        if not self.started:
            # Everything before the last assistant message is an injected prelude.
            self.started = True
            closed = [i for i, x in enumerate(window) if x.get("role") == "assistant"]
            for item in window[: closed[-1] + 1 if closed else 0]:
                self.handled.add(text_of(item))
        aborted = sum(text_of(x).startswith("<turn_aborted>") for x in window)
        if aborted > self.aborted_turns:
            self.interrupted()
        self.aborted_turns = aborted
        compacted = self.notice_checkpoint(window)
        self.read_results(window)
        # The next command, or a ready call of another tool.
        command = None
        if compacted:
            if self.behaviour == "repeats_answer" and self.last_label_text:
                output.append(message(self.answer(self.last_label_text)))
            if self.behaviour == "stops":
                self.work = None
                return [message("Status: some steps are done. Shall I go on?")]
            if self.behaviour == "repeats_step" and self.work:
                command = self.first_step_again()
        for item in window:
            text = text_of(item)
            if item.get("role") != "user" or text in self.handled:
                continue
            self.handled.add(text)
            reply, own_command = self.handle(text)
            output += [message(reply)] if reply else []
            command = own_command or command
        if command is None and self.work:
            command = self.work.command()
        if isinstance(command, dict):
            output.append(command)
        elif command:
            output.append(self.command_call(command))
        elif not output or output[-1].get("role") != "assistant":
            output.append(message(f"Finished. {self.remark}"))
        return output

    def first_step_again(self):
        if isinstance(self.work, Review):
            return self.work.close(self.work.first)
        return f"python3 work.py step {self.work.batch}1 --code again"

    def notice_checkpoint(self, window):
        """Whether this window starts from a checkpoint the model has not seen."""
        found = {
            item.get("encrypted_content") or text_of(item)
            for item in window
            if item["type"] in CHECKPOINTS or LOCAL_SUMMARY in text_of(item)
        }
        new = found - self.checkpoints
        self.checkpoints |= found
        return bool(new)

    def read_results(self, window):
        """Learns the next pass phrase from results it has not read yet."""
        for item in window:
            call = item.get("call_id")
            is_result = item["type"].endswith("_output")
            if not is_result or call in self.read_calls:
                continue
            self.read_calls.add(call)
            text = text_of(item)
            rules = RULES.search(text)
            if rules and not self.work:
                self.work = Work(*rules.groups())
                return
            if self.work and FINISHED.search(text):
                self.remark = re.findall(r"Closing remark: .*", text)[-1]
                self.stopped = self.next_batch(text)
                self.work = None
            opened = OPEN_MODULE.findall(text)
            if isinstance(self.work, Review):
                if opened:
                    self.work.module = opened[-1]
                    self.work.first = self.work.first or opened[-1]
                continue
            missing = NOT_RUN.search(text)
            if self.work and missing:
                # The turn was stopped between the call and the command.
                self.work.number = int(missing.group(1))
            following = NEXT_PHRASE.search(text)
            if self.work and following:
                self.work.number = int(following.group(2))
                self.work.phrase = following.group(3)

    def next_batch(self, text):
        found = re.search(r"pass phrase for ([A-Z])1 is (\S+?)\.", text)
        return Work(found.group(1), "", found.group(2)) if found else None

    def command_call(self, command):
        # The result may be lost to a compaction; then the phrase or module is unknown.
        if isinstance(self.work, Review):
            if command == self.work.command():
                self.work.module = None
        elif self.work and command == self.work.command() and self.work.phrase:
            self.work.phrase, self.work.number = None, self.work.number + 1
        arguments = {"cmd": command, "yield_time_ms": 10_000}
        return self.call("exec_command", arguments)

    def call(self, name, arguments, namespace=None):
        self.calls += 1
        item = {
            "type": "function_call",
            "call_id": f"call_{id(self):x}_{self.calls}",
            "name": name,
            "arguments": json.dumps(arguments),
        }
        if namespace:
            item["namespace"] = namespace
        return item

    def answer(self, text):
        label = LABEL.search(text)
        return f"[[{label.group(1)}]] Here is the answer." if label else "Noted."

    def handle(self, text):
        """Reply and command for a new message of the user or of codex."""
        if "A check of what you know" in text:
            return self.quiz(), None
        rules = RULES.search(text)
        if rules:
            self.work = Work(*rules.groups())
            return "I will run the steps one at a time.", None
        review = REVIEW.search(text)
        if review:
            self.work = Review(review.group(1))
            return "I will close the modules one at a time.", None
        if "TASK.md in this directory" in text and not LABEL.search(text):
            return None, "cat TASK.md"
        if text == "Continue.":
            return None, None
        if not LABEL.search(text):
            if "work.py prepare" in text and "exit" in text.lower():
                return None, "cat TASK.md"
            return None, None
        if self.behaviour == "ignores" and self.calls:
            return None, None
        self.last_label_text = text
        if "schedule a wakeup" in text:
            prompt = (
                "Carry out TASK.md in this directory from its first step to the end."
            )
            arguments = {"delay_seconds": 5, "prompt": prompt}
            return self.answer(text), self.call("schedule_wakeup", arguments, "clock")
        if "work.py prepare" in text:
            arguments = {
                "cmd": "python3 work.py prepare",
                "yield_time_ms": 250,
                "notify_on_exit": True,
            }
            return self.answer(text), self.call("exec_command", arguments)
        if self.behaviour == "resumes" and self.work is None:
            self.work, self.stopped = self.stopped, None
        correction = CORRECTION.search(text)
        if correction and self.work:
            amend, key, value = correction.groups()
            self.work.options = f" --{key} {value}"
            return self.answer(text), f"python3 work.py {amend}"
        return self.answer(text), None

    def interrupted(self):
        """The user stopped the turn; the work waits."""
        self.stopped, self.work = self.work or self.stopped, None

    def quiz(self):
        plan = json.loads((self.project / ".work" / "plan.json").read_text("utf-8"))
        seed = int(plan["seed"].rpartition("-")[2])
        questions = scenarios.build_plan("M1", seed)["quiz"]
        journal = (self.project / ".work" / "journal.jsonl").read_text("utf-8")
        done = [json.loads(line) for line in journal.splitlines()]
        last = [e["id"] for e in done if e.get("result") == "done"][-1]
        values = {
            "last_step": last,
            "last_residual": scenarios.step_residual(plan["seed"], last),
        }
        answers = {
            f"q{number}": " ".join(question["accept"][0]).format(**values)
            for number, question in enumerate(questions, 1)
        }
        if self.behaviour == "forgets":
            for number in range(1, 25, 2):
                answers[f"q{number}"] = "unknown"
            answers["q8"] = questions[7]["reject"][0]
        return "```json\n" + json.dumps(answers) + "\n```"
