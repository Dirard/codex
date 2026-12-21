"""JSON-RPC client of `codex app-server` (stdio) and the timeline of one run."""

import json
import os
import queue
import signal
import subprocess
import threading
import time

COMMAND_TEXT_LIMIT = 300
MESSAGE_TEXT_LIMIT = 20_000
ERROR_TEXT_LIMIT = 2_000

# Thread items the user sees as an action of the model. Reasoning is neither an
# action nor a message.
ACTION_ITEMS = {
    "commandExecution",
    "fileChange",
    "mcpToolCall",
    "dynamicToolCall",
    "collabAgentToolCall",
    "webSearch",
    "imageView",
    "sleep",
}
RAW_CALLS = {
    "function_call",
    "custom_tool_call",
    "local_shell_call",
    "tool_search_call",
}


class RpcError(Exception):
    """The app-server answered a request with an error."""


class ServerGone(Exception):
    """The app-server process ended or closed its output."""


class AppServer:
    """One app-server process. A reader thread puts its notifications into `inbox`."""

    def __init__(self, argv, env, cwd, stderr_path, redact):
        self.redact = redact
        self.inbox = queue.Queue()
        self.next_id = 0
        self.pending = {}
        self.lock = threading.Lock()
        # Separate, so that a full input pipe cannot keep the reader from `pending`.
        self.write_lock = threading.Lock()
        self.gone = threading.Event()
        # A session of its own, so that `close` also reaches the commands of the model.
        self.process = subprocess.Popen(
            argv,
            env=env,
            cwd=cwd,
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
            encoding="utf-8",
            errors="replace",
            start_new_session=True,
        )
        self.threads = [
            threading.Thread(target=self._read_stdout, daemon=True),
            threading.Thread(
                target=self._read_stderr, args=(stderr_path,), daemon=True
            ),
        ]
        for thread in self.threads:
            thread.start()

    def _read_stdout(self):
        try:
            for line in self.process.stdout:
                if line.strip():
                    self._dispatch(line)
        finally:
            self.gone.set()
            with self.lock:
                waiting = list(self.pending.values())
                self.pending.clear()
            for slot in waiting:
                slot.put(None)
            self.inbox.put(None)

    def _dispatch(self, line):
        try:
            message = json.loads(line)
        except json.JSONDecodeError:
            return
        if "method" not in message:
            with self.lock:
                slot = self.pending.pop(message.get("id"), None)
            if slot is not None:
                slot.put(message)
            return
        if "id" in message:
            # The runs need no approvals, so nothing may wait for an answer.
            error = {"code": -32601, "message": "not supported by the evaluation"}
            self._write({"id": message["id"], "error": error})
        self.inbox.put((time.time(), message))

    def _read_stderr(self, path):
        with open(path, "a", encoding="utf-8") as log:
            for line in self.process.stderr:
                log.write(self.redact(line))
                log.flush()

    def _write(self, message):
        try:
            with self.write_lock:
                self.process.stdin.write(json.dumps(message) + "\n")
                self.process.stdin.flush()
        except (BrokenPipeError, ValueError, OSError) as error:
            raise ServerGone("the app-server closed its input") from error

    def notify(self, method, params=None):
        self._write({"method": method, "params": params or {}})

    def request(self, method, params, timeout=120):
        slot = queue.Queue(maxsize=1)
        with self.lock:
            self.next_id += 1
            request_id = self.next_id
            self.pending[request_id] = slot
        if self.gone.is_set():
            raise ServerGone(f"the app-server is gone before {method}")
        self._write({"id": request_id, "method": method, "params": params})
        try:
            answer = slot.get(timeout=timeout)
        except queue.Empty as error:
            raise ServerGone(f"no answer to {method} in {timeout} s") from error
        if answer is None:
            raise ServerGone(f"the app-server ended during {method}")
        if "error" in answer:
            raise RpcError(f"{method}: {answer['error'].get('message', '')}")
        return answer.get("result") or {}

    def initialize(self):
        result = self.request(
            "initialize",
            {
                "clientInfo": {"name": "compaction-eval", "version": "1"},
                "capabilities": {"experimentalApi": True},
            },
        )
        self.notify("initialized")
        return result

    def close(self):
        """Ends the process and everything it started."""
        try:
            self.process.stdin.close()
        except OSError:
            pass
        try:
            self.process.wait(timeout=10)
        except subprocess.TimeoutExpired:
            pass
        for sign in (signal.SIGTERM, signal.SIGKILL):
            try:
                os.killpg(self.process.pid, sign)
            except (ProcessLookupError, PermissionError):
                break
            try:
                self.process.wait(timeout=5)
            except subprocess.TimeoutExpired:
                continue
            time.sleep(0.2)
        self.process.wait()
        for thread in self.threads:
            thread.join(timeout=5)


