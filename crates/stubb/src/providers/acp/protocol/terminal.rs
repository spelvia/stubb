//! Commands the agent runs through its client: ACP's `terminal/*` requests.
//!
//! Each terminal is a process Stubb starts for the agent, in its own process
//! group, so stopping it also stops what it started. Its output is kept up
//! to a limit and streamed to the tool call that shows it. A terminal the
//! agent released keeps its output, because the tool call may still name it.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, Weak};
use std::time::Duration;

use agent_client_protocol as sdk;
use agent_client_protocol::v1::schema as wire;
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::process::{Child, Command};
use tokio::sync::{Notify, broadcast, watch};

use crate::process::Environment;
use crate::session;
use crate::turn::Delta;

/// Output kept for a terminal whose request sets no limit, and the most
/// streamed live from any terminal.
const DEFAULT_OUTPUT_LIMIT: usize = 1024 * 1024;
/// How long a finished command's output is still awaited: a program it left
/// running in the background can hold it open for ever.
const DRAIN_GRACE: Duration = Duration::from_millis(500);
/// Released terminals whose output is kept.
const RELEASED_KEPT: usize = 32;

type Answer<T> = std::result::Result<T, sdk::Error>;

/// What terminal processes start with: the same as the agent.
#[derive(Debug, Clone)]
pub(in crate::providers::acp) struct Host {
    pub(in crate::providers::acp) environment: Environment,
    pub(in crate::providers::acp) env: Vec<(String, String)>,
}

/// The terminals of one connection.
pub(in crate::providers::acp) struct Terminals {
    /// `None` when the session offers no terminals.
    host: Option<Host>,
    events: broadcast::Sender<session::Event>,
    entries: Mutex<BTreeMap<u64, Entry>>,
    next: AtomicU64,
}

struct Entry {
    terminal: Arc<Terminal>,
    released: bool,
}

struct Terminal {
    command: String,
    cwd: PathBuf,
    buffer: Mutex<Buffer>,
    exit: watch::Sender<Option<wire::TerminalExitStatus>>,
    kill: Notify,
}

#[derive(Default)]
struct Buffer {
    text: String,
    truncated: bool,
    limit: usize,
    /// Bytes already streamed to the tool call.
    streamed: usize,
    /// The turn and tool call the output belongs to.
    link: Option<(String, String)>,
}

/// A terminal as a tool call shows it.
pub(in crate::providers::acp) struct Snapshot {
    pub(in crate::providers::acp) command: String,
    pub(in crate::providers::acp) cwd: PathBuf,
    pub(in crate::providers::acp) output: String,
    pub(in crate::providers::acp) exit_code: Option<i32>,
}

impl std::fmt::Debug for Terminals {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Terminals").finish_non_exhaustive()
    }
}

impl Drop for Terminals {
    fn drop(&mut self) {
        self.kill_all();
    }
}

impl Terminals {
    pub(in crate::providers::acp) fn new(
        host: Option<Host>,
        events: broadcast::Sender<session::Event>,
    ) -> Self {
        Self {
            host,
            events,
            entries: Mutex::new(BTreeMap::new()),
            next: AtomicU64::new(1),
        }
    }

    pub(in crate::providers::acp) fn offered(&self) -> bool {
        self.host.is_some()
    }

