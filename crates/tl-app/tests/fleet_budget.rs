//! UI-FLT-003. Run with the perf profile on a private KWin output.
use gpui_kit::{App, Entity, QuitMode, Window, point, px};
use rustix::time::{ClockId, clock_gettime};
use std::cell::RefCell;
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tl_model::fleet::{FleetGpu, FleetSnapshot, MemoryKind};
use tl_model::ids::DeviceIdx;
use tl_model::remote_proto::Capabilities;
use tl_model::snapshot::ComponentHeader;
use tl_model::validity::Validity;
use tl_ui::bench::TlAssets;
use tl_ui::bench::scenes::TableScroll;
use tl_ui::bench::stats::{
    BenchClocks, FrameBudget, FrameProbe, REFRESH_ENV, count_missed, no_side_start, no_side_stop,
    percentiles_ms, read_memory_mb,
};
use tl_ui::hosts_api::{HostLinkStatus, HostsApi};
use tl_ui::window::fleet::FleetPage;
use tl_ui::window::main::{main_window_view, open_main_window};
use tl_ui::{AppEnv, TasklensUi, UiInit};
use tl_ui_settings::fleet::PresetId;
use tl_ui_settings::settings::{HostEntry, Settings, UiState};
use tl_ui_testkit::fake_engine::FakeEngine;

fn clock(id: ClockId) -> u64 {
    let t = clock_gettime(id);
    t.tv_sec as u64 * 1_000_000_000 + t.tv_nsec as u64
}

fn publish(engines: &[Arc<FakeEngine>], tick: u64) {
    for (i, engine) in engines.iter().enumerate() {
        let load = (i as u64 * 7 + tick * 3) % 100;
        engine.publish_with(|s| {
            s.fleet = Some(Arc::new(FleetSnapshot {
                header: ComponentHeader {
                    version: s.sequence,
                    validity: Validity::Valid,
                    ..Default::default()
                },
                engine_instance: 1,
                machine_id: format!("host{i}").into(),
                boot_id: s.boot_id,
                sample_ns: s.sequence * 1_000_000_000,
                cpu_pct: Some(load as f32),
                ram_total_bytes: Some(32 << 30),
                ram_used_bytes: Some(load << 28),
                ram_available_bytes: Some((128 - load) << 28),
                installed_count: Some(2),
                inventory_complete: true,
                devices: [0, 1]
                    .map(|index| FleetGpu {
                        key: format!("key{index}").into(),
                        index: DeviceIdx(index),
                        label: format!("card{index}").into(),
                        utilization_pct: Some((load + 1 - u64::from(index)) as f32),
                        memory_kind: MemoryKind::Dedicated,
                        vram_used_bytes: Some((load + u64::from(index)) << 26),
                        vram_total_bytes: Some(8 << 30),
                    })
                    .into(),
                health: None,
                units: None,
            }));
        });
    }
}

struct Drive {
    page: Entity<FleetPage>,
    engines: Vec<Arc<FakeEngine>>,
    scroll: TableScroll,
    start: Instant,
    last: Instant,
    tick: u64,
    moved: usize,
}

impl Drive {
    fn arm(mut self, window: &Window, probe: Rc<RefCell<FrameProbe>>) {
        window.on_next_frame(move |window, cx| {
            if !probe.borrow().is_active() {
                return;
            }
            let now = Instant::now();
            let tick = (now - self.start).as_secs();
            if tick != self.tick {
                self.tick = tick;
                publish(&self.engines, tick);
                self.page.update(cx, |page, cx| match tick % 10 {
                    0 => page.select_preset(PresetId::Gpu, cx),
                    4 => page.bench_low_cpu(true, cx),
                    5 => page.bench_low_cpu(false, cx),
                    7 => page.select_preset(PresetId::Overview, cx),
                    _ => {}
                });
            }
            let handle = self.page.read(cx).bench_scroll();
            let y = self.scroll.advance(
                (now - self.last).as_nanos() as u64,
                handle.max_offset().y.into(),
            );
            self.last = now;
            if handle.offset().y != px(-y) {
                handle.set_offset(point(px(0.), px(-y)));
                self.moved += 1;
                window.refresh();
            }
            if tick == 34 {
                assert!(self.moved > 0);
            }
            self.arm(window, probe);
        });
    }
}

