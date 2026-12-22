//! Fork: `codex exec workflow <SCRIPT>` runs a workflow script without a turn of the root
//! model (`specs/claude-workflows-on-codex-2026-12-21.md`, UC4).
//!
//! stdout gets the JSON the script returned and nothing else, and only of a completed run;
//! progress goes to stderr. It is read from the run's journal, which has every record, while
//! run snapshots are throttled and keep only the last log lines. The exit code follows the
//! status of the run (R4.7).

use std::fmt;
use std::future::Future;
use std::path::Path;
use std::path::PathBuf;
use std::time::Duration;

use anyhow::Context;
use codex_app_server_client::AppServerClient;
use codex_app_server_client::AppServerEvent;
use codex_app_server_protocol::ClientRequest;
use codex_app_server_protocol::CyberAccessProgram;
use codex_app_server_protocol::ServerNotification;
use codex_app_server_protocol::ThreadWorkflowCancelParams;
use codex_app_server_protocol::ThreadWorkflowCancelResponse;
use codex_app_server_protocol::ThreadWorkflowReadParams;
use codex_app_server_protocol::ThreadWorkflowReadResponse;
use codex_app_server_protocol::WorkflowRun;
use codex_app_server_protocol::WorkflowRunStatus;
use codex_core::HostWorkflowRequest;
use codex_core::HostWorkflowRun;
use codex_core::config::Config;
use codex_exec_server::BoundOutput;
use codex_protocol::ThreadId;
use codex_workflow::JournalEvent;
use codex_workflow::JournalTail;
use codex_workflow::RESULT_FILE;
use codex_workflow::RunTracker;
use codex_workflow::read_text_file;
use tokio::sync::mpsc::UnboundedReceiver;
use tokio::sync::oneshot;
use tokio::sync::watch;
use tokio::time::Instant;
use tracing::warn;

use crate::RequestIdSequencer;
use crate::cli::Cli;
use crate::cli::Command;
use crate::fork_startup_warnings::repeats_startup_warning;
use crate::handle_server_request;

/// How often new journal records reach stderr.
const JOURNAL_POLL: Duration = Duration::from_millis(250);
/// How long the end of the run may take to reach the journal after its terminal snapshot,
/// which is published first.
const JOURNAL_END_LIMIT: Duration = Duration::from_secs(5);
/// How long the result file may take to appear: the run writes it right after `run_finished`.
const RESULT_FILE_LIMIT: Duration = Duration::from_millis(500);
/// Signals this soon after the first one repeat it: `timeout` without `--foreground` sends
/// SIGTERM twice in a row.
const REPEATED_SIGNAL: Duration = Duration::from_secs(2);
/// R4.8: the command ends within 30 seconds of the first signal, which the limits below share.
/// Without a signal nothing but the reader of the output holds the command.
/// The run is cancelled within this time and
const CANCEL_LIMIT: Duration = Duration::from_secs(10);
/// the embedded app-server shuts down within this;
const SHUTDOWN_LIMIT: Duration = Duration::from_secs(15);
/// reading the run, finding the branches of its agents, writing the result and writing the
/// summary take at most this each.
const OUTPUT_LIMIT: Duration = Duration::from_secs(1);

const EXIT_FAILED: i32 = 1;
const EXIT_SIGNAL: i32 = 130;

#[derive(Debug, clap::Args)]
#[command(
    override_usage = "codex exec [OPTIONS] workflow <SCRIPT> [--args JSON|@FILE] [--budget-tokens N]\n       codex exec [OPTIONS] workflow --resume <RUN_ID> [SCRIPT] [--args JSON|@FILE] [--budget-tokens N]"
)]
pub struct WorkflowArgs {
    /// Workflow script to run. With --resume, replaces the script of that run.
    #[arg(
        value_name = "SCRIPT",
        value_hint = clap::ValueHint::FilePath,
        required_unless_present = "resume"
    )]
    script: Option<PathBuf>,

    /// The `args` of the script: JSON text, or @FILE to read it from a file.
    #[arg(long, value_name = "JSON|@FILE", allow_hyphen_values = true)]
    args: Option<String>,

    /// Start no more agents once the run spent N tokens (non-cached input plus output).
    #[arg(long, value_name = "N", value_parser = clap::value_parser!(u64).range(1..))]
    budget_tokens: Option<u64>,

    /// Continue a stopped or finished run in a new one. Its script, args and budget apply
    /// unless given, and its answers are reused until the first agent of the new run ends.
    #[arg(long, value_name = "RUN_ID")]
    resume: Option<String>,

    #[arg(skip)]
    prepared: Option<Prepared>,
}

