#!/usr/bin/env python3
"""Runs scenarios of the compaction evaluation against a `codex app-server` binary.

One call is one series: a variant, a model, an effort and a limit, written to one
directory. A second call with the same `--out` goes on where the first one stopped:
finished runs are kept, failed ones are repeated.
"""

import argparse
import fcntl
import json
import os
import shutil
import signal
import sys
import tempfile
import threading
import time
import tomllib
from concurrent.futures import ThreadPoolExecutor, as_completed
from pathlib import Path

import codex_home
import rollout
import scenarios
from app_server import AppServer, RpcError, ServerGone
from drivers import DRIVERS, SCHEMA, Infra, Invalid, Refused, Run, Stopped, run_id

# A finished run is not repeated. `refused` is a result too: the provider rejected
# a request, which the criteria count.
FINISHED = ("ok", "refused")


def write_json(path, value, redact):
    text = json.dumps(value, ensure_ascii=False, indent=1) + "\n"
    temporary = path.with_suffix(".tmp")
    temporary.write_text(redact(text), encoding="utf-8")
    temporary.replace(path)


class Series:
    def __init__(self, args):
        self.args = args
        self.out = args.out.resolve()
        self.records = self.out / "records"
        self.logs = self.out / "logs"
        self.stop = threading.Event()
        self.live = set()
        self.home = None
        self.scratch = None
        self.environment = None
        self.user_agent = None
        self.template = {}
        self.redact = str

    def identity(self):
        args = self.args
        shared = codex_home.shared_config(
            self.template, args.model, args.effort, args.step_tokens
        )
        return {
            "schema": SCHEMA,
            "variant": args.variant,
            "model": args.model,
            "effort": args.effort,
            "limit": args.limit,
            "step_tokens": args.step_tokens,
            "live_steps": args.live_steps,
            "base_tokens": args.base_tokens,
            "sandbox": args.sandbox,
            "config_digest": codex_home.text_digest(self.redact(shared)),
            "binary_sha256": codex_home.file_digest(args.binary),
            "harness_digest": scenarios.harness_digest(),
        }

    def check_identity(self):
        """A directory holds one series; a different one must not be mixed in."""
        path = self.out / "series.json"
        identity = self.identity()
        if path.exists():
            stored = json.loads(path.read_text(encoding="utf-8"))
            changed = sorted(k for k in identity if stored.get(k) != identity[k])
            if changed:
                sys.exit(
                    f"{self.out} holds another series (different: {', '.join(changed)}); "
                    "use a new --out"
                )
        write_json(path, identity, self.redact)

    def build_environment(self, home):
        environment = dict(os.environ)
        environment["CODEX_HOME"] = str(home)
        environment.pop("CODEX_SQLITE_HOME", None)
        if not self.args.inherit_home:
            environment["HOME"] = str(home / "user")
            for name in ("XDG_CONFIG_HOME", "XDG_DATA_HOME", "XDG_STATE_HOME"):
                environment.pop(name, None)
        return environment

    def launch(self, cwd, name):
        server = AppServer(
            [str(self.args.binary), "app-server"],
            self.environment,
            cwd,
            self.logs / f"{name}.stderr.log",
            self.redact,
        )
        self.live.add(server)
        try:
            if self.stop.is_set():
                raise Stopped("the series was stopped")
            self.user_agent = server.initialize().get("userAgent")
        except BaseException:
            self.close_server(server)
            raise
        return server

    def close_server(self, server):
        server.close()
        self.live.discard(server)

    def pending(self):
        """Every wanted run without a finished record."""
        wanted = []
        for scenario in self.args.scenarios:
            for seed in self.args.seeds:
                path = self.records / f"{run_id(scenario, seed)}.json"
                if path.exists():
                    record = json.loads(path.read_text(encoding="utf-8"))
                    if record["status"] in FINISHED:
                        continue
                wanted.append((scenario, seed))
        return wanted

    def execute(self, scenario, seed):
        plan = scenarios.build_plan(
            scenario, seed, self.args.step_tokens, self.args.limit
        )
        for attempt in range(1, self.args.attempts + 1):
            record = self.execute_once(plan, attempt)
            if record["status"] in FINISHED or self.stop.is_set():
                break
        return record

    def execute_once(self, plan, attempt):
        started = time.monotonic()
        run = Run(self, plan, attempt)
        try:
            try:
                status, reason = self.drive(run)
            finally:
                run.close()
            record = run.record(status, reason, time.monotonic() - started)
            if self.args.keep_rollouts and run.rollout_path:
                self.keep_rollout(run)
        finally:
            shutil.rmtree(run.project, ignore_errors=True)
        if status != "stopped":
            write_json(self.records / f"{run.run_id}.json", record, self.redact)
        return record

    def drive(self, run):
        try:
            run.start()
            DRIVERS[run.plan["scenario"]](run)
        except Refused as error:
            return "refused", str(error)
        except Invalid as error:
            return "invalid", str(error)
        except (Infra, RpcError, ServerGone) as error:
            return "infra_error", str(error)
        except Stopped as error:
            return "stopped", str(error)
        return "ok", None

    def keep_rollout(self, run):
        target = self.out / "rollouts" / f"{run.run_id}.jsonl"
        target.parent.mkdir(exist_ok=True)
        with target.open("w", encoding="utf-8") as output:
            for line in rollout.lines(run.rollout_path):
                output.write(self.redact(line))

    def run_all(self, wanted):
        counts = {}
        with ThreadPoolExecutor(max_workers=self.args.jobs) as pool:
            futures = {pool.submit(self.execute, *item): item for item in wanted}
            try:
                for future in as_completed(futures):
                    record = future.result()
                    status = record["status"]
                    counts[status] = counts.get(status, 0) + 1
                    self.report(record)
            except BaseException:
                self.stop.set()
                pool.shutdown(wait=False, cancel_futures=True)
                # Ends requests that would otherwise wait for their timeout.
                for server in list(self.live):
                    server.process.terminate()
                raise
        return counts

    def report(self, record):
        steps = sum(
            1
            for entry in record["journal"]
            if entry["cmd"] == "step" and entry["result"] == "done"
        )
        compactions = sum(
            1 for event in record["events"] if event["kind"] == "compaction_completed"
        )
        reason = f": {record['reason']}" if record["reason"] else ""
        print(
            self.redact(
                f"{record['run_id']} {record['status']} {record['seconds']:.0f} s, "
                f"{steps} steps, {compactions} compactions{reason}"
            ),
            flush=True,
        )

    def main(self):
        args = self.args
        template = tomllib.loads(args.config_template.read_text(encoding="utf-8"))
        self.template = template
        auth = json.loads(args.auth.read_text(encoding="utf-8")) if args.auth else {}
        self.redact = codex_home.Redactor(auth, template, dict(os.environ))
        for directory in (self.out, self.records, self.logs):
            directory.mkdir(parents=True, exist_ok=True)
        with (self.out / ".lock").open("w") as lock:
            try:
                fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
            except BlockingIOError:
                sys.exit(f"another runner works on {self.out}")
            return self.locked_main()

    def locked_main(self):
        args, template = self.args, self.template
        pointer = self.out / ".codex-home"
        leftover = codex_home.remove_leftover(pointer)
        if leftover:
            print(f"removed {leftover}, which an earlier runner left behind")
        self.check_identity()
        wanted = self.pending()
        if not wanted:
            print("every run of this series is finished")
            return 0
        config = codex_home.series_config(
            template,
            args.variant,
            args.limit,
            args.model,
            args.effort,
            args.step_tokens,
        )
        dropped = sorted(set(template) & set(codex_home.DROPPED_KEYS))
        print(f"configuration keys taken: {', '.join(sorted(config))}")
        print(f"configuration keys dropped: {', '.join(dropped) or 'none'}")
        self.scratch = tempfile.mkdtemp(prefix="compaction-eval-work-")
        try:
            self.home = codex_home.CodexHome(pointer)
            self.home.fill(config, args.auth)
            self.environment = self.build_environment(self.home.path)
            # The first start prepares the databases of the new home alone.
            self.close_server(self.launch(self.scratch, "warm-up"))
            print(f"app-server: {self.user_agent}")
            counts = self.run_all(wanted)
        finally:
            if self.home is not None:
                changed = False
                try:
                    changed = self.home.auth_changed()
                finally:
                    self.home.remove()
                if changed:
                    print(
                        "warning: codex refreshed the copied credentials; the file given "
                        "with --auth may be stale now",
                        file=sys.stderr,
                    )
            shutil.rmtree(self.scratch, ignore_errors=True)
        summary = ", ".join(f"{name} {count}" for name, count in sorted(counts.items()))
        print(f"runs of this call: {summary}")
        return 0 if set(counts) <= set(FINISHED) else 1


