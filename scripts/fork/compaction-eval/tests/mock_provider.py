"""A Responses API server with the scripted model, to try a real codex binary without
a real model. Remote compaction (`compaction_trigger`) and the local summary prompt
are answered like a provider would."""

import json
import threading
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

from fake_model import LOCAL_SUMMARY, ScriptedModel, message, text_of

# Long enough for the runner to send a message meanwhile.
COMPACTION_SECONDS = 0.5
SUMMARY_PROMPT = "CONTEXT CHECKPOINT COMPACTION"


class MockProvider(ThreadingHTTPServer):
    daemon_threads = True

    def __init__(self, behaviour, find_project):
        super().__init__(("127.0.0.1", 0), Handler)
        self.behaviour = behaviour
        self.find_project = find_project
        self.models = {}
        self.windows = []
        self.checkpoints = 0
        self.lock = threading.Lock()

    @property
    def url(self):
        return f"http://127.0.0.1:{self.server_address[1]}/v1"

    def respond(self, body):
        """The output items, and whether the request was a compaction."""
        window = body["input"]
        with self.lock:
            users = [text_of(item) for item in window if item.get("role") == "user"]
            remote = window[-1]["type"] == "compaction_trigger"
            if not remote and not (users and SUMMARY_PROMPT in users[-1]):
                self.windows.append(window)
                return self.model(body).respond(window), False
            self.checkpoints += 1
            if remote:
                text = f"checkpoint-{self.checkpoints}"
                return [{"type": "compaction", "encrypted_content": text}], True
            return [message(f"{LOCAL_SUMMARY} #{self.checkpoints}")], True

    def model(self, body):
        """The state of the thread; a fork starts from the state of its source."""
        key = body["prompt_cache_key"]
        if key not in self.models:
            project = self.find_project(json.dumps(body["input"]))
            sources = [m for m in self.models.values() if m.project == project]
            model = ScriptedModel(self.behaviour, project)
            self.models[key] = sources[0].fork() if sources else model
        return self.models[key]


class Handler(BaseHTTPRequestHandler):
    def do_POST(self):
        size = int(self.headers["Content-Length"])
        body = json.loads(self.rfile.read(size))
        output, compaction = self.server.respond(body)
        if compaction:
            time.sleep(COMPACTION_SECONDS)
        used = size // 4
        usage = {
            "input_tokens": used,
            "input_tokens_details": {"cached_tokens": used // 2},
            "output_tokens": 50,
            "output_tokens_details": {"reasoning_tokens": 10},
            "total_tokens": used + 50,
        }
        events = [{"type": "response.created", "response": {"id": "resp"}}]
        for number, item in enumerate(output):
            item = {"id": f"item_{number}", **item}
            events.append({"type": "response.output_item.done", "item": item})
        response = {"id": "resp", "usage": usage}
        events.append({"type": "response.completed", "response": response})
        self.send_response(200)
        self.send_header("Content-Type", "text/event-stream")
        self.end_headers()
        for event in events:
            data = json.dumps(event)
            self.wfile.write(f"event: {event['type']}\ndata: {data}\n\n".encode())

    def do_GET(self):
        self.send_error(404)

    def log_message(self, *_arguments):
        pass