/// What [`fork_prepare`] claimed and read.
struct Prepared {
    request: HostWorkflowRequest,
    output: Option<BoundOutput>,
}

impl fmt::Debug for Prepared {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("Prepared")
    }
}

/// In the help of this command the global flags of exec that it refuses are hidden, and `-o`
/// says what it writes.
pub(crate) fn adapt_global_flags(mut command: clap::Command) -> clap::Command {
    for flag in [
        "json",
        "output_schema",
        "ephemeral",
        "worktree",
        "cloud",
        "cloud_env",
        "exec_remote",
        "exec_remote_auth_token_env",
        "cyber_access_program",
    ] {
        command = command.mut_arg(flag, |arg| arg.hide(true));
    }
    command.mut_arg("last_message_file", |arg| {
        arg.help("File for the JSON result; emptied at once and written only by a completed run")
    })
}

/// Hook at the start of `run_main` (R4.1, R4.5): takes over the files of `codex exec
/// workflow`. The output file is emptied before anything else can fail, so that the result of
/// an earlier run never passes for a new one; relative paths are relative to the current
/// folder, not to `--cd`.
pub(crate) fn fork_prepare(cli: &mut Cli) -> anyhow::Result<()> {
    if !matches!(cli.command, Some(Command::Workflow(_))) {
        return Ok(());
    }
    let output_path = cli.last_message_file.take();
    let refused = refused_flags(cli);
    let Some(Command::Workflow(args)) = &mut cli.command else {
        return Ok(());
    };
    let args_file = args
        .args
        .as_deref()
        .and_then(|args| args.strip_prefix('@'))
        .map(PathBuf::from);
    let output = output_path
        .map(|path| claim_output(&path, [args.script.as_deref(), args_file.as_deref()]))
        .transpose()?;
    anyhow::ensure!(
        refused.is_empty(),
        "`codex exec workflow` does not support {}",
        refused.join(", ")
    );
    let script = args
        .script
        .as_deref()
        .map(|path| read_text_file(path, codex_workflow::MAX_SCRIPT_BYTES))
        .transpose()
        .map_err(anyhow::Error::msg)?;
    let args_json = match args_file {
        Some(path) => Some(
            read_text_file(&path, codex_workflow::MAX_ARGS_BYTES).map_err(anyhow::Error::msg)?,
        ),
        None => args.args.clone(),
    };
    if let Some(json) = &args_json {
        serde_json::from_str::<serde::de::IgnoredAny>(json)
            .map_err(|error| anyhow::anyhow!("--args is not JSON: {error}"))?;
    }
    args.prepared = Some(Prepared {
        request: HostWorkflowRequest {
            script,
            args_json,
            budget_tokens: args.budget_tokens,
            resume_from: args.resume.clone(),
            // Only the server's catalog tells it, so `run` sets it.
            cyber_access_program: None,
        },
        output,
    });
    // Mail for the root thread stays queued instead of starting a turn (R4.2). The embedded
    // app-server builds the thread's config from these overrides, and the last one wins.
    cli.config_overrides
        .raw_overrides
        .push("features.wake_on_agent_messages=false".to_string());
    Ok(())
}

/// R4.1: what of `cli` a workflow has no use for.
fn refused_flags(cli: &Cli) -> Vec<&'static str> {
    let memories = cli.memory.preference();
    [
        (cli.json, "--json"),
        (cli.output_schema.is_some(), "--output-schema"),
        (!cli.shared.images.is_empty(), "--image"),
        (cli.ephemeral, "--ephemeral"),
        (cli.shared.worktree, "--worktree"),
        (cli.cloud.enabled, "--cloud"),
        (cli.remote.is_some(), "--remote"),
        (cli.cyber_access_program.is_some(), "--cyber-access-program"),
        (memories == Some(true), "--read-memories"),
        (memories == Some(false), "--no-read-memories"),
        (cli.prompt.is_some(), "a prompt before `workflow`"),
    ]
    .into_iter()
    .filter_map(|(given, name)| given.then_some(name))
    .collect()
}

