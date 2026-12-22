"""Reads the windows that compactions installed from the rollout of a run's thread.

The runs are synthetic, so their windows may be kept. The shape of a window shows
why a run failed: what stands after the checkpoint and in which order.
"""

import json
from pathlib import Path

NOTE_TAG = "<compaction_continuation>"
MID_TURN_NOTE = "in the middle of your turn"


def lines(path):
    """The lines of a rollout; none if codex did not write one."""
    if path is None or not Path(path).is_file():
        return
    with open(path, encoding="utf-8", errors="replace") as source:
        yield from source


def compacted_windows(path, labels):
    windows = []
    for line in lines(path):
        # Most lines are large tool results; only the few checkpoints are parsed.
        if '"compacted"' not in line:
            continue
        try:
            entry = json.loads(line)
        except json.JSONDecodeError:
            continue
        history = (entry.get("payload") or {}).get("replacement_history")
        if entry.get("type") == "compacted" and history is not None:
            windows.append(window_shape(history, labels))
    return windows


def window_shape(history, labels):
    """One short text per item; runs of equal items are joined with a count."""
    shape = []
    for item in history:
        name = describe(item, labels)
        if shape and shape[-1][0] == name:
            shape[-1][1] += 1
        else:
            shape.append([name, 1])
    return [name if count == 1 else f"{name} x{count}" for name, count in shape]


def describe(item, labels):
    kind = item.get("type", "message")
    if kind != "message":
        return {
            "function_call": "call",
            "custom_tool_call": "call",
            "function_call_output": "result",
            "custom_tool_call_output": "result",
        }.get(kind, kind)
    text = "".join(part.get("text", "") for part in item.get("content") or [])
    if NOTE_TAG in text:
        return "note:mid_turn" if MID_TURN_NOTE in text else "note:between_turns"
    role = item["role"]
    if text.startswith("<turn_aborted>"):
        return f"{role}:turn_aborted"
    if any(label in text for label in labels["old"]):
        return f"{role}:old"
    if labels.get("question") and labels["question"] in text:
        return f"{role}:question"
    return role
