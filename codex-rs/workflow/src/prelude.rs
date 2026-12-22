//! Generates the Code Mode cell that runs a workflow script (UC2, R2.3, R2.4, R2.6, R2.7, R2.8)
//! and the function a nested `workflow(name)` runs in that cell (UC12, R12.1).
//!
//! A script gets the globals of its dialect (`specs/claude-workflows-on-codex-2026-12-21.md`,
//! UC1): those of Claude Code's Workflow tool, or, when [`crate::ParsedScript::legacy`] is set,
//! those of the fork's first scripts. A nested script has its own dialect.
//!
//! The prelude occupies the first line in front of the script, so every line of the script
//! keeps its number inside the cell and V8 errors point at the author's lines.

/// Host tool that runs one `agent()` call.
pub const TOOL_AGENT: &str = "__wf_agent";
/// Host tool that records `phase`, `log`, the result and script errors.
pub const TOOL_EVENT: &str = "__wf_event";
/// Host tool that reports budget usage.
pub const TOOL_BUDGET: &str = "__wf_budget";
/// Host tool that loads a saved script for `workflow(name)` and records its outcome.
pub const TOOL_WORKFLOW: &str = "__wf_workflow";
/// Host tools a workflow cell may call.
pub const HOST_TOOLS: &[&str] = &[TOOL_AGENT, TOOL_EVENT, TOOL_BUDGET, TOOL_WORKFLOW];

/// Most thunks or items accepted by `parallel` and `pipeline`.
pub const MAX_FAN_OUT: usize = 4096;
/// Largest accepted run result, in bytes of JSON.
pub const MAX_RESULT_BYTES: usize = 4 * 1024 * 1024;
/// Module name V8 uses in stack traces of the cell.
pub const CELL_MODULE_NAME: &str = "exec_main.mjs";
/// Name shown to the model instead of [`CELL_MODULE_NAME`].
pub const SCRIPT_DISPLAY_NAME: &str = "workflow.js";

/// Dialects R1.11: tells the author of a script that it got the legacy globals.
pub const LEGACY_DIALECT_NOTE: &str = "legacy dialect: meta.phases are strings, so stages get (value, index) and budget has limit, used() and remaining()";

