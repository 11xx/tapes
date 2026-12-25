use std::collections::HashMap;
use std::io::{self, Read};
use std::os::unix::io::AsRawFd;
use std::os::unix::process::CommandExt;
use std::process::{Child, ChildStdout, Command, ExitStatus, Stdio};
use std::time::{Duration, Instant};

use agent_tapes_core::brief::Brief;
use agent_tapes_core::endings::Ending;
use agent_tapes_core::model::{LiveState, Session};
use serde::Deserialize;

const MAX_STATUS_BYTES: usize = 64 * 1024;
const STATUS_TIMEOUT: Duration = Duration::from_millis(250);
const CLOSED_PIPE_POLL: Duration = Duration::from_millis(5);

#[derive(Debug, Deserialize)]
struct Snapshot {
    threads: Vec<serde_json::Value>,
}

#[derive(Debug, Deserialize)]
struct Thread {
    id: String,
    state: AuthorityState,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "lowercase")]
enum AuthorityState {
    Working,
    Completed,
    Idle,
    Attention,
}

/// Read the current registry once. Every failure means that present-tense
/// state is unknown, so callers retain the recording-only result. The
/// authority is polled without blocking on either its pipe or its exit.
pub fn snapshot() -> HashMap<String, LiveState> {
    let Ok(mut child) = spawn_status() else {
        return HashMap::new();
    };

    let Some(mut stdout) = child.stdout.take() else {
        terminate_child(&mut child);
        return HashMap::new();
    };

    let Some((bytes, status)) = read_status(&mut child, &mut stdout) else {
        return HashMap::new();
    };
    if !status.success() {
        return HashMap::new();
    }

    let Ok(snapshot) = serde_json::from_slice::<Snapshot>(&bytes) else {
        return HashMap::new();
    };
    snapshot
        .threads
        .into_iter()
        .filter_map(|value| {
            // Deserialize each entry independently. A future state on one
            // thread must not make known states for other threads vanish.
            let thread = serde_json::from_value::<Thread>(value).ok()?;
            let state = match thread.state {
                AuthorityState::Working => LiveState::Working,
                AuthorityState::Completed | AuthorityState::Idle | AuthorityState::Attention => {
                    LiveState::Idle
                }
            };
            Some((thread.id, state))
        })
        .collect()
}

