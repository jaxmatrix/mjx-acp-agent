//! The terminal capability, backed by a real PTY.
//!
//! A pipe would be simpler, but most commands worth watching — test runners,
//! build tools — change their behaviour when stdout isn't a TTY: no colour, no
//! progress, sometimes different output entirely. A PTY means the browser sees
//! what a terminal would show.
//!
//! Output accounting follows Zed's `acp_thread::TerminalOutput`
//! (`reference/zed-acp/acp_thread/src/terminal.rs`): a byte budget, oldest
//! output discarded first, and a `truncated` flag once anything has been lost.

use std::collections::VecDeque;
use std::io::{Read, Write};
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use portable_pty::{CommandBuilder, NativePtySystem, PtySize, PtySystem};
use tokio::sync::watch;

use crate::{WorkspaceError, WorkspaceEvent};

/// How long to wait before flushing a coalesced PTY chunk to the browser.
/// ~one frame; enough to collapse a chatty build into fewer WebSocket writes.
const COALESCE_INTERVAL: Duration = Duration::from_millis(16);

/// Flush sooner than the tick if a single burst already fills this many bytes.
const COALESCE_FLUSH_BYTES: usize = 64 * 1024;

/// Cap on `TerminalOutput` bytes sitting in the events channel waiting to be
/// mirrored. The ring buffer already bounds what is *retained*; this bounds
/// what is *queued to send*. The reader blocks (backpressuring the PTY) when
/// the cap is reached.
const MAX_INFLIGHT_OUTPUT_BYTES: usize = 512 * 1024;

/// What a terminal's process ended with.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ExitStatus {
    /// Exit code, absent if the process was signalled.
    pub exit_code: Option<i32>,
    /// Signal name, absent on a normal exit.
    pub signal: Option<String>,
}

/// The bytes a terminal has produced, within its budget.
#[derive(Debug)]
struct Output {
    buffer: VecDeque<u8>,
    limit: usize,
    truncated: bool,
}

impl Output {
    fn new(limit: usize) -> Self {
        Self {
            buffer: VecDeque::new(),
            limit,
            truncated: false,
        }
    }

    /// Appends `chunk`, discarding the oldest bytes if that exceeds the budget.
    fn push(&mut self, chunk: &[u8]) {
        self.buffer.extend(chunk);
        while self.buffer.len() > self.limit {
            self.buffer.pop_front();
            self.truncated = true;
        }
    }

    /// The retained output as text.
    ///
    /// Dropping bytes off the front can leave a partial UTF-8 sequence, so the
    /// lossy decode is deliberate — the protocol wants a string, and the
    /// alternative is failing a read because of a character we already threw
    /// away.
    fn text(&self) -> String {
        let bytes: Vec<u8> = self.buffer.iter().copied().collect();
        String::from_utf8_lossy(&bytes).into_owned()
    }
}

/// One running (or finished) terminal.
struct Terminal {
    output: Arc<Mutex<Output>>,
    exit: watch::Receiver<Option<ExitStatus>>,
    /// Kills the process. `None` once it has been used or the process ended.
    killer: Mutex<Option<Box<dyn portable_pty::ChildKiller + Send + Sync>>>,
    /// Kept alive so the PTY isn't closed while the process still runs, and so
    /// an interactive terminal can be resized to the size the browser shows it
    /// at — a login prompt laid out for 120 columns in an 80-column pane wraps
    /// into nonsense.
    ///
    /// Behind a mutex only to make `Terminal` `Sync`: `MasterPty` is `Send`
    /// but not `Sync`, and the workspace is shared across connection tasks.
    master: Mutex<Box<dyn portable_pty::MasterPty + Send>>,
    /// The write half, present only on an interactive terminal.
    ///
    /// `None` is the *refusal*, not an absence: a terminal the agent asked for
    /// is one the agent owns, and nothing in ACP lets a client type into it. It
    /// is taken at creation rather than on demand because `take_writer` can only
    /// be called once, so a lazy version would need its own locking to be no
    /// more capable.
    writer: Mutex<Option<Box<dyn Write + Send>>>,
}

