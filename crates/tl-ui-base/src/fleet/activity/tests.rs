use super::*;
use gpui_kit::TestAppContext;
use tl_model::{
    fleet::{FleetGpu, MemoryKind},
    ids::DeviceIdx,
    time::BootId,
};

const OBSERVED: u64 = 1_797_842_000;

#[gpui_kit::test]
fn badge_tracks_samples_and_worker_deadlines_independently(cx: &mut TestAppContext) {
    use crate::{
        app_env::EngineGlobal,
        hub::{GlobalHub, SnapshotHub},
    };
    use tl_ui_testkit::fake_engine::FakeEngine;
    let engine = FakeEngine::new();
    engine.set_capabilities(tl_model::remote_proto::Capabilities::ALL);
    let queues = cx.new(|_| QueueState::default());
    let host = cx.update(|cx| {
        let hub = cx.new(|cx| SnapshotHub::new(engine.clone(), cx));
        cx.set_global(GlobalHub(hub));
        cx.set_global(EngineGlobal(engine.clone()));
        HostContext::local(cx)
    });
    let state = cx.new(|cx| FleetHostState::new(host, "local".into(), queues.clone(), cx));
    let publish = |cx: &mut TestAppContext, second, peak| {
        engine.publish_with(|s| {
            let mut f = sample(peak, 0);
            f.header.version = s.sequence;
            f.sample_ns = second * 1_000_000_000_u64;
            s.published_ns = f.sample_ns;
            s.fleet = Some(Arc::new(f));
        });
        cx.run_until_parked();
    };
    let poll = |cx: &mut TestAppContext, age, gated| {
        queues.update(cx, |q, cx| {
            *q = QueueState::fixture(cx.background_executor().now(), |w| {
                w.state = "up".into();
                w.eligible_since = Some(OBSERVED - age);
                w.away_gated = gated;
            });
            cx.notify();
        });
        cx.run_until_parked();
    };
    let low = |cx: &TestAppContext| state.read_with(cx, |s, _| s.low_since);
    publish(cx, 1, 19.99);
    let received = state.read_with(cx, |s, _| s.received_at.unwrap());
    assert_eq!(low(cx), None);
    poll(cx, 1200, false);
    assert_eq!(
        received.duration_since(low(cx).unwrap()),
        Duration::from_secs(900)
    );
    assert_eq!(
        state.read_with(cx, |s, _| s.display().low_minutes),
        Some(15)
    );
    // A jobd restart moves eligibility one second past the load window start.
    poll(cx, 899, false);
    assert_eq!(low(cx), None);
    cx.executor().advance_clock(Duration::from_secs(1));
    cx.run_until_parked();
    let eligible_since = received - Duration::from_secs(899);
    assert_eq!(low(cx), Some(eligible_since));
    assert_eq!(
        state.read_with(cx, |s, _| s.display().low_minutes),
        Some(15)
    );
    publish(cx, 2, 25.);
    assert_eq!(low(cx), Some(eligible_since));
    publish(cx, 3, 26.);
    assert_eq!(low(cx), None);
    publish(cx, 4, 20.);
    assert_eq!(low(cx), None);
    cx.executor().advance_clock(Duration::from_secs(1));
    publish(cx, 5, 19.);
    assert_eq!(low(cx), Some(received - Duration::from_secs(898)));
    poll(cx, 901, true);
    assert_eq!(low(cx), None);
    poll(cx, 901, false);
    assert!(low(cx).is_some());
    publish(cx, 905, 23.);
    assert_eq!(low(cx), None);
    publish(cx, 906, 18.);
    assert!(low(cx).is_some());
    cx.executor().advance_clock(Duration::from_secs(46));
    cx.run_until_parked();
    assert_eq!(low(cx), None);
}