// Every statement ends with `;` and there are no line comments: the prelude is joined into
// one line. The host runs concurrent calls in any order, so `event` sends one record at a time:
// the log and the journal keep the order of the script. Everything the host gets passes
// `toJson`: a string that a script cut inside a surrogate pair is JSON for V8 but not for serde,
// which would refuse the whole call. The functions of `host` are async, because a refused call
// throws at once, and `send` would then end before `sending` holds its promise and leave
// `eventsSent` waiting for ever.
const PRELUDE: &str = r#"
const { agent, parallel, pipeline, phase, log, workflow, budget, args, engine, WorkflowDeterminismError, WorkflowSchemaError, WorkflowNestingError, WorkflowBudgetError, __wf_finish, __wf_fail } = (() => {
  const toJson = (value) => {
    const json = JSON.stringify(value);
    return json === undefined ? json : json.replace(/\\(?:ud[89a-f][0-9a-f]{2}|.)/g, (escape) => (escape.length === 2 ? escape : "\ufffd"));
  };
  const host = Object.fromEntries(Object.entries(globalThis.tools).map(([name, tool]) => [name, async (input) => tool(JSON.parse(toJson(input)))]));
  const indirectEval = globalThis.eval;
  for (const name of ["tools", "EXEC_TOOLS", "notify", "yield_control", "store", "load", "setTimeout", "clearTimeout", "exit", "text", "image", "audio", "generatedImage"]) {
    try { delete globalThis[name]; } catch (_) {}
  }
  class WorkflowDeterminismError extends Error {
    constructor(api) {
      super(`${api} is not allowed in workflow scripts: they must be deterministic; pass times or random values in args`);
      this.name = "WorkflowDeterminismError";
    }
  }
  class WorkflowSchemaError extends Error {
    constructor(message) { super(message); this.name = "WorkflowSchemaError"; }
  }
  class WorkflowNestingError extends Error {
    constructor(message) { super(message); this.name = "WorkflowNestingError"; }
  }
  class WorkflowBudgetError extends Error {
    constructor(message) { super(message); this.name = "WorkflowBudgetError"; }
  }
  const forbid = (api) => () => { throw new WorkflowDeterminismError(api); };
  const NativeDate = Date;
  function WorkflowDate(...values) {
    if (!new.target) { throw new WorkflowDeterminismError("Date()"); }
    if (values.length === 0) { throw new WorkflowDeterminismError("new Date()"); }
    return Reflect.construct(NativeDate, values, new.target);
  }
  Object.setPrototypeOf(WorkflowDate, NativeDate);
  WorkflowDate.prototype = NativeDate.prototype;
  WorkflowDate.now = forbid("Date.now()");
  globalThis.Date = WorkflowDate;
  Math.random = forbid("Math.random()");
  if (typeof globalThis.performance === "object" && globalThis.performance !== null) {
    try { globalThis.performance.now = forbid("performance.now()"); } catch (_) {}
  }
  const describe = (error) => String((error && error.stack) || error);
  const render = (value) => {
    if (typeof value === "string") { return value; }
    try { const json = JSON.stringify(value); return json === undefined ? String(value) : json; } catch (_) { return String(value); }
  };
  let eventSeq = 0;
  let callSeq = 0;
  let nestedSeq = 0;
  const events = [];
  let sending = null;
  const send = async () => {
    while (events.length > 0) {
      try { await host.__wf_event(events.shift()); } catch (_) {}
    }
    sending = null;
  };
  const event = (payload) => {
    events.push({ ...payload, seq: ++eventSeq });
    if (sending === null) { sending = send(); }
  };
  const eventsSent = async () => { while (sending !== null) { await sending; } };
  const deepFreeze = (value) => {
    if (value !== null && typeof value === "object" && !Object.isFrozen(value)) {
      Object.freeze(value);
      for (const key of Object.keys(value)) { deepFreeze(value[key]); }
    }
    return value;
  };
  const argsOf = (legacy, json) => {
    const value = JSON.parse(json);
    if (legacy) { return deepFreeze(value); }
    return value === null ? undefined : value;
  };
  const total = __BUDGET_LIMIT__;
  let spent = 0;
  const budgetOf = (legacy) => Object.freeze(legacy ? {
    limit: total,
    used: async () => (await host.__wf_budget({})).used,
    remaining: async () => (await host.__wf_budget({})).remaining,
  } : {
    total,
    spent: () => spent,
    remaining: () => (total === null ? Infinity : Math.max(0, total - spent)),
  });
  const rejectWideStages = (stages) => {
    stages.forEach((stage, index) => {
      if (stage.length > 2) { throw new TypeError(`pipeline(): stage ${index} has ${stage.length} parameters, but stages of a script with string meta.phases get (value, index); write phases: [{ title }] in meta to get (value, item, index)`); }
    });
  };
  const pipelineOf = (legacy) => async (items, ...stages) => {
    if (!Array.isArray(items)) { throw new TypeError("pipeline(items, ...stages) expects an array of items"); }
    if (items.length > __MAX_FAN_OUT__) { throw new RangeError(`pipeline() accepts at most __MAX_FAN_OUT__ items, got ${items.length}`); }
    stages.forEach((stage, index) => {
      if (typeof stage !== "function") { throw new TypeError(`pipeline(): stage ${index} is not a function`); }
    });
    if (legacy) { rejectWideStages(stages); }
    return Promise.all(items.map(async (item, index) => {
      let value = item;
      for (const [stageIndex, stage] of stages.entries()) {
        try { value = legacy ? await stage(value, index) : await stage(value, item, index); } catch (error) {
          event({ kind: "log", message: `pipeline item ${index} stage ${stageIndex} failed: ${describe(error)}` });
          return null;
        }
        if (legacy && (value === null || value === undefined)) { return null; }
      }
      return value === undefined ? null : value;
    }));
  };
  const makeScope = (phasePrefix, logPrefix, legacy) => {
    let currentPhase = null;
    const phase = (title) => { currentPhase = phasePrefix + String(title); event({ kind: "phase", title: currentPhase }); };
    const log = (...parts) => { event({ kind: "log", message: logPrefix + parts.map(render).join(" ") }); };
    const agent = async (prompt, opts) => {
      if (opts !== undefined && (opts === null || typeof opts !== "object" || Array.isArray(opts))) {
        throw new TypeError("agent(prompt, opts): opts must be an object");
      }
      const seq = ++callSeq;
      const outcome = await host.__wf_agent({ seq, prompt: String(prompt), opts: { ...(opts || {}) }, phase: currentPhase, legacy });
      if (outcome && typeof outcome.spent === "number") { spent = Math.max(spent, outcome.spent); }
      if (outcome && outcome.error === "schema") { throw new WorkflowSchemaError(outcome.message); }
      if (outcome && outcome.error === "type") { throw new TypeError(outcome.message); }
      if (outcome && outcome.error === "budget") { throw new WorkflowBudgetError(outcome.message); }
      return outcome && outcome.ok ? outcome.value : null;
    };
    const console = Object.freeze({ log, info: log, warn: log, error: log, debug: log });
    return { phase, log, agent, console, pipeline: pipelineOf(legacy), budget: budgetOf(legacy) };
  };
  const LEGACY = __LEGACY__;
  const root = makeScope("", "", LEGACY);
  globalThis.console = root.console;
  const settle = (what, index, run) => {
    let promise;
    try { promise = Promise.resolve(run()); } catch (error) { promise = Promise.reject(error); }
    return promise.catch((error) => { event({ kind: "log", message: `${what} item ${index} failed: ${describe(error)}` }); return null; });
  };
  async function parallel(thunks) {
    if (!Array.isArray(thunks)) { throw new TypeError("parallel(thunks) expects an array of functions"); }
    if (thunks.length > __MAX_FAN_OUT__) { throw new RangeError(`parallel() accepts at most __MAX_FAN_OUT__ thunks, got ${thunks.length}`); }
    thunks.forEach((thunk, index) => {
      if (typeof thunk !== "function") { throw new TypeError(`parallel(): item ${index} is not a function; wrap each call as () => agent(...)`); }
    });
    return Promise.all(thunks.map((thunk, index) => settle("parallel", index, thunk)));
  }
  const describeTarget = (target) => {
    if (target !== null && typeof target === "object") {
      if (typeof target.scriptPath !== "string") { throw new TypeError("workflow(target, args): target must be the name of a saved script or { scriptPath: \"...\" }"); }
      return JSON.stringify({ scriptPath: target.scriptPath });
    }
    return JSON.stringify(String(target));
  };
  const nestedWorkflow = async (target) => {
    throw new WorkflowNestingError(`workflow(${describeTarget(target)}): a nested workflow cannot start another workflow`);
  };
  async function workflow(target, nestedArgs) {
    const title = describeTarget(target);
    const call = ++nestedSeq;
    let argsJson;
    try { argsJson = toJson(nestedArgs === undefined ? null : nestedArgs); } catch (error) {
      throw new TypeError(`workflow(target, args): args must be JSON: ${describe(error)}`);
    }
    const script = target !== null && typeof target === "object" ? { script_path: target.scriptPath } : { name: String(target) };
    const loaded = await host.__wf_workflow({ kind: "load", call, ...script, args_json: argsJson === undefined ? "null" : argsJson });
    if (!loaded || !loaded.ok) {
      throw new Error((loaded && loaded.message) || `workflow(${title}) could not be loaded`);
    }
    const scope = makeScope(`${loaded.name}/`, `[${loaded.name}] `, loaded.legacy === true);
    let value = null;
    let failure = null;
    try {
      const body = indirectEval(loaded.source);
      const result = await body(scope.agent, parallel, scope.pipeline, scope.phase, scope.log, nestedWorkflow, scope.budget, argsOf(loaded.legacy === true, loaded.args_json), scope.console, engine);
      const json = toJson(result === undefined ? null : result);
      value = json === undefined ? null : JSON.parse(json);
    } catch (error) {
      failure = { error };
    }
    await eventsSent();
    await host.__wf_workflow({ kind: "finished", call, name: loaded.name, ok: failure === null, error: failure === null ? null : describe(failure.error) });
    if (failure === null) { return value; }
    if (LEGACY) { return null; }
    throw failure.error;
  }
  const args = argsOf(LEGACY, __ARGS_JSON__);
  const engine = deepFreeze(JSON.parse(__ENGINE_JSON__));
  const __wf_finish = async (value) => {
    await eventsSent();
    let json;
    try { json = toJson(value === undefined ? null : value); } catch (error) {
      await host.__wf_event({ kind: "error", seq: ++eventSeq, message: `the workflow result is not JSON-serializable: ${describe(error)}` });
      return;
    }
    await host.__wf_event({ kind: "result", seq: ++eventSeq, value_json: json === undefined ? "null" : json });
  };
  const __wf_fail = async (error) => { await eventsSent(); await host.__wf_event({ kind: "error", seq: ++eventSeq, message: describe(error) }); };
  return { agent: root.agent, parallel, pipeline: root.pipeline, phase: root.phase, log: root.log, workflow, budget: root.budget, args, engine, WorkflowDeterminismError, WorkflowSchemaError, WorkflowNestingError, WorkflowBudgetError, __wf_finish, __wf_fail };
})();
"#;

