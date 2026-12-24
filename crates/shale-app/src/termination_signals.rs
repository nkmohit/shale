//! Turns `SIGTERM`, `SIGINT` and `SIGHUP` into a clean application quit.
//!
//! The default action of these signals kills the process at once, which loses
//! the tail of a streaming reply and orphans MCP servers: they run in their own
//! process groups, so a terminal's signals never reach them.

use std::io;
use std::thread;
use std::time::Duration;

use tokio::runtime::Builder as RuntimeBuilder;
use tokio::signal::unix::{Signal, SignalKind, signal};
use tokio::sync::oneshot;

use crate::app_lifecycle::LONGEST_CLEAN_SHUTDOWN_MILLIS;

/// Resolves when the first termination signal arrives.
pub(crate) type TerminationSignalReceiver = oneshot::Receiver<()>;

/// Signals this close to the first one belong to the same request and do not
/// force an exit. systemd sends `SIGHUP` right after `SIGTERM` when it ends a
/// session, and a closing terminal can deliver `SIGHUP` from both the shell and
/// the kernel.
const DUPLICATE_SIGNAL_WINDOW: Duration = Duration::from_millis(500);

/// Time from the first signal until Shale exits even if the shutdown is not done.
///
/// The shutdown starts on the UI thread, so a frozen UI thread would otherwise
/// make a single `kill` do nothing. The value lies between two limits:
/// - It is longer than a shutdown that saves the reply and stops the MCP servers
///   can take ([`LONGEST_CLEAN_SHUTDOWN_MILLIS`], 11.5 s), so it never cuts one short.
/// - It is shorter than the time service managers wait before they send `SIGKILL`
///   (20 s for launchd, 90 s for systemd by default), after which nothing could
///   stop the MCP servers any more.
const FORCED_EXIT_DEADLINE: Duration = Duration::from_secs(15);

const _: () = assert!(FORCED_EXIT_DEADLINE.as_millis() > LONGEST_CLEAN_SHUTDOWN_MILLIS);

/// `SIG_IGN` from `<signal.h>`, which has this value on every Unix Shale supports.
const SIG_IGN: usize = 1;

unsafe extern "C" {
    #[link_name = "signal"]
    fn set_signal_disposition(signum: i32, handler: usize) -> usize;
    fn _exit(status: i32) -> !;
}

/// Installs the handlers and starts the thread that waits for signals.
///
/// The first signal resolves the returned receiver. If the process is still
/// there after [`FORCED_EXIT_DEADLINE`], or when a later signal arrives after
/// [`DUPLICATE_SIGNAL_WINDOW`], the thread kills the MCP servers that are left and
/// ends the process with `128 + signal`, so a hung drain or UI thread can always
/// be stopped. The thread is independent of the engine runtime because that
/// runtime is torn down during the drain.
///
/// After an error some signals may be left without effect, so the caller must
/// not carry on running.
pub(crate) fn watch() -> io::Result<TerminationSignalReceiver> {
    watch_with_deadline(FORCED_EXIT_DEADLINE)
}

fn watch_with_deadline(forced_exit_deadline: Duration) -> io::Result<TerminationSignalReceiver> {
    let runtime = RuntimeBuilder::new_current_thread().enable_all().build()?;
    let mut signals = {
        // Register before returning so there is no gap in which a signal kills us.
        let _guard = runtime.enter();
        TerminationSignals {
            terminate: listen_unless_ignored(SignalKind::terminate())?,
            interrupt: listen_unless_ignored(SignalKind::interrupt())?,
            hangup: listen_unless_ignored(SignalKind::hangup())?,
        }
    };

    let (first_signal_tx, first_signal_rx) = oneshot::channel();
    thread::Builder::new()
        .name("shale-signals".to_owned())
        .spawn(move || {
            runtime.block_on(async move {
                let first = signals.recv().await;
                let received_at = tokio::time::Instant::now();
                // Before anything else, so that nothing can keep the shutdown from
                // starting. The receiver is gone if the application is already quitting.
                let _ = first_signal_tx.send(());
                log_signal(first);

                let later_signal = async {
                    loop {
                        let signal = signals.recv().await;
                        if received_at.elapsed() >= DUPLICATE_SIGNAL_WINDOW {
                            break signal;
                        }
                    }
                };
                let signal =
                    tokio::time::timeout_at(received_at + forced_exit_deadline, later_signal)
                        .await
                        .unwrap_or(first);
                force_exit(signal)
            });
        })?;
    Ok(first_signal_rx)
}