    fn entries(&self) -> MutexGuard<'_, BTreeMap<u64, Entry>> {
        self.entries.lock().expect("terminals lock")
    }

    /// `terminal/create`: starts the command, in `cwd` unless the request
    /// names a folder.
    pub(in crate::providers::acp) fn create(
        &self,
        request: &wire::CreateTerminalRequest,
        cwd: Option<PathBuf>,
    ) -> Answer<wire::CreateTerminalResponse> {
        let host = self
            .host
            .as_ref()
            .ok_or_else(sdk::Error::method_not_found)?;
        let cwd = request
            .cwd
            .clone()
            .or(cwd)
            .filter(|cwd| cwd.is_absolute())
            .ok_or_else(|| {
                sdk::Error::invalid_params().data("cwd must be an absolute path".to_owned())
            })?;
        let mut command = command(request);
        command
            .current_dir(&cwd)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        #[cfg(unix)]
        command.process_group(0);
        crate::process::die_with_parent(&mut command);
        host.environment.apply(&mut command);
        for (name, value) in &host.env {
            command.env(name, value);
        }
        for variable in &request.env {
            command.env(&variable.name, &variable.value);
        }
        let child = command
            .spawn()
            .map_err(|error| sdk::Error::internal_error().data(error.to_string()))?;
        let shown = std::iter::once(request.command.as_str())
            .chain(request.args.iter().map(String::as_str))
            .collect::<Vec<_>>()
            .join(" ");
        let terminal = Arc::new(Terminal {
            command: shown,
            cwd,
            buffer: Mutex::new(Buffer {
                limit: request
                    .output_byte_limit
                    .map_or(DEFAULT_OUTPUT_LIMIT, |limit| {
                        usize::try_from(limit).unwrap_or(usize::MAX)
                    }),
                ..Buffer::default()
            }),
            exit: watch::channel(None).0,
            kill: Notify::new(),
        });
        tokio::spawn(run(child, Arc::clone(&terminal), self.events.clone()));
        let number = self.next.fetch_add(1, Ordering::Relaxed);
        self.entries().insert(
            number,
            Entry {
                terminal,
                released: false,
            },
        );
        Ok(wire::CreateTerminalResponse::new(terminal_id(number)))
    }

    /// The terminal the agent names, unless it released it.
    fn get(&self, id: &wire::TerminalId) -> Answer<Arc<Terminal>> {
        if !self.offered() {
            return Err(sdk::Error::method_not_found());
        }
        number(&id.0)
            .and_then(|number| {
                self.entries()
                    .get(&number)
                    .filter(|entry| !entry.released)
                    .map(|entry| Arc::clone(&entry.terminal))
            })
            .ok_or_else(|| {
                sdk::Error::new(
                    sdk::ErrorCode::RESOURCE_NOT_FOUND,
                    format!("no terminal {}", id.0),
                )
            })
    }

    /// `terminal/output`: the output so far, and how the command ended.
    pub(in crate::providers::acp) fn output(
        &self,
        id: &wire::TerminalId,
    ) -> Answer<wire::TerminalOutputResponse> {
        let terminal = self.get(id)?;
        // The status first: output that arrives in between is then included.
        let status = terminal.exit.borrow().clone();
        let buffer = terminal.buffer();
        Ok(
            wire::TerminalOutputResponse::new(buffer.text.clone(), buffer.truncated)
                .exit_status(status),
        )
    }

    /// `terminal/wait_for_exit`: resolves once the command ended.
    pub(in crate::providers::acp) fn wait(
        &self,
        id: &wire::TerminalId,
    ) -> Answer<impl Future<Output = Answer<wire::WaitForTerminalExitResponse>> + use<>> {
        let mut exit = self.get(id)?.exit.subscribe();
        Ok(async move {
            let status = exit
                .wait_for(Option::is_some)
                .await
                .map_err(|_| sdk::Error::internal_error())?
                .clone()
                .unwrap_or_default();
            Ok(wire::WaitForTerminalExitResponse::new(status))
        })
    }

    /// `terminal/kill`: stops the command; its output stays readable.
    pub(in crate::providers::acp) fn kill(
        &self,
        id: &wire::TerminalId,
    ) -> Answer<wire::KillTerminalResponse> {
        self.get(id)?.kill.notify_one();
        Ok(wire::KillTerminalResponse::new())
    }

    /// `terminal/release`: stops the command and forgets the terminal, but
    /// for what a tool call shows of it.
    pub(in crate::providers::acp) fn release(
        &self,
        id: &wire::TerminalId,
    ) -> Answer<wire::ReleaseTerminalResponse> {
        self.get(id)?.kill.notify_one();
        let mut entries = self.entries();
        if let Some(entry) = number(&id.0).and_then(|number| entries.get_mut(&number)) {
            entry.released = true;
        }
        let released: Vec<u64> = entries
            .iter()
            .filter(|(_, entry)| entry.released)
            .map(|(number, _)| *number)
            .collect();
        for number in released.iter().rev().skip(RELEASED_KEPT) {
            entries.remove(number);
        }
        Ok(wire::ReleaseTerminalResponse::new())
    }

    fn shown(&self, id: &str) -> Option<Arc<Terminal>> {
        let entries = self.entries();
        Some(Arc::clone(&entries.get(&number(id)?)?.terminal))
    }

    /// Streams the terminal's output, from its start, to a tool call that
    /// was already announced.
    pub(in crate::providers::acp) fn link(&self, id: &str, turn_id: &str, item_id: &str) {
        if let Some(terminal) = self.shown(id) {
            let mut buffer = terminal.buffer();
            if buffer.link.is_none() {
                buffer.link = Some((turn_id.to_owned(), item_id.to_owned()));
                let text = buffer.text.clone();
                buffer.stream(&text, &self.events);
            }
        }
    }

    /// Stops streaming, before the tool call ends, and returns the
    /// terminal's final state.
    pub(in crate::providers::acp) fn finish(&self, id: &str) -> Option<Snapshot> {
        let terminal = self.shown(id)?;
        let exit_code = terminal
            .exit
            .borrow()
            .as_ref()
            .and_then(|status| status.exit_code)
            .and_then(|code| i32::try_from(code).ok());
        let mut buffer = terminal.buffer();
        buffer.link = None;
        // Nothing may follow the item's end.
        buffer.streamed = usize::MAX;
        Some(Snapshot {
            command: terminal.command.clone(),
            cwd: terminal.cwd.clone(),
            output: buffer.text.clone(),
            exit_code,
        })
    }

    /// Stops every command, when the session ends.
    pub(in crate::providers::acp) fn kill_all(&self) {
        for entry in self.entries().values() {
            entry.terminal.kill.notify_one();
        }
    }
}