fn run(cx: &mut App) {
    let engines: Vec<_> = (0..15).map(|_| FakeEngine::new()).collect();
    for engine in &engines {
        engine.set_capabilities(Capabilities::ALL);
    }
    publish(&engines, 0);
    let mut settings = Settings::default();
    for id in [PresetId::Overview, PresetId::Gpu] {
        settings.fleet.presets.selected = id;
        settings.fleet.presets.edit().heat = true;
    }
    settings.hosts = (1..15)
        .map(|i| HostEntry {
            id: format!("{i:032x}"),
            name: format!("h{i}"),
            target: format!("me@h{i}"),
            ..Default::default()
        })
        .collect();
    let mut state = UiState::default();
    state.tabs.show_all_hosts = true;
    state.window.width = 1600;
    state.window.height = 1000;
    state.window.maximized = false;
    let mut env = AppEnv::test();
    let hosts = engines.clone();
    env.hosts = Some(HostsApi {
        connect: Arc::new(move |entry| {
            Ok(hosts[entry.name[1..]
                .parse::<usize>()
                .expect("fixture host number")]
            .clone())
        }),
        sync: Arc::new(|_| Vec::new()),
        status: Arc::new(|_| Some(HostLinkStatus::Connected)),
        remove: Arc::new(|_| true),
        reconnect: Arc::new(|_| unreachable!()),
        test: Arc::new(|_| unreachable!()),
    });
    TasklensUi::init(
        cx,
        engines[0].clone(),
        UiInit {
            settings,
            state,
            env,
            themes_json: None,
            persist: Box::new(|_, _| {}),
            persist_themes: Box::new(|_| {}),
            app_requests: async_channel::bounded(1).1,
            startup_toasts: Vec::new(),
        },
    );
    let handle = open_main_window(cx).expect("open fleet window");
    let page = main_window_view(cx)
        .expect("main window")
        .read(cx)
        .fleet_page
        .clone();
    let budget = FrameBudget::from_env_value(std::env::var_os(REFRESH_ENV).as_deref())
        .expect("output refresh rate");
    let clocks = BenchClocks {
        thread_cpu_ns: || clock(ClockId::ThreadCPUTime),
        process_cpu_ns: || clock(ClockId::ProcessCPUTime),
        side_start: no_side_start,
        side_stop: no_side_stop,
    };
    let probe = Rc::new(RefCell::new(FrameProbe::new(clocks, budget.capacity)));
    handle
        .update(cx, |_, window, _| {
            FrameProbe::start(probe.clone(), window);
            let start = Instant::now();
            Drive {
                page: page.clone(),
                engines,
                scroll: TableScroll::default(),
                start,
                last: start,
                tick: 0,
                moved: 0,
            }
            .arm(window, probe.clone());
        })
        .expect("start the frame probe");
    cx.spawn(async move |cx| {
        cx.background_executor().timer(Duration::from_secs(5)).await;
        handle.update(cx, |_, window, cx| {
            assert!(window.is_window_active());
            assert_eq!(page.read(cx).rows(cx).len(), 15);
            assert!(page.read(cx).preset().heat);
        }).expect("check the warmed up window");
        probe.borrow_mut().reset();
        let start = Instant::now();
        let memory = std::thread::spawn(move || {
            (0..30).map(|s| {
                std::thread::sleep((start + Duration::from_secs(s)).saturating_duration_since(Instant::now()));
                read_memory_mb().pss
            }).collect::<Vec<_>>()
        });
        cx.background_executor().timer(Duration::from_secs(30)).await;
        probe.borrow_mut().stop();
        let probe = probe.borrow();
        let cpu = probe.cpu_ns();
        let intervals = probe.intervals_ns();
        let pss = memory.join().expect("PSS sampler");
        assert!(pss.iter().all(|v| *v > 0.));
        assert!(!cpu.is_empty() && cpu.len() < budget.capacity);
        eprintln!("hz={} frames={} cpu_ms={:?} interval_ms={:?} missed_long={:?} cpu_over_6.94={} pss_mb={pss:?}",
            budget.refresh_hz, cpu.len(), percentiles_ms(cpu), percentiles_ms(intervals),
            count_missed(intervals, &budget), cpu.iter().filter(|&&v| v > 6_940_000).count());
        cx.update(|cx| cx.quit());
    }).detach();
}

#[test]
#[ignore = "requires a private nested Wayland display"]
fn fleet_frames() {
    assert!(
        std::env::var("WAYLAND_DISPLAY")
            .expect("private display socket")
            .ends_with("/tasklens-fleet-bench")
    );
    gpui_kit::application()
        .with_assets(TlAssets)
        .with_quit_mode(QuitMode::Explicit)
        .run(run);
}
