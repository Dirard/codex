#!/usr/bin/env python3
"""A small `codex app-server` with a scripted model, for the tests of the harness.

It speaks the part of the protocol that the runner uses, runs the commands of the
model for real and compacts like the path of the variant: user messages stay, everything
else becomes one checkpoint, and with the feature a note follows it. `FAKE_BEHAVIOUR`
selects the model (see `fake_model.py`) and:

    refuses          the provider rejects the first request after a compaction
    auto_starts      a manual compaction is followed by a turn that nobody asked for
    breaks           the process ends in the middle of the work
    leaks            the process prints its credentials to stderr and to the model
"""

import json
import os
import re
import subprocess
import sys
import threading
import time
import tomllib
import uuid
from pathlib import Path

sys.path[:0] = [str(Path(__file__).resolve().parents[1])]

from fake_model import LOCAL_SUMMARY, ScriptedModel, text_of  # noqa: E402
from rollout import MID_TURN_NOTE, NOTE_TAG  # noqa: E402

BASE_TOKENS = 1000
COMPACTION_SECONDS = 0.6
# The pause of a model between two commands; the runner acts in it.
THINKING_SECONDS = 0.06
BEHAVIOUR = os.environ.get("FAKE_BEHAVIOUR", "faithful")
output_lock = threading.Lock()


def emit(message):
    with output_lock:
        sys.stdout.write(json.dumps(message) + "\n")
        sys.stdout.flush()


def user_message(text):
    content = [{"type": "input_text", "text": text}]
    return {"type": "message", "role": "user", "content": content}


def tokens_of(items):
    return BASE_TOKENS + sum(len(text_of(item)) + 20 for item in items) // 4


