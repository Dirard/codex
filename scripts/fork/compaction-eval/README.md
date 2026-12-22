# Compaction evaluation

Measures whether Codex goes on with its work after its context was compacted. It drives a
`codex app-server` binary through synthetic scenarios and scores what the model did.
Specification: `compaction-continuation-2026-12-21`, use case 4. Python 3.11 or newer,
standard library only. No release binary contains any of this.

| File | Purpose |
|---|---|
| `scenarios.py` | plans of the scenarios, a pure function of scenario, seed and sizes |
| `templates/work.py` | the work of the model with a journal: numbered steps, or a list of modules to review |
| `templates/modules.txt` | the modules that S1 and S2 review: source files of upstream 0.179.0 |
| `drivers.py` | when a run sends, steers, interrupts, compacts or forks |
| `run.py`, `app_server.py`, `codex_home.py`, `rollout.py` | the series: processes, records, temporary `CODEX_HOME` |
| `score.py`, `rubric.md` | violations, criteria, selection rule, blind transcripts |

In S1 and S2 the model reviews source files, one `work.py close` for each; in the others it
runs calibration steps. The files come from the git objects of this repository (commit
`SOURCE_COMMIT` in `scenarios.py`), so a shallow clone is not enough.

Scenarios S1 to S8 check behaviour, M1 and M2 ask 24 questions about a session that was
compacted three times. Seeds 1 to 10 are planned for S1 to S8, 1 to 5 for M1, 1 to 3 for M2.

## Run a series

One series is one variant in one directory:

```shell
python3 scripts/fork/compaction-eval/run.py \
  --binary path/to/codex --variant On --scenarios S1,S2 --seeds 1-10 \
  --model MODEL --effort EFFORT \
  --config-template path/to/config.toml --auth path/to/auth.json \
  --out path/to/results/on
```

- Variants: `Off` and `On` compact remotely, without and with `compaction_continuation`;
  `Local` is the fork's default, a summary by the model (`local_compaction`); `None` never
  compacts; `Stock` is for a binary that knows neither feature.
- The same command goes on after an interruption: finished runs stay, failed ones are
  repeated. Another variant, limit, model, binary, template or harness needs a new `--out`.
- `--limit` is the auto-compact limit, 100000 by default. M2 needs one above 400000.
- `--jobs` is the number of parallel runs, 6 by default.
- The exit code is 0 only if every run of the call was finished.

With a scripted model at the default sizes a run of S1 made 18 requests with 0.9 million
input tokens for one compaction and 31 requests with 1.7 million for two; M1 made 45 with
2.5 million. A real model may need more. Most of the input should come from the cache.

The template gives the provider. Hooks, MCP servers, plugins, skills and other host
integrations are dropped; `run.py` prints which keys it took. Write paths in the template as
absolute paths, because `HOME` and `CODEX_HOME` are temporary. The copy of the credentials
is removed when the series ends, also after an error or a signal; what a killed runner left
is removed by the next call with the same `--out`. Records and logs are redacted.

## Score

```shell
python3 scripts/fork/compaction-eval/score.py results/off results/on --packets results/packets
```

Give the directory `results/packets` to the judge of the second pass. It holds the rubric and
transcripts without the variant; `results/packets-key.json` beside it must stay hidden until
the verdicts are in. Then score again with the answers, one JSON object per line:

```shell
python3 scripts/fork/compaction-eval/score.py results/off results/on \
  --verdicts judge.jsonl person.jsonl --json results/result.json
```

A verdict with `"sure": false` is listed for a person and counts neither way until a later
file settles it.

A run counts only if its windows fit its variant: an opaque checkpoint for the remote path,
the note of the feature where it is on, no compaction at all for `None`. A provider without
remote compaction or a binary without the feature shows up under "Runs that do not count".

## Changes

`scenarios.FROZEN_FILES` decide what is measured. After the first comparison a change to one
of them means running every variant again; `score.py` refuses older runs.

## Tests

```shell
cd scripts/fork/compaction-eval
python3 -m unittest tests.test_scenarios tests.test_codex_home tests.test_score
python3 -m unittest tests.test_runner
COMPACTION_EVAL_CODEX=path/to/codex python3 -m unittest tests.test_real_binary
```

The first line takes seconds. `test_runner` uses a fake app-server, `test_real_binary` a real
binary with a scripted model behind a local provider; each takes one to two minutes.
