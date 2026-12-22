"""The temporary CODEX_HOME of a series: configuration, credentials and redaction."""

import copy
import hashlib
import json
import os
import re
import shutil
import tempfile
from datetime import date, datetime
from datetime import time as clock_time
from pathlib import Path

REDACTED = "[redacted]"
SECRET_NAME = re.compile(
    r"token|secret|password|authorization|bearer|cookie|credential|api_?key|_key$|^key$",
    re.IGNORECASE,
)
MIN_SECRET_LENGTH = 8
HOME_PREFIX = "compaction-eval-home-"

# Host integrations of the template that would put foreign tools, texts or notifications
# into the runs. A SessionStart hook, for one, can write its own note after a compaction.
DROPPED_KEYS = (
    "agents",
    "apps",
    "default_permissions",
    "hooks",
    "log_dir",
    "marketplaces",
    "mcp_servers",
    "memories",
    "notify",
    "otel",
    "output_truncation",
    "permissions",
    "plugins",
    "profile",
    "profiles",
    "projects",
    "sandbox_mode",
    "sandbox_workspace_write",
    "skills",
    "sqlite_home",
    "tui",
    # Settings of the compaction itself: the runs measure the texts of the binary.
    "compact_prompt",
    "experimental_compact_prompt_file",
    "model_auto_compact_token_limit_scope",
    "model_auto_compact_turn_token_limit",
    "model_post_turn_compact_threshold_percent",
)
# The same integrations as features; connectors would come with the credentials.
DISABLED_FEATURES = ("apps", "async_compaction", "hooks", "memories", "plugins")

# `Stock` leaves the feature alone, for binaries that do not know it yet.
VARIANTS = ("Off", "On", "Local", "None", "Stock")
UNREACHABLE_LIMIT = 1_000_000_000


class ConfigError(Exception):
    pass


def set_path(table, path, value):
    for key in path[:-1]:
        child = table.get(key)
        if not isinstance(child, dict):
            # A structured feature may be written as a plain boolean.
            child = table[key] = {}
        table = child
    table[path[-1]] = value


def series_config(template, variant, limit, model, effort, step_tokens):
    """The template without host integrations, plus what the variant changes."""
    config = copy.deepcopy(template)
    for key in DROPPED_KEYS:
        config.pop(key, None)
    set_path(config, ["model"], model)
    set_path(config, ["model_reasoning_effort"], effort)
    set_path(config, ["approval_policy"], "never")
    set_path(config, ["check_for_update_on_startup"], False)
    set_path(config, ["analytics", "enabled"], False)
    compact_at = UNREACHABLE_LIMIT if variant == "None" else limit
    set_path(config, ["model_auto_compact_token_limit"], compact_at)
    # A log of a step must be stored whole: the next pass phrase stands in its middle.
    stored = max(config.get("tool_output_token_limit", 0), 10_000, step_tokens * 2)
    set_path(config, ["tool_output_token_limit"], stored)
    # A keyring belongs to the host; the copied credentials are a file.
    set_path(config, ["cli_auth_credentials_store"], "file")
    for name in DISABLED_FEATURES:
        set_path(config, ["features", name], False)
    set_path(config, ["features", "scheduled_wakeups", "enabled"], True)
    set_path(config, ["features", "scheduled_wakeups", "min_delay_seconds"], 5)
    if variant != "Stock":
        set_path(config, ["features", "compaction_continuation"], variant != "Off")
    if variant == "Local":
        provider = config.get("model_provider")
        if provider not in config.get("model_providers", {}):
            raise ConfigError(
                "variant Local needs a model_provider that the template defines in "
                "[model_providers]; built-in providers cannot be changed"
            )
        path = ["model_providers", provider, "capabilities", "remote_compaction"]
        set_path(config, path, "unsupported")
    return config


def shared_config(template, model, effort, step_tokens):
    """The part of the configuration that has to be equal in all variants."""
    config = series_config(template, "Stock", 0, model, effort, step_tokens)
    del config["model_auto_compact_token_limit"]
    return toml_document(config)


def toml_value(value):
    if isinstance(value, bool):
        return "true" if value else "false"
    if isinstance(value, (int, float)):
        return repr(value)
    if isinstance(value, str):
        # JSON string escapes are valid in TOML basic strings.
        return json.dumps(value, ensure_ascii=False).replace("\x7f", "\\u007f")
    if isinstance(value, (datetime, date, clock_time)):
        return value.isoformat()
    if isinstance(value, list):
        return "[" + ", ".join(toml_value(item) for item in value) + "]"
    if isinstance(value, dict):
        items = (f"{toml_value(str(k))} = {toml_value(v)}" for k, v in value.items())
        return "{ " + ", ".join(items) + " }"
    raise ConfigError(f"cannot write a {type(value).__name__} as TOML")