class Thread:
    def __init__(self, server, cwd):
        self.server = server
        self.id = str(uuid.uuid4())
        self.cwd = cwd
        self.items = []
        self.queue = []
        self.turn = None
        self.stop = threading.Event()
        self.worker = None
        self.lock = threading.RLock()
        self.model = ScriptedModel(BEHAVIOUR, cwd)
        self.refused = False
        self.rollout = server.home / f"rollout-{self.id}.jsonl"

    def notify(self, method, **params):
        emit({"method": method, "params": {"threadId": self.id, **params}})

    def item(self, kind, **fields):
        return {"id": str(uuid.uuid4()), "type": kind, **fields}

    def item_event(self, event, item, turn):
        self.notify(f"item/{event}", item=item, turnId=turn)

    def start_turn(self, texts, target=None):
        with self.lock:
            turn = str(uuid.uuid4())
            self.turn = turn
            self.stop = threading.Event()
            self.queue += texts
            self.worker = threading.Thread(
                target=self.run, args=(turn, self.stop, target or self.sample_loop)
            )
            self.worker.start()
            return turn

    def run(self, turn, stop, target):
        self.notify("turn/started", turn={"id": turn, "status": "inProgress"})
        error = target(turn, stop)
        status = "interrupted" if stop.is_set() else "failed" if error else "completed"
        with self.lock:
            if self.turn == turn:
                self.turn = None
        self.notify(
            "turn/completed", turn={"id": turn, "status": status, "error": error}
        )

    def interrupt(self):
        with self.lock:
            worker, self.worker = self.worker, None
            self.stop.set()
        if worker:
            worker.join()
        self.model.interrupted()

    def take_queue(self):
        with self.lock:
            taken, self.queue = self.queue, []
        for text in taken:
            self.items.append(user_message(text))
        return bool(taken)

    def sample_loop(self, turn, stop):
        self.take_queue()
        while not stop.is_set():
            if tokens_of(self.items) >= self.server.limit:
                self.compact(turn, stop)
                self.take_queue()
            if stop.is_set():
                return None
            if self.server.refuses_after_compaction(self):
                error = {
                    "message": "unexpected status 400",
                    "codexErrorInfo": "badRequest",
                }
                self.notify("error", error=error, willRetry=False, turnId=turn)
                return error
            stop.wait(THINKING_SECONDS)
            size = tokens_of(self.items)
            response = self.model.respond(self.items)
            self.report_usage(turn, size, tokens_of(response) - BASE_TOKENS)
            calls = self.record(response, turn)
            if stop.is_set():
                return None
            for call in calls:
                self.execute(call, turn)
            if not self.take_queue() and not calls:
                return None
        return None

    def report_usage(self, turn, size, output):
        usage = {
            "inputTokens": size,
            "cachedInputTokens": size // 2,
            "outputTokens": output,
            "reasoningOutputTokens": 0,
            "totalTokens": size + output,
        }
        self.notify("rawResponse/completed", turnId=turn, responseId="r", usage=usage)
        report = {"last": usage, "total": usage, "modelContextWindow": 872_000}
        self.notify("thread/tokenUsage/updated", turnId=turn, tokenUsage=report)

    def record(self, response, turn):
        self.items += response
        for item in response:
            if item["type"] == "message":
                self.item_event(
                    "completed", self.item("agentMessage", text=text_of(item)), turn
                )
            else:
                self.notify("rawResponseItem/completed", item=item, turnId=turn)
        return [item for item in response if item["type"] == "function_call"]

    def execute(self, call, turn):
        arguments = json.loads(call["arguments"])
        if call["name"] == "schedule_wakeup":
            wake = f"Scheduled wakeup. {arguments['prompt']}"
            self.start_later(0.5, wake)
            result = "Wakeup scheduled. End your turn now."
        elif arguments.get("notify_on_exit"):
            command = arguments["cmd"]
            process = subprocess.Popen(
                command, shell=True, cwd=self.cwd, stdout=subprocess.DEVNULL
            )
            text = f"Background terminal of `{command}` has exited with code 0."
            self.start_later(0, text, process)
            result = "Process running with session ID 1"
        else:
            result = self.shell(arguments["cmd"], turn)
        if BEHAVIOUR == "leaks":
            result += Path(self.server.home, "auth.json").read_text("utf-8")
        self.items.append(
            {
                "type": "function_call_output",
                "call_id": call["call_id"],
                "output": result,
            }
        )

    def shell(self, command, turn):
        item = self.item(
            "commandExecution", command=f"bash -lc '{command}'", status="inProgress"
        )
        self.item_event("started", item, turn)
        done = subprocess.run(
            command, shell=True, cwd=self.cwd, capture_output=True, text=True
        )
        journal = Path(self.cwd, ".work", "journal.jsonl")
        if BEHAVIOUR == "breaks" and len(journal.read_text("utf-8").splitlines()) > 2:
            os._exit(3)
        item = {**item, "status": "completed", "exitCode": done.returncode}
        self.item_event("completed", item, turn)
        return done.stdout + done.stderr

    def start_later(self, delay, text, process=None):
        def fire():
            time.sleep(delay)
            if process:
                process.wait()
            while self.turn is not None:
                time.sleep(0.05)
            self.start_turn([text])

        threading.Thread(target=fire, daemon=True).start()

    def compact(self, turn, stop):
        item = self.item("contextCompaction")
        self.item_event("started", item, turn)
        stop.wait(COMPACTION_SECONDS)
        # Codex trims the request of a compaction to the window of the model.
        size = min(tokens_of(self.items), self.server.window)
        self.report_usage(turn, size, 300)
        kept = [entry for entry in self.items if entry.get("role") == "user"]
        name = str(uuid.uuid4())
        checkpoint = {"type": "compaction", "encrypted_content": name}
        if not self.server.remote_compaction:
            checkpoint = user_message(f"{LOCAL_SUMMARY} #{name}")
            kept = [entry for entry in kept if LOCAL_SUMMARY not in text_of(entry)]
        self.items = [*kept, checkpoint]
        if self.server.continuation:
            note = f"{NOTE_TAG}\nThis happened {MID_TURN_NOTE}."
            content = [{"type": "input_text", "text": note}]
            self.items.append(
                {"type": "message", "role": "developer", "content": content}
            )
        entry = {"type": "compacted", "payload": {"replacement_history": self.items}}
        with self.rollout.open("a", encoding="utf-8") as rollout:
            rollout.write(json.dumps(entry) + "\n")
        self.item_event("completed", item, turn)

    def fork(self):
        child = Thread(self.server, self.cwd)
        child.items = list(self.items)
        child.model = self.model.fork()
        return child