/// Every terminal belonging to one connection.
pub struct Terminals {
    terminals: Mutex<std::collections::HashMap<String, Arc<Terminal>>>,
    next_id: std::sync::atomic::AtomicU64,
    /// Bytes of [`WorkspaceEvent::TerminalOutput`] queued but not yet mirrored.
    output_inflight: Arc<AtomicUsize>,
}

impl Default for Terminals {
    fn default() -> Self {
        Self {
            terminals: Mutex::default(),
            next_id: std::sync::atomic::AtomicU64::new(0),
            output_inflight: Arc::new(AtomicUsize::new(0)),
        }
    }
}

impl Terminals {
    /// Builds a set that shares an in-flight byte counter with the event
    /// consumer, so the PTY reader can block when the socket falls behind.
    pub fn with_output_inflight(output_inflight: Arc<AtomicUsize>) -> Self {
        Self {
            terminals: Mutex::default(),
            next_id: std::sync::atomic::AtomicU64::new(0),
            output_inflight,
        }
    }

    /// Shared with the workspace event consumer so mirrored bytes release the
    /// reader's budget.
    pub fn output_inflight(&self) -> Arc<AtomicUsize> {
        self.output_inflight.clone()
    }
}

/// The default output budget when the agent doesn't ask for one. Matches the
/// size Zed uses.
const DEFAULT_OUTPUT_LIMIT: usize = 1024 * 1024;

/// What to start, and how the caller may drive it.
///
/// A struct rather than a longer argument list, so `interactive` is named at
/// every call site. A bare `true` in seventh position deciding whether a browser
/// may type into a process is not something a reader should have to count
/// commas to find.
pub struct TerminalSpec<'a> {
    /// Program name.
    pub command: &'a str,
    /// Arguments.
    pub args: &'a [String],
    /// Extra environment, on top of what this process inherits.
    pub env: &'a [(String, String)],
    /// Working directory. Already resolved; this type does no jailing.
    pub cwd: PathBuf,
    /// How much output to retain, defaulting to [`DEFAULT_OUTPUT_LIMIT`].
    pub output_byte_limit: Option<usize>,
    /// Whether anything may be written to it.
    ///
    /// False for every terminal the *agent* asks for, and true only for a login
    /// flow this server started on the operator's behalf. The difference is the
    /// whole security boundary: a browser that could write to any terminal would
    /// be a shell, on a viewer that has no authentication of its own.
    pub interactive: bool,
}

