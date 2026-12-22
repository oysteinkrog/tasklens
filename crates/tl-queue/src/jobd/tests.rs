use super::*;

const FULL: &str = include_str!("../../tests/fixtures/jobd-snapshot-fixture.json");
const CUT: &[u8] = include_bytes!("../../tests/fixtures/jobd-snapshot-fixture-truncated.json");

#[test]
fn schema_and_pre_cap_totals() {
    let s = parse(FULL.as_bytes()).unwrap();
    assert_eq!(
        (&*s.queue, &*s.scope, s.workers_total),
        ("office", "global", 5)
    );
    assert_eq!(s.waiting.iter().filter(|j| j.starting()).count(), 1);
    assert_eq!(s.waiting[4].vram_gib, Some(10.));
    assert_eq!(s.running[1].worker, "home");
    assert!(s.running[1].unit.is_none());
    let s = parse(CUT).unwrap();
    assert_eq!((s.waiting.len(), s.cut.waiting), (200, 30));
    assert_eq!(
        (
            s.waiting_total,
            s.starting_total,
            s.oldest_waiting_submitted
        ),
        (207, 23, Some(1797830000))
    );
}

#[test]
fn private_fields_cannot_change_the_model_or_escape_in_errors() {
    let raw = "/home/fixture/private/token=FAKE_CREDENTIAL_FOR_TESTS";
    assert!(FULL.contains(raw));
    let clean = parse(FULL.as_bytes()).unwrap();
    assert!(clean == parse(FULL.replace(raw, "different").as_bytes()).unwrap());
    assert_eq!(
        clean.waiting[6].reason_short,
        "key: lock key cargo:<path> is busy"
    );
    assert!(clean == parse(FULL.replace("<path>", raw).as_bytes()).unwrap());
    for bad in [
        FULL.replace("\"schema_version\": 1", "\"schema_version\": 2"),
        FULL.replace("\"jobd_up\": true", "\"jobd_up\": false"),
        FULL.replace(
            "\"workers_total\": 5",
            &format!("\"workers_total\": \"{raw}\""),
        ),
    ] {
        assert_eq!(parse(bad.as_bytes()).err(), Some(Failure::InvalidOutput));
    }
}

#[test]
fn both_clocks_expire_and_failure_keeps_only_age() {
    let now = Instant::now();
    let refresh = Duration::from_secs(5);
    let mut queue = Queue::default();
    let good = Arc::new(Update {
        received: now,
        result: parse(FULL.as_bytes()),
    });
    let observed = UNIX_EPOCH + Duration::from_secs(1797842000);
    for (wall, seconds) in [
        (observed, 10),
        (observed + refresh, 5),
        (observed - refresh, 10),
    ] {
        let deadline = now + Duration::from_secs(seconds);
        assert_eq!(
            queue.install(good.clone(), refresh, now, wall),
            Some(deadline)
        );
        assert!(queue.fresh(deadline - Duration::from_millis(1)).is_some());
        assert!(queue.fresh(deadline).is_none());
    }
    let (s, receipt) = queue.fresh(now).unwrap();
    assert_eq!(
        receipt.age_of(s.workers[1].status_at.unwrap(), now),
        Some(Duration::from_secs(15))
    );
    assert_eq!(
        receipt.age_of(s.waiting[0].submitted, now),
        Some(Duration::from_secs(1000))
    );
    queue.install(
        Arc::new(Update {
            received: now,
            result: Err(Failure::Exit),
        }),
        refresh,
        now,
        observed,
    );
    assert!(queue.fresh(now).is_none());
    assert_eq!(queue.last_good().unwrap().age(now + refresh), refresh);
}

#[test]
fn exit_three_is_unavailable() {
    let cmd = crate::Source::new(
        vec![
            "/bin/sh".into(),
            "-c".into(),
            r#"echo '{"schema_version":1,"jobd_up":false,"error":"down"}'; exit 3"#.into(),
        ],
        5,
        2,
    )
    .unwrap();
    assert_eq!(
        crate::command::run(&cmd, || false).err(),
        Some(Failure::Exit)
    );
}

#[test]
fn runner_wakes_the_reader_after_publishing() {
    let source = crate::Source::new(
        vec!["/usr/bin/printf".into(), "%s".into(), FULL.into()],
        30,
        2,
    )
    .unwrap();
    let (tx, rx) = std::sync::mpsc::sync_channel(1);
    let runner = source
        .start_notifying(parse, move || {
            let _ = tx.try_send(());
        })
        .unwrap();
    let subscription = runner.subscribe();
    runner.set_visible(true);
    rx.recv_timeout(Duration::from_secs(5)).unwrap();
    let update = subscription.latest().unwrap();
    assert_eq!(update.result.as_ref().unwrap().workers_total, 5);
    runner.set_visible(false);
    assert!(subscription.latest().is_none());
}