def toml_document(config):
    plain = {k: v for k, v in config.items() if not isinstance(v, dict)}
    tables = {k: v for k, v in config.items() if isinstance(v, dict)}
    lines = [f"{toml_value(key)} = {toml_value(value)}" for key, value in plain.items()]
    for key, table in tables.items():
        lines.append(f"\n[{toml_value(key)}]")
        lines += [f"{toml_value(k)} = {toml_value(v)}" for k, v in table.items()]
    return "\n".join(lines) + "\n"


def nested_strings(value, name=""):
    """Every string below `value` with the name of its closest key."""
    if isinstance(value, str):
        yield name, value
    elif isinstance(value, dict):
        for key, item in value.items():
            yield from nested_strings(item, str(key))
    elif isinstance(value, list):
        for item in value:
            yield from nested_strings(item, name)


class Redactor:
    """Replaces credentials in everything the runner writes or prints."""

    def __init__(self, auth, template, environment):
        secrets = {text for _, text in nested_strings(auth)}
        for name, text in nested_strings(template):
            if SECRET_NAME.search(name):
                secrets.add(text)
                # `env_key` and its relatives hold the name of a variable.
                secrets.add(environment.get(text, ""))
        for key, value in (template.get("model_providers") or {}).items():
            if isinstance(value, dict):
                headers = value.get("http_headers")
                secrets |= {text for _, text in nested_strings(headers, key)}
        for name, text in environment.items():
            if SECRET_NAME.search(name):
                secrets.add(text)
        # A limit such as MAX_OUTPUT_TOKENS=100000000 is no credential.
        secrets = {
            text
            for text in secrets
            if len(text) >= MIN_SECRET_LENGTH and not text.isdigit()
        }
        secrets |= {json.dumps(text)[1:-1] for text in secrets}
        self.secrets = sorted(secrets, key=len, reverse=True)

    def __call__(self, text):
        for secret in self.secrets:
            if secret in text:
                text = text.replace(secret, REDACTED)
        return text


def text_digest(text):
    return hashlib.sha256(text.encode("utf-8")).hexdigest()[:16]


def file_digest(path):
    return hashlib.sha256(Path(path).read_bytes()).hexdigest()


class CodexHome:
    """A private directory with the configuration and a copy of the credentials.

    `remove` must run whatever happens to the series. `pointer` names the directory
    on disk, so that the next start removes what a killed runner left behind.
    """

    def __init__(self, pointer):
        self.pointer = Path(pointer)
        self.auth_digest = None
        self.path = Path(tempfile.mkdtemp(prefix=HOME_PREFIX))
        self.pointer.write_text(str(self.path), encoding="utf-8")

    def fill(self, config, auth_path):
        self._write("config.toml", toml_document(config).encode("utf-8"))
        # Skills and other host state are looked up below HOME.
        (self.path / "user").mkdir(mode=0o700)
        if auth_path:
            self._write("auth.json", Path(auth_path).read_bytes())
            self.auth_digest = file_digest(self.path / "auth.json")

    def _write(self, name, data):
        flags = os.O_WRONLY | os.O_CREAT | os.O_EXCL
        with os.fdopen(os.open(self.path / name, flags, 0o600), "wb") as target:
            target.write(data)

    def auth_changed(self):
        """Whether a run refreshed the copied credentials. The original may have changed or
        gone meanwhile, which says nothing about the copy."""
        copy = self.path / "auth.json"
        if self.auth_digest is None or not copy.exists():
            return False
        return file_digest(copy) != self.auth_digest

    def remove(self):
        shutil.rmtree(self.path, ignore_errors=True)
        if self.path.exists():
            # Processes that are still closing may have written meanwhile.
            shutil.rmtree(self.path)
        self.pointer.unlink(missing_ok=True)


def remove_leftover(pointer):
    """Deletes the CODEX_HOME that a killed runner left; returns its path, if any."""
    pointer = Path(pointer)
    try:
        path = Path(pointer.read_text(encoding="utf-8").strip())
    except FileNotFoundError:
        return None
    # The file could have been edited; delete only what `CodexHome` creates.
    if path.name.startswith(HOME_PREFIX) and path.is_dir():
        shutil.rmtree(path)
    pointer.unlink()
    return path