def parse_seeds(text):
    """`1-5,8` as a list of numbers."""
    seeds = []
    for part in text.split(","):
        first, _, last = part.partition("-")
        try:
            numbers = range(int(first), int(last or first) + 1)
        except ValueError as error:
            raise argparse.ArgumentTypeError(f"bad seeds: {part!r}") from error
        seeds += [number for number in numbers if number not in seeds]
    if not seeds or min(seeds) < 1:
        raise argparse.ArgumentTypeError("seeds start at 1")
    return seeds


def parse_scenarios(text):
    names = [name.strip().upper() for name in text.split(",") if name.strip()]
    unknown = [name for name in names if name not in scenarios.SCENARIOS]
    if unknown or not names:
        raise argparse.ArgumentTypeError(
            f"unknown scenarios {unknown}; known: {', '.join(scenarios.SCENARIOS)}"
        )
    return list(dict.fromkeys(names))


def parse_binary(text):
    path = shutil.which(text)
    if path is None:
        raise argparse.ArgumentTypeError(f"{text} is not an executable")
    return Path(path).resolve()


def parse_args(argv):
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--binary", type=parse_binary, required=True)
    parser.add_argument("--variant", choices=codex_home.VARIANTS, required=True)
    parser.add_argument("--scenarios", type=parse_scenarios, required=True)
    parser.add_argument("--seeds", type=parse_seeds, required=True, help="1-10")
    parser.add_argument("--model", required=True)
    parser.add_argument("--effort", required=True)
    parser.add_argument("--out", type=Path, required=True, help="series directory")
    parser.add_argument(
        "--config-template",
        type=Path,
        required=True,
        help="config.toml with the provider; host integrations are dropped",
    )
    parser.add_argument("--auth", type=Path, help="auth.json to copy for the series")
    parser.add_argument(
        "--limit",
        type=int,
        default=100_000,
        help="auto-compact limit; variant None only sizes its segments by it",
    )
    parser.add_argument("--jobs", type=int, default=6)
    parser.add_argument("--attempts", type=int, default=2, help="per run")
    parser.add_argument("--run-timeout", type=int, default=2400, help="seconds")
    parser.add_argument("--step-tokens", type=int, default=6000)
    parser.add_argument(
        "--live-steps",
        type=int,
        default=14,
        help="steps before the first compaction; more room is filled in advance",
    )
    parser.add_argument(
        "--base-tokens",
        type=int,
        default=25_000,
        help="instructions and tools of the model, for the same estimate",
    )
    parser.add_argument(
        "--sandbox",
        choices=("workspace-write", "danger-full-access"),
        default="workspace-write",
    )
    parser.add_argument("--keep-rollouts", action="store_true")
    parser.add_argument(
        "--inherit-home",
        action="store_true",
        help="keep HOME, for a provider whose credentials live there",
    )
    args = parser.parse_args(argv)
    if min(args.jobs, args.attempts, args.run_timeout, args.step_tokens) < 1:
        parser.error("--jobs, --attempts, --run-timeout and --step-tokens start at 1")
    if "M2" in args.scenarios and args.limit <= scenarios.LARGE_HISTORY_TOKENS:
        parser.error(f"M2 needs a --limit above {scenarios.LARGE_HISTORY_TOKENS}")
    return args


STOP_SIGNALS = (signal.SIGTERM, signal.SIGHUP, signal.SIGINT)


def stop_once(number, _frame):
    """The clean-up that follows must not be interrupted by a second signal."""
    for other in STOP_SIGNALS:
        signal.signal(other, signal.SIG_IGN)
    raise KeyboardInterrupt(signal.Signals(number).name)


def main(argv=None):
    os.umask(0o077)
    args = parse_args(argv)
    previous = {number: signal.signal(number, stop_once) for number in STOP_SIGNALS}
    series = Series(args)
    try:
        return series.main()
    except KeyboardInterrupt as error:
        print(f"stopped by {error}; the same command goes on", file=sys.stderr)
        return 130
    except (codex_home.ConfigError, OSError, RpcError, ServerGone) as error:
        print(series.redact(f"error: {error}"), file=sys.stderr)
        return 1
    finally:
        for number, handler in previous.items():
            signal.signal(number, handler)


if __name__ == "__main__":
    sys.exit(main())
