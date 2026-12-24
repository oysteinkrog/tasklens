//! Bench scenes and the run loop (E01-007, UI-PRF-053). Run with `--features bench`.
#![cfg(feature = "bench")]

use std::cell::RefCell;
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use gpui_kit::{Entity, EntityId, TestAppContext, VisualTestContext};
use tl_model::client::EngineClient;
use tl_model::demand::CpuDemand;
use tl_model::ids::{NodeId, ProcessKey};
use tl_model::table::ProcessTableView;
use tl_model::time::now_boot_ns;
use tl_ui::bench::engine::{BenchEngine, BenchFeed};
use tl_ui::bench::scenes::{SOAK_TITLES, TABLE_SCROLL_PX_PER_S, TableScroller, open_scene};
use tl_ui::bench::stats::OUTPUT_PERIOD_NS;
use tl_ui::bench::synth::{
    BenchRng, SEED, TABLE_GROUP_SIZE, TABLE_GROUPS, TABLE_PROCESSES, TableSynth,
};
use tl_ui::bench::{BenchOptions, BenchScene};
use tl_ui_base::anim::AnimationDriver;
use tl_ui_base::demand::GlobalDemand;
use tl_ui_base::host::HostContext;
use tl_ui_base::settings_global::TlSettings;
use tl_ui_overview::widget::container::WidgetView;
use tl_ui_perf::performance::DeviceKey;
use tl_ui_perf::performance::cpu::CpuPage;
use tl_ui_perf::performance::overview::{OVERVIEW_KEY, OverviewPage};
use tl_ui_perf::performance::page::header_value_renders;
use tl_ui_testkit::fake_engine::FakeEngine;

use super::bench_run::run_scene;

fn draw(cx: &mut VisualTestContext) {
    for _ in 0..2 {
        cx.run_until_parked();
        cx.update(|window, cx| {
            window.simulate_next_frame(cx);
            window.draw(cx).clear(cx);
        });
    }
}

#[test]
fn scene_names_round_trip() {
    for scene in BenchScene::ALL {
        assert_eq!(BenchScene::from_arg(scene.as_str()), Some(scene));
    }
    assert_eq!(
        BenchScene::from_arg("table-2000"),
        Some(BenchScene::Table2000)
    );
    assert_eq!(BenchScene::from_arg("soak"), Some(BenchScene::Soak));
    assert_eq!(
        BenchScene::from_arg("perf-overview"),
        Some(BenchScene::PerfOverview)
    );
    assert_eq!(BenchScene::from_arg("charts"), None);
    let opts = BenchOptions::default();
    assert_eq!((opts.duration_s, opts.warmup_s, opts.json), (30, 5, None));
    let soak = BenchOptions::for_scene(BenchScene::Soak);
    assert_eq!((soak.duration_s, soak.warmup_s), (600, 0));
    assert_eq!(
        BenchOptions::for_scene(BenchScene::PerfCpu),
        BenchOptions::default()
    );
}

#[gpui_kit::test]
fn bench_scene_perf_cpu_builds_32_cells_and_9_cards(cx: &mut TestAppContext) {
    cx.executor().allow_parking();
    let engine = BenchEngine::start(BenchFeed::Synthetic, SEED, now_boot_ns());
    let window = cx
        .update(|cx| open_scene(cx, BenchScene::PerfCpu, engine.clone()))
        .expect("the scene window opens");
    let mut vcx = VisualTestContext::from_window(window.handle, cx);
    draw(&mut vcx);

    let view = window.view.clone();
    let (cells, cards, both, selected) = vcx.update(|_, cx| {
        let page = view.read(cx).page().expect("the Performance tab").read(cx);
        let cpu = page
            .page(&DeviceKey(Arc::from(DeviceKey::CPU)))
            .expect("CPU page built")
            .clone()
            .downcast::<CpuPage>()
            .expect("a CpuPage")
            .read(cx);
        (
            cpu.grid().view.read(cx).spec.cells.len(),
            page.sidebar().read(cx).cards().len(),
            cpu.bench_show_both(),
            page.selected().map(|k| k.0.to_string()),
        )
    });
    assert_eq!(cells, 32, "8 x 4 per-core grid");
    assert_eq!(
        cards, 9,
        "CPU, Memory, GPU 0, Disk 0 to 3, enp38s0, tailscale0"
    );
    assert!(both, "overall chart above the grid");
    assert_eq!(selected.as_deref(), Some(DeviceKey::CPU));
    engine.stop();
}