/// Logs from a thread of its own: if stdout is a full pipe that nobody reads, the
/// write blocks, and that must not hold up the deadline or a later signal.
fn log_signal(signal: i32) {
    // Without the thread only the log line is lost.
    let _ = thread::Builder::new()
        .name("shale-signal-log".to_owned())
        .spawn(move || {
            // A closed terminal fails this write; `diagnostics::init` makes that harmless.
            tracing::info!(signal, "termination signal received; shutting down");
        });
}

/// Ends the process without the clean shutdown. Must not log, see [`log_signal`].
fn force_exit(signal: i32) -> ! {
    // The servers run in their own process groups and may ignore `SIGTERM`, so
    // nothing else would stop them once Shale is gone.
    shale_mcp::stdio::kill_all_servers_before_exit();
    // SAFETY: `_exit` takes a plain status and never returns. Unlike `exit` it
    // runs no exit handlers, which could block on the very thread that hangs.
    unsafe { _exit(128 + signal) }
}

struct TerminationSignals {
    terminate: Option<Signal>,
    interrupt: Option<Signal>,
    hangup: Option<Signal>,
}

impl TerminationSignals {
    /// Waits for the next signal and returns its number.
    async fn recv(&mut self) -> i32 {
        tokio::select! {
            () = recv_one(&mut self.terminate) => SignalKind::terminate().as_raw_value(),
            () = recv_one(&mut self.interrupt) => SignalKind::interrupt().as_raw_value(),
            () = recv_one(&mut self.hangup) => SignalKind::hangup().as_raw_value(),
        }
    }
}

async fn recv_one(signal: &mut Option<Signal>) {
    let received = match signal {
        Some(signal) => signal.recv().await,
        None => None,
    };
    if received.is_none() {
        std::future::pending::<()>().await;
    }
}

/// Listens for `kind` unless the parent process made Shale ignore it, as `nohup`
/// does with `SIGHUP`. Installing a handler would undo that choice.
fn listen_unless_ignored(kind: SignalKind) -> io::Result<Option<Signal>> {
    let signum = kind.as_raw_value();
    // SAFETY: `signum` is a valid catchable signal and `SIG_IGN` is a valid
    // disposition. Setting it is the only way to read the current disposition
    // without the platform-specific `sigaction` layout; when the signal was not
    // ignored, `signal` below replaces it straight away.
    let previous = unsafe { set_signal_disposition(signum, SIG_IGN) };
    if previous == SIG_IGN {
        return Ok(None);
    }
    signal(kind).map(Some)
}

#[cfg(test)]
mod tests {
    //! Real signals can only be tested against another process, so each test
    //! runs this test binary again and lets [`child_process`] play the app. The
    //! child has no GPUI event loop: it waits for the signal itself and then
    //! runs the same [`ShutdownCoordinator`] drain as the quit hook.

    use std::collections::BTreeMap;
    use std::fs;
    use std::os::unix::process::ExitStatusExt;
    use std::path::{Path, PathBuf};
    use std::process::{Child, Command, ExitStatus, Stdio};
    use std::sync::Arc;
    use std::time::Instant;

    use shale_app::{DeferredHotkeyDaemon, EngineConfig, HotkeyDaemon, ShaleEngine};
    use shale_bench::{MOCK_ARENA_MODELS, MockServerConfig, spawn_mock_server};
    use shale_core::{
        AppCommand, CoreEvent, McpServerConfig, McpTransport, MessageId, MessageStatus,
        ModelParams, ProviderConfig, ProviderKind, SecretStore,
    };
    use shale_store::{MemorySecretStore, Store};

    use super::*;
    use crate::app_lifecycle::ShutdownCoordinator;

    const CHILD_DIR_ENV: &str = "SHALE_TEST_SIGNAL_CHILD_DIR";
    const CHILD_PROVIDER_URL_ENV: &str = "SHALE_TEST_SIGNAL_CHILD_PROVIDER_URL";
    /// Makes the hanging child start an MCP server that ignores `SIGTERM`.
    const CHILD_MCP_ENV: &str = "SHALE_TEST_SIGNAL_CHILD_MCP";
    /// Makes the hanging child fill its stdout pipe, so that logging blocks.
    const CHILD_FILL_STDOUT_ENV: &str = "SHALE_TEST_SIGNAL_CHILD_FILL_STDOUT";
    /// Replaces [`FORCED_EXIT_DEADLINE`] in the child.
    const CHILD_DEADLINE_MS_ENV: &str = "SHALE_TEST_SIGNAL_CHILD_DEADLINE_MS";
    const WAIT: Duration = Duration::from_secs(30);