/// Opens and empties the file of `-o`, unless it is one of `inputs`.
fn claim_output(path: &Path, inputs: [Option<&Path>; 2]) -> anyhow::Result<BoundOutput> {
    if let Some(input) = inputs
        .into_iter()
        .flatten()
        .find(|input| is_same_file(path, input))
    {
        anyhow::bail!(
            "the output file {} is the input file {} of the workflow; name another file with -o",
            path.display(),
            input.display()
        );
    }
    let output = BoundOutput::open(path)
        .with_context(|| format!("cannot open the output file {}", path.display()))?;
    output
        .truncate()
        .with_context(|| format!("cannot empty the output file {}", path.display()))?;
    Ok(output)
}

fn is_same_file(left: &Path, right: &Path) -> bool {
    #[cfg(unix)]
    if let (Ok(left), Ok(right)) = (std::fs::metadata(left), std::fs::metadata(right)) {
        use std::os::unix::fs::MetadataExt;
        return left.dev() == right.dev() && left.ino() == right.ino();
    }
    match (left.canonicalize(), right.canonicalize()) {
        (Ok(left), Ok(right)) => left == right,
        _ => false,
    }
}

/// What the configuration summary shows in place of the prompt.
pub(crate) fn summary(args: &WorkflowArgs) -> String {
    let script = args.script.as_ref().map(|path| path.display().to_string());
    match (&args.resume, script) {
        (Some(run_id), Some(script)) => format!("workflow --resume {run_id} {script}"),
        (Some(run_id), None) => format!("workflow --resume {run_id}"),
        (None, script) => format!("workflow {}", script.unwrap_or_default()),
    }
}

/// Runs the workflow of `command` on the idle thread `thread_id` and ends the process with the
/// exit code of R4.7; returns only for exit code 0 and for a run that did not start.
pub(crate) async fn run(
    command: Option<Command>,
    config: &Config,
    client: AppServerClient,
    request_ids: RequestIdSequencer,
    thread_id: ThreadId,
    interrupts: UnboundedReceiver<()>,
    cyber_access_program: Option<CyberAccessProgram>,
) -> anyhow::Result<()> {
    let Some(Command::Workflow(WorkflowArgs {
        prepared: Some(Prepared {
            mut request,
            output,
        }),
        ..
    })) = command
    else {
        anyhow::bail!("the workflow command was not prepared");
    };
    request.cyber_access_program = cyber_access_program.map(Into::into);
    crate::approval_warning::warn_if_human_approval(
        config.permissions.approval_policy.value().into(),
        config.approvals_reviewer.into(),
        /*flags_supported*/ false,
    );
    // Before the start, so that no signal is lost between the run and its watcher.
    let signals = Signals::watch(interrupts)?;
    let mut session = Session {
        client,
        request_ids,
        thread_id,
        signals,
        progress: Progress::start()?,
        startup_warnings: &config.startup_warnings,
    };
    match session.start(request).await {
        Some(Ok(run)) => {
            session
                .follow(run, config.codex_home.as_path(), output)
                .await
        }
        Some(Err(error)) if !session.signals.received() => {
            let (signals, progress) = session.shut_down().await;
            signals.bounded(OUTPUT_LIMIT, progress.finish()).await;
            Err(error).context("the workflow did not start")
        }
        Some(Err(_)) | None => {
            session
                .progress
                .line("interrupted before the workflow started".to_string());
            let (signals, progress) = session.shut_down().await;
            signals.bounded(OUTPUT_LIMIT, progress.finish()).await;
            std::process::exit(EXIT_SIGNAL);
        }
    }
}

/// What an app-server event says about the run.
enum Seen {
    Nothing,
    /// The run is terminal.
    Ended,
    /// No more events will come.
    Lost,
}

struct Session<'a> {
    client: AppServerClient,
    request_ids: RequestIdSequencer,
    thread_id: ThreadId,
    signals: Signals,
    progress: Progress,
    startup_warnings: &'a [String],
}