#[gpui_kit::test]
fn bench_scene_perf_overview_builds_five_boxes(cx: &mut TestAppContext) {
    cx.executor().allow_parking();
    let engine = BenchEngine::start(BenchFeed::Overview, SEED, now_boot_ns());
    let window = cx
        .update(|cx| open_scene(cx, BenchScene::PerfOverview, engine.clone()))
        .expect("the scene window opens");
    let mut vcx = VisualTestContext::from_window(window.handle, cx);
    draw(&mut vcx);

    let view = window.view.clone();
    let (selected, boxes, bars, cpu_built) = vcx.update(|_, cx| {
        let page = view.read(cx).page().expect("the Performance tab").read(cx);
        let overview = page
            .page(&DeviceKey(Arc::from(OVERVIEW_KEY)))
            .expect("Overview page built")
            .clone()
            .downcast::<OverviewPage>()
            .expect("an OverviewPage")
            .read(cx);
        (
            page.selected().map(|k| k.0.to_string()),
            overview.placement().boxes.len(),
            overview.cpu_box().read(cx).bars().values.len(),
            page.page(&DeviceKey(Arc::from(DeviceKey::CPU))).is_some(),
        )
    });
    assert_eq!(selected.as_deref(), Some(OVERVIEW_KEY));
    assert_eq!(boxes, 6, "CPU, memory, GPU, disk, network and Timeline");
    assert_eq!(bars, 32, "one bar per logical CPU");
    assert!(!cpu_built, "the CPU page is not built");
    let merged = vcx.update(|_, cx| cx.global::<GlobalDemand>().0.read(cx).merged());
    assert_eq!(merged.cpu, CpuDemand::PerCore);
    assert!(merged.cpu_fast, "{merged:?}");
    engine.stop();
}

/// crw.45: perf-overview-procs places the Top processes box with 10 rows and asks for the
/// process sweep.
#[gpui_kit::test]
fn bench_scene_perf_overview_procs_shows_top_processes(cx: &mut TestAppContext) {
    cx.executor().allow_parking();
    let engine = BenchEngine::start(BenchFeed::OverviewProcs, SEED, now_boot_ns());
    let window = cx
        .update(|cx| open_scene(cx, BenchScene::PerfOverviewProcs, engine.clone()))
        .expect("the scene window opens");
    let mut vcx = VisualTestContext::from_window(window.handle, cx);
    draw(&mut vcx);

    let view = window.view.clone();
    let (boxes, rows) = vcx.update(|_, cx| {
        let page = view.read(cx).page().expect("the Performance tab").read(cx);
        let overview = page
            .page(&DeviceKey(Arc::from(OVERVIEW_KEY)))
            .expect("Overview page built")
            .clone()
            .downcast::<OverviewPage>()
            .expect("an OverviewPage")
            .read(cx);
        (
            overview.placement().boxes.len(),
            overview
                .procs_box()
                .map(|b| b.read(cx).rows().len())
                .unwrap_or(0),
        )
    });
    assert_eq!(
        boxes, 7,
        "the five device boxes, Timeline and Top processes"
    );
    assert_eq!(rows, 10);
    let merged = vcx.update(|_, cx| cx.global::<GlobalDemand>().0.read(cx).merged());
    assert!(merged.process_top && !merged.process_table, "{merged:?}");
    engine.stop();
}

#[gpui_kit::test]
fn perf_overview_static_requests_no_frames(cx: &mut TestAppContext) {
    // Like `static`: the run fails if the driver requested a frame.
    let report = run_scene(cx, BenchScene::PerfOverviewStatic, 2, None, None, true)
        .expect("perf-overview-static passes");
    assert_eq!(report.scene, "perf-overview-static");
    assert!(report.frames > 0, "the window painted");
}

#[gpui_kit::test]
fn json_written_when_requested(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().expect("temp dir");
    let path = dir.path().join("perf-cpu.json");
    let report = run_scene(cx, BenchScene::PerfCpu, 1, Some(path.clone()), None, true)
        .expect("perf-cpu passes");
    assert_eq!(report.scene, "perf-cpu");
    let text = std::fs::read_to_string(&path).expect("the JSON file exists");
    let json: serde_json::Value = serde_json::from_str(&text).expect("valid JSON");
    assert_eq!(json["scene"], "perf-cpu");
    assert!(json["bridge_latency_ms"].is_null());
    assert!(json["gpu"].is_null());
    assert!(report.frames > 0, "simulated frames were recorded");
    assert_eq!(json["warmup_stalls"], 0);
}

#[gpui_kit::test]
fn moving_scene_without_frames_fails(cx: &mut TestAppContext) {
    let result = run_scene(cx, BenchScene::PerfCpu, 1, None, None, false);
    assert_eq!(
        result.map(|r| r.scene).map_err(|e| e.to_string()),
        Err("perf-cpu: 0 frames drawn; possible frame-callback stall".to_owned())
    );
}