    /// Kills the child if a test fails before it exits by itself.
    struct ChildGuard(Child);

    impl Drop for ChildGuard {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    impl ChildGuard {
        fn signal(&self, name: &str) {
            send_signal(name, self.0.id());
        }

        /// Breaks the child's stdout and stderr, as closing its terminal does. The
        /// child must come from [`with_closable_output`] and be past its startup.
        fn close_output(&mut self) {
            drop(self.0.stdout.take().expect("piped stdout"));
            drop(self.0.stderr.take().expect("piped stderr"));
        }

        fn wait_exit(&mut self) -> ExitStatus {
            let deadline = Instant::now() + WAIT;
            loop {
                if let Some(status) = self.0.try_wait().expect("poll child") {
                    return status;
                }
                assert!(Instant::now() < deadline, "child did not exit");
                thread::sleep(Duration::from_millis(20));
            }
        }
    }

    fn send_signal(name: &str, pid: u32) {
        let status = Command::new("kill")
            .args(["-s", name, &pid.to_string()])
            .status()
            .expect("run kill");
        assert!(status.success(), "kill -s {name} {pid} failed");
    }

    fn process_exists(pid: u32) -> bool {
        Command::new("kill")
            .args(["-0", &pid.to_string()])
            .stderr(Stdio::null())
            .status()
            .expect("run kill -0")
            .success()
    }

    /// Script of an MCP server that ignores stdin EOF and `SIGTERM`, as does its
    /// own child. [`McpProcesses::wait_started`] reads the files it writes.
    fn stubborn_server_script(dir: &Path) -> String {
        format!(
            "trap '' TERM; sleep 300 & echo $! > '{0}/grandchild.pid'; echo $$ > '{0}/server.pid'; wait",
            dir.display()
        )
    }

    /// The server's processes. Kills what is left of them if a test fails.
    struct McpProcesses([u32; 2]);

    impl McpProcesses {
        fn wait_started(dir: &Path) -> Self {
            let processes = Self(["server.pid", "grandchild.pid"].map(|name| {
                wait_for_file(&dir.join(name))
                    .parse::<u32>()
                    .expect("parse pid")
            }));
            assert_eq!(processes.running().len(), 2);
            processes
        }

        fn running(&self) -> Vec<u32> {
            let pids = self.0.iter().copied();
            pids.filter(|pid| process_exists(*pid)).collect()
        }

        /// Killed orphans exist until init has reaped them, so this polls.
        fn assert_killed(&self) {
            let deadline = Instant::now() + Duration::from_secs(5);
            while !self.running().is_empty() {
                assert!(
                    Instant::now() < deadline,
                    "orphaned MCP processes: {:?}",
                    self.running()
                );
                thread::sleep(Duration::from_millis(20));
            }
        }
    }

    impl Drop for McpProcesses {
        fn drop(&mut self) {
            for pid in self.running() {
                // Not `send_signal`: it panics if the process has just exited.
                let _ = Command::new("kill")
                    .args(["-s", "KILL", &pid.to_string()])
                    .status();
            }
        }
    }

    fn wait_for_file(path: &Path) -> String {
        let deadline = Instant::now() + WAIT;
        loop {
            // Writers finish each file with a newline, so this never reads half of one.
            if let Ok(text) = fs::read_to_string(path)
                && text.ends_with('\n')
            {
                return text.trim_end().to_owned();
            }
            assert!(
                Instant::now() < deadline,
                "{} was not written",
                path.display()
            );
            thread::sleep(Duration::from_millis(20));
        }
    }

    /// Command that runs [`child_process`] through `sh`, after `setup`.
    fn child_command(setup: &str, dir: &Path) -> Command {
        let mut command = Command::new("sh");
        command
            .args(["-c", &format!("{setup} exec \"$@\""), "sh"])
            .arg(std::env::current_exe().expect("test binary path"))
            .args([
                "--exact",
                "termination_signals::tests::child_process",
                "--nocapture",
            ])
            .env(CHILD_DIR_ENV, dir)
            .env(shale_app::diagnostics::LOG_DIR_ENV, dir.join("logs"))
            // The default level logs the signal, which these tests rely on.
            .env_remove("RUST_LOG")
            .stdout(Stdio::null());
        command
    }