impl Session<'_> {
    /// UC4.1: starts the run while the requests of the app-server are served: an MCP server may
    /// ask for something before its tools are listed. A signal drops the start and answers
    /// `None`; the run is registered only by a start that returned.
    async fn start(
        &mut self,
        request: HostWorkflowRequest,
    ) -> Option<std::io::Result<HostWorkflowRun>> {
        let AppServerClient::InProcess(embedded) = &self.client else {
            return Some(Err(std::io::Error::other(
                "a workflow needs the embedded app-server",
            )));
        };
        let start = embedded.fork_start_workflow(self.thread_id, request);
        tokio::pin!(start);
        loop {
            tokio::select! {
                biased;
                _ = self.signals.first() => return None,
                started = &mut start => return Some(started),
                event = self.client.next_event() => {
                    if let Seen::Lost = self.observe(event, /*run_id*/ None).await {
                        return Some(Err(std::io::Error::other("the embedded app-server stopped")));
                    }
                }
            }
        }
    }

    /// UC4.2, UC4.3: shows the progress of `run` until it ended, then its summary and result.
    async fn follow(
        mut self,
        run: HostWorkflowRun,
        codex_home: &Path,
        output: Option<BoundOutput>,
    ) -> anyhow::Result<()> {
        self.progress.line(format!(
            "workflow {}: run {}, journal {}",
            run.name,
            run.run_id,
            run.run_dir.display()
        ));
        let mut journal = JournalPrinter::new(&run.run_dir);
        self.wait_for_end(&run, &mut journal).await;
        let read = self.read_run(&run.run_id).await;
        let (signals, progress) = self.shut_down().await;
        // What the shutdown added: the end of the calls it interrupted, and of the run.
        journal.print_new(&progress);

        let (settled, result) = match read {
            Some(read) if read.run.status.is_terminal() => (Some(read.run), read.result),
            // The app-server is gone or did not stop the run in time; the directory of the run
            // has what it did until then.
            _ => (replay(&run), codex_workflow::read_result(&run.run_dir)),
        };
        let home = codex_home.to_path_buf();
        let agents = std::mem::take(&mut journal.agents);
        let changes = signals
            .bounded(
                OUTPUT_LIMIT,
                tokio::task::spawn_blocking(move || changes_of(&home, &agents)),
            )
            .await
            .and_then(Result::ok)
            .unwrap_or_default();
        for line in summary_lines(&run, settled.as_ref(), changes) {
            progress.line(line);
        }
        let status = settled.map(|settled| settled.status);
        let written = status == Some(WorkflowRunStatus::Completed) && {
            let result_file = run.run_dir.join(RESULT_FILE);
            if appears(&result_file).await {
                progress.line(format!("result: {}", result_file.display()));
            }
            let write = async {
                match result {
                    Some(result) => write_result(result, output).await,
                    None => Err(std::io::ErrorKind::NotFound.into()),
                }
            };
            let outcome = signals
                .bounded(OUTPUT_LIMIT, write)
                .await
                .unwrap_or_else(|| Err(std::io::ErrorKind::TimedOut.into()));
            if let Err(error) = &outcome {
                progress.line(format!("Error: cannot write the result: {error}"));
            }
            outcome.is_ok()
        };
        // A reader that has stopped reading stderr holds the command until a signal.
        signals.bounded(OUTPUT_LIMIT, progress.finish()).await;
        let signalled = signals.received();
        match exit_code(status, written, signalled) {
            // The caller flushes its telemetry, which no signal is waiting for.
            0 if !signalled => Ok(()),
            code => std::process::exit(code),
        }
    }

    /// Prints journal records until the run ended and its last record was printed. The first
    /// signal cancels the run in a task of its own, so that its agents are still served.
    async fn wait_for_end(&mut self, run: &HostWorkflowRun, journal: &mut JournalPrinter) {
        let mut tick = tokio::time::interval(JOURNAL_POLL);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let mut cancelling = false;
        let mut ended_at: Option<Instant> = None;
        loop {
            let deadline = async {
                match ended_at {
                    Some(ended_at) => tokio::time::sleep_until(ended_at + JOURNAL_END_LIMIT).await,
                    None => std::future::pending().await,
                }
            };
            tokio::select! {
                _ = self.signals.first(), if !cancelling => {
                    cancelling = true;
                    self.cancel_run(&run.run_id);
                }
                _ = tick.tick() => {
                    if journal.print_new(&self.progress) {
                        return;
                    }
                }
                () = self.signals.passed(CANCEL_LIMIT) => return,
                () = deadline => return,
                event = self.client.next_event() => {
                    match self.observe(event, Some(&run.run_id)).await {
                        Seen::Nothing => {}
                        Seen::Ended => {
                            ended_at.get_or_insert_with(Instant::now);
                            tick.reset_immediately();
                        }
                        Seen::Lost => {
                            self.progress
                                .line("Error: the embedded app-server stopped".to_string());
                            return;
                        }
                    }
                }
            }
        }
    }

    fn cancel_run(&mut self, run_id: &str) {
        let AppServerClient::InProcess(embedded) = &self.client else {
            return;
        };
        let handle = embedded.request_handle();
        let request = ClientRequest::ThreadWorkflowCancel {
            request_id: self.request_ids.next(),
            params: ThreadWorkflowCancelParams {
                thread_id: self.thread_id.to_string(),
                run_id: run_id.to_string(),
            },
        };
        tokio::spawn(async move {
            if let Err(error) = handle
                .request_typed::<ThreadWorkflowCancelResponse>(request)
                .await
            {
                warn!("thread/workflow/cancel failed: {error}");
            }
        });
    }

    /// The run with its result, unless the app-server is gone or a signal left no time.
    async fn read_run(&mut self, run_id: &str) -> Option<ThreadWorkflowReadResponse> {
        let request = ClientRequest::ThreadWorkflowRead {
            request_id: self.request_ids.next(),
            params: ThreadWorkflowReadParams {
                thread_id: self.thread_id.to_string(),
                run_id: run_id.to_string(),
                include_result: true,
            },
        };
        tokio::select! {
            // A run that settled within the time of its cancellation is read in it as well.
            biased;
            response = self.client.request_typed(request) => match response {
                Ok(response) => Some(response),
                Err(error) => {
                    warn!("thread/workflow/read failed: {error}");
                    None
                }
            },
            () = self.signals.passed(CANCEL_LIMIT + OUTPUT_LIMIT) => None,
        }
    }

    async fn observe(&self, event: Option<AppServerEvent>, run_id: Option<&str>) -> Seen {
        match event {
            None | Some(AppServerEvent::Disconnected { .. }) => return Seen::Lost,
            Some(AppServerEvent::ServerRequest(request)) => {
                // Approvals are refused as in any exec (R4.3); a refusal is the agent's matter.
                handle_server_request(&self.client, *request, &mut false).await;
            }
            Some(AppServerEvent::ServerNotification(notification)) => match *notification {
                ServerNotification::ThreadWorkflowUpdated(update)
                    if run_id == Some(update.run.run_id.as_str())
                        && update.run.status.is_terminal() =>
                {
                    return Seen::Ended;
                }
                ServerNotification::ConfigWarning(warning) => {
                    let details = warning
                        .details
                        .map(|details| format!(" ({details})"))
                        .unwrap_or_default();
                    self.progress
                        .line(format!("warning: {}{details}", warning.summary));
                }
                notification @ ServerNotification::Warning(_)
                    if !repeats_startup_warning(&notification, self.startup_warnings) =>
                {
                    if let ServerNotification::Warning(warning) = notification
                        && warning
                            .thread_id
                            .is_none_or(|thread_id| thread_id == self.thread_id.to_string())
                    {
                        self.progress.line(format!("warning: {}", warning.message));
                    }
                }
                _ => {}
            },
            Some(_) => {}
        }
        Seen::Nothing
    }

    /// Shuts the app-server down, which settles a run that is still active and records the last
    /// changes of isolated agents on their branches.
    async fn shut_down(self) -> (Signals, Progress) {
        let Self {
            client,
            signals,
            progress,
            ..
        } = self;
        match signals.bounded(SHUTDOWN_LIMIT, client.shutdown()).await {
            Some(Ok(())) => {}
            Some(Err(error)) => warn!("in-process app-server shutdown failed: {error}"),
            None => warn!("in-process app-server did not shut down in time after a signal"),
        }
        (signals, progress)
    }
}