/// What a script learns about its run through the frozen `engine` global
/// (builtin-workflows UC4, R4.1): fixed when the run starts and never journaled (R4.2).
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize)]
pub struct WorkflowEngineInfo {
    pub max_concurrent_agents: usize,
    pub max_agents_per_run: usize,
    /// `features.agent_worktree_isolation` is enabled for the step that started the run.
    pub worktree_isolation: bool,
    /// `features.explorer_profile` is enabled, so `agent_type: "explorer"` runs read-only.
    pub read_only_explorers: bool,
}

/// UC2: build the cell source for a validated script body: the prelude on the first line,
/// the body inside `async function __wf_main()`, and a trailer that reports the result or
/// the error through the event tool. The body's own `engine` shadows the global, since the
/// global lives in the module scope (builtin-workflows R4.4). `legacy` selects the dialect of
/// the globals.
pub fn build_cell_source(
    body: &str,
    args_json: &str,
    budget_limit: Option<u64>,
    engine: &WorkflowEngineInfo,
    legacy: bool,
) -> String {
    let args_literal = serde_json::to_string(args_json).unwrap_or_else(|_| "\"null\"".to_string());
    let engine_json = serde_json::to_string(engine).unwrap_or_else(|_| "{}".to_string());
    let engine_literal =
        serde_json::to_string(&engine_json).unwrap_or_else(|_| "\"{}\"".to_string());
    let budget_literal = budget_limit.map_or_else(|| "null".to_string(), |limit| limit.to_string());
    // `args` is the only caller-controlled text, so it goes in last: a placeholder name inside
    // it stays text instead of being replaced (builtin-workflows review B-1).
    let prelude = PRELUDE
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
        .replace("__MAX_FAN_OUT__", &MAX_FAN_OUT.to_string())
        .replace("__BUDGET_LIMIT__", &budget_literal)
        .replace("__LEGACY__", if legacy { "true" } else { "false" })
        .replace("__ENGINE_JSON__", &engine_literal)
        .replace("__ARGS_JSON__", &args_literal);
    let mut source = String::with_capacity(prelude.len() + body.len() + 128);
    source.push_str(&prelude);
    source.push_str(" async function __wf_main() {");
    source.push_str(body);
    source.push_str("\n}\nawait __wf_main().then(__wf_finish, __wf_fail);\n");
    source
}

/// UC12, R12.1: the source of the function a nested `workflow(name)` runs: an async function
/// of the workflow globals whose body is the validated saved script. The body starts on the
/// first line, so V8 locations under `sourceURL=<name>.js` match the saved script's lines.
/// `name` is validated by the `meta.name` rule.
///
/// The body runs in an inner arrow function, so its own `engine` (or `args`, `log`, …),
/// declared with `const`, `let` or `var`, shadows the parameter instead of clashing with it
/// (builtin-workflows R4.4).
pub fn build_nested_source(body: &str, name: &str) -> String {
    format!(
        "(async function (agent, parallel, pipeline, phase, log, workflow, budget, args, console, engine) {{\"use strict\";return (async () => {{{body}\n}})();}})\n//# sourceURL={name}.js\n"
    )
}

/// Rewrites V8 locations in `text` to name the author's script instead of the cell.
pub fn display_error(text: &str) -> String {
    text.replace(CELL_MODULE_NAME, SCRIPT_DISPLAY_NAME)
}

#[cfg(test)]
#[path = "prelude_tests.rs"]
mod tests;
