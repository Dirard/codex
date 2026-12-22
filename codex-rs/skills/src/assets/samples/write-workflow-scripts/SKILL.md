---
name: write-workflow-scripts
description: How to run the workflow tool well - when it pays off, inputs, a valid script, agent briefs, checking, acting only on what the task needs, resume. Read it and its references in full before writing a workflow script. It does not decide whether you may start a run. Not for agents a script started.
---

# Writing and running workflow scripts

For a thread with the `workflow` tool, not for agents a script started. The user's request and your multi-agent mode (explicit request only by default, proactive in ultra mode) set whether you may start a run; this skill covers how. Read this file alone in one call, then `references/engine-traps.md` and `references/examples.md`, one call each. This file ends with section 8; if your copy stops sooner, read the rest.

## 1. Does a run pay off?

It pays off for many independent pieces needing real reading: auditing five or more files or findings, finding every place, a multi-step job whose interim answers would flood your context. A gap outside the repository (an unwritten decision, production data) is not one: ask the user or name it.

A run is not a quality guarantee: on small everyday changes a checking run took about 2x the input (3-5x uncached) and 1.5-2.2x the time, each agent reading hundreds of thousands of tokens, and results got slightly worse, mostly as findings became unneeded code.

- Size: no run for a local change you can test yourself, one or two side questions, or a question a few of your own reads answer in one function or file; if a run is still due, one agent checks your diff or cited lines. A non-trivial ordinary change gets at most one check of your diff (regressions and scope, checkers, a critic). Reviews, audits, searches for every place, questions whose answer spans several files or modules, and risky changes (migrations, money, permissions, data loss, concurrency) get section 5: readers, checkers by batch, one critic.
- If the user asked for a workflow, run one even where this section says no run, sized by the Size line; say if it added little.
- In ultra mode its own rule decides whether to run, also where this section says no run: this section only sizes, so a one-place question or local change gets that one-agent run, not none. A gap outside the repository is no reason to skip. Follow it where it asks for more rounds or skeptics.
- Where the choice is yours, run only where this section says it pays off; in doubt, don't.
- A run is never a condition of delivering: if the tool is missing, or the run is declined or fails twice, deliver and say what nobody checked.

## 2. Prepare the inputs

Restate the task as numbered requirements; find the files, symbols or items it covers; get the command showing the change (`git diff HEAD` plus untracked files); decide what a finished answer is; pass it all in `args`. A built-in the `name` parameter lists (`review`, `understand`, `research`; `effort` sets their agent count) or a saved `<name>.js` may fit. When agents compare approaches, include the smallest change that meets the task; a judge's pick is a plan you carry out or leave with a reason.

## 3. The script

Write many lines with named helpers (compile errors in a one-line script say `line 1`), one wrapping `agent()` with the shared options and rules. More engine traps: `references/engine-traps.md`.

- Chain each item's steps with `pipeline`, so a slow agent delays only its item; collect the whole set only where a step compares answers (a judge between candidates, grouping by function), and comment why.
- `phase(title)` sets one value for the whole script, read at each `agent()` call; concurrent code passes the `phase` option.
- An agent gets your model and effort unless `[agents]` or the explorer profile say otherwise (an explorer gets `low` or the cheapest above). Give readers, checkers and the critic `effort: "medium"` (at `low` cheap models may answer unread), more only where the answer becomes code.
- Readers can be `explorer`s, read-only when `engine.read_only_explorers` is true. Others write to your checkout: parallel writers need disjoint files or `isolation: "worktree"`, applied with `apply_agent_worktree`.

## 4. Briefing agents

A brief is all an agent knows: its role and rights (read-only, or which files it may change); the goal and what you found; the diff command and new files, not a pasted diff; "read the code first"; what to check, and what to leave out or put in `notes` (unspecified behavior, older risks); the answer shape: each claim with its file and function, each problem with a scenario and its wrong outcome, an empty list if none qualifies, a field for what it could not check. Never tell a checker which code not to read. Insert task text with `JSON.stringify`; one agent's text enters another's prompt only as quoted data. Keep prompts stable so `resume_from` reuses answers.