#[gpui_kit::test]
fn bridge_fails_without_samples(cx: &mut TestAppContext) {
    let real: Arc<dyn EngineClient> = FakeEngine::new();
    let result = run_scene(cx, BenchScene::Bridge, 1, None, Some(real), true);
    assert_eq!(
        result.map(|r| r.scene).map_err(|e| e.to_string()),
        Err("bridge: only 0 samples arrived".to_owned())
    );
}

#[test]
fn bench_fixture_runs_unpaced() {
    assert!(
        tl_ui_settings::settings::Settings::default()
            .performance
            .pixel_paced_scrolling,
        "the user default is paced"
    );
    for scene in BenchScene::ALL {
        let (settings, _) = tl_ui::bench::scenes::fixture(scene);
        assert!(!settings.performance.pixel_paced_scrolling, "{scene:?}");
    }
}

/// Runs `scene` with the setting at the fixture value: the report says "off" and frames drew.
fn unpaced_run(cx: &mut TestAppContext, scene: BenchScene, secs: u32) {
    let report = run_scene(cx, scene, secs, None, None, true)
        .unwrap_or_else(|e| panic!("{scene:?} runs: {e}"));
    assert_eq!(report.pacing, "off", "{scene:?} pacing");
    assert!(report.frames > 0, "{scene:?} drew no frames");
}

#[gpui_kit::test]
fn perf_cpu_runs_unpaced(cx: &mut TestAppContext) {
    unpaced_run(cx, BenchScene::PerfCpu, 1);
}

#[gpui_kit::test]
fn perf_overview_runs_unpaced(cx: &mut TestAppContext) {
    unpaced_run(cx, BenchScene::PerfOverview, 1);
}

#[gpui_kit::test]
fn perf_overview_procs_runs_unpaced(cx: &mut TestAppContext) {
    unpaced_run(cx, BenchScene::PerfOverviewProcs, 1);
}

#[gpui_kit::test]
fn table_2000_runs_unpaced(cx: &mut TestAppContext) {
    unpaced_run(cx, BenchScene::Table2000, 1);
}

#[gpui_kit::test]
fn static_runs_unpaced(cx: &mut TestAppContext) {
    unpaced_run(cx, BenchScene::Static, 1);
}

#[gpui_kit::test]
fn perf_overview_static_runs_unpaced(cx: &mut TestAppContext) {
    unpaced_run(cx, BenchScene::PerfOverviewStatic, 1);
}

#[gpui_kit::test]
fn soak_runs_unpaced(cx: &mut TestAppContext) {
    unpaced_run(cx, BenchScene::Soak, 3);
}

/// The process keys of `view`'s process rows, in display order.
fn process_keys(view: &ProcessTableView) -> Vec<ProcessKey> {
    view.rows
        .iter()
        .filter_map(|r| match r.node {
            NodeId::Process(key) => Some(key),
            _ => None,
        })
        .collect()
}

fn first_tick(seed: u64) -> (TableSynth, BenchRng, Arc<ProcessTableView>) {
    let mut rng = BenchRng::new(seed);
    let mut synth = TableSynth::new(&mut rng);
    let view = synth.tick_1hz(&mut rng, 3_600_000_000_000);
    (synth, rng, view)
}

#[test]
fn bench_table_2000_scene_exists_and_is_deterministic() {
    assert_eq!(
        BenchScene::from_arg("table-2000"),
        Some(BenchScene::Table2000)
    );
    let (_, _, a) = first_tick(SEED);
    let (_, _, b) = first_tick(SEED);
    let keys = process_keys(&a);
    assert_eq!(keys.len(), TABLE_PROCESSES);
    assert_eq!(keys, process_keys(&b));
}

#[test]
fn table_synth_sorted_grouped_2000() {
    let (synth, _, view) = first_tick(SEED);
    let procs = synth.processes();
    assert_eq!(view.rows.len(), 1 + TABLE_GROUPS + TABLE_PROCESSES);
    assert_eq!((view.total, view.shown, view.restricted), (2000, 2000, 0));
    assert_eq!(view.rows[0].depth, 0, "the Apps header first");

    let mut group_cpu: Vec<f32> = Vec::new();
    let mut members: Vec<(f32, ProcessKey)> = Vec::new();
    let check_members = |members: &mut Vec<(f32, ProcessKey)>| {
        assert!(members.is_empty() || members.len() == TABLE_GROUP_SIZE);
        for pair in members.windows(2) {
            let ((ca, ka), (cb, kb)) = (pair[0], pair[1]);
            assert!(ca > cb || (ca == cb && ka < kb), "member order");
        }
        members.clear();
    };
    for row in &view.rows[1..] {
        match (row.group, row.record) {
            (Some(g), None) => {
                check_members(&mut members);
                let group = &view.groups[g as usize];
                assert_eq!(row.depth, 1);
                assert_eq!(group.members as usize, TABLE_GROUP_SIZE);
                group_cpu.push(group.cpu_pct);
            }
            (None, Some(i)) => {
                let r = &procs.records[i as usize];
                assert_eq!(row.depth, 2);
                assert_eq!(row.node, NodeId::Process(r.key));
                members.push((r.cpu_pct, r.key));
            }
            other => panic!("unexpected row {other:?}"),
        }
    }
    check_members(&mut members);
    assert_eq!(group_cpu.len(), TABLE_GROUPS);
    assert!(
        group_cpu.windows(2).all(|p| p[0] >= p[1]),
        "groups by CPU descending"
    );
    for g in view.groups.iter() {
        let sum: f32 = procs
            .records
            .iter()
            .filter(|r| r.group == g.key)
            .map(|r| r.cpu_pct)
            .sum();
        assert!(
            (g.cpu_pct - sum).abs() < 1e-3,
            "group CPU is the member sum"
        );
    }
    assert!(
        procs.records.windows(2).all(|p| p[0].key < p[1].key),
        "records sorted by ProcessKey"
    );
}

