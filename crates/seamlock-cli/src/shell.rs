//! Bounded shell execution with process-group cleanup on timeout.
//!
//! Seamlock runs user- and agent-supplied test/check commands (`check_cmd`,
//! `test_cmd`, peer checks, post-merge repair checks). An agent's generated
//! code can contain an infinite loop; without a timeout and process-group kill,
//! a single stuck test process stalls the entire run.

use std::io::Read;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

/// Default timeout for any acceptance-check or test command (2 minutes).
/// Override with `SEAMLOCK_CHECK_TIMEOUT_SECS` for slow test suites.
pub const DEFAULT_CHECK_TIMEOUT_SECS: u64 = 120;

/// Configured timeout for check/test commands.
pub fn check_timeout() -> Duration {
    std::env::var("SEAMLOCK_CHECK_TIMEOUT_SECS")
        .ok()
        .and_then(|s| s.parse::<u64>().ok())
        .filter(|&n| n > 0)
        .map(Duration::from_secs)
        .unwrap_or(Duration::from_secs(DEFAULT_CHECK_TIMEOUT_SECS))
}

/// Outcome of a bounded shell command.
#[derive(Clone, Debug)]
pub struct ShellOutput {
    pub ok: bool,
    pub timed_out: bool,
    pub output: String,
}

/// Terminate an entire process group on Unix (SIGTERM, brief grace, SIGKILL),
/// or the full process tree on Windows (`taskkill /T /F`).
pub fn kill_process_group(pid: u32) {
    #[cfg(unix)]
    {
        // `--` so that the negative id (the whole group) is never read as an option: procps' kill (Linux) needs it.
        let pgid = format!("-{pid}");
        let _ = Command::new("kill")
            .args(["-s", "TERM", "--", &pgid])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
        std::thread::sleep(Duration::from_millis(200));
        let _ = Command::new("kill")
            .args(["-s", "KILL", "--", &pgid])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
    #[cfg(windows)]
    {
        let _ = Command::new("taskkill")
            .args(["/PID", &pid.to_string(), "/T", "/F"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = pid;
    }
}

/// Run a shell command in `dir` with a hard wall-clock `timeout`.
///
/// Uses `sh -c <cmd>` on Unix and `cmd /C <cmd>` on Windows. The child runs in
/// its own process group so grandchildren (such as `pytest` or `python`) are
/// killed together on timeout rather than left spinning as orphans.
pub fn run_shell_timeout(cmd: &str, dir: &Path, timeout: Duration) -> std::io::Result<ShellOutput> {
    #[cfg(windows)]
    let mut command = {
        use std::os::windows::process::CommandExt;
        let mut c = Command::new("cmd");
        // Use raw_arg so Rust does not backslash-escape quotes inside the shell command string.
        c.arg("/C").raw_arg(cmd);
        c
    };
    #[cfg(not(windows))]
    let mut command = {
        let mut c = Command::new("sh");
        c.arg("-c").arg(cmd);
        c
    };
    command
        .current_dir(dir)
        .env("PYTHONDONTWRITEBYTECODE", "1")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        command.process_group(0);
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
        command.creation_flags(CREATE_NEW_PROCESS_GROUP);
    }

    let mut child = command.spawn()?;
    let pid = child.id();

    let mut stdout_pipe = child.stdout.take();
    let mut stderr_pipe = child.stderr.take();
    let (out_tx, out_rx) = std::sync::mpsc::channel();
    let (err_tx, err_rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(ref mut r) = stdout_pipe {
            let _ = r.read_to_end(&mut buf);
        }
        let _ = out_tx.send(buf);
    });
    std::thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(ref mut r) = stderr_pipe {
            let _ = r.read_to_end(&mut buf);
        }
        let _ = err_tx.send(buf);
    });

    let start = Instant::now();
    let mut timed_out = false;
    let status = loop {
        match child.try_wait()? {
            Some(st) => break Some(st),
            None => {
                if start.elapsed() >= timeout {
                    timed_out = true;
                    kill_process_group(pid);
                    let _ = child.kill();
                    let _ = child.wait();
                    break None;
                }
                std::thread::sleep(Duration::from_millis(50));
            }
        }
    };

    // Whatever the command started and left behind (a server, a stuck `npm exec` under a script whose shell already
    // exited) goes with it: it would otherwise keep the output pipes open, and reading them would never end.
    if !timed_out {
        kill_process_group(pid);
    }
    // A process that left the group (setsid, a daemon) may still hold the pipes: read what came, then stop waiting.
    let drain = Duration::from_secs(5);
    let out_bytes = out_rx.recv_timeout(drain).unwrap_or_default();
    let err_bytes = err_rx.recv_timeout(drain).unwrap_or_default();
    let mut output = String::new();
    if timed_out {
        output.push_str(&format!(
            "[seamlock: command timed out after {}s — possible infinite loop]\n",
            timeout.as_secs()
        ));
    }
    output.push_str(&String::from_utf8_lossy(&out_bytes));
    output.push_str(&String::from_utf8_lossy(&err_bytes));

    let ok = !timed_out && status.is_some_and(|s| s.success());
    Ok(ShellOutput { ok, timed_out, output })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shell_timeout_success_and_failure() {
        let dir = std::env::temp_dir();
        let ok = run_shell_timeout("echo hello && echo err >&2", &dir, Duration::from_secs(5)).unwrap();
        assert!(ok.ok);
        assert!(!ok.timed_out);
        assert!(ok.output.contains("hello"));
        assert!(ok.output.contains("err"));

        let fail = run_shell_timeout("echo bad && exit 3", &dir, Duration::from_secs(5)).unwrap();
        assert!(!fail.ok);
        assert!(!fail.timed_out);
        assert!(fail.output.contains("bad"));
    }

    #[test]
    fn shell_timeout_kills_hanging_command_and_children() {
        let dir = std::env::temp_dir();
        let start = Instant::now();
        let cmd = if cfg!(windows) {
            "ping -n 30 127.0.0.1 >nul"
        } else {
            "sleep 30 & wait"
        };
        let res = run_shell_timeout(cmd, &dir, Duration::from_millis(400)).unwrap();
        let elapsed = start.elapsed();
        assert!(!res.ok);
        assert!(res.timed_out);
        assert!(res.output.contains("timed out"));
        assert!(
            elapsed < Duration::from_secs(5),
            "expected prompt timeout kill, took {elapsed:?}"
        );
    }
}
