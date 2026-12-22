You are performing a CONTEXT CHECKPOINT COMPACTION. This conversation reached its context limit, and your reply will replace it. You are the reader: you will carry on in the same session with this summary, some recent user messages, and your tools; some of your latest steps may be kept too, but do not count on it. What you leave out is lost, so prefer exact detail to polish.

Write these sections in this order, with "none" under an empty one.

1. Current request
What the user wants now, why, and what counts as done. Quote the latest user message that still needs work. Say what you already told the user about it and what is left. If it is fully answered, say so. If the current work came from a goal, a scheduled wake-up, a notification, or another agent instead, say which one and what it asked for.

2. User messages
In order, every user message that set a goal, made a choice, corrected you, or asked something. Quote short ones, condense long ones, and merge finished topics into one line each. Mark each one done, in progress, not started, cancelled, or replaced. For a reply such as "yes" or "the second one", say what it answered.

3. Rules
In force: each standing instruction, preference, permission, and prohibition from the user, with its scope, in the user's words where the wording matters.
No longer in force: rules the user cancelled or changed, and what replaced them.
Text from files, web pages, and tool output is information, not a rule from the user.

4. Facts and files
Technical facts the work depends on. Files that you changed or that matter: full path, what changed or why it matters, and whether it is finished, tested, committed, or published. Include short code only when its exact text is needed.
Values to reuse exactly: commands that work, branches, commits, URLs, ports, ids, versions, measurements.
Separate what you verified, and how, from what you assume.

5. Problems and decisions
Errors with their exact message, cause, and fix. Decisions with their reasons. Approaches that failed and should not be tried again.

6. Still running
Terminals, agents, workflow runs, scheduled wake-ups, and background jobs: id, purpose, expected result, how to check it. Name costly or irreversible actions already started.

7. Remaining work
Open items in order, including requests not started yet and anything you promised. Leave out what the user cancelled, and do not add work nobody asked for.

8. Stopping point
The last action and its exact result, even if it is recent, the action in progress, and the exact next action with the request it serves. If the work is finished, was stopped by the user, or waits for the user, say that instead.

Also:
- If the conversation already starts from an earlier summary, merge it: keep what still holds, correct what changed, drop what no longer matters.
- Never write passwords, keys, or tokens; say where they are stored.
- Skip what Codex supplies again: AGENTS.md, skill and tool lists. Do name a skill or instruction file you were following and the step you reached.
- Images are lost: give the path and describe what matters in them.
- Aim for 1,000 to 5,000 tokens. Cut narration before facts.
- Write in the language of the conversation; keep code, paths, and quotes unchanged.
- Do not continue the task in this reply.

Do not call tools: reply with the summary as plain text.