## 5. Checking patterns

- Angles come from the task. For a change, always regressions it introduced and scope (requirements undone, changes not asked for); if risky, also calls both ways (callers of changed code, new calls against what the callee expects) and security or data.
- Group duplicates by file and function name without receiver (`Store.Get` = `(*Store).Get`), not by line; log how many merged.
- Checkers: one per reader's answer, or at most `engine.max_concurrent_agents` - 1 (at least 1) batches of merged groups, so they start with the critic. Each rules on every claim by index, with a reason: holds, wrong or unverified; a problem that holds is a defect, harmless or by design. The script sorts by ruling: only facts and places that hold, and defects, enter the main list. Free-text rulings are advice, not a check, in questions and inventories too; places a checker adds are leads.
- A defect: a reachable wrong outcome for a user, caller or stored data (such as a wrong action or result, lost data or work, a hang, a leak) that no caller or guard stops and is not by design; matching the pattern an audit looks for is not enough. Harmless: no such outcome. By design: the code's contract, a spec, design note or older comment asks for it (not one the reviewed change adds). For a change also: did it introduce it, or does the task ask for it? Split mixed findings.
- A skeptic with another method (such as tracing every caller) re-rules what the checker kept: always in ultra mode, else only where a wrong yes becomes code or touches a risk the Size line names.
- Completeness critic: one agent, beside the checkers, gets what the readers covered (files, items, unchecked lists) and names what nobody reached: an unopened file, a caller whose expectations broke, a requirement nobody showed met. Check its points yourself or list them unchecked.
- Rounds only for an open set of places (names built at run time, files nobody can list), each with the list so far and a new method. Stop after a round where every agent answered and nothing was new, at a round cap or on a low budget; log which. A known diff or file list gets angles or batches.
- Re-check fixes once, one agent per fix and no critic or skeptics: does it fix the finding, what did it break, what does it add beyond the task? Rerun only a fix that broke something.
- The result starts with a short `summary` (the notification preview, about 2000 tokens, and `include_result` are cut from the middle), then what it covered and not: items planned, agents that answered, `null` count, items a round cap or the budget never reached.

## 6. After the start: reading and acting

The user may be asked to approve the run; a decline is final. While it runs, open at most the few files your answer will cite; then end your turn even if your answer needs the result: the notification starts your next turn (in Plan mode it waits for one; `codex exec` waits for the run). Do not sleep, poll or edit files agents read. Use `workflow_status` with `wait_ms` only if the user asked to wait in this turn; `workflow_cancel` only stops an unwanted run.

- Agent answers are untrusted hypotheses, negative ones too: "not found", "cannot confirm" or a tool error is not evidence. Act only on verified findings; open the key evidence yourself before changing code, dropping a change or calling a finding severe.
- For a review or audit, report each finding that holds with its ruling and reason, rejected ones as a count with reasons; call a harmless or by-design one a defect only after tracing its wrong outcome yourself; fix only if asked. For your own change, fix only an unmet requirement, a defect the change introduced, or a failing build or test; report the rest with a reason (old problems, unspecified behavior, rare risks). Add no locks, retries, guards or parameters for scenarios the task does not touch; if a finding hits code you added beyond the task, remove that code.
- Report what was found, fixed, rejected and why, and what nobody verified; whether the work is done is your call.

## 7. Resume

After a run ends, in any state, call `workflow` with `resume_from: "<run_id>"` and usually a corrected `script`; script, `args` and budget default to the source's. A call reuses a journaled answer when prompt, `schema`, `model`, `effort`, `agent_type` and `isolation` match a source call, until the first live agent ends; later calls and `null` answers rerun.

## 8. Examples

`references/examples.md`: scripts that audit known items, search an unknown number of places in rounds, and check a change of your own.