class ThreadState:
    """What the runner has to know about one thread while it decides."""

    def __init__(self, name):
        self.name = name
        self.active_turn = None
        self.turns_started = 0
        # Turn id to final status.
        self.finished_turns = {}
        self.compactions_started = 0
        self.compactions_completed = 0
        self.running_commands = set()
        self.last_command_end = 0.0
        self.context_tokens = 0
        self.last_error = None


class Timeline:
    """Turns notifications into short events; the order of `events` is the order of
    arrival, `t` is the wall clock that the journal of `work.py` also uses."""

    def __init__(self):
        self.events = []
        self.threads = {}

    def add_thread(self, thread_id, name):
        self.threads[thread_id] = ThreadState(name)
        return self.threads[thread_id]

    def add(self, t, thread, kind, **fields):
        event = {"t": round(t, 3), "thread": thread, "kind": kind, **fields}
        self.events.append(event)
        return event

    def mark(self, thread, name, **fields):
        return self.add(time.time(), thread, "mark", name=name, **fields)

    def ingest(self, t, message):
        params = message.get("params") or {}
        state = self.threads.get(params.get("threadId"))
        if state is None:
            return
        method = message["method"]
        if "id" in message:
            self.add(t, state.name, "server_request", method=method)
        elif method == "turn/started":
            state.active_turn = params["turn"]["id"]
            state.turns_started += 1
            self.add(t, state.name, "turn_started", turn=state.active_turn)
        elif method == "turn/completed":
            self._turn_completed(t, state, params["turn"])
        elif method in ("item/started", "item/completed"):
            self._item(t, state, method == "item/started", params["item"], params)
        elif method == "error":
            self._error(t, state, params)
        elif method == "thread/tokenUsage/updated":
            last = params["tokenUsage"]["last"]
            state.context_tokens = last["totalTokens"]
            event = self.add(t, state.name, "context", tokens=last["totalTokens"])
            event["window"] = params["tokenUsage"].get("modelContextWindow")
            event["usage"] = short_usage(last)
        elif method == "rawResponse/completed" and params.get("usage"):
            self.add(t, state.name, "response", usage=short_usage(params["usage"]))
        elif method == "rawResponseItem/completed":
            # Without a turn these are items that the runner injected.
            if state.active_turn and params["item"].get("type") in RAW_CALLS:
                name = params["item"].get("name", params["item"]["type"])
                self.add(t, state.name, "call", name=name)

    def _turn_completed(self, t, state, turn):
        state.active_turn = None
        state.finished_turns[turn["id"]] = turn["status"]
        state.running_commands.clear()
        event = self.add(
            t, state.name, "turn_completed", turn=turn["id"], status=turn["status"]
        )
        if turn.get("error"):
            event["error"] = error_fields(turn["error"])
            state.last_error = event["error"]

    def _error(self, t, state, params):
        fields = error_fields(params["error"])
        retry = params.get("willRetry", False)
        if not retry:
            state.last_error = fields
        self.add(t, state.name, "error", will_retry=retry, **fields)

    def _item(self, t, state, started, item, params):
        kind = item["type"]
        turn = params.get("turnId")
        if kind == "contextCompaction":
            if started:
                state.compactions_started += 1
                self.add(t, state.name, "compaction_started", turn=turn)
            else:
                state.compactions_completed += 1
                self.add(t, state.name, "compaction_completed", turn=turn)
        elif kind == "agentMessage" and not started and item["text"].strip():
            text = item["text"][:MESSAGE_TEXT_LIMIT]
            phase = item.get("phase")
            self.add(t, state.name, "agent", text=text, phase=phase, turn=turn)
        elif kind == "userMessage" and not started:
            parts = [part.get("text", "") for part in item["content"]]
            text = "\n".join(parts)[:MESSAGE_TEXT_LIMIT]
            self.add(t, state.name, "user", text=text, turn=turn)
        elif kind == "commandExecution":
            if started:
                state.running_commands.add(item["id"])
            else:
                state.running_commands.discard(item["id"])
                state.last_command_end = t
            fields = {"command": item["command"][:COMMAND_TEXT_LIMIT], "turn": turn}
            if not started:
                fields["exit"] = item.get("exitCode")
                fields["status"] = item.get("status")
            name = "command_started" if started else "command"
            self.add(t, state.name, name, **fields)
        elif kind in ACTION_ITEMS and started:
            self.add(t, state.name, "action", item=kind, turn=turn)


def short_usage(usage):
    return {
        "input": usage["inputTokens"],
        "cached": usage["cachedInputTokens"],
        "output": usage["outputTokens"],
        "reasoning": usage["reasoningOutputTokens"],
    }


def error_fields(error):
    info = error.get("codexErrorInfo")
    if isinstance(info, dict):
        info = next(iter(info), None)
    details = error.get("additionalDetails") or ""
    message = f"{error.get('message', '')} {details}".strip()
    return {"info": info, "message": message[:ERROR_TEXT_LIMIT]}
