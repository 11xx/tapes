//! Bounded subprocess execution with process-group cleanup and busy retries.

use crate::transient;
use crate::DiscoveryError;
use std::ffi::{OsStr, OsString};
use std::io::{self, Read};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::thread;
use std::time::{Duration, Instant};

const MAX_RESPONSE_BYTES: u64 = 8 * 1024 * 1024;
/// Bytes of a failed command's stderr kept to classify its failure.
const MAX_STDERR_BYTES: usize = 4 * 1024;

#[cfg(test)]
pub(crate) static ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

struct ChildGuard {
    child: Child,
    reaped: bool,
}

impl ChildGuard {
    fn new(child: Child) -> Self {
        Self {
            child,
            reaped: false,
        }
    }

    fn terminate(&mut self) {
        #[cfg(unix)]
        unsafe {
            let _ = libc::kill(-(self.child.id() as i32), libc::SIGKILL);
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
        self.reaped = true;
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        if !self.reaped {
            self.terminate();
        }
    }
}

#[cfg(test)]
fn run_command(
    program: &OsStr,
    args: &[OsString],
    coordinate: &str,
    deadline_after: Duration,
) -> Result<Vec<u8>, DiscoveryError> {
    run_command_with_xdg(program, args, coordinate, None, deadline_after)
}

/// Run a metadata command, again after a pause when it failed because the
/// store was busy, up to the transient attempt bound.
pub(crate) fn run_command_with_xdg(
    program: &OsStr,
    args: &[OsString],
    coordinate: &str,
    xdg_data_home: Option<&OsStr>,
    deadline_after: Duration,
) -> Result<Vec<u8>, DiscoveryError> {
    let mut attempt = 0;
    loop {
        match run_command_once(program, args, coordinate, xdg_data_home, deadline_after) {
            Ok(bytes) => return Ok(bytes),
            Err(CommandFailure::Failed(error)) => return Err(error),
            Err(CommandFailure::Busy(cause)) => {
                attempt += 1;
                if attempt >= transient::ATTEMPTS {
                    return Err(DiscoveryError::Transient {
                        coordinate: coordinate.to_owned(),
                        cause,
                    });
                }
                thread::sleep(transient::retry_delay(attempt));
            }
        }
    }
}

/// Why one run of a metadata command produced no response.
enum CommandFailure {
    /// The command failed saying the store was busy or locked.
    Busy(String),
    Failed(DiscoveryError),
}

impl From<DiscoveryError> for CommandFailure {
    fn from(error: DiscoveryError) -> Self {
        Self::Failed(error)
    }
}

fn run_command_once(
    program: &OsStr,
    args: &[OsString],
    coordinate: &str,
    xdg_data_home: Option<&OsStr>,
    deadline_after: Duration,
) -> Result<Vec<u8>, CommandFailure> {
    let deadline = Instant::now() + deadline_after;
    let mut command = Command::new(program);
    if let Some(xdg_data_home) = xdg_data_home {
        command.env("XDG_DATA_HOME", xdg_data_home);
    }
    command
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        unsafe {
            command.pre_exec(|| {
                if libc::setpgid(0, 0) == -1 {
                    return Err(io::Error::last_os_error());
                }
                Ok(())
            });
        }
    }
    let child = command.spawn().map_err(|error| {
        DiscoveryError::io(coordinate.to_owned(), "spawn metadata command", &error)
    })?;
    let mut child = ChildGuard::new(child);
    let stdout = child.child.stdout.take().expect("piped stdout is present");
    let stderr = child.child.stderr.take().expect("piped stderr is present");
    let mut stdout_reader = Some(thread::spawn(move || {
        let mut bytes = Vec::new();
        stdout
            .take(MAX_RESPONSE_BYTES + 1)
            .read_to_end(&mut bytes)
            .map(|_| bytes)
    }));
    let mut stderr_reader = Some(thread::spawn(move || {
        let mut stderr = stderr;
        let mut buffer = [0_u8; 8192];
        let mut kept = Vec::new();
        loop {
            match stderr.read(&mut buffer) {
                Ok(0) => return Ok(kept),
                Ok(count) => {
                    let room = MAX_STDERR_BYTES.saturating_sub(kept.len()).min(count);
                    kept.extend_from_slice(&buffer[..room]);
                }
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(error) => return Err(error),
            }
        }
    }));
    let mut completed_stdout = None;
    let mut completed_stderr = None;
    let mut status = None;
    loop {
        if completed_stdout.is_none()
            && stdout_reader
                .as_ref()
                .is_some_and(thread::JoinHandle::is_finished)
        {
            let bytes = join_stdout(stdout_reader.take().expect("reader exists"), coordinate)?;
            if bytes.len() as u64 > MAX_RESPONSE_BYTES {
                child.terminate();
                if let Some(reader) = stderr_reader.take() {
                    let _ = reader.join();
                }
                return Err(CommandFailure::Failed(DiscoveryError::BoundExhausted {
                    coordinate: coordinate.to_owned(),
                    bound: "8 MiB OpenCode response",
                }));
            }
            completed_stdout = Some(bytes);
        }
        if completed_stderr.is_none()
            && stderr_reader
                .as_ref()
                .is_some_and(thread::JoinHandle::is_finished)
        {
            completed_stderr = Some(stderr_reader.take().expect("stderr reader exists").join());
        }
        if status.is_none() {
            status = child.child.try_wait().map_err(|error| {
                DiscoveryError::io(coordinate, "wait for metadata command", &error)
            })?;
            child.reaped = status.is_some();
        }
        if status.is_some() && completed_stdout.is_some() && completed_stderr.is_some() {
            break;
        }
        if Instant::now() >= deadline {
            child.terminate();
            if let Some(reader) = stdout_reader.take() {
                let _ = reader.join();
            }
            if let Some(reader) = stderr_reader.take() {
                let _ = reader.join();
            }
            return Err(CommandFailure::Failed(DiscoveryError::TimedOut {
                coordinate: coordinate.to_owned(),
            }));
        }
        thread::sleep(Duration::from_millis(5));
    }
    let bytes = completed_stdout.expect("stdout completed before command acceptance");
    let stderr_bytes = completed_stderr
        .expect("stderr completed before command acceptance")
        .map_err(|_| DiscoveryError::CommandFailed {
            coordinate: coordinate.to_owned(),
            status: "stderr reader stopped".to_owned(),
        })?
        .map_err(|error| DiscoveryError::io(coordinate, "drain metadata stderr", &error))?;
    if bytes.len() as u64 > MAX_RESPONSE_BYTES {
        return Err(DiscoveryError::BoundExhausted {
            coordinate: coordinate.to_owned(),
            bound: "8 MiB OpenCode response",
        }
        .into());
    }
    let status = status.expect("command status set before loop exit");
    if !status.success() {
        if let Some(cause) = transient::busy_output(&stderr_bytes) {
            return Err(CommandFailure::Busy(cause));
        }
        return Err(CommandFailure::Failed(DiscoveryError::CommandFailed {
            coordinate: coordinate.to_owned(),
            status: exit_status_label(status),
        }));
    }
    Ok(bytes)
}