fn terminal_id(number: u64) -> String {
    format!("terminal-{number}")
}

fn number(id: &str) -> Option<u64> {
    id.strip_prefix("terminal-")?.parse().ok()
}

/// The process for a request. Agents send either a program with its
/// arguments, or a whole command line without any, which needs a shell.
fn command(request: &wire::CreateTerminalRequest) -> Command {
    if !request.args.is_empty() || Path::new(&request.command).is_file() {
        let mut command = Command::new(&request.command);
        command.args(&request.args);
        return command;
    }
    #[cfg(windows)]
    let (shell, flag) = ("cmd", "/C");
    #[cfg(not(windows))]
    let (shell, flag) = ("/bin/sh", "-c");
    let mut command = Command::new(shell);
    command.arg(flag).arg(&request.command);
    command
}

impl Terminal {
    fn buffer(&self) -> MutexGuard<'_, Buffer> {
        self.buffer.lock().expect("terminal lock")
    }
}

impl Buffer {
    fn push(&mut self, text: &str, events: &broadcast::Sender<session::Event>) {
        if text.is_empty() {
            return;
        }
        if self.link.is_some() {
            self.stream(text, events);
        }
        self.text.push_str(text);
        if self.text.len() > self.limit {
            let mut cut = self.text.len() - self.limit;
            while !self.text.is_char_boundary(cut) {
                cut += 1;
            }
            self.text.drain(..cut);
            self.truncated = true;
        }
    }

    fn stream(&mut self, text: &str, events: &broadcast::Sender<session::Event>) {
        let Some((turn_id, item_id)) = &self.link else {
            return;
        };
        if text.is_empty() || self.streamed >= DEFAULT_OUTPUT_LIMIT {
            return;
        }
        self.streamed += text.len();
        let _ = events.send(session::Event::ItemDelta {
            turn_id: turn_id.clone(),
            item_id: item_id.clone(),
            delta: Delta::Output {
                text: text.to_owned(),
            },
        });
    }
}