/// R4.7: the exit code follows the status of the run, so a result that was ready when a signal
/// came is not lost. `status` is `None` when nothing tells it.
fn exit_code(status: Option<WorkflowRunStatus>, written: bool, signalled: bool) -> i32 {
    match status {
        Some(WorkflowRunStatus::Completed) if written => 0,
        Some(WorkflowRunStatus::Completed) => EXIT_FAILED,
        _ if signalled => EXIT_SIGNAL,
        _ => EXIT_FAILED,
    }
}

/// SIGINT and SIGTERM, or Ctrl-C, from the start of the run to the end of the process (R4.8).
struct Signals {
    first: watch::Receiver<Option<Instant>>,
}

impl Signals {
    /// The handler of exec takes one signal and reports it through `interrupts`; a signal seen
    /// both there and here counts once. A second signal ends the process from this task,
    /// whatever the command waits for.
    fn watch(mut interrupts: UnboundedReceiver<()>) -> std::io::Result<Self> {
        #[cfg(unix)]
        use tokio::signal::unix::SignalKind;
        #[cfg(unix)]
        use tokio::signal::unix::signal;
        #[cfg(unix)]
        let (mut interrupt, mut terminate) = (
            signal(SignalKind::interrupt())?,
            signal(SignalKind::terminate())?,
        );
        #[cfg(windows)]
        let mut interrupt = tokio::signal::windows::ctrl_c()?;
        let (sender, first) = watch::channel(None);
        tokio::spawn(async move {
            let mut handler_open = true;
            loop {
                let received = async {
                    #[cfg(unix)]
                    tokio::select! {
                        _ = interrupt.recv() => {}
                        _ = terminate.recv() => {}
                    }
                    #[cfg(windows)]
                    interrupt.recv().await;
                };
                tokio::select! {
                    () = received => {}
                    message = interrupts.recv(), if handler_open => {
                        if message.is_none() {
                            handler_open = false;
                            continue;
                        }
                    }
                }
                let now = Instant::now();
                let first: Option<Instant> = *sender.borrow();
                match first {
                    None => {
                        sender.send_replace(Some(now));
                    }
                    Some(first) if now.duration_since(first) >= REPEATED_SIGNAL => {
                        std::process::exit(EXIT_SIGNAL);
                    }
                    Some(_) => {}
                }
            }
        });
        Ok(Self { first })
    }