impl Terminals {
    /// Starts a terminal and begins streaming its output.
    ///
    /// `events` receives an incremental chunk per read, so the browser can show
    /// output as it appears rather than only when the process exits.
    pub fn create(
        &self,
        spec: TerminalSpec<'_>,
        events: tokio::sync::mpsc::UnboundedSender<WorkspaceEvent>,
    ) -> Result<String, WorkspaceError> {
        let TerminalSpec {
            command,
            args,
            env,
            cwd,
            output_byte_limit,
            interactive,
        } = spec;
        let id = format!(
            "term-{}",
            self.next_id
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        );

        let pty = NativePtySystem::default()
            .openpty(PtySize {
                rows: 24,
                cols: 120,
                pixel_width: 0,
                pixel_height: 0,
            })
            .map_err(|err| WorkspaceError::Terminal(err.to_string()))?;

        let mut builder = CommandBuilder::new(command);
        builder.args(args);
        builder.cwd(&cwd);
        for (name, value) in env {
            builder.env(name, value);
        }

        let mut child = pty
            .slave
            .spawn_command(builder)
            .map_err(|err| WorkspaceError::Terminal(format!("could not run `{command}`: {err}")))?;

        // The slave handle must be dropped or the reader below never sees EOF:
        // this process would still be holding the other end open after the
        // child exits.
        drop(pty.slave);

        let mut reader = pty
            .master
            .try_clone_reader()
            .map_err(|err| WorkspaceError::Terminal(err.to_string()))?;

        let writer = if interactive {
            Some(
                pty.master
                    .take_writer()
                    .map_err(|err| WorkspaceError::Terminal(err.to_string()))?,
            )
        } else {
            None
        };

        let output = Arc::new(Mutex::new(Output::new(
            output_byte_limit.unwrap_or(DEFAULT_OUTPUT_LIMIT).max(1),
        )));
        let killer = child.clone_killer();
        let (exit_tx, exit_rx) = watch::channel(None);

        // Announce before the reader starts. A fast command can produce output
        // in the microseconds between spawning and returning, and a client that
        // received output for a terminal it had never heard of would have
        // nowhere to put it.
        let _ = events.send(WorkspaceEvent::TerminalCreated {
            terminal_id: id.clone(),
            command: command.to_string(),
            args: args.to_vec(),
            cwd: cwd.display().to_string(),
        });

        // portable-pty is a blocking API, so the reader and the waiter each get
        // a blocking thread rather than being polled. A third tick thread
        // flushes coalesced output every ~16 ms so a chatty build collapses
        // into fewer WebSocket writes without delaying a quiet prompt by more
        // than one frame.
        let (output_done_tx, output_done_rx) = std::sync::mpsc::channel::<()>();
        {
            let output = output.clone();
            let events_reader = events.clone();
            let id_reader = id.clone();
            let inflight_reader = self.output_inflight.clone();
            let pending = Arc::new(Mutex::new(CoalesceBuffer::default()));
            let pending_reader = pending.clone();
            let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let stop_tick = stop.clone();

            std::thread::spawn(move || {
                let mut buffer = [0u8; 8192];
                loop {
                    match reader.read(&mut buffer) {
                        Ok(0) | Err(_) => break,
                        Ok(n) => {
                            let chunk = &buffer[..n];
                            let truncated = {
                                let mut output =
                                    output.lock().unwrap_or_else(|e| e.into_inner());
                                output.push(chunk);
                                output.truncated
                            };
                            let mut pending =
                                pending_reader.lock().unwrap_or_else(|e| e.into_inner());
                            pending.bytes.extend_from_slice(chunk);
                            pending.truncated = truncated;
                            let overflow = pending.bytes.len() >= COALESCE_FLUSH_BYTES;
                            drop(pending);
                            if overflow
                                && !flush_coalesced(
                                    &pending_reader,
                                    &inflight_reader,
                                    &events_reader,
                                    &id_reader,
                                )
                            {
                                break;
                            }
                        }
                    }
                }
                // Final flush before anyone is told the process is done, so a
                // client waiting on TerminalExit never races an empty buffer.
                let _ = flush_coalesced(
                    &pending_reader,
                    &inflight_reader,
                    &events_reader,
                    &id_reader,
                );
                stop.store(true, Ordering::Relaxed);
                let _ = output_done_tx.send(());
            });

            let inflight_tick = self.output_inflight.clone();
            let events_tick = events.clone();
            let id_tick = id.clone();
            std::thread::spawn(move || {
                while !stop_tick.load(Ordering::Relaxed) {
                    std::thread::sleep(COALESCE_INTERVAL);
                    if !flush_coalesced(&pending, &inflight_tick, &events_tick, &id_tick) {
                        break;
                    }
                }
                let _ = flush_coalesced(&pending, &inflight_tick, &events_tick, &id_tick);
            });
        }

        {
            let id = id.clone();
            std::thread::spawn(move || {
                let status = match child.wait() {
                    Ok(status) => exit_status(&status),
                    Err(err) => ExitStatus {
                        exit_code: None,
                        signal: Some(err.to_string()),
                    },
                };
                // Prefer waiting for the reader's final flush; time out so a
                // stuck reader cannot hide the exit forever.
                let _ = output_done_rx.recv_timeout(Duration::from_secs(5));
                let _ = events.send(WorkspaceEvent::TerminalExit {
                    terminal_id: id,
                    status: status.clone(),
                });
                let _ = exit_tx.send(Some(status));
            });
        }

        self.terminals
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(
                id.clone(),
                Arc::new(Terminal {
                    output,
                    exit: exit_rx,
                    killer: Mutex::new(Some(killer)),
                    master: Mutex::new(pty.master),
                    writer: Mutex::new(writer),
                }),
            );

        Ok(id)
    }

