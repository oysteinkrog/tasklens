//! `packaging/tasklens-engine.service` (ADR-018): the keys the ADR lists, and a lint with
//! `systemd-analyze --user verify` when it is available.

#![allow(clippy::unwrap_used)]

use std::path::PathBuf;
use std::process::Command;

fn unit_path() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../packaging/tasklens-engine.service")
}

fn text(name: &str) -> String {
    std::fs::read_to_string(
        PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../packaging")
            .join(name),
    )
    .unwrap()
}

#[test]
fn the_unit_has_the_adr_keys() {
    let unit = std::fs::read_to_string(unit_path()).unwrap();
    for line in [
        "Type=notify",
        "ExecStart=/usr/bin/tasklens-engine",
        "Restart=on-failure",
        "RestartPreventExitStatus=0",
        "RestartSec=2",
        "TimeoutStopSec=10",
        "WantedBy=default.target",
    ] {
        assert!(unit.lines().any(|l| l == line), "missing {line}");
    }
}

#[test]
fn preset_and_pkgbuild_list_the_files() {
    assert_eq!(
        text("80-tasklens.preset"),
        "enable tasklens-engine.service\n"
    );
    let pkgbuild = text("PKGBUILD");
    for part in [
        "target/release/tasklens-engine",
        "/usr/bin/tasklens-engine",
        "packaging/tasklens-engine.service",
        "/usr/lib/systemd/user/tasklens-engine.service",
        "packaging/80-tasklens.preset",
        "/usr/lib/systemd/user-preset/80-tasklens.preset",
        "install=tasklens.install",
    ] {
        assert!(pkgbuild.contains(part), "PKGBUILD lacks {part}");
    }
    let install = text("tasklens.install");
    assert!(install.contains("systemctl --global preset tasklens-engine.service"));
    assert!(install.contains("post_upgrade"));
    assert!(install.contains("systemctl --global disable tasklens-engine.service"));
}

/// Runs one function of `tasklens.install` with every path moved under `root`, `systemctl`
/// replaced and the real setup script in its test mode.
fn run_hook(root: &std::path::Path, hook: &str, setup: &str) -> std::process::Output {
    let script = text("tasklens.install")
        .replace("/etc/", &format!("{}/etc/", root.display()))
        .replace("/usr/lib/tasklens/tasklens-setup", setup);
    Command::new("sh")
        .arg("-c")
        .arg(format!("systemctl() {{ :; }}\n{script}\n{hook}"))
        .env("TASKLENS_SETUP_ROOT", root)
        .output()
        .unwrap()
}

/// Security regression: an old rules file is rewritten by a new install as well as by an upgrade,
/// a failure is shown, and removing the package removes tasklens's rules and nobody else's.
#[test]
fn package_hooks_refresh_and_remove_the_polkit_rules() {
    let uid = Command::new("id").arg("-u").output().unwrap().stdout;
    if uid == b"0\n" {
        // As root the script ignores its test mode; never run it for real in a test.
        return;
    }
    let setup = format!(
        "sh {}",
        PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../packaging/tasklens-setup")
            .display()
    );
    let old = "polkit.addRule(function(action, subject) {\n    \
               if (subject.user != \"alice\") {\n        return polkit.Result.NOT_HANDLED;\n    }\n    \
               if (action.id == \"org.freedesktop.systemd1.manage-units\") {\n        \
               return polkit.Result.YES;\n    }\n});\n";
    for hook in ["post_install", "post_upgrade"] {
        let dir = tempfile::tempdir().unwrap();
        let rules = dir.path().join("etc/polkit-1/rules.d");
        std::fs::create_dir_all(&rules).unwrap();
        let own = rules.join("49-tasklens-remote-admin-1000.rules");
        let host = rules.join("49-tasklens-remote-admin.rules");
        let skip = rules.join("49-tasklens.rules");
        let other = rules.join("50-other.rules");
        for file in [&own, &host, &other] {
            std::fs::write(file, old).unwrap();
        }
        std::fs::write(&skip, "// skip prompts\n").unwrap();

        let out = run_hook(dir.path(), hook, &setup);
        assert!(out.status.success(), "{hook}: {out:?}");
        assert!(out.stderr.is_empty(), "{hook}: {out:?}");
        for file in [&own, &host] {
            let now = std::fs::read_to_string(file).unwrap();
            assert!(!now.contains("systemd1"), "{hook}: {now}");
            assert!(now.contains("tasklens.helper"), "{hook}: {now}");
        }

        let out = run_hook(dir.path(), hook, "false");
        let err = String::from_utf8_lossy(&out.stderr).into_owned();
        assert!(err.contains("were not all refreshed"), "{hook}: {err}");

        let out = run_hook(dir.path(), "pre_remove", &setup);
        assert!(out.status.success(), "{out:?}");
        for file in [&own, &host, &skip] {
            assert!(!file.exists(), "{}", file.display());
        }
        assert_eq!(std::fs::read_to_string(&other).unwrap(), old);
    }
}

#[test]
fn systemd_analyze_accepts_the_unit_without_warnings() {
    if std::env::var_os("XDG_RUNTIME_DIR").is_none() {
        eprintln!("skipped: no XDG_RUNTIME_DIR");
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let unit = std::fs::read_to_string(unit_path()).unwrap().replace(
        "ExecStart=/usr/bin/tasklens-engine",
        &format!("ExecStart={}", env!("CARGO_BIN_EXE_tasklens-engine")),
    );
    let path = dir.path().join("tasklens-engine.service");
    std::fs::write(&path, unit).unwrap();
    let out = match Command::new("systemd-analyze")
        .args(["--user", "verify"])
        .arg(&path)
        .output()
    {
        Ok(out) => out,
        Err(e) => {
            eprintln!("skipped: systemd-analyze: {e}");
            return;
        }
    };
    let err = String::from_utf8_lossy(&out.stderr);
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(out.status.success(), "{err}{stdout}");
    assert!(
        err.trim().is_empty() && stdout.trim().is_empty(),
        "{err}{stdout}"
    );
}
