use super::*;
use std::fs;

fn source(argv: &[&str]) -> Source {
    Source::new(argv.iter().map(|s| s.to_string()).collect(), 5, 2).unwrap()
}

fn until(mut ready: impl FnMut() -> bool) {
    let end = Instant::now() + Duration::from_secs(5);
    while !ready() {
        assert!(Instant::now() < end, "worker did not reach expected state");
        thread::sleep(Duration::from_millis(5));
    }
}

#[test]
fn rejects_relative_executables_and_passes_literal_arguments() {
    assert!(Source::new(vec!["echo".into()], 5, 2).is_err());
    let cmd = source(&["/usr/bin/printf", "%s", "$HOME; echo ignored"]);
    assert_eq!(
        command::run(&cmd, || false).unwrap(),
        b"$HOME; echo ignored"
    );
}

#[test]
fn isolated_environment_and_stdin() {
    let env = command::run(&source(&["/usr/bin/env"]), || false).unwrap();
    let env = String::from_utf8(env).unwrap();
    assert!(env.lines().all(|v| {
        [
            "HOME=",
            "XDG_RUNTIME_DIR=",
            "PATH=/usr/bin:/bin",
            "LANG=C.UTF-8",
        ]
        .iter()
        .any(|key| v.starts_with(key))
    }));
    let cmd = source(&[
        "/bin/sh",
        "-c",
        r#"test "$PWD" = "$HOME" && ! read -r line"#,
    ]);
    assert!(command::run(&cmd, || false).is_ok());
}

#[test]
fn timeout_with_open_or_closed_pipes() {
    for script in ["exec sleep 30", "exec >&- 2>&-; exec sleep 30"] {
        let mut cmd = source(&["/bin/sh", "-c", script]);
        cmd.timeout = Duration::from_millis(100);
        assert_eq!(command::run(&cmd, || false), Err(Failure::Timeout));
    }
}

#[test]
fn exact_caps_and_endless_output() {
    let cmd = source(&[
        "/bin/sh",
        "-c",
        "head -c 4096 /dev/zero >&2; head -c 1048576 /dev/zero",
    ]);
    assert_eq!(command::run(&cmd, || false).unwrap().len(), 1048576);
    for script in [
        "exec yes",
        "exec yes >&2",
        "head -c 4097 /dev/zero >&2",
        "head -c 1048577 /dev/zero",
    ] {
        assert!(matches!(
            command::run(&source(&["/bin/sh", "-c", script]), || false),
            Err(Failure::Overflow)
        ));
    }
}

#[test]
fn cancel_kills_grandchild_after_leader_exits() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("pid");
    let cmd = source(&[
        "/bin/sh",
        "-c",
        r#"sleep 30 & echo $$ $! > "$1""#,
        "test",
        path.to_str().unwrap(),
    ]);
    let pids = || {
        let text = fs::read_to_string(&path).ok()?;
        let (leader, grandchild) = text.trim().split_once(' ')?;
        Some((leader.parse::<u32>().ok()?, grandchild.parse::<u32>().ok()?))
    };
    // The runner keeps the exited leader waitable until it kills the group.
    let leader_exited = || {
        pids().is_some_and(|(leader, _)| {
            fs::read_to_string(format!("/proc/{leader}/stat")).is_ok_and(|s| s.contains(") Z "))
        })
    };
    assert_eq!(command::run(&cmd, leader_exited), Err(Failure::Cancelled));
    let stat = format!("/proc/{}/stat", pids().unwrap().1);
    until(|| fs::read_to_string(&stat).map_or(true, |s| s.contains(") Z ")));
}

#[test]
fn shared_poll_and_visibility() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("calls");
    let cmd = source(&[
        "/bin/sh",
        "-c",
        r#"echo call >> "$1"; echo value"#,
        "test",
        path.to_str().unwrap(),
    ]);
    let runner = cmd.start(|bytes| Ok(bytes.to_vec())).unwrap();
    let first = runner.subscribe();
    let second = runner.subscribe();
    assert!(!path.exists());
    runner.set_visible(true);
    until(|| first.latest().is_some());
    let update = first.latest().unwrap();
    assert!(Arc::ptr_eq(&update, &second.latest().unwrap()));
    assert_eq!(update.result.as_deref(), Ok(b"value\n".as_slice()));
    drop(first);
    assert!(second.latest().is_some());
    runner.set_visible(false);
    assert!(second.latest().is_none());
    runner.set_visible(true);
    until(|| second.latest().is_some());
    assert_eq!(fs::read_to_string(path).unwrap(), "call\ncall\n");
}

#[test]
fn hide_and_last_unsubscribe_cancel_in_flight() {
    for hide in [true, false] {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("pid");
        let cmd = source(&[
            "/bin/sh",
            "-c",
            r#"echo $$ > "$1"; exec sleep 30"#,
            "test",
            path.to_str().unwrap(),
        ]);
        let runner = cmd.start(|_| Ok(())).unwrap();
        runner.set_visible(true);
        let subscription = runner.subscribe();
        let pid = || fs::read_to_string(&path).ok()?.trim().parse::<u32>().ok();
        until(|| pid().is_some());
        let proc = format!("/proc/{}", pid().unwrap());
        if hide {
            runner.set_visible(false);
        } else {
            drop(subscription);
        }
        until(|| !Path::new(&proc).exists());
        assert!(!runner.0.state.lock().unwrap().active());
    }
}

#[test]
fn backoff_until_success() {
    let mut failures = 0;
    for (success, seconds) in [
        (false, 5),
        (false, 5),
        (false, 30),
        (false, 30),
        (true, 5),
        (false, 5),
    ] {
        assert_eq!(
            delay(Duration::from_secs(5), &mut failures, success).as_secs(),
            seconds
        );
    }
}

#[test]
fn backoff_never_shortens_a_long_refresh() {
    let refresh = Duration::from_secs(60);
    let mut failures = 0;
    for _ in 0..4 {
        assert_eq!(delay(refresh, &mut failures, false), refresh);
    }
}

#[test]
fn reactivation_does_not_skip_backoff() {
    use std::sync::mpsc::{RecvTimeoutError, channel};

    for hide in [true, false] {
        let (tx, rx) = channel();
        let cmd = source(&["/usr/bin/true"]);
        let runner = cmd
            .start(move |_| {
                tx.send(()).unwrap();
                Err::<(), _>(Failure::InvalidOutput)
            })
            .unwrap();
        runner.set_visible(true);
        let mut subscription = runner.subscribe();
        for _ in 0..3 {
            rx.recv_timeout(Duration::from_secs(5)).unwrap();
            // Publication means the worker counted this failure.
            until(|| subscription.latest().is_some());
            if hide {
                runner.set_visible(false);
                runner.set_visible(true);
            } else {
                drop(subscription);
                subscription = runner.subscribe();
            }
        }
        assert_eq!(
            rx.recv_timeout(Duration::from_secs(2)),
            Err(RecvTimeoutError::Timeout)
        );
        assert!(subscription.latest().is_none());
    }
}