#[test]
fn table_synth_changes_every_tick() {
    let (mut synth, mut rng, first) = first_tick(SEED);
    let before = synth.processes();
    let second = synth.tick_1hz(&mut rng, 3_601_000_000_000);
    let after = synth.processes();
    assert!(second.header.version > first.header.version);
    for (a, b) in before.records.iter().zip(after.records.iter()) {
        assert_eq!(a.key, b.key);
        assert_ne!(a.cpu_pct, b.cpu_pct, "{} CPU changed", a.meta.name);
        assert_ne!(a.rss_anon_bytes, b.rss_anon_bytes);
        assert_ne!(a.gpu_util_pct, b.gpu_util_pct);
    }
    assert_ne!(process_keys(&first), process_keys(&second), "order changed");
}

#[gpui_kit::test]
fn table_scroll_bounces_at_1200_px_per_s(cx: &mut TestAppContext) {
    cx.executor().allow_parking();
    let engine = BenchEngine::start(BenchFeed::Table, SEED, now_boot_ns());
    let window = cx
        .update(|cx| open_scene(cx, BenchScene::Table2000, engine.clone()))
        .expect("the scene window opens");
    let mut vcx = VisualTestContext::from_window(window.handle, cx);
    let page = window
        .view
        .read_with(&vcx, |v, _| v.processes().cloned())
        .expect("the Processes tab");

    // The engine answers the page's first query on its next 1 Hz tick, in real time.
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        draw(&mut vcx);
        let rows = vcx.update(|_, cx| {
            page.read(cx)
                .table()
                .read(cx)
                .delegate
                .query()
                .shown()
                .map_or(0, |v| v.rows.len())
        });
        if rows > 0 {
            break;
        }
        assert!(Instant::now() < deadline, "the table never arrived");
        std::thread::sleep(Duration::from_millis(50));
    }

    // No more samples: one that lands just before the last draw re-sorts the table, which then
    // follows its top row (UI-PRC-010), and that would count as scrolling.
    engine.stop();
    draw(&mut vcx);

    let scroller = vcx.update(|_, cx| Rc::new(RefCell::new(TableScroller::new(&page, cx))));
    let handle = vcx.update(|_, cx| page.read(cx).scroll_handle(cx));
    let offset = || -f32::from(handle.0.borrow().base_handle.offset().y);
    let start = offset();
    for _ in 0..144 {
        vcx.update(|_, cx| scroller.borrow_mut().frame(OUTPUT_PERIOD_NS, cx));
        draw(&mut vcx);
    }
    let moved = offset() - start;
    assert!(
        (moved - TABLE_SCROLL_PX_PER_S).abs() <= 20.,
        "moved {moved} px in 1 s"
    );

    // Run on to the bottom; the next frame moves up.
    let mut frames = 0;
    while !scroller.borrow().scroll().up {
        vcx.update(|_, cx| scroller.borrow_mut().frame(OUTPUT_PERIOD_NS, cx));
        frames += 1;
        assert!(frames < 100_000, "never reached the bottom");
    }
    let bottom = offset();
    let max = f32::from(handle.0.borrow().base_handle.max_offset().y);
    assert!((bottom - max).abs() < 0.5, "stopped at {bottom}, max {max}");
    vcx.update(|_, cx| scroller.borrow_mut().frame(OUTPUT_PERIOD_NS, cx));
    assert!(offset() < bottom, "moves upward after the bottom");
}