/// Follows one command until it ended and its output was read.
async fn run(mut child: Child, terminal: Arc<Terminal>, events: broadcast::Sender<session::Event>) {
    let group = child.id();
    let weak = Arc::downgrade(&terminal);
    let stdout = child.stdout.take().expect("stdout is piped");
    let stderr = child.stderr.take().expect("stderr is piped");
    let mut readers = tokio::spawn({
        let (weak, events) = (weak.clone(), events.clone());
        async move {
            tokio::join!(
                read(stdout, weak.clone(), events.clone()),
                read(stderr, weak, events)
            );
        }
    });
    let status = loop {
        tokio::select! {
            status = child.wait() => break status,
            () = terminal.kill.notified() => {
                kill_group(group);
                let _ = child.start_kill();
            }
        }
    };
    let drained = tokio::time::timeout(DRAIN_GRACE, &mut readers)
        .await
        .is_ok();
    terminal.exit.send_replace(Some(
        status.map_or_else(|_| Default::default(), exit_status),
    ));
    if !drained {
        // Something the command started still runs and holds its output.
        tokio::select! {
            _ = &mut readers => {}
            () = terminal.kill.notified() => kill_group(group),
        }
    }
}

async fn read(
    mut stream: impl AsyncRead + Unpin,
    terminal: Weak<Terminal>,
    events: broadcast::Sender<session::Event>,
) {
    let mut chunk = vec![0; 16 * 1024];
    let mut bytes = Vec::new();
    while let Ok(count) = stream.read(&mut chunk).await {
        bytes.extend_from_slice(&chunk[..count]);
        let text = decode(&mut bytes, count == 0);
        let Some(terminal) = terminal.upgrade() else {
            return;
        };
        terminal.buffer().push(&text, &events);
        if count == 0 {
            return;
        }
    }
}

/// Takes the text out of `bytes`, leaving a character that is not complete
/// yet, unless this is the end.
fn decode(bytes: &mut Vec<u8>, end: bool) -> String {
    let complete = if end {
        bytes.len()
    } else {
        // A character has up to four bytes: look for one that starts in the
        // last three and is cut off.
        let tail = bytes.len().saturating_sub(3);
        (tail..bytes.len())
            .find(|start| {
                std::str::from_utf8(&bytes[*start..])
                    .is_err_and(|error| error.valid_up_to() == 0 && error.error_len().is_none())
            })
            .unwrap_or(bytes.len())
    };
    let taken: Vec<u8> = bytes.drain(..complete).collect();
    String::from_utf8_lossy(&taken).into_owned()
}

fn exit_status(status: std::process::ExitStatus) -> wire::TerminalExitStatus {
    #[cfg(unix)]
    let signal = std::os::unix::process::ExitStatusExt::signal(&status).map(signal_name);
    #[cfg(not(unix))]
    let signal: Option<String> = None;
    wire::TerminalExitStatus::new()
        .exit_code(status.code().and_then(|code| u32::try_from(code).ok()))
        .signal(signal)
}

#[cfg(unix)]
fn signal_name(signal: i32) -> String {
    match signal {
        libc::SIGHUP => "SIGHUP".to_owned(),
        libc::SIGINT => "SIGINT".to_owned(),
        libc::SIGQUIT => "SIGQUIT".to_owned(),
        libc::SIGABRT => "SIGABRT".to_owned(),
        libc::SIGKILL => "SIGKILL".to_owned(),
        libc::SIGSEGV => "SIGSEGV".to_owned(),
        libc::SIGPIPE => "SIGPIPE".to_owned(),
        libc::SIGTERM => "SIGTERM".to_owned(),
        signal => format!("signal {signal}"),
    }
}