    /// Pipes stdout and stderr so that [`ChildGuard::close_output`] can break them.
    fn with_closable_output(mut command: Command) -> Command {
        command.stdout(Stdio::piped()).stderr(Stdio::piped());
        command
    }

    /// Body of the child process. Does nothing in a normal test run.
    #[test]
    fn child_process() {
        let Some(dir) = std::env::var_os(CHILD_DIR_ENV).map(PathBuf::from) else {
            return;
        };
        let _diagnostics = shale_app::diagnostics::init();
        let first_signal = match std::env::var(CHILD_DEADLINE_MS_ENV) {
            Ok(millis) => watch_with_deadline(Duration::from_millis(
                millis.parse().expect("parse deadline"),
            )),
            Err(_) => watch(),
        }
        .expect("install signal handlers");
        match std::env::var(CHILD_PROVIDER_URL_ENV) {
            Ok(provider_url) => {
                stream_until_signalled(&dir, provider_url, first_signal);
                // Returning would let the test harness print its result, which
                // fails when the parent has closed stdout.
                std::process::exit(0);
            }
            Err(_) => {
                let _server = std::env::var_os(CHILD_MCP_ENV).map(|_| start_stubborn_server(&dir));
                if std::env::var_os(CHILD_FILL_STDOUT_ENV).is_some() {
                    fill_stdout();
                }
                fs::write(dir.join("ready"), "ready\n").expect("write ready");
                first_signal.blocking_recv().expect("first signal");
                fs::write(dir.join("signalled"), "signalled\n").expect("write signalled");
                // Stands for a drain that never finishes.
                thread::sleep(WAIT * 2);
            }
        }
    }

    /// Runs the server on a runtime that is never shut down, like the engine's
    /// when the UI thread is frozen.
    fn start_stubborn_server(
        dir: &Path,
    ) -> (
        tokio::runtime::Runtime,
        Arc<shale_mcp::stdio::StdioTransport>,
    ) {
        let runtime = RuntimeBuilder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .expect("build runtime");
        let (events, _events_rx) =
            shale_mcp::transport_event_channel(shale_mcp::TRANSPORT_EVENT_QUEUE_CAP);
        let transport = {
            let _guard = runtime.enter();
            shale_mcp::stdio::StdioTransport::spawn(
                "sh",
                &["-c".to_owned(), stubborn_server_script(dir)],
                &BTreeMap::new(),
                events,
            )
            .expect("start MCP server")
        };
        (runtime, transport)
    }

    /// Leaves a thread blocked in a write to stdout, which nobody reads.
    fn fill_stdout() {
        use std::io::Write as _;
        use std::sync::atomic::{AtomicUsize, Ordering};

        static WRITTEN: AtomicUsize = AtomicUsize::new(0);
        thread::spawn(|| {
            let mut stdout = io::stdout().lock();
            while stdout.write_all(&[b'\n'; 1024]).is_ok() {
                WRITTEN.fetch_add(1, Ordering::Relaxed);
            }
        });
        let mut before = 0;
        loop {
            thread::sleep(Duration::from_millis(200));
            let written = WRITTEN.load(Ordering::Relaxed);
            if written > 0 && written == before {
                return;
            }
            before = written;
        }
    }