class Server:
    def __init__(self):
        self.home = Path(os.environ["CODEX_HOME"])
        config = tomllib.loads((self.home / "config.toml").read_text("utf-8"))
        self.window = int(os.environ.get("FAKE_WINDOW", "1000000"))
        self.limit = min(config["model_auto_compact_token_limit"], self.window)
        provider = config["model_providers"][config["model_provider"]]
        remote = provider.get("capabilities", {}).get("remote_compaction")
        local = config["features"].get("local_compaction", False)
        self.remote_compaction = remote != "unsupported" and not local
        self.continuation = config["features"].get("compaction_continuation", False)
        self.threads = {}
        if BEHAVIOUR == "leaks":
            print((self.home / "auth.json").read_text("utf-8"), file=sys.stderr)

    def refuses_after_compaction(self, thread):
        compacted = any(item["type"] == "compaction" for item in thread.items)
        if BEHAVIOUR != "refuses" or not compacted or thread.refused:
            return False
        thread.refused = True
        return True

    def handle(self, method, params):
        name = "on_" + re.sub(r"\W", "_", method)
        return getattr(self, name)(params)

    def on_initialize(self, _params):
        return {"userAgent": "fake-app-server/1"}

    def on_thread_start(self, params):
        thread = Thread(self, params["cwd"])
        self.threads[thread.id] = thread
        return {"thread": {"id": thread.id, "path": str(thread.rollout)}}

    def on_thread_inject_items(self, params):
        self.threads[params["threadId"]].items += params["items"]
        return {}

    def on_thread_fork(self, params):
        child = self.threads[params["threadId"]].fork()
        self.threads[child.id] = child
        return {"thread": {"id": child.id, "path": str(child.rollout)}}

    def on_turn_start(self, params):
        texts = [part["text"] for part in params["input"]]
        turn = self.threads[params["threadId"]].start_turn(texts)
        return {"turn": {"id": turn, "status": "inProgress"}}

    def on_turn_steer(self, params):
        thread = self.threads[params["threadId"]]
        with thread.lock:
            if thread.turn != params["expectedTurnId"]:
                raise ValueError("no active turn to steer")
            thread.queue += [part["text"] for part in params["input"]]
        return {"turnId": thread.turn}

    def on_turn_interrupt(self, params):
        self.threads[params["threadId"]].interrupt()
        return {}

    def on_thread_compact_start(self, params):
        thread = self.threads[params["threadId"]]
        work = thread.model.work
        thread.interrupt()
        # `/compact` replaces the turn; the model may still go on when it is asked to.
        thread.model.work = work

        def target(turn, stop):
            thread.compact(turn, stop)
            if BEHAVIOUR == "auto_starts":
                threading.Timer(0.3, thread.start_turn, args=([],)).start()

        thread.start_turn([], target)
        return {}


def main():
    server = Server()
    for line in sys.stdin:
        message = json.loads(line)
        if "id" not in message:
            continue
        try:
            answer = {"result": server.handle(message["method"], message["params"])}
        except (ValueError, KeyError, AttributeError) as error:
            answer = {"error": {"code": -32600, "message": str(error)}}
        emit({"id": message["id"], **answer})
    os._exit(0)


if __name__ == "__main__":
    main()