    /// The output so far, whether the process has exited, and whether anything
    /// was discarded.
    pub fn output(&self, id: &str) -> Result<(String, bool, Option<ExitStatus>), WorkspaceError> {
        let terminal = self.get(id)?;
        let (text, truncated) = {
            let output = terminal.output.lock().unwrap_or_else(|e| e.into_inner());
            (output.text(), output.truncated)
        };
        Ok((text, truncated, terminal.exit.borrow().clone()))
    }

    /// Waits for the process to exit, returning immediately if it already has.
    pub async fn wait_for_exit(&self, id: &str) -> Result<ExitStatus, WorkspaceError> {
        let mut exit = self.get(id)?.exit.clone();
        loop {
            if let Some(status) = exit.borrow().clone() {
                return Ok(status);
            }
            if exit.changed().await.is_err() {
                // The waiter thread went away without reporting; treat it as an
                // unknown exit rather than hanging the agent forever.
                return Ok(ExitStatus::default());
            }
        }
    }

    /// Writes to an interactive terminal's stdin.
    ///
    /// Refused on any other, with [`WorkspaceError::NotInteractive`] rather than
    /// a generic failure: "this terminal does not take input" and "there is no
    /// such terminal" are different answers, and only the first means the caller
    /// asked for the wrong thing.
    pub fn write(&self, id: &str, bytes: &[u8]) -> Result<(), WorkspaceError> {
        let terminal = self.get(id)?;
        let mut writer = terminal.writer.lock().unwrap_or_else(|e| e.into_inner());
        let Some(writer) = writer.as_mut() else {
            return Err(WorkspaceError::NotInteractive(id.to_string()));
        };
        writer
            .write_all(bytes)
            .and_then(|()| writer.flush())
            .map_err(|err| WorkspaceError::Terminal(err.to_string()))
    }

    /// Tells the PTY how large the browser is showing it.
    ///
    /// Allowed on any terminal, unlike [`Terminals::write`]. Size is not input:
    /// the worst a wrong one does is make output wrap badly, and a terminal the
    /// agent started is still one the browser has to render.
    pub fn resize(&self, id: &str, rows: u16, cols: u16) -> Result<(), WorkspaceError> {
        // A zero in either dimension means the browser has not laid the pane out
        // yet. Passing it through would tell the process it has no screen.
        if rows == 0 || cols == 0 {
            return Ok(());
        }
        let terminal = self.get(id)?;
        terminal
            .master
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .resize(PtySize {
                rows,
                cols,
                pixel_width: 0,
                pixel_height: 0,
            })
            .map_err(|err| WorkspaceError::Terminal(err.to_string()))
    }

    /// Signals the process. Killing an already-dead terminal is not an error.
    pub fn kill(&self, id: &str) -> Result<(), WorkspaceError> {
        let terminal = self.get(id)?;
        let mut killer = terminal.killer.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(mut killer) = killer.take() {
            let _ = killer.kill();
        }
        Ok(())
    }

    /// Drops the terminal. Its output is no longer readable.
    ///
    /// The process is killed first: an agent that releases a terminal without
    /// waiting for it would otherwise leave a build running with nobody
    /// watching.
    pub fn release(&self, id: &str) -> Result<(), WorkspaceError> {
        let _ = self.kill(id);
        self.terminals
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(id);
        Ok(())
    }

    /// Kills everything. Called when the connection ends.
    pub fn release_all(&self) {
        let ids: Vec<String> = self
            .terminals
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .keys()
            .cloned()
            .collect();
        for id in ids {
            let _ = self.release(&id);
        }
    }