    /// Streams a reply with an MCP server running, drains on the first signal and
    /// records the text that the UI would have received.
    fn stream_until_signalled(
        dir: &Path,
        provider_url: String,
        first_signal: TerminationSignalReceiver,
    ) {
        let secrets: Arc<dyn SecretStore> = Arc::new(MemorySecretStore::new());
        let store =
            Arc::new(Store::open(dir.join("shale.db"), Arc::clone(&secrets)).expect("open store"));
        let runtime = RuntimeBuilder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .expect("build runtime");
        let config = EngineConfig {
            auto_detect_local: false,
            // Never checkpoints during the test, so the text can only reach the
            // database through the final persist of a clean drain.
            stream_persist_interval: Duration::from_secs(3600),
            ..EngineConfig::default()
        };
        let (engine, mut events) =
            ShaleEngine::spawn_on(runtime.handle(), Arc::clone(&store), secrets, config);
        let send = engine.command_sender();

        send.send(AppCommand::SaveMcpServer {
            config: McpServerConfig {
                id: "stubborn".into(),
                name: "stubborn".into(),
                transport: McpTransport::Stdio {
                    command: "sh".into(),
                    args: vec!["-c".into(), stubborn_server_script(dir)],
                    env: BTreeMap::new(),
                },
                enabled: true,
                tool_timeout_secs: None,
            },
        })
        .expect("save MCP server");

        let mut provider = ProviderConfig::for_kind(ProviderKind::OpenAiCompatible);
        provider.base_url = provider_url;
        provider.enabled = true;
        send.send(AppCommand::SaveProviderConfig { config: provider })
            .expect("save provider");
        send.send(AppCommand::CreateConversation {
            request_id: None,
            title: Some("Signal test".into()),
            folder_id: None,
            preset_id: None,
        })
        .expect("create conversation");

        let mut provider_ready = false;
        let mut conversation = None;
        let mut sent = false;
        let mut streamed = String::new();
        let mut message: Option<MessageId> = None;
        let mut record = |event: CoreEvent| {
            match event {
                CoreEvent::ProvidersUpdated { providers, .. } => {
                    provider_ready |= providers
                        .iter()
                        .any(|p| p.kind == ProviderKind::OpenAiCompatible && p.enabled);
                }
                CoreEvent::ConversationCreated { tree, .. } => {
                    conversation = Some(tree.conversation().id);
                }
                CoreEvent::StreamDelta {
                    message_id,
                    text_delta,
                    ..
                } => {
                    streamed.push_str(&text_delta);
                    if message.replace(message_id).is_none() {
                        fs::write(dir.join("ready"), "ready\n").expect("write ready");
                    }
                }
                _ => {}
            }
            if let (true, false, Some(conversation_id)) = (provider_ready, sent, conversation) {
                sent = true;
                send.send(AppCommand::SendMessage {
                    conversation_id,
                    parent_id: None,
                    content: "Stream until the signal arrives.".into(),
                    attachments: Vec::new(),
                    provider_id: None,
                    provider: ProviderKind::OpenAiCompatible,
                    model_id: MOCK_ARENA_MODELS[0].0.into(),
                    params: ModelParams::default(),
                    use_knowledge: false,
                    preset_id: shale_core::ActivePreset::None,
                })
                .expect("send message");
            }
        };

        runtime.block_on(async {
            tokio::pin!(first_signal);
            loop {
                tokio::select! {
                    biased;
                    signal = &mut first_signal => {
                        signal.expect("first signal");
                        break;
                    }
                    Some(event) = events.recv() => record(event),
                }
            }
        });

        let (backend, _controller) = shale_app::MockHotkeyBackend::new(shale_app::Platform::Linux);
        let (mut hotkeys, _hotkey_events) = HotkeyDaemon::new(Box::new(backend));
        let outcome = hotkeys.start_with_quick_ask();
        ShutdownCoordinator::new(
            engine,
            DeferredHotkeyDaemon::from_started(hotkeys, outcome),
            runtime,
            store,
        )
        .shutdown_and_wait();

        while let Ok(event) = events.try_recv() {
            record(event);
        }
        let message = message.expect("a delta was streamed");
        fs::write(
            dir.join("streamed.json"),
            serde_json::to_string(&(message, streamed)).expect("encode result") + "\n",
        )
        .expect("write result");
    }

    #[test]
    fn sigterm_mid_stream_persists_the_whole_reply_and_reaps_mcp_processes() {
        assert_signal_mid_stream_drains("TERM", false);
    }

    #[test]
    fn signals_drain_cleanly_after_the_terminal_is_closed() {
        for signal in ["HUP", "TERM", "INT"] {
            assert_signal_mid_stream_drains(signal, true);
        }
    }

    /// Signals a child in the middle of a stream and checks that it drained fully,
    /// optionally with its stdout and stderr broken first.
    fn assert_signal_mid_stream_drains(signal: &str, close_output: bool) {
        let dir = tempfile::tempdir().expect("create tempdir");
        let runtime = RuntimeBuilder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .expect("build runtime");
        // Slow enough that the reply is still streaming when the signal arrives.
        let provider = runtime
            .block_on(spawn_mock_server(MockServerConfig::ephemeral(
                20.0, 5, 4_000,
            )))
            .expect("spawn mock provider");

        let mut command = child_command("", dir.path());
        command.env(CHILD_PROVIDER_URL_ENV, provider.base_url_v1());
        if close_output {
            command = with_closable_output(command);
        }
        let mut child = ChildGuard(command.spawn().expect("spawn child"));
        wait_for_file(&dir.path().join("ready"));
        let mcp_processes = McpProcesses::wait_started(dir.path());
        thread::sleep(Duration::from_millis(300));

        if close_output {
            child.close_output();
        }
        child.signal(signal);
        let status = child.wait_exit();
        let survivors = mcp_processes.running();
        assert!(
            status.success(),
            "child did not exit cleanly after {signal}: {status}"
        );
        assert!(
            survivors.is_empty(),
            "orphaned MCP processes: {survivors:?}"
        );

        // Checked before the database is opened again, which recreates the file.
        let wal_len = fs::metadata(dir.path().join("shale.db-wal")).map_or(0, |meta| meta.len());
        assert_eq!(wal_len, 0, "WAL was not truncated");

        let (message, streamed): (MessageId, String) =
            serde_json::from_str(&wait_for_file(&dir.path().join("streamed.json")))
                .expect("decode result");
        let store = Store::open(
            dir.path().join("shale.db"),
            Arc::new(MemorySecretStore::new()),
        )
        .expect("reopen store");
        let persisted = store.get_message(message).expect("load reply");
        assert_eq!(persisted.status, MessageStatus::Cancelled);
        assert!(!streamed.is_empty());
        assert_eq!(persisted.content, streamed);
    }

