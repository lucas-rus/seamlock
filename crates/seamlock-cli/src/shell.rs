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

/// Let `cmd` outlive this process and its terminal, on Windows.
///
/// It gets a console of its own without a window: with none at all, every
/// `git` it runs would open one. A started program also inherits the pipes
/// this process writes to, and whoever reads them (an AI tool, a script)
/// would wait until the background program ends.
#[cfg(windows)]
pub(crate) fn detach(cmd: &mut std::process::Command) {
    use std::ffi::c_void;
    use std::os::windows::process::CommandExt;

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetStdHandle(which: u32) -> *mut c_void;
        fn SetHandleInformation(handle: *mut c_void, mask: u32, flags: u32) -> i32;
    }
    const HANDLE_FLAG_INHERIT: u32 = 1;
    const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    for std_handle in [-10i32, -11, -12] {
        // SAFETY: the handles stay open and usable here; an invalid one is
        // refused by the call.
        unsafe {
            SetHandleInformation(GetStdHandle(std_handle as u32), HANDLE_FLAG_INHERIT, 0);
        }
    }
    cmd.creation_flags(CREATE_NEW_PROCESS_GROUP | CREATE_NO_WINDOW);
}

/// Everything a command starts, ended together when this is dropped.
///
/// `taskkill /T` follows parent processes, and the `sh` of Git for Windows
/// starts programs whose parent is already gone. A job keeps them all.
#[cfg(windows)]
struct Job(std::os::windows::io::OwnedHandle);

#[cfg(windows)]
impl Job {
    fn holding(child: &std::process::Child) -> Option<Job> {
        use std::ffi::c_void;
        use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};

        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn CreateJobObjectW(security: *const c_void, name: *const u16) -> *mut c_void;
            fn SetInformationJobObject(job: *mut c_void, class: i32, info: *const c_void, len: u32) -> i32;
            fn AssignProcessToJobObject(job: *mut c_void, process: *mut c_void) -> i32;
        }
        /// `JOBOBJECT_EXTENDED_LIMIT_INFORMATION`; only the flags are used.
        #[repr(C)]
        #[derive(Default)]
        struct Limits {
            times: [i64; 2],
            flags: u32,
            working_set: [usize; 2],
            processes: u32,
            affinity: usize,
            classes: [u32; 2],
            io: [u64; 6],
            memory: [usize; 4],
        }
        const EXTENDED_LIMIT_INFORMATION: i32 = 9;
        const KILL_ON_JOB_CLOSE: u32 = 0x2000;
        let limits = Limits {
            flags: KILL_ON_JOB_CLOSE,
            ..Default::default()
        };
        // SAFETY: a new job is owned here and closed once, by `OwnedHandle`;
        // `limits` outlives the call and has the size passed; the handle of
        // the child is open while `child` is borrowed.
        unsafe {
            let raw = CreateJobObjectW(std::ptr::null(), std::ptr::null());
            if raw.is_null() {
                return None;
            }
            let job = Job(OwnedHandle::from_raw_handle(raw));
            let size = std::mem::size_of::<Limits>() as u32;
            let ready = SetInformationJobObject(raw, EXTENDED_LIMIT_INFORMATION, (&raw const limits).cast(), size) != 0
                && AssignProcessToJobObject(job.0.as_raw_handle(), child.as_raw_handle()) != 0;
            ready.then_some(job)
        }
    }
}

/// `cmd` as one argument of a Windows command line, always in quotes: the `sh`
/// of Git for Windows expands patterns such as `*` in an argument without them.
#[cfg(any(windows, test))]
fn quoted(cmd: &str) -> String {
    let mut out = String::from("\"");
    let mut backslashes = 0;
    for ch in cmd.chars() {
        if ch == '\\' {
            backslashes += 1;
            continue;
        }
        // Backslashes count double only in front of a quote.
        let n = if ch == '"' { backslashes * 2 + 1 } else { backslashes };
        out.push_str(&"\\".repeat(n));
        out.push(ch);
        backslashes = 0;
    }
    // Those at the end are in front of the closing quote.
    out.extend(std::iter::repeat_n('\\', 2 * backslashes));
    out.push('"');
    out
}

/// Run a shell command in `dir` with a hard wall-clock `timeout`.
///
/// Uses `sh -c <cmd>` on Unix and `cmd /C <cmd>` on Windows, where
/// `SEAMLOCK_SHELL` may name an `sh.exe` (such as the one of Git for Windows)
/// so that one command works for people on every system. The child runs in
/// its own process group so grandchildren (such as `pytest` or `python`) are
/// killed together on timeout rather than left spinning as orphans.
pub fn run_shell_timeout(cmd: &str, dir: &Path, timeout: Duration) -> std::io::Result<ShellOutput> {
    #[cfg(windows)]
    let mut command = {
        use std::os::windows::process::CommandExt;
        if let Some(sh) = std::env::var_os("SEAMLOCK_SHELL").filter(|s| !s.is_empty()) {
            let mut c = Command::new(sh);
            c.arg("-c").raw_arg(quoted(cmd));
            c
        } else {
            let mut c = Command::new("cmd");
            // Use raw_arg so Rust does not backslash-escape quotes inside the shell command string.
            c.arg("/C").raw_arg(cmd);
            c
        }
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
    #[cfg(windows)]
    let job = Job::holding(&child);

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
    #[cfg(windows)]
    drop(job);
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
    fn a_command_is_one_quoted_windows_argument() {
        assert_eq!(quoted("ls *.py"), r#""ls *.py""#);
        assert_eq!(quoted(r#"python -c "import m""#), r#""python -c \"import m\"""#);
        assert_eq!(quoted(r#"a\b \"c\"#), r#""a\b \\\"c\\""#);
    }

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

    /// What a command leaves running ends with it, and its output is kept.
    #[test]
    fn a_program_left_in_the_background_does_not_hold_the_output() {
        let cmd = if cfg!(windows) {
            "start /b ping -n 30 127.0.0.1 & echo done"
        } else {
            "sleep 30 & echo done"
        };
        let start = Instant::now();
        let res = run_shell_timeout(cmd, &std::env::temp_dir(), Duration::from_secs(20)).unwrap();
        assert!(res.ok && res.output.contains("done"), "{res:?}");
        assert!(start.elapsed() < Duration::from_secs(5), "took {:?}", start.elapsed());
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