#[gpui_kit::test]
fn soak_scene_opens_three_windows(cx: &mut TestAppContext) {
    cx.executor().allow_parking();
    let engine = BenchEngine::start(BenchFeed::Soak, SEED, now_boot_ns());
    let scene = cx
        .update(|cx| open_scene(cx, BenchScene::Soak, engine.clone()))
        .expect("the soak windows open");
    assert_eq!(scene.graphs.len(), SOAK_TITLES.len());
    assert_eq!(cx.update(|cx| cx.windows().len()), 3);
    let handles: Vec<_> = std::iter::once(scene.handle)
        .chain(scene.graphs.iter().map(|(h, _)| *h))
        .collect();
    // 10 s of simulated time, one frame per window per 100 ms.
    for _ in 0..100 {
        for &h in &handles {
            let mut vcx = VisualTestContext::from_window(h, cx);
            vcx.run_until_parked();
            vcx.update(|window, cx| {
                window.simulate_next_frame(cx);
                window.draw(cx).clear(cx);
            });
        }
        cx.executor().advance_clock(Duration::from_millis(100));
    }
    let requested: Vec<u64> = cx.update(|cx| {
        scene
            .drivers(cx)
            .iter()
            .map(|d| d.read(cx).stats.requested)
            .collect()
    });
    assert_eq!(requested.len(), 3);
    assert!(
        requested.iter().all(|&r| r > 0),
        "every window's charts request frames: {requested:?}"
    );
    engine.stop();
}

#[gpui_kit::test]
fn soak_sums_stalls(cx: &mut TestAppContext) {
    // Only the last window gets simulated frames, so the other two stall.
    let report = run_scene(cx, BenchScene::Soak, 3, None, None, true).expect("soak passes");
    assert_eq!(report.scene, "soak");
    let per_window: Vec<u64> = cx.update(|cx| {
        cx.windows()
            .into_iter()
            .map(|h| {
                h.update(cx, |_, window, cx| {
                    AnimationDriver::global(window, cx).read(cx).stats.stalls
                })
                .expect("window open")
            })
            .collect()
    });
    assert_eq!(per_window.len(), 3);
    assert_eq!(
        u64::from(report.stalls + report.warmup_stalls),
        per_window.iter().sum::<u64>(),
        "report {} + {} vs windows {per_window:?}",
        report.stalls,
        report.warmup_stalls
    );
}

/// Work counters of one perf-cpu or static window, summed over its charts.
#[derive(Clone, Copy, Debug, Default)]
struct Work {
    paints: u64,
    sidebar_renders: u32,
    card_renders: u32,
    card_builds: u32,
    card_paths: u32,
    overall_renders: u32,
    overall_builds: u32,
    overall_paths: u32,
    grid_renders: u32,
    grid_builds: u32,
    grid_paths: u32,
    grid_text_shapes: u32,
}

fn work(scene: &tl_ui::bench::scenes::SceneWindow, cx: &mut VisualTestContext) -> Work {
    let view = scene.view.clone();
    cx.update(|_, cx| {
        let v = view.read(cx);
        let page = v.page().expect("the Performance tab").read(cx);
        let sidebar = page.sidebar().read(cx);
        let cpu = page
            .page(&DeviceKey(Arc::from(DeviceKey::CPU)))
            .expect("CPU page built")
            .clone()
            .downcast::<CpuPage>()
            .expect("a CpuPage")
            .read(cx);
        let overall = cpu.overall(cx).expect("the Overall chart").read(cx);
        let grid = cpu.grid().view.read(cx);
        let mut w = Work {
            paints: v.paints(),
            sidebar_renders: sidebar.render_count.get(),
            overall_renders: overall.render_count.get(),
            overall_builds: overall.build_count.get(),
            overall_paths: overall.path_paints.get(),
            grid_renders: grid.render_count.get(),
            grid_builds: grid.build_count.get(),
            grid_paths: grid.path_paints.get(),
            grid_text_shapes: grid.heading_shapes.get() + grid.value_shapes.get(),
            ..Work::default()
        };
        for card in sidebar.cards() {
            let c = card.chart.read(cx);
            w.card_renders += c.render_count.get();
            w.card_builds += c.build_count.get();
            w.card_paths += c.path_paints.get();
        }
        w
    })
}