    #[test]
    fn one_signal_ends_a_process_whose_shutdown_never_finishes() {
        const DEADLINE: Duration = Duration::from_secs(1);

        for fill_stdout in [false, true] {
            let dir = tempfile::tempdir().expect("create tempdir");
            let mut command = child_command("", dir.path());
            command
                .env(CHILD_MCP_ENV, "1")
                .env(CHILD_DEADLINE_MS_ENV, DEADLINE.as_millis().to_string());
            if fill_stdout {
                command.env(CHILD_FILL_STDOUT_ENV, "1");
                command.stdout(Stdio::piped());
            }
            let mut child = ChildGuard(command.spawn().expect("spawn child"));
            let mcp_processes = McpProcesses::wait_started(dir.path());
            wait_for_file(&dir.path().join("ready"));

            let signalled_at = Instant::now();
            child.signal("TERM");
            let status = child.wait_exit();
            assert!(signalled_at.elapsed() >= DEADLINE, "exited too early");
            assert_eq!(status.code(), Some(143), "stdout full: {fill_stdout}");
            // The application was told to shut down before it was ended.
            wait_for_file(&dir.path().join("signalled"));
            mcp_processes.assert_killed();
        }
    }

    #[test]
    fn repeated_signal_forces_exit_when_the_drain_hangs() {
        let dir = tempfile::tempdir().expect("create tempdir");
        let mut command = child_command("", dir.path());
        command.env(CHILD_MCP_ENV, "1");
        let mut child = ChildGuard(command.spawn().expect("spawn child"));
        let mcp_processes = McpProcesses::wait_started(dir.path());
        wait_for_file(&dir.path().join("ready"));

        child.signal("TERM");
        wait_for_file(&dir.path().join("signalled"));
        // systemd sends this straight after SIGTERM; it must not cut the drain short.
        child.signal("HUP");
        thread::sleep(DUPLICATE_SIGNAL_WINDOW + Duration::from_millis(200));
        assert!(child.0.try_wait().expect("poll child").is_none());

        child.signal("INT");
        let status = child.wait_exit();
        assert_eq!(status.signal(), None);
        assert_eq!(status.code(), Some(130));
        mcp_processes.assert_killed();
    }

    #[test]
    fn repeated_signal_forces_exit_after_the_terminal_is_closed() {
        let dir = tempfile::tempdir().expect("create tempdir");
        let mut child = ChildGuard(
            with_closable_output(child_command("", dir.path()))
                .spawn()
                .expect("spawn child"),
        );
        wait_for_file(&dir.path().join("ready"));
        child.close_output();

        child.signal("HUP");
        wait_for_file(&dir.path().join("signalled"));
        // Passes only if logging the first signal left the signal thread alive.
        thread::sleep(DUPLICATE_SIGNAL_WINDOW + Duration::from_millis(200));
        child.signal("TERM");
        assert_eq!(child.wait_exit().code(), Some(143));
    }

    #[test]
    fn hangup_stays_ignored_under_nohup() {
        let dir = tempfile::tempdir().expect("create tempdir");
        let mut child = ChildGuard(
            child_command("trap '' HUP;", dir.path())
                .spawn()
                .expect("spawn child"),
        );
        wait_for_file(&dir.path().join("ready"));

        child.signal("HUP");
        thread::sleep(Duration::from_millis(300));
        assert!(!dir.path().join("signalled").exists());
        assert!(child.0.try_wait().expect("poll child").is_none());

        child.signal("TERM");
        wait_for_file(&dir.path().join("signalled"));
    }
}
