//! Run the real logger and panic hook in their own process. Both are global.
use crate::{crash, logging, paths::Paths, settings_store::Store};
use gpui_kit::{AppContext, TestAppContext};
use std::{
    fs,
    path::Path,
    process::Command,
    sync::{Arc, OnceLock},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use tl_ui::queue::QueueState;
use tl_ui_settings::{
    fleet::WorkloadSource,
    settings::{Settings, UiState},
};

const FIXTURE: &str = include_str!("../../tl-queue/tests/fixtures/jobd-snapshot-fixture.json");

fn check(text: &str) {
    for marker in ["FAKE_CREDENTIAL_FOR_TESTS", "/home/fixture/private"] {
        assert!(FIXTURE.contains(marker));
        assert!(!text.contains(marker), "private jobd reason escaped");
    }
}

fn output_from(dir: &Path) -> String {
    fs::read_dir(dir)
        .unwrap()
        .map(|entry| fs::read_to_string(entry.unwrap().path()).unwrap())
        .collect()
}

#[test]
fn jobd_reason_stays_out_of_reports_and_settings() {
    const CHILD: &str = "TASKLENS_QUEUE_PRIVACY_CHILD";
    if std::env::var_os(CHILD).is_none() {
        let output = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "queue_privacy::jobd_reason_stays_out_of_reports_and_settings",
                "--nocapture",
            ])
            .env(CHILD, "1")
            .env("TASKLENS_LOG", "trace")
            .output()
            .unwrap();
        check(&String::from_utf8_lossy(&output.stdout));
        check(&String::from_utf8_lossy(&output.stderr));
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(String::from_utf8_lossy(&output.stdout).contains("1 passed"));
        return;
    }

    let dir = tempfile::tempdir().unwrap();
    let paths = Paths::from_vars(|key| (key == "HOME").then(|| dir.path().into())).unwrap();
    let (guard, recent) = logging::init(&paths.logs_dir()).unwrap();
    let ring = Arc::new(OnceLock::from(recent));
    crash::install_hook(paths.crash_dir(), ring.clone(), || {});
    let file = dir.path().join("snapshot.json");
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs();
    fs::write(&file, FIXTURE.replace("1797842000", &now.to_string())).unwrap();
    let mut settings = Settings::default();
    settings.fleet.workload_sources.push(WorkloadSource {
        id: "office".into(),
        command: vec!["/usr/bin/cat".into(), file.display().to_string()],
        refresh_seconds: 30,
        timeout_seconds: 2,
    });
    let mut cx = TestAppContext::single();
    cx.executor().allow_parking();
    let queues = cx.new(|_| QueueState::default());
    queues.update(&mut cx, |state, cx| state.sync(&settings.fleet, true, cx));
    let end = Instant::now() + Duration::from_secs(8);
    loop {
        cx.run_until_parked();
        if queues.read_with(&cx, |state, _| {
            state.queues().any(|(_, q)| {
                q.fresh(Instant::now())
                    .is_some_and(|(s, _)| s.waiting[6].reason_short.contains("<path>"))
            })
        }) {
            break;
        }
        assert!(Instant::now() < end, "no fixture response");
        std::thread::sleep(Duration::from_millis(10));
    }

    let store = Store::new(
        &paths,
        false,
        false,
        (Settings::default(), UiState::default()),
    );
    store.write_settings_now(&settings).unwrap();
    let saved = fs::read_to_string(paths.settings_file()).unwrap();
    assert!(saved.contains("workload_sources"));
    check(&saved);
    tracing::info!("queue privacy control");
    let thread = std::thread::spawn(|| panic!("test crash"));
    assert!(thread.join().is_err());
    let report = output_from(&paths.crash_dir());
    assert!(report.contains("test crash") && report.contains("queue privacy control"));
    check(&report);
    check(&ring.get().unwrap().snapshot().join("\n"));
    queues.update(&mut cx, |state, cx| state.sync(&settings.fleet, false, cx));
    drop(guard);
    let logs = output_from(&paths.logs_dir());
    assert!(logs.contains("queue privacy control"));
    check(&logs);
}
