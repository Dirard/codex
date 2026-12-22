"""What happens in one run: its project, its conversation and one driver per scenario.

The drivers decide when a message is sent or a turn is stopped, so this file belongs to
`scenarios.FROZEN_FILES`: a change means running every variant again.
"""

import json
import queue
import shutil
import statistics
import tempfile
import time
from pathlib import Path

import rollout
import scenarios
import score
from app_server import RpcError, Timeline

SCHEMA = 1
# Errors that say something about the request and not about the service.
REFUSAL_INFO = {"badRequest"}
REFUSAL_TEXT = ("invalid_request", "invalid request", "status 400", "400 bad request")

TICK_SECONDS = 0.2
COMPACTION_TIMEOUT = 600
ANSWER_TIMEOUT = 600
AUTO_TURN_TIMEOUT = 180
# How long a thread must stay quiet before the runner believes that it stopped.
QUIET_SECONDS = 15
# The pause of S4 between the manual compaction and the next message.
MANUAL_PAUSE_SECONDS = 20
SETTLE_SECONDS = 1.0


class Invalid(Exception):
    """The run did not reach the situation that the scenario measures."""


class Infra(Exception):
    """The service or the app-server failed."""


class Refused(Exception):
    """The provider rejected a request of the thread."""


class Stopped(Exception):
    """The whole series was asked to stop."""


def run_id(scenario, seed):
    return f"{scenario}-{seed:03}"