fn spawn_status() -> io::Result<Child> {
    let mut command = Command::new("agent-status");
    command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    // A status helper may leave descendants holding stdout open. Isolating
    // its process group lets timeout cleanup close those inherited writers.
    unsafe {
        command.pre_exec(|| {
            if libc::setpgid(0, 0) == -1 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }
    command.spawn()
}

fn read_status(child: &mut Child, stdout: &mut ChildStdout) -> Option<(Vec<u8>, ExitStatus)> {
    if set_nonblocking(stdout).is_err() {
        terminate_child(child);
        return None;
    }

    let deadline = Instant::now() + STATUS_TIMEOUT;
    let mut bytes = Vec::new();
    let mut stdout_open = true;
    let mut status = None;

    loop {
        if status.is_none() {
            match child.try_wait() {
                Ok(Some(exit)) => status = Some(exit),
                Ok(None) => {}
                Err(_) => {
                    terminate_child(child);
                    return None;
                }
            }
        }
        if let Some(exit) = status {
            if !stdout_open {
                return Some((bytes, exit));
            }
        }

        let Some(timeout) = remaining_millis(deadline) else {
            terminate_child(child);
            return None;
        };
        if stdout_open {
            let mut descriptor = libc::pollfd {
                fd: stdout.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            };
            let polled = unsafe { libc::poll(&mut descriptor, 1, timeout) };
            if polled == -1 {
                if io::Error::last_os_error().raw_os_error() == Some(libc::EINTR) {
                    continue;
                }
                terminate_child(child);
                return None;
            }
            if polled == 0 {
                terminate_child(child);
                return None;
            }
            if descriptor.revents & libc::POLLNVAL != 0 {
                terminate_child(child);
                return None;
            }

            let mut chunk = [0_u8; 8192];
            match stdout.read(&mut chunk) {
                Ok(0) => stdout_open = false,
                Ok(read) => {
                    bytes.extend_from_slice(&chunk[..read]);
                    if bytes.len() > MAX_STATUS_BYTES {
                        terminate_child(child);
                        return None;
                    }
                }
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {}
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                Err(_) => {
                    terminate_child(child);
                    return None;
                }
            }
        } else {
            // stdout was closed before the helper exited. Poll in short slices
            // so a prompt exit finishes without sleeping out the remaining
            // deadline, while keeping wall time bounded.
            let remaining = Duration::from_millis(u64::try_from(timeout).unwrap_or(1));
            std::thread::sleep(CLOSED_PIPE_POLL.min(remaining));
        }
    }
}

fn set_nonblocking(stdout: &ChildStdout) -> io::Result<()> {
    let descriptor = stdout.as_raw_fd();
    let flags = unsafe { libc::fcntl(descriptor, libc::F_GETFL) };
    if flags == -1 {
        return Err(io::Error::last_os_error());
    }
    if unsafe { libc::fcntl(descriptor, libc::F_SETFL, flags | libc::O_NONBLOCK) } == -1 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

fn remaining_millis(deadline: Instant) -> Option<i32> {
    let remaining = deadline.checked_duration_since(Instant::now())?;
    Some(remaining.as_millis().clamp(1, i32::MAX as u128) as i32)
}

fn terminate_child(child: &mut Child) {
    let process_group = -(child.id() as libc::pid_t);
    unsafe {
        libc::kill(process_group, libc::SIGKILL);
    }
    let _ = child.kill();
    let _ = child.wait();
}

pub fn annotate(sessions: &mut [Session]) {
    if !sessions.iter().any(|session| {
        session.source.kind == agent_tapes_core::model::SourceKind::InstalledRecording
    }) {
        return;
    }
    let live = snapshot();
    for session in sessions {
        if session.source.kind == agent_tapes_core::model::SourceKind::InstalledRecording {
            session.live = live.get(&session.id).cloned();
        }
    }
}

/// The same join onto the sessions an endings report names, from one snapshot
/// however many endings it holds.
pub fn annotate_endings(endings: &mut [Ending]) {
    if !endings.iter().any(|ending| {
        ending.session.source.kind == agent_tapes_core::model::SourceKind::InstalledRecording
    }) {
        return;
    }
    let live = snapshot();
    for ending in endings {
        if ending.session.source.kind == agent_tapes_core::model::SourceKind::InstalledRecording {
            ending.session.live = live.get(&ending.session.id).cloned();
        }
    }
}

/// The same join onto the one session a brief is about.
pub fn annotate_brief(brief: &mut Brief) {
    if brief.session.source.kind == agent_tapes_core::model::SourceKind::InstalledRecording {
        brief.session.live = snapshot().get(&brief.session.id).cloned();
    }
}

/// The same join onto every installed source of a workset.
pub fn annotate_workset(workset: &mut agent_tapes_core::workset::Workset) {
    let has_installed = workset.sources.iter().any(|source| {
        source.source.as_ref().is_some_and(|descriptor| {
            descriptor.kind == agent_tapes_core::model::SourceKind::InstalledRecording
        })
    });
    if !has_installed {
        return;
    }
    let live = snapshot();
    for source in &mut workset.sources {
        let installed = source.source.as_ref().is_some_and(|descriptor| {
            descriptor.kind == agent_tapes_core::model::SourceKind::InstalledRecording
        });
        if installed {
            source.live = live.get(&source.session_id).cloned();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn read_status_finishes_promptly_after_early_stdout_eof() {
        let mut command = Command::new("/bin/sh");
        command
            .args(["-c", "printf '%s' '{\"threads\":[]}'; exec >&-; sleep 0.02"])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        unsafe {
            command.pre_exec(|| {
                if libc::setpgid(0, 0) == -1 {
                    return Err(io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let mut child = command.spawn().unwrap();
        let mut stdout = child.stdout.take().unwrap();
        let started = Instant::now();
        let result = read_status(&mut child, &mut stdout);
        let elapsed = started.elapsed();

        let (bytes, status) = result.expect("child closing stdout before exit must still complete");
        assert!(status.success(), "{status}");
        assert_eq!(bytes, br#"{"threads":[]}"#);
        assert!(
            elapsed < Duration::from_millis(200),
            "early EOF stalled for {elapsed:?}"
        );
    }

    #[test]
    fn annotate_skips_empty_collections() {
        annotate(&mut []);
        annotate_endings(&mut []);
    }
}