    fn received(&self) -> bool {
        self.first.borrow().is_some()
    }

    /// When the first signal came; pending until then.
    async fn first(&self) -> Instant {
        let mut first = self.first.clone();
        let received = first.wait_for(Option::is_some).await.map(|first| *first);
        match received {
            Ok(Some(at)) => at,
            _ => std::future::pending().await,
        }
    }

    /// Returns `after` the first signal; pending without one.
    async fn passed(&self, after: Duration) {
        let first = self.first().await;
        tokio::time::sleep_until(first + after).await;
    }

    /// The outcome of `work`, or `None` once it ran for `limit` since the first signal and
    /// since this call.
    async fn bounded<T>(&self, limit: Duration, work: impl Future<Output = T>) -> Option<T> {
        let called = Instant::now();
        let expired = async {
            let first = self.first().await;
            tokio::time::sleep_until(first.max(called) + limit).await;
        };
        tokio::select! {
            outcome = work => Some(outcome),
            () = expired => None,
        }
    }
}

/// Lines for stderr, written by a thread of their own: neither a closed stream nor a reader that
/// stopped reading may stop the run or its signals. The first failed write ends the output.
struct Progress {
    lines: std::sync::mpsc::Sender<String>,
    finished: oneshot::Receiver<()>,
}

impl Progress {
    fn start() -> std::io::Result<Self> {
        let (lines, queue) = std::sync::mpsc::channel::<String>();
        let (done, finished) = oneshot::channel();
        std::thread::Builder::new()
            .name("workflow-progress".to_string())
            .spawn(move || {
                let mut open = true;
                for line in queue {
                    open = open && write_line(&std::io::stderr(), line).is_ok();
                }
                let _ = done.send(());
            })?;
        Ok(Self { lines, finished })
    }

    fn line(&self, line: String) {
        let _ = self.lines.send(entry(line));
    }

    /// Waits until every line was written or dropped.
    async fn finish(self) {
        drop(self.lines);
        let _ = self.finished.await;
    }
}

/// `text` as one entry of the progress. Scripts and agents wrote parts of it: these may neither
/// control the terminal nor start a line of their own, because a caller takes the branches of
/// agents from the lines of the command.
fn entry(text: String) -> String {
    codex_utils_cli::sanitize_terminal_text(text.into()).replace('\n', "\n    ")
}

#[cfg(unix)]
use crate::event_processor::write_line;

#[cfg(not(unix))]
fn write_line<S>(stream: &S, line: String) -> std::io::Result<()>
where
    for<'a> &'a S: std::io::Write,
{
    use std::io::Write;
    let mut stream = stream;
    stream.write_all(format!("{line}\n").as_bytes())?;
    stream.flush()
}