fn join_stdout(
    reader: thread::JoinHandle<io::Result<Vec<u8>>>,
    coordinate: &str,
) -> Result<Vec<u8>, DiscoveryError> {
    reader
        .join()
        .map_err(|_| DiscoveryError::CommandFailed {
            coordinate: coordinate.to_owned(),
            status: "stdout reader stopped".to_owned(),
        })?
        .map_err(|error| DiscoveryError::io(coordinate, "read metadata response", &error))
}

fn exit_status_label(status: ExitStatus) -> String {
    status
        .code()
        .map(|code| format!("exited with exit status: {code}"))
        .unwrap_or_else(|| "terminated by signal".to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn command_deadline_kills_and_reaps_the_child() {
        let error = run_command(
            OsStr::new("/bin/sleep"),
            &[OsString::from("5")],
            "fake-opencode",
            Duration::from_millis(50),
        )
        .unwrap_err();
        assert!(matches!(error, DiscoveryError::TimedOut { .. }));
    }

    #[test]
    fn deadline_covers_descendants_that_keep_the_response_pipes_open() {
        // The shell resolves `sleep` through PATH, which another test replaces
        // while it runs; the shared lock is what keeps the environment it
        // inherited from changing underneath it.
        let _lock = ENV_LOCK.lock().unwrap_or_else(|error| error.into_inner());
        let started = Instant::now();
        let error = run_command(
            OsStr::new("/bin/sh"),
            &[OsString::from("-c"), OsString::from("(sleep 5) & exit 0")],
            "fake-opencode",
            Duration::from_millis(75),
        )
        .unwrap_err();
        assert!(matches!(error, DiscoveryError::TimedOut { .. }));
        assert!(started.elapsed() < Duration::from_secs(1));
    }

    #[test]
    fn trickling_and_silent_commands_stop_at_the_deadline() {
        // The shells below resolve `sleep` through PATH, which another test
        // replaces while it runs.
        let _lock = ENV_LOCK.lock().unwrap_or_else(|error| error.into_inner());
        for body in ["printf '{'; sleep 5", "sleep 5"] {
            let error = run_command(
                OsStr::new("/bin/sh"),
                &[OsString::from("-c"), OsString::from(body)],
                "fake-opencode",
                Duration::from_millis(50),
            )
            .unwrap_err();
            assert!(
                matches!(error, DiscoveryError::TimedOut { .. }),
                "{body}: {error:?}"
            );
        }
    }

    #[test]
    fn oversized_stdout_is_capped_and_stderr_is_drained() {
        let oversized = run_command(
            OsStr::new("/usr/bin/head"),
            &[
                OsString::from("-c"),
                OsString::from((MAX_RESPONSE_BYTES + 1).to_string()),
                OsString::from("/dev/zero"),
            ],
            "fake-opencode",
            Duration::from_secs(5),
        )
        .unwrap_err();
        assert!(matches!(
            oversized,
            DiscoveryError::BoundExhausted {
                bound: "8 MiB OpenCode response",
                ..
            }
        ));

        let body = run_command(
            OsStr::new("/bin/sh"),
            &[
                OsString::from("-c"),
                OsString::from("/usr/bin/head -c 2097152 /dev/zero >&2; printf '{}'"),
            ],
            "fake-opencode",
            Duration::from_secs(5),
        )
        .unwrap();
        assert_eq!(body, b"{}");
    }

    #[test]
    fn nonzero_command_status_is_typed_without_captured_output() {
        let error = run_command(
            OsStr::new("/bin/sh"),
            &[
                OsString::from("-c"),
                OsString::from("printf 'private output'; exit 17"),
            ],
            "fake-opencode",
            Duration::from_secs(5),
        )
        .unwrap_err();
        assert!(matches!(
            error,
            DiscoveryError::CommandFailed { ref status, .. }
                if status == "exited with exit status: 17"
        ));
        assert!(!error.to_string().contains("private output"));
    }
}
