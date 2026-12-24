//! A private desktop for tests that start the real programs: its own PID and network namespace,
//! X server (`Xvfb`), session bus and XDG folders.
//!
//! The PID namespace is what makes these tests safe to run on a PC in use. They end processes
//! through the real window, and inside the namespace the window sees, and can signal, only the
//! processes the test started. The control groups are read-only in it, because ending an app
//! writes to them. Everything in it ends with the test.
//!
//! X sockets are shared by the whole PC. Here the socket folder is private, and so is the network,
//! which holds the abstract sockets: a key press from a test cannot reach another display.
//!
//! A missing tool fails the test with its name. It never skips: a skipped test reads as a pass.
//!
//! `TASKLENS_TEST_BIN_DIR` runs the tests against other builds, such as `target/release` or the
//! installed programs in `/usr/bin`.

#![allow(clippy::unwrap_used)]
#![allow(dead_code, reason = "each test file uses part of the module")]

use std::io::{BufRead, BufReader};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};

/// The longest wait for one step. A debug build on a loaded PC needs about 10 s to open.
pub const STEP: Duration = Duration::from_secs(60);

const INSIDE: &str = "TASKLENS_TEST_INSIDE";
/// Path of the file that stands for `/proc/meminfo` inside the namespace, when a test has one.
const MEMINFO: &str = "TASKLENS_TEST_MEMINFO";
/// The X display number: another one for each test, because Xvfb writes `/tmp/server-<n>.xkm`.
const DISPLAY: &str = "TASKLENS_TEST_DISPLAY";
static STARTED: AtomicU32 = AtomicU32::new(0);