/// R4.5: writes `result` as it is to stdout, with a line break, and to the file of `-o`. The
/// file is checked before stdout gets anything, so a file that was replaced during the run
/// leaves both empty. The thread keeps a reader that has stopped reading from blocking the
/// runtime.
async fn write_result(result: String, output: Option<BoundOutput>) -> std::io::Result<()> {
    let (done, written) = oneshot::channel();
    std::thread::Builder::new()
        .name("workflow-result".to_string())
        .spawn(move || {
            let write = || {
                let output = output.filter(|output| !output.is_stdout());
                if let Some(output) = &output {
                    output.truncate()?;
                }
                write_line(&std::io::stdout(), result.clone())?;
                output.map_or(Ok(()), |output| output.write(result.as_bytes()))
            };
            let _ = done.send(write());
        })?;
    written.await.map_err(std::io::Error::other)?
}

/// Whether the run has written `path` by now or soon does.
async fn appears(path: &Path) -> bool {
    let written = async {
        while !path.is_file() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    };
    tokio::time::timeout(RESULT_FILE_LIMIT, written)
        .await
        .is_ok()
}

/// An agent of the run whose changes the summary may name.
struct Agent {
    name: String,
    source: AgentSource,
}

enum AgentSource {
    /// Started by this run: the host's record tells whether it was isolated.
    Thread(String),
    /// Answered from the journal of the resumed run, with the worktree details in it.
    Journal(serde_json::Value),
}

/// Turns the journal of the run into lines of progress, one for each record (R4.6).
struct JournalPrinter {
    tail: JournalTail,
    agents: Vec<Agent>,
    finished: bool,
    failed: bool,
}

impl JournalPrinter {
    fn new(run_dir: &Path) -> Self {
        Self {
            tail: JournalTail::new(run_dir),
            agents: Vec::new(),
            finished: false,
            failed: false,
        }
    }

    /// Prints the records since the last call; returns whether the run has finished.
    fn print_new(&mut self, progress: &Progress) -> bool {
        match self.tail.read_new() {
            Ok(records) => {
                for record in records {
                    if let Some(line) = self.line(record.event) {
                        progress.line(line);
                    }
                }
            }
            Err(error) if !self.failed => {
                self.failed = true;
                progress.line(format!("warning: cannot read the journal: {error}"));
            }
            Err(_) => {}
        }
        self.finished
    }

    fn line(&mut self, event: JournalEvent) -> Option<String> {
        Some(match event {
            // The first line of progress and the summary stand for these two.
            JournalEvent::RunStarted { .. } => return None,
            JournalEvent::RunFinished { .. } => {
                self.finished = true;
                return None;
            }
            JournalEvent::Phase { title } => format!("phase: {title}"),
            JournalEvent::Log { message } => format!("log: {message}"),
            JournalEvent::AgentStarted {
                call,
                label,
                thread_id,
                ..
            } => {
                let name = agent_name(call, label);
                let line = format!("{name} started");
                self.agents.push(Agent {
                    name,
                    source: AgentSource::Thread(thread_id),
                });
                line
            }
            JournalEvent::AgentFinished {
                call,
                label,
                ok,
                reason,
                tokens,
                cached,
                worktree_details,
                ..
            } => {
                let name = agent_name(call, label);
                let line = if !ok {
                    format!("{name} null: {}", reason.unwrap_or_default())
                } else if cached {
                    format!("{name} done, answered from the journal of the resumed run")
                } else {
                    format!("{name} done, {} tokens", tokens.charged)
                };
                if cached && let Some(details) = worktree_details {
                    self.agents.push(Agent {
                        name,
                        source: AgentSource::Journal(details),
                    });
                }
                line
            }
            JournalEvent::WorkflowStarted { name, path, .. } => {
                format!("nested workflow {name} started: {path}")
            }
            JournalEvent::WorkflowFinished { name, error, .. } => match error {
                None => format!("nested workflow {name} finished"),
                Some(error) => format!("nested workflow {name} failed: {error}"),
            },
        })
    }
}

/// `agent 5 [fix:a]`: the call number in the script and the label.
fn agent_name(call: Option<u64>, label: Option<String>) -> String {
    let call = call.map(|call| format!(" {call}")).unwrap_or_default();
    match label {
        Some(label) => format!("agent{call} [{}]", label.replace('\n', " ")),
        None => format!("agent{call}"),
    }
}

/// The run as its journal tells it.
fn replay(run: &HostWorkflowRun) -> Option<WorkflowRun> {
    let records = codex_workflow::read_records(&run.run_dir).ok()?;
    let tracker = RunTracker::replay(
        run.run_id.clone(),
        /*description*/ String::new(),
        /*declared_phases*/ &[],
        &records,
        /*fallback_ms*/ 0,
        /*result_preview*/ None,
    );
    Some(WorkflowRun::from_snapshot(
        tracker.snapshot(/*include_agents*/ false),
        /*include_agents*/ false,
    ))
}