/// Diagnostic for tasklens-wlf.27 and wlf.28, not a gate: how much chart work one redraw asks
/// for in `static` and `perf-cpu`, counted in the test platform (no GPU). Run with `cargo test
/// -p tl-ui --features bench --test ui -- bench_scenes::redraw_work --ignored --nocapture`.
fn redraw_work(cx: &mut TestAppContext, scene_kind: BenchScene) {
    cx.executor().allow_parking();
    {
        let engine = BenchEngine::start(BenchFeed::Synthetic, SEED, now_boot_ns());
        let scene = cx
            .update(|cx| open_scene(cx, scene_kind, engine.clone()))
            .expect("the scene window opens");
        let mut vcx = VisualTestContext::from_window(scene.handle, cx);
        draw(&mut vcx);
        let draws = 20u32;
        let before = work(&scene, &mut vcx);
        // One draw per real 100 ms, so each draw follows one 10 Hz publish.
        for _ in 0..draws {
            std::thread::sleep(Duration::from_millis(100));
            vcx.run_until_parked();
            vcx.update(|window, cx| {
                window.simulate_next_frame(cx);
                window.draw(cx).clear(cx);
            });
            vcx.executor().advance_clock(Duration::from_millis(100));
        }
        let after = work(&scene, &mut vcx);
        let d = |a: u32, b: u32| f64::from(a - b) / f64::from(draws);
        eprintln!(
            "{}: per draw: paints {:.1}, sidebar renders {:.1}, 9 cards renders {:.1} builds {:.1} \
             paths {:.1}, overall renders {:.1} builds {:.1} paths {:.1}, grid renders {:.1} \
             builds {:.1} paths {:.1} text shapes {:.1}",
            scene_kind.as_str(),
            (after.paints - before.paints) as f64 / f64::from(draws),
            d(after.sidebar_renders, before.sidebar_renders),
            d(after.card_renders, before.card_renders),
            d(after.card_builds, before.card_builds),
            d(after.card_paths, before.card_paths),
            d(after.overall_renders, before.overall_renders),
            d(after.overall_builds, before.overall_builds),
            d(after.overall_paths, before.overall_paths),
            d(after.grid_renders, before.grid_renders),
            d(after.grid_builds, before.grid_builds),
            d(after.grid_paths, before.grid_paths),
            d(after.grid_text_shapes, before.grid_text_shapes),
        );
        engine.stop();
    }
}

#[gpui_kit::test]
#[ignore = "diagnostic; prints counters"]
fn redraw_work_static(cx: &mut TestAppContext) {
    redraw_work(cx, BenchScene::Static);
}

#[gpui_kit::test]
#[ignore = "diagnostic; prints counters"]
fn redraw_work_perf_cpu(cx: &mut TestAppContext) {
    redraw_work(cx, BenchScene::PerfCpu);
}

/// The views on the perf-cpu CPU page path, in the order [`path_counts`] reads them.
const PATH_VIEWS: [&str; 14] = [
    "performance page",
    "sidebar",
    "9 card views",
    "9 card charts",
    "cpu page",
    "page header",
    "header value",
    "widget editor",
    "widget container",
    "widgets",
    "details view",
    "core grid view",
    "core grid chart",
    "overall chart",
];

/// The render counters of the views in [`PATH_VIEWS`].
fn path_counts(
    scene: &tl_ui::bench::scenes::SceneWindow,
    cx: &mut VisualTestContext,
) -> [u32; PATH_VIEWS.len()] {
    let view = scene.view.clone();
    cx.update(|_, cx| {
        let page = view.read(cx).page().expect("the Performance tab").read(cx);
        let sidebar = page.sidebar().read(cx);
        let cpu = page
            .page(&DeviceKey(Arc::from(DeviceKey::CPU)))
            .expect("CPU page built")
            .clone()
            .downcast::<CpuPage>()
            .expect("a CpuPage")
            .read(cx);
        let container = cpu.container().read(cx);
        let mut widgets = 0;
        for id in container.placed_ids() {
            widgets += match container.view(id) {
                Some(WidgetView::Metric(w)) => w.read(cx).render_count.get(),
                Some(WidgetView::Group(g)) => g.read(cx).render_count.get(),
                Some(WidgetView::Fixed(f)) => f.read(cx).render_count.get(),
                None => 0,
            };
        }
        let (mut card_views, mut card_charts) = (0, 0);
        for card in sidebar.cards() {
            card_views += card.view.read(cx).render_count.get();
            card_charts += card.chart.read(cx).render_count.get();
        }
        [
            page.render_count.get(),
            sidebar.render_count.get(),
            card_views,
            card_charts,
            cpu.render_count.get(),
            cpu.header_view()
                .expect("the page header")
                .read(cx)
                .render_count
                .get(),
            header_value_renders(),
            cpu.editor().read(cx).render_count.get(),
            container.render_count.get(),
            widgets,
            cpu.details_view().read(cx).render_count.get(),
            cpu.grid_view().read(cx).render_count.get(),
            cpu.grid().view.read(cx).render_count.get(),
            cpu.overall(cx)
                .expect("the Overall chart")
                .read(cx)
                .render_count
                .get(),
        ]
    })
}