/// Runs `body` in a new PID namespace, by starting this test program again for the one test
/// `name`. With `own_meminfo`, `/proc/meminfo` in there is a file the test can write
/// ([`set_meminfo`]), because real memory shortage would hit the whole PC, and
/// `/proc/pressure/memory` never reports a stall, because the PC's own would open the rescue
/// window.
pub fn in_own_namespace(name: &str, own_meminfo: bool, body: impl FnOnce()) {
    if std::env::var_os(INSIDE).is_some() {
        return body();
    }
    let tmp = tempfile::tempdir().unwrap();
    let meminfo = tmp.path().join("meminfo");
    // Not `fs::copy`: that keeps the mode of /proc/meminfo, which is read-only.
    std::fs::write(&meminfo, std::fs::read("/proc/meminfo").unwrap()).unwrap();
    // The mounts need capabilities in the namespace; the test itself runs without them.
    // Control groups are not part of a PID namespace: End task on an app writes `cgroup.kill`,
    // which could end the terminal this test runs in. So they are read-only in here.
    let mut script = "mount --bind /sys/fs/cgroup /sys/fs/cgroup && \
         mount -o remount,bind,ro,nosuid,nodev,noexec /sys/fs/cgroup && \
         mkdir -p /tmp/.X11-unix && mount -t tmpfs tmpfs /tmp/.X11-unix && "
        .to_owned();
    if own_meminfo {
        script += "mount --bind \"$TASKLENS_TEST_MEMINFO\" /proc/meminfo && \
             mount --bind /dev/null /proc/pressure/memory && ";
    }
    script += "exec setpriv --ambient-caps=-all --inh-caps=-all \"$0\" \"$@\"";
    let nth = STARTED.fetch_add(1, Ordering::Relaxed);
    let display = 1000 + (std::process::id().wrapping_mul(8).wrapping_add(nth)) % 50_000;
    let out = Command::new("unshare")
        .args([
            "--user",
            "--map-current-user",
            "--keep-caps",
            "--net",
            "--mount",
        ])
        .args(["--pid", "--fork", "--kill-child", "--mount-proc"])
        .args(["sh", "-c", &script])
        .arg(std::env::current_exe().unwrap())
        .args([name, "--exact", "--nocapture", "--test-threads=1"])
        .env(INSIDE, "1")
        .env(MEMINFO, &meminfo)
        .env(DISPLAY, format!(":{display}"))
        .output()
        .expect("start unshare (package util-linux)");
    assert!(
        out.status.success(),
        "{name} failed in its own PID namespace ({}). \"Operation not permitted\" from unshare \
         means this PC does not allow user namespaces. Its output:\n{}{}",
        out.status,
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

/// Sets the share of memory `/proc/meminfo` calls available, in percent.
pub fn set_meminfo(available_pct: u64) {
    let path = std::env::var_os(MEMINFO).expect("own_meminfo");
    let text = std::fs::read_to_string(&path).unwrap();
    let total: u64 = text
        .lines()
        .find_map(|l| l.strip_prefix("MemTotal:"))
        .and_then(|v| v.trim().strip_suffix(" kB"))
        .and_then(|v| v.trim().parse().ok())
        .unwrap();
    let new: String = text
        .lines()
        .map(|l| match l.starts_with("MemAvailable:") {
            true => format!("MemAvailable: {} kB\n", total * available_pct / 100),
            false => format!("{l}\n"),
        })
        .collect();
    // In place: a new file would not be the one that is mounted.
    std::fs::write(&path, new).unwrap();
}

/// A child process that ends with the test.
pub struct Proc(pub Child);

impl Proc {
    pub fn pid(&self) -> u32 {
        self.0.id()
    }

    pub fn running(&mut self) -> bool {
        self.0.try_wait().unwrap().is_none()
    }

    /// The exit status, waiting at most `limit`.
    pub fn wait(&mut self, limit: Duration) -> Option<ExitStatus> {
        poll(limit, || self.0.try_wait().unwrap())
    }
}

impl Drop for Proc {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// Polls `f` every 100 ms until it returns `Some`, for at most `limit`.
pub fn poll<T>(limit: Duration, mut f: impl FnMut() -> Option<T>) -> Option<T> {
    let start = Instant::now();
    loop {
        let found = f();
        if found.is_some() || start.elapsed() > limit {
            return found;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

pub struct Desktop {
    // Dropped in this order: the bus and the X server before the folder they use.
    bus: Proc,
    xvfb: Proc,
    display: String,
    pub address: String,
    pub dir: tempfile::TempDir,
}

/// Starts `cmd` and returns it with the first line it prints.
fn first_line(cmd: &mut Command, package: &str) -> (Proc, String) {
    let mut child = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap_or_else(|e| panic!("start {cmd:?} (package {package}): {e}"));
    let mut line = String::new();
    BufReader::new(child.stdout.take().unwrap())
        .read_line(&mut line)
        .unwrap();
    let line = line.trim().to_owned();
    assert!(!line.is_empty(), "{cmd:?} printed nothing");
    (Proc(child), line)
}

/// A script for `Desktop::named` that waits 10 minutes with no child process: nothing is ever
/// written to its input.
pub const WAIT: &str = "read -rt 600";

impl Desktop {
    pub fn start() -> Self {
        let dir = tempfile::tempdir().unwrap();
        for name in ["home", "config", "state", "cache", "run"] {
            let path = dir.path().join(name);
            std::fs::create_dir(&path).unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700)).unwrap();
        }
        let display = std::env::var(DISPLAY).expect("a test inside in_own_namespace");
        // It prints the number once clients can connect. `-noreset`: without it the server starts
        // over each time its last client leaves, and refuses a program that connects just then.
        let (xvfb, _) = first_line(
            Command::new("Xvfb")
                .args([&display, "-displayfd", "1", "-screen", "0", "1600x1000x24"])
                .args(["-nolisten", "tcp", "-noreset"]),
            "xorg-server-xvfb, xvfb on Ubuntu",
        );
        let (bus, address) = first_line(
            Command::new("dbus-daemon")
                .args(["--session", "--nofork", "--nopidfile", "--print-address=1"])
                .env("XDG_RUNTIME_DIR", dir.path().join("run")),
            "dbus",
        );
        Desktop {
            bus,
            xvfb,
            display,
            address,
            dir,
        }
    }

    /// A command that sees only this desktop.
    pub fn command(&self, program: impl AsRef<std::ffi::OsStr>) -> Command {
        let dir = self.dir.path();
        let mut cmd = Command::new(program);
        cmd.env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("LANG", "C.UTF-8")
            .env("HOME", dir.join("home"))
            .env("XDG_CONFIG_HOME", dir.join("config"))
            .env("XDG_STATE_HOME", dir.join("state"))
            .env("XDG_CACHE_HOME", dir.join("cache"))
            .env("XDG_RUNTIME_DIR", dir.join("run"))
            .env("DISPLAY", &self.display)
            .env("DBUS_SESSION_BUS_ADDRESS", &self.address)
            // No helper prompts and no system services from here.
            .env("DBUS_SYSTEM_BUS_ADDRESS", "unix:path=/nonexistent/bus")
            .env("VK_ICD_FILENAMES", software_vulkan())
            .env("TASKLENS_LOG", "warn")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        cmd
    }

    /// Starts a Tasklens program (`tasklens`, `tasklens-watch`). What it prints as warnings and
    /// errors goes to the test's own output.
    pub fn program(&self, name: &str, args: &[&str]) -> Proc {
        let mut cmd = self.command(program_path(name));
        Proc(cmd.args(args).stderr(Stdio::inherit()).spawn().unwrap())
    }

    /// Starts `script` in a copy of bash under the process name `name`. Not a copy of `sleep` or
    /// `yes`: on Ubuntu 26.04 those are one program that looks at its own name.
    pub fn named(&self, name: &str, script: &str) -> Proc {
        let path = self.dir.path().join(name);
        std::fs::copy("/usr/bin/bash", &path).unwrap();
        let mut cmd = self.command(&path);
        // `Proc` keeps the other end of the input open.
        Proc(
            cmd.args(["-c", script])
                .stdin(Stdio::piped())
                .spawn()
                .unwrap(),
        )
    }

    fn tool(&self, name: &str, args: &[&str]) -> String {
        let out = self
            .command(name)
            .args(args)
            .stdout(Stdio::piped())
            .output()
            .unwrap_or_else(|e| panic!("start {name} (package {name}): {e}"));
        String::from_utf8_lossy(&out.stdout).trim().to_owned()
    }

    /// Ids of the visible windows whose title matches the regular expression `title`.
    pub fn windows(&self, title: &str) -> Vec<String> {
        let found = self.tool("xdotool", &["search", "--onlyvisible", "--name", title]);
        found.lines().map(str::to_owned).collect()
    }

    /// Waits for the one window titled `title` and gives it the keyboard.
    pub fn focus_window(&self, title: &str) {
        let ids = poll(STEP, || Some(self.windows(title)).filter(|w| !w.is_empty()));
        let ids = ids.unwrap_or_else(|| panic!("no window titled {title}"));
        assert_eq!(ids.len(), 1, "windows titled {title}: {ids:?}");
        self.tool("xdotool", &["windowfocus", "--sync", &ids[0]]);
    }

    pub fn key(&self, key: &str) {
        self.tool("xdotool", &["key", key]);
    }

    pub fn type_text(&self, text: &str) {
        self.tool("xdotool", &["type", "--delay", "50", text]);
    }

    /// Selects `pid` in the open window as `tasklens --select-pid` does, and returns its row as
    /// "Copy rows as table" (Ctrl+Shift+C) puts it on the clipboard: (column label, cell).
    pub fn row_of(&self, pid: u32) -> Vec<(String, String)> {
        let pid = pid.to_string();
        let mut last = String::new();
        let row = poll(STEP, || {
            let mut second = self.program("tasklens", &["--select-pid", &pid]);
            let status = second.wait(STEP).expect("the second copy did not exit");
            assert!(status.success(), "the second copy: {status}");
            poll(Duration::from_secs(5), || {
                self.key("ctrl+shift+c");
                std::thread::sleep(Duration::from_millis(200));
                let text = self.tool("timeout", &["5", "xclip", "-selection", "clipboard", "-o"]);
                last.clone_from(&text);
                let (header, row) = text.split_once('\n')?;
                let cells: Vec<_> = header
                    .split('\t')
                    .zip(row.split('\t'))
                    .map(|(h, c)| (h.trim().to_owned(), c.trim().to_owned()))
                    .collect();
                // "13 +1" is process 13 with one child in the row.
                let shown = cell(&cells, "PID").split(' ').next();
                (!row.contains('\n') && shown == Some(pid.as_str())).then_some(cells)
            })
        });
        row.unwrap_or_else(|| {
            panic!("the window never selected the row of process {pid}; last copied: {last:?}")
        })
    }
}

/// The cell under the column `label`, empty when the row has no such column.
pub fn cell<'a>(row: &'a [(String, String)], label: &str) -> &'a str {
    row.iter()
        .find(|(h, _)| h == label)
        .map_or("", |(_, c)| c.as_str())
}

fn program_path(name: &str) -> PathBuf {
    let path = match std::env::var_os("TASKLENS_TEST_BIN_DIR") {
        Some(dir) => Path::new(&dir).join(name),
        None => Path::new(env!("CARGO_BIN_EXE_tasklens")).with_file_name(name),
    };
    assert!(
        path.is_file(),
        "{} is missing: build the workspace first",
        path.display()
    );
    path
}

/// Mesa's software Vulkan driver: the same on every PC, and it leaves the GPU alone. Arch and
/// Ubuntu name the file differently.
fn software_vulkan() -> &'static str {
    ["lvp_icd.json", "lvp_icd.x86_64.json"]
        .iter()
        .map(|f| match *f {
            "lvp_icd.json" => "/usr/share/vulkan/icd.d/lvp_icd.json",
            _ => "/usr/share/vulkan/icd.d/lvp_icd.x86_64.json",
        })
        .find(|p| Path::new(p).is_file())
        .expect("Mesa's software Vulkan driver (package vulkan-swrast, mesa-vulkan-drivers)")
}