/// R4.6: where the changes of every isolated agent are, also of one that gave no answer. The
/// shutdown of its thread has put the last changes on the branch by now; a worktree without a
/// branch still holds what could not be recorded.
fn changes_of(codex_home: &Path, agents: &[Agent]) -> Vec<String> {
    let records = codex_home.join("agent-worktrees");
    agents
        .iter()
        .filter_map(|Agent { name, source }| match source {
            AgentSource::Thread(thread_id) => {
                let record = codex_worktree::read_agent_record(&records, thread_id).ok()??;
                let worktree = record.root.display();
                match agent_branch(&record) {
                    Some(branch) => Some(format!(
                        "{name} changes: branch {branch}, base {}, worktree {worktree}",
                        record.base_sha
                    )),
                    None if record.root.is_dir() => {
                        Some(format!("{name} changes: no branch, worktree {worktree}"))
                    }
                    None => None,
                }
            }
            AgentSource::Journal(details) => {
                let text = |key: &str| details[key].as_str().unwrap_or("unknown");
                (details["changed"] == true).then(|| {
                    format!(
                        "{name} changes: branch {}, base {}, worktree {}",
                        text("branch"),
                        text("base"),
                        text("checkout")
                    )
                })
            }
        })
        .collect()
}

/// The branch with the changes of an agent. Without the worktree only a checkpoint commit of the
/// host tells whose a branch is; an agent that committed its changes itself has none.
fn agent_branch(record: &codex_worktree::AgentWorktreeRecord) -> Option<String> {
    let in_worktree = || {
        let metadata = codex_worktree::read_agent_metadata(&record.root).ok()??;
        codex_worktree::agent_worktree_status(&record.root, &metadata)
            .ok()?
            .branch
    };
    in_worktree().or_else(|| {
        codex_worktree::agent_branch_for_thread(
            &record.source_root,
            &record.branch,
            &record.thread_id,
        )
        .ok()?
        .map(|recovered| recovered.branch)
    })
}

/// The block that ends the progress, up to the path of the result.
fn summary_lines(
    run: &HostWorkflowRun,
    settled: Option<&WorkflowRun>,
    changes: Vec<String>,
) -> Vec<String> {
    let mut lines = Vec::new();
    match settled {
        Some(settled) => {
            let status = match settled.status {
                WorkflowRunStatus::Completed => "completed",
                WorkflowRunStatus::Failed => "failed",
                WorkflowRunStatus::Cancelled => "cancelled",
                WorkflowRunStatus::Interrupted => "interrupted",
                WorkflowRunStatus::Running => "did not stop",
            };
            let end = settled
                .finished_at_ms
                .unwrap_or_else(|| chrono::Utc::now().timestamp_millis());
            let duration = u64::try_from(end.saturating_sub(settled.started_at_ms)).unwrap_or(0);
            let answers = settled.agent_counts.completed;
            let reused = match &settled.resume {
                Some(resume) => format!(" ({} reused)", resume.served),
                None => String::new(),
            };
            let nulls = settled.agent_counts.null_results;
            let reasons = if settled.null_reasons.is_empty() {
                String::new()
            } else {
                let reasons: Vec<String> = settled
                    .null_reasons
                    .iter()
                    .map(|(reason, count)| format!("{reason}: {count}"))
                    .collect();
                format!(" ({})", reasons.join(", "))
            };
            lines.push(format!(
                "workflow {} {status} in {}: {answers} {}{reused}, {nulls} null{reasons}, {} tokens",
                run.name,
                codex_workflow::format_duration(duration),
                if answers == 1 { "answer" } else { "answers" },
                settled.charged_tokens,
            ));
            if let Some(error) = &settled.error {
                lines.push(format!("error: {error}"));
            }
        }
        None => lines.push(format!(
            "workflow {} stopped, and its journal cannot be read",
            run.name
        )),
    }
    lines.extend(changes);
    if settled.is_none_or(|settled| settled.status != WorkflowRunStatus::Completed) {
        lines.push(format!(
            "continue with: codex exec <the same options> workflow --resume {}",
            run.run_id
        ));
    }
    lines
}

#[cfg(test)]
#[path = "workflow_command_tests.rs"]
mod tests;