/// The entity id of every view [`path_counts`] reads, each with its [`PATH_VIEWS`] index, in
/// the same order. The header value has no view of its own and is left out.
fn path_ids(
    scene: &tl_ui::bench::scenes::SceneWindow,
    cx: &mut VisualTestContext,
) -> Vec<(usize, Option<EntityId>)> {
    let view = scene.view.clone();
    cx.update(|_, cx| {
        let page_entity = view.read(cx).page().expect("the Performance tab").clone();
        let page = page_entity.read(cx);
        let sidebar = page.sidebar().read(cx);
        let cpu_entity = page
            .page(&DeviceKey(Arc::from(DeviceKey::CPU)))
            .expect("CPU page built")
            .clone()
            .downcast::<CpuPage>()
            .expect("a CpuPage");
        let cpu = cpu_entity.read(cx);
        let container = cpu.container().read(cx);
        let mut ids = vec![
            (0, Some(page_entity.entity_id())),
            (1, Some(page.sidebar().entity_id())),
        ];
        for card in sidebar.cards() {
            ids.push((2, Some(card.view.entity_id())));
        }
        for card in sidebar.cards() {
            ids.push((3, Some(card.chart.entity_id())));
        }
        ids.push((4, Some(cpu_entity.entity_id())));
        ids.push((5, cpu.header_view().map(Entity::entity_id)));
        ids.push((7, Some(cpu.editor().entity_id())));
        ids.push((8, Some(cpu.container().entity_id())));
        for id in container.placed_ids() {
            let entity = match container.view(id) {
                Some(WidgetView::Metric(w)) => Some(w.entity_id()),
                Some(WidgetView::Group(g)) => Some(g.entity_id()),
                Some(WidgetView::Fixed(f)) => Some(f.entity_id()),
                None => None,
            };
            ids.push((9, entity));
        }
        ids.push((10, Some(cpu.details_view().entity_id())));
        ids.push((11, Some(cpu.grid_view().entity_id())));
        ids.push((12, Some(cpu.grid().view.entity_id())));
        ids.push((13, cpu.overall(cx).map(|c| c.entity_id())));
        ids
    })
}

/// The first view in `now` whose entity is not the one in `then`, by name, or the list length
/// when a view came or went.
fn replaced_view(then: &[(usize, Option<EntityId>)], now: &[(usize, Option<EntityId>)]) -> String {
    match then.iter().zip(now).find(|(a, b)| a != b) {
        Some(((i, a), (j, b))) => {
            format!("{} {a:?} is now {} {b:?}", PATH_VIEWS[*i], PATH_VIEWS[*j])
        }
        None => format!("{} views are now {}", then.len(), now.len()),
    }
}

