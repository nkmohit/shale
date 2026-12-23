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

/// Resolves when the first termination signal arrives.
pub(crate) type TerminationSignalReceiver = oneshot::Receiver<()>;

/// Signals this close to the first one belong to the same request and do not
/// force an exit. systemd sends `SIGHUP` right after `SIGTERM` when it ends a
/// session, and a closing terminal can deliver `SIGHUP` from both the shell and
/// the kernel.
const DUPLICATE_SIGNAL_WINDOW: Duration = Duration::from_millis(500);

/// `SIG_IGN` from `<signal.h>`, which has this value on every Unix Shale supports.
const SIG_IGN: usize = 1;

unsafe extern "C" {
    #[link_name = "signal"]
    fn set_signal_disposition(signum: i32, handler: usize) -> usize;
    fn _exit(status: i32) -> !;
}

/// Installs the handlers and starts the thread that waits for signals.
///
/// The first signal resolves the returned receiver. A later one, after
/// [`DUPLICATE_SIGNAL_WINDOW`], ends the process immediately so that a hung
/// drain or UI thread can still be stopped. The thread is independent of the
/// engine runtime because that runtime is torn down during the drain.
///
/// After an error some signals may be left without effect, so the caller must
/// not carry on running.
pub(crate) fn watch() -> io::Result<TerminationSignalReceiver> {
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
                // Before anything else, so that nothing can keep the shutdown from
                // starting. The receiver is gone if the application is already quitting.
                let _ = first_signal_tx.send(());
                // A closed terminal fails this write; `init_logging` makes that harmless.
                tracing::info!(signal = first, "termination signal received; shutting down");

                let duplicates_end = tokio::time::Instant::now() + DUPLICATE_SIGNAL_WINDOW;
                let repeated = loop {
                    let signal = signals.recv().await;
                    if tokio::time::Instant::now() >= duplicates_end {
                        break signal;
                    }
                };
                // SAFETY: `_exit` takes a plain status and never returns. Unlike
                // `exit` it runs no exit handlers, which could block on the very
                // thread that the user is trying to get rid of.
                unsafe { _exit(128 + repeated) }
            });
        })?;
    Ok(first_signal_rx)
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
        crate::init_logging();
        let first_signal = watch().expect("install signal handlers");
        match std::env::var(CHILD_PROVIDER_URL_ENV) {
            Ok(provider_url) => {
                stream_until_signalled(&dir, provider_url, first_signal);
                // Returning would let the test harness print its result, which
                // fails when the parent has closed stdout.
                std::process::exit(0);
            }
            Err(_) => {
                fs::write(dir.join("ready"), "ready\n").expect("write ready");
                first_signal.blocking_recv().expect("first signal");
                fs::write(dir.join("signalled"), "signalled\n").expect("write signalled");
                // Stands for a drain that never finishes.
                thread::sleep(WAIT * 2);
            }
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

        // Ignores stdin EOF and SIGTERM, as does its own child.
        let script = format!(
            "trap '' TERM; sleep 300 & echo $! > '{0}/grandchild.pid'; echo $$ > '{0}/server.pid'; wait",
            dir.display()
        );
        send.send(AppCommand::SaveMcpServer {
            config: McpServerConfig {
                id: "stubborn".into(),
                name: "stubborn".into(),
                transport: McpTransport::Stdio {
                    command: "sh".into(),
                    args: vec!["-c".into(), script],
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
                CoreEvent::ConversationLoaded { tree } => {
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
        let mcp_pids = ["server.pid", "grandchild.pid"].map(|name| {
            wait_for_file(&dir.path().join(name))
                .parse::<u32>()
                .expect("parse pid")
        });
        assert!(mcp_pids.iter().all(|pid| process_exists(*pid)));
        thread::sleep(Duration::from_millis(300));

        if close_output {
            child.close_output();
        }
        child.signal(signal);
        let status = child.wait_exit();
        let survivors: Vec<u32> = mcp_pids
            .into_iter()
            .filter(|pid| process_exists(*pid))
            .collect();
        for pid in &survivors {
            send_signal("KILL", *pid);
        }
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
    fn repeated_signal_forces_exit_when_the_drain_hangs() {
        let dir = tempfile::tempdir().expect("create tempdir");
        let mut child = ChildGuard(child_command("", dir.path()).spawn().expect("spawn child"));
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