fn sample(cpu: f32, count: u16) -> FleetSnapshot {
    let devices: Vec<_> = (0..count)
        .map(|i| FleetGpu {
            key: format!("card{i}").into(),
            index: DeviceIdx(i),
            label: "card".into(),
            utilization_pct: Some(3.),
            memory_kind: MemoryKind::Dedicated,
            vram_used_bytes: None,
            vram_total_bytes: None,
        })
        .collect();
    let health = FleetHealth {
        tone: FleetTone::Calm,
        since_ns: 0,
        rules: Arc::default(),
        coverage: Arc::default(),
        window_complete: true,
        cpu_max_pct: Some(cpu),
        gpu_max_pct: devices
            .iter()
            .map(|g| (g.key.clone(), Some(9.99)))
            .collect(),
    };
    FleetSnapshot {
        header: Default::default(),
        engine_instance: 1,
        machine_id: "host".into(),
        boot_id: BootId(1),
        sample_ns: 1,
        cpu_pct: Some(12.),
        ram_total_bytes: None,
        ram_used_bytes: None,
        ram_available_bytes: None,
        installed_count: Some(count.into()),
        inventory_complete: true,
        devices: devices.into(),
        health: Some(Arc::new(health)),
        units: None,
    }
}

#[test]
fn raw_maxima_require_all_devices_and_complete_windows() {
    let low = LowActivity::default();
    assert!(qualifies(&sample(19.99, 0), low, false));
    assert!(!qualifies(&sample(20., 0), low, false));
    assert!(qualifies(&sample(25., 0), low, true));
    assert!(!qualifies(&sample(26., 0), low, true));
    let mut f = sample(10., 8);
    assert!(qualifies(&f, low, false));
    f.installed_count = Some(9);
    f.inventory_complete = false;
    assert!(!qualifies(&f, low, true));
    f.inventory_complete = true;
    assert!(!qualifies(&f, low, true));
    f.installed_count = Some(8);
    for (peak, enter, stay) in [
        (Some(10.), false, true),
        (Some(15.), false, true),
        (Some(15.01), false, false),
        (None, false, false),
    ] {
        Arc::make_mut(&mut Arc::make_mut(f.health.as_mut().unwrap()).gpu_max_pct)[7].1 = peak;
        assert_eq!(qualifies(&f, low, false), enter);
        assert_eq!(qualifies(&f, low, true), stay);
    }
    let mut f = sample(10., 0);
    Arc::make_mut(f.health.as_mut().unwrap()).window_complete = false;
    assert!(!qualifies(&f, low, true));
    assert!(!qualifies(
        &sample(12., 0),
        LowActivity {
            cpu_below_pct: 12,
            ..low
        },
        false
    ));
}

#[test]
fn only_fresh_mapped_workers_qualify_for_the_requested_duration() {
    let now = Instant::now();
    let q = QueueState::fixture(now, |_| {});
    assert!(QueueState::default().worker("local", now).is_none());
    assert!(q.worker("home", now).is_none());
    assert!(q.worker("local", now + Duration::from_secs(120)).is_none());
    let work = q.workload("local", now).unwrap();
    assert_eq!(work.source, "office");
    assert_eq!(work.running.len(), 1);
    assert_eq!(work.running[0].worker, "home");
    let (w, r) = q.worker("local", now).unwrap();
    assert_eq!(
        eligibility(w, r, now, duration(LowActivity::default()))
            .unwrap()
            .0,
        None
    );
    let window = duration(LowActivity {
        for_minutes: 10,
        ..Default::default()
    });
    assert_eq!(
        eligibility(w, r, now, window).unwrap().0,
        Some(now - Duration::from_secs(600))
    );
    let last = now + Duration::from_secs(45);
    assert!(eligibility(w, r, last, window).is_some());
    assert!(eligibility(w, r, last + Duration::from_nanos(1), window).is_none());
    let changes: [fn(&mut Worker); 8] = [
        |w| w.state = "off".into(),
        |w| w.state = "unreachable".into(),
        |w| w.routing = false,
        |w| w.held = true,
        |w| w.frozen = true,
        |w| w.away_gated = true,
        |w| w.eligible_since = None,
        |w| w.status_at = None,
    ];
    for change in changes {
        let q = QueueState::fixture(now, change);
        let (w, r) = q.worker("local", now).unwrap();
        assert!(eligibility(w, r, now, window).is_none());
    }
}