    fn get(&self, id: &str) -> Result<Arc<Terminal>, WorkspaceError> {
        self.terminals
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(id)
            .cloned()
            .ok_or_else(|| WorkspaceError::NoSuchTerminal(id.to_string()))
    }
}

/// Splits a process exit into the protocol's code/signal pair.
fn exit_status(status: &portable_pty::ExitStatus) -> ExitStatus {
    // portable-pty reports a signal death as a non-zero code on Unix, so the
    // code is always what we have to go on.
    ExitStatus {
        exit_code: i32::try_from(status.exit_code()).ok(),
        signal: None,
    }
}

#[derive(Default)]
struct CoalesceBuffer {
    bytes: Vec<u8>,
    truncated: bool,
}

/// Sends any buffered PTY bytes as one `TerminalOutput`, honouring the
/// in-flight cap. Returns `false` when the events channel is gone.
fn flush_coalesced(
    pending: &Mutex<CoalesceBuffer>,
    inflight: &AtomicUsize,
    events: &tokio::sync::mpsc::UnboundedSender<WorkspaceEvent>,
    id: &str,
) -> bool {
    let (chunk, truncated) = {
        let mut pending = pending.lock().unwrap_or_else(|e| e.into_inner());
        if pending.bytes.is_empty() {
            return true;
        }
        (std::mem::take(&mut pending.bytes), pending.truncated)
    };
    while inflight.load(Ordering::Relaxed) + chunk.len() > MAX_INFLIGHT_OUTPUT_BYTES {
        std::thread::sleep(Duration::from_millis(1));
    }
    inflight.fetch_add(chunk.len(), Ordering::Relaxed);
    events
        .send(WorkspaceEvent::TerminalOutput {
            terminal_id: id.to_string(),
            chunk,
            truncated,
        })
        .is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn channel() -> (
        tokio::sync::mpsc::UnboundedSender<WorkspaceEvent>,
        tokio::sync::mpsc::UnboundedReceiver<WorkspaceEvent>,
    ) {
        tokio::sync::mpsc::unbounded_channel()
    }

    fn cwd() -> PathBuf {
        std::env::temp_dir().canonicalize().unwrap()
    }

    /// Waits until a terminal's retained output contains `needle`.
    ///
    /// A process exiting does not mean its output has been read: the reader is
    /// a separate thread, and asserting on `output()` the instant `wait_for_exit`
    /// returns is a race.
    async fn output_containing(terminals: &Terminals, id: &str, needle: &str) -> String {
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        loop {
            let (output, _, _) = terminals.output(id).unwrap();
            if output.contains(needle) {
                return output;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "{needle:?} never appeared; got {output:?}"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    #[tokio::test]
    async fn runs_a_command_and_collects_its_output() {
        let terminals = Terminals::default();
        let (tx, _rx) = channel();
        let id = terminals
            .create(
                TerminalSpec {
                    command: "echo",
                    args: &["hello".into()],
                    env: &[],
                    cwd: cwd(),
                    output_byte_limit: None,
                    interactive: false,
                },
                tx,
            )
            .unwrap();

        let status = terminals.wait_for_exit(&id).await.unwrap();
        assert_eq!(status.exit_code, Some(0));

        output_containing(&terminals, &id, "hello").await;
        let (_, truncated, exit) = terminals.output(&id).unwrap();
        assert!(!truncated);
        assert_eq!(exit.unwrap().exit_code, Some(0));
    }

    #[tokio::test]
    async fn output_is_streamed_incrementally_not_only_at_exit() {
        let terminals = Terminals::default();
        let (tx, mut rx) = channel();
        let id = terminals
            .create(
                TerminalSpec {
                    command: "echo",
                    args: &["streamed".into()],
                    env: &[],
                    cwd: cwd(),
                    output_byte_limit: None,
                    interactive: false,
                },
                tx,
            )
            .unwrap();

        let mut streamed = Vec::new();
        let mut saw_exit = false;

        // Read until both have arrived rather than stopping at the exit event.
        // The reader and the waiter are independent threads, so nothing orders
        // the last output chunk before the exit — a test that assumed
        // otherwise would pass or fail depending on scheduling.
        let collected = tokio::time::timeout(Duration::from_secs(10), async {
            while let Some(event) = rx.recv().await {
                match event {
                    WorkspaceEvent::TerminalOutput { chunk, .. } => streamed.extend(chunk),
                    WorkspaceEvent::TerminalExit { .. } => saw_exit = true,
                    _ => {}
                }
                if saw_exit && !streamed.is_empty() {
                    return;
                }
            }
        })
        .await;

        assert!(collected.is_ok(), "timed out; saw_exit={saw_exit}");
        assert!(saw_exit, "no exit event");
        assert!(
            String::from_utf8_lossy(&streamed).contains("streamed"),
            "output never arrived as chunks: {:?}",
            String::from_utf8_lossy(&streamed)
        );
        let _ = id;
    }

    #[tokio::test]
    async fn a_chatty_command_coalesces_output_events() {
        let terminals = Terminals::default();
        let (tx, mut rx) = channel();
        // 200 KiB of printable bytes forces many 8 KiB PTY reads. Null bytes
        // through a PTY are unreliable, so translate them first.
        let id = terminals
            .create(
                TerminalSpec {
                    command: "sh",
                    args: &["-c".into(), "dd if=/dev/zero bs=1024 count=200 status=none | tr '\\0' a".into()],
                    env: &[],
                    cwd: cwd(),
                    output_byte_limit: Some(512 * 1024),
                    interactive: false,
                },
                tx,
            )
            .unwrap();

        let mut output_events = 0usize;
        let mut total_bytes = 0usize;
        let release = |terminals: &Terminals, n: usize| {
            terminals
                .output_inflight()
                .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |c| {
                    Some(c.saturating_sub(n))
                })
                .ok();
        };
        let collected = tokio::time::timeout(Duration::from_secs(15), async {
            while let Some(event) = rx.recv().await {
                match event {
                    WorkspaceEvent::TerminalOutput { chunk, .. } => {
                        let n = chunk.len();
                        total_bytes += n;
                        output_events += 1;
                        release(&terminals, n);
                    }
                    WorkspaceEvent::TerminalExit { .. } => {
                        // The coalesce tick may still hold a tail after exit.
                        tokio::time::sleep(COALESCE_INTERVAL + Duration::from_millis(20)).await;
                        while let Ok(event) = rx.try_recv() {
                            if let WorkspaceEvent::TerminalOutput { chunk, .. } = event {
                                let n = chunk.len();
                                total_bytes += n;
                                output_events += 1;
                                release(&terminals, n);
                            }
                        }
                        return;
                    }
                    _ => {}
                }
            }
        })
        .await;

        assert!(collected.is_ok(), "timed out collecting coalesced output");
        // A PTY may insert a trailing newline; require the payload, not an
        // exact length.
        assert!(
            total_bytes >= 200 * 1024,
            "lost bytes while coalescing: got {total_bytes}"
        );
        assert!(
            output_events < 25,
            "expected coalescing to cut well below one-event-per-read; got {output_events}"
        );
        let _ = id;
    }

    #[tokio::test]
    async fn a_failing_command_reports_its_exit_code() {
        let terminals = Terminals::default();
        let (tx, _rx) = channel();
        let id = terminals
            .create(
                TerminalSpec {
                    command: "sh",
                    args: &["-c".into(), "exit 3".into()],
                    env: &[],
                    cwd: cwd(),
                    output_byte_limit: None,
                    interactive: false,
                },
                tx,
            )
            .unwrap();
        assert_eq!(
            terminals.wait_for_exit(&id).await.unwrap().exit_code,
            Some(3)
        );
    }

    #[tokio::test]
    async fn the_environment_and_working_directory_are_honoured() {
        let terminals = Terminals::default();
        let (tx, _rx) = channel();
        let id = terminals
            .create(
                TerminalSpec {
                    command: "sh",
                    args: &["-c".into(), "echo $MJX_TERM_TEST; pwd".into()],
                    env: &[("MJX_TERM_TEST".into(), "set".into())],
                    cwd: cwd(),
                    output_byte_limit: None,
                    interactive: false,
                },
                tx,
            )
            .unwrap();

        terminals.wait_for_exit(&id).await.unwrap();
        let output = output_containing(&terminals, &id, &cwd().display().to_string()).await;
        assert!(output.contains("set"), "env not honoured: {output:?}");
    }

    #[tokio::test]
    async fn output_beyond_the_byte_limit_is_truncated_from_the_front() {
        let terminals = Terminals::default();
        let (tx, _rx) = channel();
        // Far more output than the 64-byte budget allows.
        let id = terminals
            .create(
                TerminalSpec {
                    command: "sh",
                    args: &[
                        "-c".into(),
                        "for i in $(seq 1 500); do echo line$i; done".into(),
                    ],
                    env: &[],
                    cwd: cwd(),
                    output_byte_limit: Some(64),
                    interactive: false,
                },
                tx,
            )
            .unwrap();

        terminals.wait_for_exit(&id).await.unwrap();
        // The reader thread may still be draining after the process exits.
        output_containing(&terminals, &id, "line500").await;

        let (output, truncated, _) = terminals.output(&id).unwrap();
        assert!(truncated, "the truncation flag was never set");
        assert!(
            output.len() <= 64,
            "kept {} bytes of a 64 budget",
            output.len()
        );
        // The *end* is what survives: recent output is the useful part.
        assert!(output.contains("line500"), "{output:?}");
        assert!(!output.contains("line1\n"), "{output:?}");
    }

    #[tokio::test]
    async fn a_long_running_process_can_be_killed() {
        let terminals = Terminals::default();
        let (tx, _rx) = channel();
        let id = terminals
            .create(
                TerminalSpec {
                    command: "sleep",
                    args: &["60".into()],
                    env: &[],
                    cwd: cwd(),
                    output_byte_limit: None,
                    interactive: false,
                },
                tx,
            )
            .unwrap();

        terminals.kill(&id).unwrap();
        let status = tokio::time::timeout(Duration::from_secs(10), terminals.wait_for_exit(&id))
            .await
            .expect("kill did not take effect")
            .unwrap();
        assert_ne!(
            status.exit_code,
            Some(0),
            "a killed process exited cleanly?"
        );

        // Killing twice is not an error.
        assert!(terminals.kill(&id).is_ok());
    }

    #[tokio::test]
    async fn releasing_forgets_the_terminal() {
        let terminals = Terminals::default();
        let (tx, _rx) = channel();
        let id = terminals
            .create(
                TerminalSpec {
                    command: "echo",
                    args: &["x".into()],
                    env: &[],
                    cwd: cwd(),
                    output_byte_limit: None,
                    interactive: false,
                },
                tx,
            )
            .unwrap();

        terminals.wait_for_exit(&id).await.unwrap();
        terminals.release(&id).unwrap();

        assert!(matches!(
            terminals.output(&id),
            Err(WorkspaceError::NoSuchTerminal(_))
        ));
    }

    #[tokio::test]
    async fn an_unknown_terminal_id_is_an_error_not_a_panic() {
        let terminals = Terminals::default();
        assert!(matches!(
            terminals.output("nope"),
            Err(WorkspaceError::NoSuchTerminal(_))
        ));
        assert!(terminals.wait_for_exit("nope").await.is_err());
    }

    #[tokio::test]
    async fn a_command_that_does_not_exist_fails_with_its_name() {
        let terminals = Terminals::default();
        let (tx, _rx) = channel();
        let result = terminals.create(
            TerminalSpec {
                command: "mjx-no-such-command",
                args: &[],
                env: &[],
                cwd: cwd(),
                output_byte_limit: None,
                interactive: false,
            },
            tx,
        );
        let Err(err) = result else {
            panic!("spawning a nonexistent command should fail");
        };
        assert!(err.to_string().contains("mjx-no-such-command"), "{err}");
    }

    #[tokio::test]
    async fn an_interactive_terminal_reads_what_is_written_to_it() {
        let terminals = Terminals::default();
        let (tx, _rx) = channel();
        // `cat` is the smallest thing that proves the write reached the far end:
        // it echoes stdin back, so the bytes come out through the same reader
        // the browser is watching.
        let id = terminals
            .create(
                TerminalSpec {
                    command: "cat",
                    args: &[],
                    env: &[],
                    cwd: cwd(),
                    output_byte_limit: None,
                    interactive: true,
                },
                tx,
            )
            .unwrap();

        terminals
            .write(&id, b"a-secret-typed-by-the-operator\n")
            .unwrap();

        // A PTY echoes as well as `cat` doing so, which is exactly what a login
        // prompt relies on; either copy proves the write landed.
        output_containing(&terminals, &id, "a-secret-typed-by-the-operator").await;
        terminals.kill(&id).unwrap();
    }

    #[tokio::test]
    async fn a_terminal_the_agent_owns_takes_no_input() {
        // The security boundary. Every terminal `terminal/create` produces is
        // built this way, and a browser that could type into one would be a
        // shell on a server with no authentication of its own.
        let terminals = Terminals::default();
        let (tx, _rx) = channel();
        let id = terminals
            .create(
                TerminalSpec {
                    command: "sleep",
                    args: &["60".into()],
                    env: &[],
                    cwd: cwd(),
                    output_byte_limit: None,
                    interactive: false,
                },
                tx,
            )
            .unwrap();

        let err = terminals.write(&id, b"whoami\n").unwrap_err();
        assert!(matches!(err, WorkspaceError::NotInteractive(_)), "{err}");
        // Refused, not absent: the caller asked for the wrong thing, and
        // asking again will not change the answer.
        assert_eq!(err.code(), -32602);
        terminals.kill(&id).unwrap();
    }

    #[tokio::test]
    async fn writing_to_a_terminal_that_is_gone_says_so() {
        let terminals = Terminals::default();
        let err = terminals.write("term-999", b"x").unwrap_err();
        assert!(matches!(err, WorkspaceError::NoSuchTerminal(_)), "{err}");
        assert_eq!(err.code(), -32002, "absent, not refused");
    }

    #[tokio::test]
    async fn a_terminal_can_be_told_the_size_it_is_shown_at() {
        let terminals = Terminals::default();
        let (tx, _rx) = channel();
        let id = terminals
            .create(
                TerminalSpec {
                    command: "sh",
                    args: &["-c".into(), "sleep 60".into()],
                    env: &[],
                    cwd: cwd(),
                    output_byte_limit: None,
                    interactive: true,
                },
                tx,
            )
            .unwrap();

        terminals.resize(&id, 40, 100).unwrap();
        // A pane that has not been laid out yet reports zero. Passing that on
        // would tell the process it has no screen, so it is ignored rather than
        // refused — the browser is not doing anything wrong.
        terminals.resize(&id, 0, 0).unwrap();

        assert!(terminals.resize("term-999", 40, 100).is_err());
        terminals.kill(&id).unwrap();
    }

    #[test]
    fn the_output_buffer_keeps_the_tail_within_budget() {
        let mut output = Output::new(5);
        output.push(b"abc");
        assert!(!output.truncated);
        assert_eq!(output.text(), "abc");

        output.push(b"defg");
        assert!(output.truncated);
        assert_eq!(output.text(), "cdefg", "the newest bytes must survive");
    }

    #[test]
    fn a_partial_character_left_by_truncation_does_not_fail_the_read() {
        // Dropping bytes off the front can cut a multi-byte character in half.
        let mut output = Output::new(3);
        output.push("é".as_bytes()); // two bytes
        output.push(b"xy");
        assert!(output.truncated);
        // Lossy rather than an error: the byte is already gone.
        assert!(output.text().ends_with("xy"));
    }
}