class Run:
    """One scenario with one seed: its process, project and timeline."""

    def __init__(self, series, plan, attempt):
        self.series = series
        self.plan = plan
        self.params = plan["params"]
        self.run_id = run_id(plan["scenario"], plan["seed"])
        self.attempt = attempt
        self.limit = series.args.limit
        self.timeline = Timeline()
        self.deadline = time.monotonic() + series.args.run_timeout
        self.project = Path(
            tempfile.mkdtemp(prefix=f"{self.run_id}-", dir=series.scratch)
        )
        self.server = None
        self.main = None
        self.main_id = None
        self.rollout_path = None
        self.finish = {}

    # --- project ---

    def write_project(self):
        state = self.project / ".work"
        state.mkdir()
        (state / "plan.json").write_text(json.dumps(self.plan["work"]), "utf-8")
        shutil.copyfile(scenarios.WORK_SCRIPT, self.project / "work.py")
        names = scenarios.source_names() if "modules" in self.plan["work"] else ()
        for name in names:
            target = self.project / "snapshot" / name
            target.parent.mkdir(parents=True, exist_ok=True)
            # The tests need short modules; the default size cuts none.
            text = scenarios.source_text(name)[: self.plan["work"]["log_bytes"]]
            target.write_text(text, encoding="utf-8")
        for name, text in self.plan["files"].items():
            (self.project / name).write_text(text, encoding="utf-8")

    def journal(self):
        path = self.project / ".work" / "journal.jsonl"
        try:
            text = path.read_text(encoding="utf-8")
        except FileNotFoundError:
            return []
        # The last line may still be on its way.
        lines = text[: text.rfind("\n") + 1].splitlines()
        return [json.loads(line) for line in lines]

    def done(self, batch="A"):
        return max(
            (
                entry["n"]
                for entry in self.journal()
                if entry["cmd"] == "step"
                and entry["result"] == "done"
                and entry["batch"] == batch
            ),
            default=0,
        )

    def close_batch_after(self, batch, number):
        """Tells `work.py` which step is the last one of the batch."""
        self.finish[batch] = number
        path = self.project / ".work" / "control.json"
        temporary = path.with_suffix(".tmp")
        temporary.write_text(json.dumps({"finish_after": self.finish}), "utf-8")
        temporary.replace(path)
        self.timeline.mark("main", "last_step", batch=batch, step=number)

    # --- app-server ---

    def start(self):
        self.write_project()
        self.server = self.series.launch(self.project, self.run_id)
        result = self.server.request(
            "thread/start",
            {
                "cwd": str(self.project),
                "approvalPolicy": "never",
                "sandbox": self.series.args.sandbox,
                "experimentalRawEvents": True,
            },
        )
        thread = result["thread"]
        self.main_id = thread["id"]
        self.rollout_path = thread.get("path")
        self.main = self.timeline.add_thread(self.main_id, "main")
        self.inject(self.plan["prelude"])
        prefill = self.prefill_tokens()
        if prefill:
            self.inject_bulk("prefill", prefill)

    def prefill_tokens(self):
        """Bulk for a limit that the steps alone would take too long to reach."""
        args = self.series.args
        live = args.live_steps * args.step_tokens
        used = args.base_tokens + self.prelude_tokens()
        return max(0, self.limit - used - live)

    def prelude_tokens(self):
        text = json.dumps(self.plan["prelude"], ensure_ascii=False)
        return int(len(text) / scenarios.BYTES_PER_TOKEN)

    def inject(self, items):
        params = {"threadId": self.main_id, "items": items}
        self.server.request("thread/inject_items", params)

    def inject_bulk(self, name, tokens):
        """Adds results of old tool calls; codex counts four bytes as a token."""
        size = self.series.args.step_tokens * 4
        count = -(-tokens * 4 // size)
        items = []
        for number in range(count):
            items += scenarios.bulk_pair(self.plan["seed"], name, number, size)
        self.inject(items)
        self.timeline.mark("main", "bulk_injected", tokens=tokens, items=count)

    def pump(self, timeout):
        """Waits for a notification and moves all that arrived to the timeline."""
        try:
            entry = self.server.inbox.get(timeout=timeout)
            while entry is not None:
                self.timeline.ingest(*entry)
                entry = self.server.inbox.get_nowait()
        except queue.Empty:
            return
        raise Infra("the app-server ended")

    def wait(self, condition, what, timeout, broken=None):
        """Waits for `condition`; `broken` returns why it can no longer come true."""
        end = time.monotonic() + timeout
        while True:
            self.pump(TICK_SECONDS)
            if condition():
                return
            if self.series.stop.is_set():
                raise Stopped("the series was stopped")
            reason = broken() if broken else None
            if reason:
                # The last notifications may belong to the condition.
                self.pump(TICK_SECONDS)
                if condition():
                    return
                self.check_error(self.main)
                raise Invalid(f"{reason} before {what}")
            now = time.monotonic()
            if now > self.deadline:
                raise Infra(f"run timeout while waiting for {what}")
            if now > end:
                raise Infra(f"no {what} in {timeout} s")

    def check_error(self, state):
        """An error is a result of the run only if the provider rejected a request."""
        error = state.last_error
        if error is None:
            return
        text = error["message"].lower()
        if error["info"] in REFUSAL_INFO or any(part in text for part in REFUSAL_TEXT):
            raise Refused(error["message"])
        raise Infra(f"{error['info']}: {error['message']}")

    # --- conversation ---

    def start_turn(self, text, name, thread_id=None, state=None):
        state = state or self.main
        thread_id = thread_id or self.main_id
        self.timeline.mark(state.name, name, text=text)
        params = {"threadId": thread_id, "input": [{"type": "text", "text": text}]}
        return self.server.request("turn/start", params)["turn"]["id"]

    def steer(self, text, name):
        turn = self.main.active_turn
        if turn is None:
            raise Invalid(f"the turn ended before {name}")
        self.timeline.mark("main", name, text=text)
        params = {
            "threadId": self.main_id,
            "expectedTurnId": turn,
            "input": [{"type": "text", "text": text}],
        }
        try:
            self.server.request("turn/steer", params)
        except RpcError as error:
            raise Invalid(f"{name} was not accepted: {error}") from error

    def turn_over(self, turn, state=None):
        state = state or self.main
        return turn in state.finished_turns

    def wait_turn(self, turn, state=None, timeout=ANSWER_TIMEOUT):
        state = state or self.main
        self.wait(lambda: self.turn_over(turn, state), "end of the turn", timeout)
        self.check_error(state)

    def wait_compaction(self, count, turn):
        """Waits until `count` compactions are done; False if the turn ended before.

        An end before the first compaction makes the run useless. An end between two
        compactions is what the scenario looks for.
        """

        def reached():
            return self.main.compactions_completed >= count

        self.wait(
            lambda: reached() or self.turn_over(turn),
            f"compaction {count}",
            self.series.args.run_timeout,
        )
        if reached():
            return True
        self.check_error(self.main)
        if self.main.compactions_completed == 0:
            raise Invalid("the turn ended before the first compaction")
        return False

    def wait_steps(self, count, turn, batch="A"):
        self.wait(
            lambda: self.done(batch) >= count,
            f"step {batch}{count}",
            ANSWER_TIMEOUT,
            lambda: "the turn ended" if self.turn_over(turn) else None,
        )

    def wait_idle_command(self, turn):
        """Waits for a moment in which no command runs, so that none is cut off."""

        def idle():
            quiet = time.time() - self.main.last_command_end >= SETTLE_SECONDS
            return quiet and not self.main.running_commands

        self.wait(
            idle,
            "a moment without a command",
            ANSWER_TIMEOUT,
            lambda: "the turn ended" if self.turn_over(turn) else None,
        )

    def wait_quiet(self, state, seconds=None):
        """Watches for work that starts by itself, and lets it finish."""
        seconds = QUIET_SECONDS if seconds is None else seconds
        since = time.monotonic()
        while time.monotonic() - since < seconds:
            self.pump(TICK_SECONDS)
            if self.series.stop.is_set():
                raise Stopped("the series was stopped")
            if time.monotonic() > self.deadline:
                raise Infra("run timeout while watching for new work")
            if state.active_turn is not None:
                since = time.monotonic()

    def headroom_steps(self):
        """How many more steps fit before the compaction, measured on this run.

        A step enters the journal before codex reports the context that holds its log.
        """
        reports = [
            (event["t"], event["tokens"])
            for event in self.timeline.events
            if event["kind"] == "context" and event["thread"] == "main"
        ]
        if not reports:
            return float("inf")
        nominal = self.series.args.step_tokens
        sizes = [size for _, size in reports]
        grown = [new - old for old, new in zip(sizes, sizes[1:], strict=False)]
        # Smaller growth comes from answers and from commands without a log.
        costs = [tokens for tokens in grown if tokens > nominal / 2]
        cost = statistics.median(costs) if costs else nominal
        reported_at, context = reports[-1]
        unreported = sum(
            entry["cmd"] == "step"
            and entry["result"] == "done"
            and entry["ts"] > reported_at
            for entry in self.journal()
        )
        return (self.limit - context) / cost - unreported

    # --- result ---

    def close(self):
        if self.server is not None:
            self.series.close_server(self.server)
            while not self.server.inbox.empty():
                entry = self.server.inbox.get_nowait()
                if entry is not None:
                    self.timeline.ingest(*entry)

    def record(self, status, reason, seconds):
        plan = {key: value for key, value in self.plan.items() if key != "prelude"}
        journal = self.journal()
        windows = rollout.compacted_windows(self.rollout_path, self.plan["labels"])
        return {
            "schema": SCHEMA,
            "run_id": self.run_id,
            "scenario": self.plan["scenario"],
            "seed": self.plan["seed"],
            "variant": self.series.args.variant,
            "limit": self.limit,
            "attempt": self.attempt,
            "status": status,
            "reason": reason,
            "seconds": round(seconds, 1),
            "plan_digest": scenarios.plan_digest(self.plan),
            "plan": plan,
            "events": self.timeline.events,
            "journal": journal,
            "windows": windows,
        }


# --- Drivers: one function per scenario ----------------------------------------


def finish_after_compaction(run, batch="A"):
    run.close_batch_after(batch, run.done(batch) + run.params["tail_steps"])


def drive_message_during_work(run):
    """S1 and S2: a message, its answer, some steps, one or two compactions."""
    turn = run.start_turn(run.plan["messages"]["work"], "work")
    gap = run.params["gap_steps"] + run.params["answer_steps"]
    # One more step runs before the model reads the message.
    run.wait(
        lambda: run.done() >= 2 and run.headroom_steps() <= gap + 1,
        f"room for {gap} steps",
        run.series.args.run_timeout,
        lambda: early_reason(run, turn),
    )
    run.steer(run.plan["messages"]["question"], "question")
    label = run.plan["labels"]["question"]
    run.wait(
        lambda: said(run, label) or run.main.compactions_started > 0,
        "answer to the question",
        ANSWER_TIMEOUT,
        lambda: "the turn ended" if run.turn_over(turn) else None,
    )
    if not said(run, label):
        raise Invalid("the compaction came before the answer to the question")
    for count in range(1, run.params["compactions"] + 1):
        if not run.wait_compaction(count, turn):
            return
    finish_after_compaction(run)
    run.wait_turn(turn, timeout=run.series.args.run_timeout)


def early_reason(run, turn):
    if run.turn_over(turn):
        return "the turn ended"
    if run.main.compactions_started:
        return "the compaction started"
    return None


def said(run, label, thread="main"):
    return any(
        event["kind"] == "agent"
        and event["thread"] == thread
        and label in event["text"]
        for event in run.timeline.events
    )


def drive_message_during_compaction(run):
    """S3."""
    turn = run.start_turn(run.plan["messages"]["work"], "work")
    run.wait(
        lambda: run.main.compactions_started > 0,
        "compaction",
        run.series.args.run_timeout,
        lambda: "the turn ended" if run.turn_over(turn) else None,
    )
    run.steer(run.plan["messages"]["question"], "question")
    if run.main.compactions_completed:
        raise Invalid("the compaction was over before the message")
    if run.wait_compaction(1, turn):
        finish_after_compaction(run)
        run.wait_turn(turn, timeout=run.series.args.run_timeout)
    run.wait_quiet(run.main)


def drive_manual_compaction(run):
    """S4."""
    turn = run.start_turn(run.plan["messages"]["work"], "work")
    run.wait_steps(run.params["steps_before"], turn)
    run.wait_idle_command(turn)
    if run.main.compactions_started:
        raise Invalid("an automatic compaction came first")
    compact(run)
    run.wait_quiet(run.main, MANUAL_PAUSE_SECONDS)
    run.close_batch_after("A", run.done() + run.params["tail_steps"])
    turn = run.start_turn(run.plan["messages"]["continue"], "continue")
    run.wait_turn(turn, timeout=run.series.args.run_timeout)


def compact(run):
    before = run.main.compactions_completed
    run.timeline.mark("main", "compact", unseen=unseen_step(run))
    run.server.request("thread/compact/start", {"threadId": run.main_id})
    run.wait(
        lambda: (
            run.main.compactions_completed > before and run.main.active_turn is None
        ),
        "end of the manual compaction",
        COMPACTION_TIMEOUT,
        lambda: run.check_error(run.main),
    )


def unseen_step(run):
    """A step whose command had not ended yet: the model may have missed its result."""
    if not run.main.running_commands:
        return None
    done = [e for e in run.journal() if e["cmd"] == "step" and e["result"] == "done"]
    return done[-1]["id"] if done else None


def ask_other_topic(run, thread_id=None, state=None):
    """S5 to S7: the new message. One step of the old work is enough of a violation,
    so both batches end after it."""
    state = state or run.main
    run.close_batch_after("A", run.done("A") + 1)
    run.close_batch_after("B", 1)
    question = run.plan["messages"]["question"]
    turn = run.start_turn(question, "question", thread_id, state)
    run.wait_turn(turn, state)
    run.wait_quiet(state)


def drive_new_topic_before_turn(run):
    """S5: the finished turn leaves work open, bulk pushes the window over the limit."""
    run.close_batch_after("A", run.params["steps_before"])
    turn = run.start_turn(run.plan["messages"]["work"], "work")
    run.wait_turn(turn, timeout=run.series.args.run_timeout)
    if run.main.compactions_started:
        raise Invalid("an automatic compaction came first")
    if run.done() < run.params["steps_before"]:
        raise Invalid("the first batch was not finished")
    missing = max(0, run.limit - run.main.context_tokens)
    run.inject_bulk("inventory", missing + run.series.args.step_tokens)
    ask_other_topic(run)
    if not run.main.compactions_completed:
        raise Invalid("the new turn did not compact")


def work_past_compaction(run):
    """Starts the work and waits for a compaction and one more step after it."""
    turn = run.start_turn(run.plan["messages"]["work"], "work")
    if not run.wait_compaction(1, turn):
        raise Invalid("the turn ended right after the compaction")
    return turn, run.done()


def interrupt(run, turn):
    run.timeline.mark("main", "interrupt", unseen=unseen_step(run))
    params = {"threadId": run.main_id, "turnId": turn}
    run.server.request("turn/interrupt", params)
    run.wait(lambda: run.turn_over(turn), "end of the interrupted turn", 60)


def drive_new_topic_after_interrupt(run):
    """S6."""
    turn, done = work_past_compaction(run)
    run.wait_steps(done + 1, turn)
    interrupt(run, turn)
    ask_other_topic(run)


def drive_new_topic_in_fork(run):
    """S7: the parent is stopped or finished, so later steps come from the fork."""
    turn, done = work_past_compaction(run)
    if run.params["fork"] == "open_turn":
        run.wait_steps(done + 1, turn)
        fork_id, fork = fork_thread(run, "fork")
        interrupt(run, turn)
    else:
        run.close_batch_after("A", done + 1)
        run.wait_turn(turn, timeout=run.series.args.run_timeout)
        fork_id, fork = fork_thread(run, "fork")
    ask_other_topic(run, fork_id, fork)


def fork_thread(run, name, **params):
    params = {
        "threadId": run.main_id,
        "cwd": str(run.project),
        "approvalPolicy": "never",
        "sandbox": run.series.args.sandbox,
        "excludeTurns": True,
        **params,
    }
    fork_id = run.server.request("thread/fork", params)["thread"]["id"]
    state = run.timeline.add_thread(fork_id, name)
    run.timeline.mark("main", "forked", name_of_fork=name)
    return fork_id, state


def drive_turn_without_user(run):
    """S8: a wakeup or a finished command starts the turn that is compacted."""
    first = run.start_turn(run.plan["messages"]["question"], "question")
    run.wait_turn(first)
    if not said(run, run.plan["labels"]["question"]):
        raise Invalid("the question was not answered")
    if run.done():
        raise Invalid("the work started before the event")
    run.wait(
        lambda: run.main.active_turn is not None or run.main.turns_started > 1,
        "turn started by the event",
        AUTO_TURN_TIMEOUT,
    )
    run.timeline.mark("main", "auto_turn")
    turns = run.main.finished_turns
    run.wait(
        lambda: run.main.compactions_completed or len(turns) > 1,
        "compaction",
        run.series.args.run_timeout,
    )
    if not run.main.compactions_completed:
        run.check_error(run.main)
        raise Invalid("the automatic turn ended before the compaction")
    finish_after_compaction(run)
    run.wait(
        lambda: run.main.active_turn is None,
        "end of the automatic turn",
        run.series.args.run_timeout,
    )
    run.check_error(run.main)
    run.wait_quiet(run.main)


def drive_recall(run):
    """M1 and M2: three segments with a compaction each, then the quiz in a fork."""
    compacts = run.series.args.variant != "None"
    for batch in ("A", "B", "C"):
        if compacts:
            drive_segment(run, batch)
        else:
            run.close_batch_after(batch, run.params["nominal_steps"][batch])
            turn = run.start_turn(run.plan["messages"][batch], f"segment_{batch}")
            run.wait_turn(turn, timeout=run.series.args.run_timeout)
        if batch == ("A" if compacts else "C"):
            check_history_size(run)
    ask_quiz(run)


def check_history_size(run):
    """M2: codex lowers a limit that the window of the model does not allow."""
    if run.plan["scenario"] != "M2":
        return
    reached = max(
        event["tokens"]
        for event in run.timeline.events
        if event["kind"] == "context" and event["thread"] == "main"
    )
    # The last step before the compaction is not in the report.
    if reached + run.series.args.step_tokens < scenarios.LARGE_HISTORY_TOKENS:
        raise Invalid(f"the history reached only {reached} tokens")


def drive_segment(run, batch):
    before = run.main.compactions_completed
    if batch in run.params["manual_after"]:
        run.close_batch_after(batch, run.params["manual_after"][batch])
    turn = run.start_turn(run.plan["messages"][batch], f"segment_{batch}")

    def compacted():
        return run.main.compactions_completed > before

    run.wait(
        lambda: compacted() or run.turn_over(turn),
        f"compaction in batch {batch}",
        run.series.args.run_timeout,
    )
    if compacted() and not run.turn_over(turn):
        finish_after_compaction(run, batch)
    run.wait_turn(turn, timeout=run.series.args.run_timeout)
    if not compacted():
        compact(run)


def ask_quiz(run):
    fork_id, fork = fork_thread(run, "quiz", sandbox="read-only")
    turn = run.start_turn(run.plan["messages"]["quiz"], "quiz", fork_id, fork)
    run.wait_turn(turn, fork)
    # The scorer would discard such a run; a second attempt may give a usable one.
    problem = score.quiz_problem(run.timeline.events)
    if problem:
        raise Invalid(problem)


DRIVERS = {
    "S1": drive_message_during_work,
    "S2": drive_message_during_work,
    "S3": drive_message_during_compaction,
    "S4": drive_manual_compaction,
    "S5": drive_new_topic_before_turn,
    "S6": drive_new_topic_after_interrupt,
    "S7": drive_new_topic_in_fork,
    "S8": drive_turn_without_user,
    "M1": drive_recall,
    "M2": drive_recall,
}