/// Stops the command and everything it started in its process group.
fn kill_group(group: Option<u32>) {
    #[cfg(unix)]
    if let Some(group) = group.and_then(|id| i32::try_from(id).ok()) {
        // SAFETY: `killpg` only takes integers. The group is the one this
        // command leads; it exists as long as one of its processes does.
        unsafe {
            libc::killpg(group, libc::SIGKILL);
        }
    }
    #[cfg(not(unix))]
    let _ = group;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn characters_split_between_reads_are_kept_whole() {
        let text = "a→b".as_bytes();
        let mut bytes = text[..2].to_vec();
        assert_eq!(decode(&mut bytes, false), "a");
        bytes.extend_from_slice(&text[2..]);
        assert_eq!(decode(&mut bytes, false), "→b");
        assert!(bytes.is_empty());
        let mut broken = vec![b'x', 0xff, b'y', 0xe2];
        assert_eq!(decode(&mut broken, false), "x\u{fffd}y");
        assert_eq!(decode(&mut broken, true), "\u{fffd}");
    }

    #[test]
    fn output_keeps_its_end_within_the_limit() {
        let (events, _) = broadcast::channel(4);
        let mut buffer = Buffer {
            limit: 4,
            ..Buffer::default()
        };
        buffer.push("ab→", &events);
        assert!(buffer.truncated);
        assert_eq!(buffer.text, "b→");
        buffer.push("cd", &events);
        assert_eq!(buffer.text, "cd");
    }

    #[cfg(unix)]
    mod processes {
        use super::*;

        fn terminals() -> Terminals {
            let host = Host {
                environment: Environment::inherit(),
                env: vec![("STUBB_TERMINAL".to_owned(), "yes".to_owned())],
            };
            Terminals::new(Some(host), broadcast::channel(64).0)
        }

        fn request(command: &str, args: &[&str]) -> wire::CreateTerminalRequest {
            wire::CreateTerminalRequest::new("s", command)
                .args(args.iter().map(|arg| (*arg).to_owned()).collect::<Vec<_>>())
        }

        async fn exit(terminals: &Terminals, id: &wire::TerminalId) -> wire::TerminalExitStatus {
            let wait = terminals.wait(id).unwrap();
            tokio::time::timeout(Duration::from_secs(10), wait)
                .await
                .expect("the command ends")
                .unwrap()
                .exit_status
        }

        #[tokio::test]
        async fn command_lines_and_programs_run_with_the_agents_environment() {
            let terminals = terminals();
            let cwd = Some(std::env::temp_dir());
            let line = request("printf \"$STUBB_TERMINAL\"; printf err >&2; exit 3", &[]);
            let id = terminals.create(&line, cwd.clone()).unwrap().terminal_id;
            assert_eq!(exit(&terminals, &id).await.exit_code, Some(3));
            let output = terminals.output(&id).unwrap();
            assert!(output.output.contains("yes") && output.output.contains("err"));
            assert!(!output.truncated);
            assert_eq!(output.exit_status.unwrap().exit_code, Some(3));

            let program = request("printf", &["%s", "a b; c"]);
            let id = terminals.create(&program, cwd).unwrap().terminal_id;
            exit(&terminals, &id).await;
            assert_eq!(terminals.output(&id).unwrap().output, "a b; c");
        }

        #[tokio::test]
        async fn killing_stops_the_whole_group_and_releasing_forgets_it() {
            let terminals = terminals();
            let line = request("sleep 60 & echo $!; wait", &[]);
            let id = terminals
                .create(&line, Some(std::env::temp_dir()))
                .unwrap()
                .terminal_id;
            let background = loop {
                let output = terminals.output(&id).unwrap().output;
                if let Some(line) = output.strip_suffix('\n') {
                    break line.parse::<i32>().unwrap();
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            };
            terminals.kill(&id).unwrap();
            let status = exit(&terminals, &id).await;
            assert_eq!(status.signal.as_deref(), Some("SIGKILL"));
            assert_eq!(status.exit_code, None);
            let alive = || {
                let state = std::fs::read_to_string(format!("/proc/{background}/stat"));
                state.is_ok_and(|state| !state.contains(") Z"))
            };
            for _ in 0..200 {
                if !alive() {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            assert!(!alive(), "the background process was stopped too");
            terminals.release(&id).unwrap();
            assert!(terminals.output(&id).is_err());
            assert!(terminals.finish(&id.0).is_some(), "still shown");
        }

        #[tokio::test]
        async fn a_background_program_does_not_hold_up_the_exit() {
            let terminals = terminals();
            let line = request("sleep 60 & echo started", &[]);
            let id = terminals
                .create(&line, Some(std::env::temp_dir()))
                .unwrap()
                .terminal_id;
            assert_eq!(exit(&terminals, &id).await.exit_code, Some(0));
            assert_eq!(terminals.output(&id).unwrap().output, "started\n");
        }

        #[tokio::test]
        async fn terminals_are_refused_unless_offered() {
            let terminals = Terminals::new(None, broadcast::channel(1).0);
            let result = terminals.create(&request("true", &[]), Some(std::env::temp_dir()));
            assert_eq!(
                result.unwrap_err().code,
                sdk::Error::method_not_found().code
            );
        }
    }
}