/// Runs the app until the hub holds the bench engine's first 1 Hz SYSTEM publish. Snapshot 1
/// has no SYSTEM data, so this publish makes the CPU page place its widgets again: the
/// secondary charts it can show change (`SecondaryAvail`). The publisher sends it on a real
/// clock, so it is waited for in real time, at most 30 s.
fn wait_for_first_system(cx: &mut VisualTestContext) {
    let start = Instant::now();
    loop {
        cx.run_until_parked();
        let version = cx.update(|_, cx| {
            HostContext::local_hub(cx)
                .expect("the local hub")
                .read(cx)
                .current()
                .system
                .header
                .version
        });
        if version >= 1 {
            return;
        }
        assert!(
            start.elapsed() < Duration::from_secs(30),
            "no SYSTEM publish within 30 s"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// Draws frames until every path view's entity stays the same for 3 frames in a row, at most
/// 200 frames. Returns the settled ids.
fn settle_path_views(
    scene: &tl_ui::bench::scenes::SceneWindow,
    cx: &mut VisualTestContext,
) -> Vec<(usize, Option<EntityId>)> {
    let mut ids = path_ids(scene, cx);
    let mut same = 0;
    for _ in 0..200 {
        cx.update(|window, cx| window.simulate_next_frame(cx));
        cx.run_until_parked();
        let now = path_ids(scene, cx);
        if now == ids {
            same += 1;
            if same == 3 {
                return ids;
            }
        } else {
            same = 0;
            ids = now;
        }
    }
    panic!("the CPU page path views did not settle in 200 frames: {ids:?}");
}

/// The sequence of the snapshot the local hub holds.
fn hub_sequence(cx: &mut VisualTestContext) -> u64 {
    cx.update(|_, cx| {
        HostContext::local_hub(cx)
            .expect("the local hub")
            .read(cx)
            .current()
            .sequence
    })
}

/// The view renders of one perf-cpu animation frame on the CPU page path (tasklens-wlf.40),
/// pinned: the median over 40 frames of each view's renders in a frame. Only frames in which
/// the hub installed no 10 Hz publish are counted (tasklens-ff0y5).
///
/// Before tasklens-wlf.40 the header row had no view of its own: each CPU page render built it
/// again, with the header value view, whose card chart notified it on every frame. Now the
/// header is a cached view, and the header value draws only when its text changes.
///
/// The widget editor is a cached view above the moving charts. A cached view that renders
/// again renders every cached view under it again (`window.refreshing`), so the container,
/// every widget and the Details view still render on every frame.
///
/// The frames are counted from the steady state (tasklens-ff0y5): after the first 1 Hz SYSTEM
/// publish, which places the CPU page's widgets again, and once no path view is replaced for 3
/// frames. A view replaced or a render count that goes down later fails the test by name.
///
/// This pins the unpaced path (every frame renders). Pixel pacing is on by default since
/// tasklens-nosaa; the bench fixture has it off and the test still sets it itself.
#[gpui_kit::test]
fn perf_cpu_frame_renders_on_cpu_page_path(cx: &mut TestAppContext) {
    let (median, report) = cpu_path_medians(cx, false);
    // Before tasklens-wlf.40: 1, 1, 9, 9, 1, (no view), 1, 1, 1, 4, 1, 1, 1, 1.
    let pinned = [1, 1, 9, 9, 1, 0, 0, 1, 1, 4, 1, 1, 1, 1];
    assert_eq!(median, pinned, "{report:?}");
}

/// With pixel pacing on, a frame that is not a pixel step arms no frame, so no view on the CPU
/// page path renders. The test clock never advances, so the pixel timer never fires.
#[gpui_kit::test]
fn perf_cpu_paced_frame_renders_nothing(cx: &mut TestAppContext) {
    let (median, report) = cpu_path_medians(cx, true);
    assert_eq!(median, vec![0u32; PATH_VIEWS.len()], "{report:?}");
}

fn cpu_path_medians(cx: &mut TestAppContext, paced: bool) -> (Vec<u32>, Vec<String>) {
    cx.executor().allow_parking();
    let engine = BenchEngine::start(BenchFeed::Synthetic, SEED, now_boot_ns());
    let scene = cx
        .update(|cx| open_scene(cx, BenchScene::PerfCpu, engine.clone()))
        .expect("the scene window opens");
    let mut vcx = VisualTestContext::from_window(scene.handle, cx);
    vcx.update(|_, cx| {
        TlSettings::update(cx, |d| d.settings.performance.pixel_paced_scrolling = paced)
    });
    draw(&mut vcx);
    wait_for_first_system(&mut vcx);
    let settled = settle_path_views(&scene, &mut vcx);
    let frames = 40usize;
    let max_frames = 400usize;
    let mut per_frame: Vec<[u32; PATH_VIEWS.len()]> = Vec::with_capacity(frames);
    let mut before = path_counts(&scene, &mut vcx);
    let mut sequence = hub_sequence(&mut vcx);
    let mut frame = 0;
    while per_frame.len() < frames {
        assert!(
            frame < max_frames,
            "only {} of {max_frames} frames took no 10 Hz publish; {frames} are needed",
            per_frame.len()
        );
        // The test platform draws a dirty window once the update's effects are flushed, as a
        // real platform draws on the next frame. A forced `draw` would render the root and its
        // plain children a second time.
        vcx.update(|window, cx| {
            window.simulate_next_frame(cx);
        });
        vcx.run_until_parked();
        let ids = path_ids(&scene, &mut vcx);
        assert!(
            ids == settled,
            "a CPU page path view was replaced in frame {frame}: {}",
            replaced_view(&settled, &ids)
        );
        let after = path_counts(&scene, &mut vcx);
        let mut delta = [0u32; PATH_VIEWS.len()];
        for (i, d) in delta.iter_mut().enumerate() {
            *d = after[i].checked_sub(before[i]).unwrap_or_else(|| {
                panic!(
                    "{} render count went down in frame {frame}: {} to {}",
                    PATH_VIEWS[i], before[i], after[i]
                )
            });
        }
        // A frame that installed a 10 Hz publish also renders for the new data. Under load
        // most frames can take one, so only the frames without one are counted.
        let now = hub_sequence(&mut vcx);
        if now == sequence {
            per_frame.push(delta);
        }
        sequence = now;
        before = after;
        frame += 1;
    }
    engine.stop();
    let median: Vec<u32> = (0..PATH_VIEWS.len())
        .map(|i| {
            let mut col: Vec<u32> = per_frame.iter().map(|f| f[i]).collect();
            col.sort_unstable();
            col[frames / 2]
        })
        .collect();
    let report: Vec<String> = PATH_VIEWS
        .iter()
        .zip(&median)
        .map(|(name, n)| format!("{name} {n}"))
        .collect();
    let label = if paced { "paced" } else { "unpaced" };
    eprintln!(
        "perf-cpu renders per frame, {label} (median): {}",
        report.join(", ")
    );
    (median, report)
}
