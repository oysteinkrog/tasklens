use crate::{Failure, Source};
use rustix::{
    event::{PollFd, PollFlags, Timespec, poll},
    io::Errno,
    process::{
        Pid, Signal, WaitId, WaitIdOptions, WaitOptions, kill_process_group, waitid, waitpgid,
    },
};
use std::{
    io::Read,
    os::unix::process::CommandExt,
    process::{Child, Command, Stdio},
    time::{Duration, Instant},
};

const STDOUT: usize = 1024 * 1024;
const STDERR: usize = 4096;

// Keep the leader waitable until cleanup, even if it exits before its children.
// This pins the group ID until we have sent the signal.
struct Group(Child);

impl Drop for Group {
    fn drop(&mut self) {
        let pid = Pid::from_child(&self.0);
        let _ = kill_process_group(pid, Signal::KILL);
        let _ = self.0.wait();
        // Reap any other group members adopted by this process. Otherwise
        // Linux assigns orphaned descendants to the nearest subreaper or init.
        while let Ok(Some(_)) | Err(Errno::INTR) = waitpgid(pid, WaitOptions::empty()) {}
    }
}

pub(super) fn run(source: &Source, cancelled: impl Fn() -> bool) -> Result<Vec<u8>, Failure> {
    let deadline = Instant::now() + source.timeout;
    let home = std::env::home_dir()
        .filter(|p| p.is_absolute())
        .ok_or(Failure::Spawn)?;
    let mut cmd = Command::new(&source.argv[0]);
    cmd.args(&source.argv[1..])
        .process_group(0)
        .current_dir(&home)
        .env_clear()
        .env("HOME", home)
        .env("PATH", "/usr/bin:/bin")
        .env("LANG", "C.UTF-8")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if let Some(dir) = std::env::var_os("XDG_RUNTIME_DIR") {
        cmd.env("XDG_RUNTIME_DIR", dir);
    }
    let remaining = || {
        if cancelled() {
            return Err(Failure::Cancelled);
        }
        deadline
            .checked_duration_since(Instant::now())
            .ok_or(Failure::Timeout)
    };
    remaining()?;
    let mut group = Group(cmd.spawn().map_err(|_| Failure::Spawn)?);
    let pid = Pid::from_child(&group.0);
    let mut out = group.0.stdout.take().ok_or(Failure::Io)?;
    let mut err = group.0.stderr.take().ok_or(Failure::Io)?;
    let mut bytes = Vec::new();
    let mut err_len = 0;
    let mut open = [true, true];
    loop {
        let left = remaining()?;
        if open == [false, false] {
            let flags = WaitIdOptions::EXITED | WaitIdOptions::NOHANG | WaitIdOptions::NOWAIT;
            match waitid(WaitId::Pid(pid), flags) {
                Ok(Some(status)) => {
                    remaining()?;
                    return if status.exit_status() == Some(0) {
                        Ok(bytes)
                    } else {
                        Err(Failure::Exit)
                    };
                }
                Ok(None) | Err(Errno::INTR) => (),
                Err(_) => return Err(Failure::Io),
            }
        }
        // Only this thread reads the pipes. One read per ready fd keeps a
        // continuous stream from starving the other pipe or the deadline.
        let mut fds = Vec::with_capacity(2);
        if open[0] {
            fds.push(PollFd::new(&out, PollFlags::IN));
        }
        if open[1] {
            fds.push(PollFd::new(&err, PollFlags::IN));
        }
        let wait =
            Timespec::try_from(left.min(Duration::from_millis(10))).map_err(|_| Failure::Io)?;
        match poll(&mut fds, Some(&wait)) {
            Ok(0) | Err(Errno::INTR) => continue,
            Err(_) => return Err(Failure::Io),
            Ok(_) => (),
        }
        let stdout_ready = open[0] && !fds[0].revents().is_empty();
        let stderr_ready = open[1] && !fds[usize::from(open[0])].revents().is_empty();
        let mut buf = [0; 8192];
        if stdout_ready {
            let n = out.read(&mut buf).map_err(|_| Failure::Io)?;
            open[0] = n != 0;
            if bytes.len() + n > STDOUT {
                return Err(Failure::Overflow);
            }
            bytes.extend_from_slice(&buf[..n]);
        }
        if stderr_ready {
            let n = err.read(&mut buf).map_err(|_| Failure::Io)?;
            open[1] = n != 0;
            err_len += n;
            if err_len > STDERR {
                return Err(Failure::Overflow);
            }
        }
    }
}
