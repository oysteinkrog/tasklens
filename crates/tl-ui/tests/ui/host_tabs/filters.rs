use super::*;
use tl_model::fleet::{
    FleetDemand, FleetHealth, FleetRule, FleetTone, FleetUnits, RuleSource, RuleValue,
};

fn labels(rig: &Rig) -> Vec<gpui_kit::SharedString> {
    rig.vcx
        .read_entity(&rig.main, |m, cx| m.fleet_page.read(cx).row_labels(cx))
}

fn advance(rig: &mut Rig, seconds: u64) {
    rig.vcx
        .executor()
        .advance_clock(Duration::from_secs(seconds));
    rig.draw();
}

fn fixture(cx: &mut TestAppContext, names: &[&'static str]) -> Rig {
    let mut rig = boot(cx, names);
    for engine in rig.remotes.values().chain([&rig.local]) {
        reconnect_fleet(engine);
    }
    rig.draw();
    rig.press("ctrl-shift-a");
    rig.settle();
    rig
}

#[gpui_kit::test]
fn raw_boundary_and_deadline_keep_cached_rows(cx: &mut TestAppContext) {
    let mut rig = fixture(
        cx,
        &[
            "a", "b", "c", "d", "e", "f", "g", "h", "i", "j", "k", "l", "m", "n",
        ],
    );
    let publish = |rig: &mut Rig, n| {
        for engine in rig.remotes.values().chain([&rig.local]) {
            engine.publish_with(|s| fleet_cpu(s, n));
        }
        rig.draw();
    };
    publish(&mut rig, 19.9);
    fleet_click(&mut rig, "fleet-low-cpu");
    let counts = |rig: &Rig| {
        rig.vcx.read_entity(&rig.main, |m, cx| {
            let p = m.fleet_page.read(cx);
            (p.draws, p.row_ids())
        })
    };
    let before = counts(&rig);
    assert_eq!(before.1.len(), 15);
    for tick in 0..60 {
        publish(&mut rig, if tick % 2 == 0 { 20.1 } else { 19.9 });
        advance(&mut rig, 1);
        assert_eq!(labels(&rig).len(), 15);
        assert_eq!(counts(&rig), before);
    }
    rig.local.publish_with(|s| fleet_cpu(s, 20.1));
    rig.draw();
    advance(&mut rig, 9);
    assert_eq!(labels(&rig).len(), 15);
    advance(&mut rig, 1);
    assert_eq!(labels(&rig).len(), 14);
    advance(&mut rig, 1);
    assert_eq!(counts(&rig), (before.0 + 1, before.1.clone()));
    for _ in 0..10 {
        rig.local.publish_with(|s| fleet_cpu(s, 19.9));
        rig.draw();
        advance(&mut rig, 1);
    }
    assert_eq!(labels(&rig).len(), 15);
    assert_eq!(counts(&rig), (before.0 + 2, before.1));
}

#[gpui_kit::test]
fn disabled_minima_preserve_cpu_deadline(cx: &mut TestAppContext) {
    let mut rig = fixture(cx, &["remote"]);
    rig.local.publish_with(|s| fleet_cpu(s, 19.9));
    rig.draw();
    fleet_click(&mut rig, "fleet-low-cpu");
    assert_eq!(labels(&rig).len(), 1);
    rig.local.publish_with(|s| fleet_cpu(s, 20.1));
    rig.draw();
    advance(&mut rig, 1);
    fleet_click(&mut rig, "TlButton-FleetMinRam-plus");
    fleet_click(&mut rig, "TlButton-FleetMinVram-plus");
    rig.vcx.read_entity(&rig.main, |m, cx| {
        let filters = m.fleet_page.read(cx).preset().filters;
        assert_eq!((filters.min_ram_gib, filters.min_vram_gib), (9, 5));
        assert!(!filters.free_ram && !filters.free_vram);
    });
    assert_eq!(labels(&rig).len(), 1);
    advance(&mut rig, 8);
    assert_eq!(labels(&rig).len(), 1);
    advance(&mut rig, 1);
    assert!(labels(&rig).is_empty());
}

#[gpui_kit::test]
fn resource_filters_use_bytes_and_each_card(cx: &mut TestAppContext) {
    let mut rig = fixture(cx, &["pair", "split", "missing"]);
    for (name, free, ram, load) in [("pair", 4_u64, 8_u64, 9.99), ("split", 2, 7, 10.)] {
        rig.remotes[name].publish_with(|s| {
            fleet_cards(s, 19., 2, &[0, 1]);
            let f = Arc::make_mut(s.fleet.as_mut().expect("fixture installed a fleet sample"));
            f.ram_available_bytes = Some(ram << 30);
            let cards = Arc::make_mut(&mut f.devices);
            for g in cards.iter_mut() {
                g.utilization_pct = Some(load);
                g.vram_used_bytes = Some(6 << 30);
            }
            cards[1].vram_used_bytes = Some((8 - free) << 30);
        });
    }
    rig.draw();
    for key in ["fleet-low-gpu", "fleet-free-ram", "fleet-free-vram"] {
        fleet_click(&mut rig, key);
        let rows = labels(&rig);
        assert_eq!(rows.len(), 1);
        assert!(rows[0].contains("pair"));
        fleet_click(&mut rig, key);
    }
    fleet_click(&mut rig, "fleet-free-vram");
    fleet_click(&mut rig, "fleet-idle-units");
    assert!(labels(&rig).is_empty());
}

fn health(s: &mut Snapshot, source: Option<RuleSource>, tone: FleetTone) {
    fleet_cpu(s, 12.);
    let f = Arc::make_mut(s.fleet.as_mut().expect("fixture installed a fleet sample"));
    f.health = Some(Arc::new(FleetHealth {
        tone,
        since_ns: 0,
        rules: source
            .into_iter()
            .map(|source| FleetRule {
                source,
                device_key: None,
                tone,
                value: RuleValue::Reading(96.),
                since_ns: 0,
            })
            .collect(),
        coverage: Arc::default(),
        window_complete: true,
        cpu_max_pct: Some(12.),
        gpu_max_pct: Arc::default(),
    }));
}

fn strip(rig: &Rig) -> Vec<gpui_kit::SharedString> {
    rig.vcx.read_entity(&rig.main, |m, cx| {
        m.fleet_page.read(cx).attention_labels(cx)
    })
}

#[gpui_kit::test]
fn attention_orders_all_hosts_and_times_links_without_samples(cx: &mut TestAppContext) {
    use FleetTone::*;
    use RuleSource::*;
    let mut rig = fixture(
        cx,
        &["down", "old", "short", "long", "a", "b", "c", "legacy"],
    );
    assert!(rig.vcx.debug_bounds("fleet-no-trouble").is_some());
    for (name, source, age) in [
        ("short", MemStall, 10),
        ("long", MemPressure, 20),
        ("a", CpuTemp, 30),
        ("b", CpuTemp, 30),
        ("c", CpuThrottle, 30),
    ] {
        rig.remotes[name].publish_with(|s| {
            health(
                s,
                Some(source),
                if name.len() == 1 { Hot } else { Saturated },
            );
            Arc::make_mut(s.fleet.as_mut().unwrap()).sample_ns = age * 1_000_000_000;
        });
    }
    rig.remotes["legacy"].set_capabilities(Default::default());
    rig.remotes["legacy"].restart(tl_ui_testkit::fake_engine::empty_snapshot());
    rig.draw();
    assert!(strip(&rig).last().unwrap().contains("update engine"));
    let draws = |r: &Rig| {
        r.vcx
            .read_entity(&r.main, |m, cx| m.fleet_page.read(cx).draws)
    };
    let before = draws(&rig);
    {
        let mut statuses = rig.statuses.lock().unwrap();
        statuses.insert("down".into(), HostLinkStatus::Failed("timeout".into()));
        statuses.insert(
            "old".into(),
            HostLinkStatus::Incompatible {
                engine: tl_model::remote_proto::BootPrefix {
                    proto: 4,
                    app_version: "1.6.8".into(),
                    flags: 0,
                },
                needs: 5,
            },
        );
    }
    rig.tick();
    let ids = fleet_ids(&rig);
    let tied = if ids[5] < ids[6] {
        ["a", "b"]
    } else {
        ["b", "a"]
    };
    let lines = strip(&rig);
    assert_eq!(lines.len(), 7, "{lines:?}");
    for (line, name) in lines
        .iter()
        .zip(["down", "old", "long", "short", tied[0], tied[1]])
    {
        assert!(line.starts_with(name), "{lines:?}");
    }
    assert!(lines[3].contains("stall 10 s"));
    assert_eq!(lines[6].as_ref(), "+2 more");
    advance(&mut rig, 10);
    assert!(strip(&rig)[0].contains("offline 10 s"));
    assert_eq!(strip(&rig)[3], lines[3]);
    assert_eq!(draws(&rig), before);
}

#[gpui_kit::test]
fn attention_refreshes_once_per_frame_and_stops_when_hidden(cx: &mut TestAppContext) {
    let mut rig = fixture(cx, &["a", "b", "c", "d", "e", "f", "g", "h"]);
    let count = |rig: &Rig| {
        rig.vcx.read_entity(&rig.main, |m, cx| {
            m.fleet_page.read(cx).attention_refreshes(cx)
        })
    };
    let publish = |rig: &mut Rig, source| {
        for engine in rig.remotes.values() {
            engine.publish_with(|s| health(s, source, FleetTone::Hot));
        }
        rig.draw();
    };
    let before = count(&rig);
    publish(&mut rig, Some(RuleSource::CpuTemp));
    assert_eq!(count(&rig), before + 1);
    assert_eq!(strip(&rig).last().unwrap().as_ref(), "+2 more");
    publish(&mut rig, Some(RuleSource::CpuThrottle));
    assert_eq!(count(&rig), before + 2);
    pick_fleet_preset(&mut rig, "FleetPreset-fleet-preset-capacity");
    let hidden = count(&rig);
    publish(&mut rig, None);
    advance(&mut rig, 11);
    assert_eq!(count(&rig), hidden);
    pick_fleet_preset(&mut rig, "FleetPreset-fleet-preset-overview");
    assert!(strip(&rig).is_empty());
    rig.press("ctrl-1");
    let hidden = count(&rig);
    publish(&mut rig, Some(RuleSource::CpuTemp));
    assert_eq!(count(&rig), hidden);
    rig.press("ctrl-shift-a");
    assert_eq!(strip(&rig).last().unwrap().as_ref(), "+2 more");
}

#[gpui_kit::test]
fn attention_pins_filtered_host_until_selection_moves(cx: &mut TestAppContext) {
    let names = [
        "a", "b", "c", "d", "e", "f", "g", "h", "i", "j", "k", "l", "m", "n", "o", "p", "q", "r",
        "s", "t", "u", "v", "w", "x", "y", "z", "aa", "ab", "ac", "ad", "warm",
    ];
    let mut rig = fixture(cx, &names);
    for engine in rig.remotes.values().chain([&rig.local]) {
        engine.publish_with(|s| health(s, None, FleetTone::Calm));
    }
    let hot = |s: &mut Snapshot| {
        health(s, Some(RuleSource::CpuTemp), FleetTone::Hot);
        Arc::make_mut(s.fleet.as_mut().unwrap()).cpu_pct = Some(95.);
    };
    rig.remotes["warm"].publish_with(hot);
    rig.draw();
    let ids = fleet_ids(&rig);
    let id = ids.last().unwrap();
    let row: &'static str = format!("FleetRow-{id}-host").leak();
    let viewport = rig.vcx.debug_bounds("FleetRows").unwrap();
    assert!(rig.vcx.debug_bounds(row).unwrap().top() >= viewport.bottom());
    fleet_click(&mut rig, "fleet-low-cpu");
    assert_eq!(labels(&rig).len(), names.len());
    assert!(rig.vcx.debug_bounds(row).is_none());
    assert!(strip(&rig)[0].contains("warm · hot"));
    let button: &'static str = format!("FleetAttention-{id}").leak();
    fleet_click(&mut rig, button);
    assert_eq!(selected(&rig).as_deref(), Some(id.as_ref()));
    let revealed = rig.vcx.debug_bounds(row).unwrap();
    let viewport = rig.vcx.debug_bounds("FleetRows").unwrap();
    assert!(revealed.top() >= viewport.top() && revealed.bottom() <= viewport.bottom());
    rig.remotes["warm"].publish_with(hot);
    rig.draw();
    advance(&mut rig, 11);
    assert_eq!(labels(&rig).len(), ids.len());
    rig.press("up");
    assert_eq!(
        selected(&rig).as_deref(),
        Some(ids[names.len() - 1].as_ref())
    );
    assert_eq!(labels(&rig).len(), names.len());
    assert!(rig.vcx.debug_bounds(row).is_none());
    let position = rig.vcx.debug_bounds(button).unwrap().center();
    rig.vcx
        .simulate_mouse_down(position, gpui_kit::MouseButton::Left, Modifiers::none());
    rig.vcx.simulate_event(gpui_kit::MouseUpEvent {
        position,
        button: gpui_kit::MouseButton::Left,
        modifiers: Modifiers::none(),
        click_count: 2,
    });
    rig.draw();
    assert_eq!(rig.shown(), names.len());
}

fn busy_with_cards(s: &mut Snapshot) {
    health(s, Some(RuleSource::Disk), FleetTone::Busy);
    let health = s.fleet.as_ref().expect("health sample").health.clone();
    fleet_cards(s, 12., 2, &[1, 0]);
    Arc::make_mut(s.fleet.as_mut().expect("device sample")).health = health;
}

#[gpui_kit::test]
fn queue_line_and_worker_counts_follow_presets_and_filters(cx: &mut TestAppContext) {
    use std::time::{Instant, UNIX_EPOCH};
    use tl_ui_settings::fleet::WorkloadSource;

    cx.executor().allow_parking();
    let mut rig = boot(cx, &["home", "other"]);
    for engine in rig.remotes.values().chain([&rig.local]) {
        reconnect_fleet(engine);
    }
    let mut snapshot: serde_json::Value = serde_json::from_str(include_str!(
        "../../../../tl-queue/tests/fixtures/jobd-snapshot-fixture.json"
    ))
    .unwrap();
    snapshot["observed_at"] = UNIX_EPOCH.elapsed().unwrap().as_secs().into();
    rig.vcx.update(|_, cx| {
        TlSettings::update(cx, |data| {
            let settings = &mut data.settings;
            settings.local.group = Some("Desk".into());
            settings.fleet.worker_map = serde_json::from_value(serde_json::json!([
                {"source_id":"office", "worker_id":"local", "host_id":"local"},
                {"source_id":"office", "worker_id":"home", "host_id":settings.hosts[0].id},
                {"source_id":"office", "worker_id":"atlas", "host_id":settings.hosts[1].id}
            ]))
            .unwrap();
            settings.fleet.workload_sources.push(WorkloadSource {
                id: "office".into(),
                command: vec!["/usr/bin/printf".into(), "%s".into(), snapshot.to_string()],
                refresh_seconds: 30,
                timeout_seconds: 2,
            });
        });
    });
    rig.draw();
    rig.press("ctrl-shift-a");
    rig.settle();
    rig.local.publish_with(|s| health(s, None, FleetTone::Calm));
    rig.remotes["home"].publish_with(busy_with_cards);
    rig.remotes["other"].publish_with(|s| fleet_cpu(s, 90.));
    let until = Instant::now() + Duration::from_secs(8);
    let fresh = |r: &Rig| {
        r.vcx.read_entity(&r.main, |m, cx| {
            m.fleet_page
                .read(cx)
                .queues
                .read(cx)
                .queues()
                .any(|(_, q)| q.fresh(Instant::now()).is_some())
        })
    };
    while !fresh(&rig) {
        assert!(Instant::now() < until, "fixture provider did not respond");
        std::thread::sleep(Duration::from_millis(10));
        rig.vcx.run_until_parked();
    }
    rig.draw();
    let check = |r: &mut Rig, line: bool, panel: bool| {
        assert!(fresh(r));
        assert_eq!(r.vcx.debug_bounds("FleetQueueLine").is_some(), line);
        assert_eq!(r.vcx.debug_bounds("FleetWorkloads").is_some(), panel);
    };
    check(&mut rig, true, true);
    pick_fleet_preset(&mut rig, "FleetPreset-fleet-preset-trouble");
    check(&mut rig, false, false);
    pick_fleet_preset(&mut rig, "FleetPreset-fleet-preset-gpu");
    check(&mut rig, false, false);
    pick_fleet_preset(&mut rig, "FleetPreset-fleet-preset-capacity");
    check(&mut rig, false, true);

    let workers = |r: &Rig, shown: usize| {
        r.vcx.read_entity(&r.main, |m, cx| {
            let messages = m.fleet_page.read(cx).queue_messages(cx);
            assert_eq!(messages.len(), 1);
            assert!(
                messages[0].contains(&format!("6 waiting. {shown} of 5 workers shown here")),
                "{messages:?}"
            );
        });
    };
    workers(&rig, 3);
    fleet_click(&mut rig, "fleet-low-cpu");
    assert_eq!(labels(&rig).len(), 2);
    workers(&rig, 2);
    fleet_click(&mut rig, "FleetGrouping");
    fleet_click(&mut rig, "FleetFoldCalm");
    assert!(rig.vcx.debug_bounds("FleetFold-Desk").is_some());
    assert_eq!(labels(&rig).len(), 1);
    workers(&rig, 2);
    let disclosure = format!("FleetDisclosure-{}", fleet_ids(&rig)[1]).leak();
    fleet_click(&mut rig, disclosure);
    assert_eq!(labels(&rig).len(), 3);
    workers(&rig, 2);
    fleet_click(&mut rig, "FleetFold-Desk");
    assert_eq!(labels(&rig).len(), 4);
    workers(&rig, 2);
    fleet_click(&mut rig, "fleet-low-cpu");
    workers(&rig, 3);
    pick_fleet_preset(&mut rig, "FleetPreset-fleet-preset-overview");
    check(&mut rig, true, true);
}

#[gpui_kit::test]
fn preset_parts_and_rows_change_once(cx: &mut TestAppContext) {
    use FleetTone::*;
    use RuleSource::{Cpu, MemStall};
    let mut rig = fixture(cx, &["legacy", "busy", "stall", "saturated", "low"]);
    rig.local.publish_with(|s| health(s, None, Calm));
    rig.remotes["legacy"].set_capabilities(Default::default());
    rig.remotes["legacy"].restart(tl_ui_testkit::fake_engine::empty_snapshot());
    rig.remotes["busy"].publish_with(busy_with_cards);
    rig.remotes["stall"].publish_with(|s| health(s, Some(MemStall), Saturated));
    rig.remotes["saturated"].publish_with(|s| health(s, Some(Cpu), Saturated));
    rig.remotes["low"].publish_with(|s| health(s, None, Calm));
    rig.draw();
    let low = rig.vcx.read_entity(&rig.main, |m, cx| {
        m.fleet_page.read(cx).rows(cx)[5].state.clone()
    });
    rig.vcx.update(|_, cx| {
        low.update(cx, |s, cx| {
            s.low_since = Some(cx.background_executor().now());
            cx.notify();
        })
    });
    rig.draw();
    let ids = fleet_ids(&rig);
    let attention: &str = format!("FleetAttention-{}", ids[3]).leak();
    let mut selectors: Vec<&'static str> = ids
        .iter()
        .map(|id| -> &'static str { format!("FleetRow-{id}-host").leak() })
        .collect();
    for key in ["key0", "key1"] {
        selectors.push(format!("FleetRow-{}-{key}", ids[2]).leak());
    }
    let check = |r: &mut Rig, strip: bool, panel: bool, order: &[usize]| {
        let table = r.vcx.debug_bounds("FleetRows").unwrap();
        assert!(table.size.height > px(0.));
        let entry = r.vcx.debug_bounds(attention);
        assert_eq!(entry.is_some(), strip);
        if let Some(entry) = entry {
            assert!(entry.bottom() <= table.top());
        }
        let workloads = r.vcx.debug_bounds("FleetWorkloads");
        assert_eq!(workloads.is_some(), panel);
        if let Some(workloads) = workloads {
            assert!(workloads.top() >= table.bottom() && workloads.size.height > px(0.));
        }
        // This fixture has no queue provider.
        assert!(r.vcx.debug_bounds("FleetQueueLine").is_none());
        let mut rows: Vec<_> = selectors
            .iter()
            .enumerate()
            .filter_map(|(i, key)| r.vcx.debug_bounds(key).map(|b| (b.top(), i)))
            .collect();
        rows.sort_by(|a, b| a.0.partial_cmp(&b.0).unwrap());
        assert_eq!(rows.iter().map(|r| r.1).collect::<Vec<_>>(), order);
        assert_eq!(labels(r).len(), order.len());
    };
    let draws = |r: &Rig| {
        r.vcx
            .read_entity(&r.main, |m, cx| m.fleet_page.read(cx).draws)
    };
    check(&mut rig, true, true, &[0, 1, 2, 3, 4, 5]);
    pick_fleet_preset(&mut rig, "FleetPreset-fleet-preset-trouble");
    check(&mut rig, true, false, &[3, 1]);
    pick_fleet_preset(&mut rig, "FleetPreset-fleet-preset-capacity");
    check(&mut rig, false, true, &[5, 0, 1, 2, 3, 4]);
    pick_fleet_preset(&mut rig, "FleetPreset-fleet-preset-gpu");
    check(&mut rig, false, false, &[0, 1, 2, 6, 7, 3, 4, 5]);
    pick_fleet_preset(&mut rig, "FleetPreset-fleet-preset-overview");
    check(&mut rig, true, true, &[0, 1, 2, 3, 4, 5]);

    // Measure the change separately from the popup's window focus refreshes.
    use tl_ui_settings::fleet::PresetId::*;
    let page = rig.vcx.read_entity(&rig.main, |m, _| m.fleet_page.clone());
    rig.draw();
    for id in [Trouble, Capacity, Gpu, Overview] {
        let before = draws(&rig);
        rig.vcx
            .update(|_, cx| page.update(cx, |p, cx| p.select_preset(id, cx)));
        rig.draw();
        rig.draw();
        assert_eq!(draws(&rig), before + 1, "{id:?}");
    }
}

#[gpui_kit::test]
fn trouble_uses_primary_reason_without_delay(cx: &mut TestAppContext) {
    use FleetTone::*;
    use RuleSource::*;
    let mut rig = fixture(cx, &["stall", "busy", "saturated", "legacy"]);
    for (name, source, tone) in [
        ("stall", MemStall, Saturated),
        ("busy", Disk, Busy),
        ("saturated", Cpu, Saturated),
    ] {
        rig.remotes[name].publish_with(|s| health(s, Some(source), tone));
    }
    rig.remotes["legacy"].set_capabilities(Default::default());
    rig.remotes["legacy"].restart(tl_ui_testkit::fake_engine::empty_snapshot());
    rig.local.publish_with(|s| health(s, None, Calm));
    rig.draw();
    pick_fleet_preset(&mut rig, "FleetPreset-fleet-preset-trouble");
    let rows = labels(&rig);
    assert_eq!(rows.len(), 2, "{rows:?}");
    let attention = strip(&rig);
    assert_eq!(attention.len(), 2, "{attention:?}");
    assert!(attention[0].contains("stall") && attention[1].contains("update engine"));
    assert!(rows[0].contains("stall") && rows[1].contains("legacy"));
    rig.remotes["stall"].publish_with(|s| health(s, None, Calm));
    rig.draw();
    assert_eq!(labels(&rig).len(), 1);
}

#[gpui_kit::test]
fn empty_trouble_table_tracks_hidden_hosts(cx: &mut TestAppContext) {
    let mut rig = fixture(cx, &["remote"]);
    for engine in [&rig.local, &rig.remotes["remote"]] {
        engine.publish_with(|s| health(s, None, FleetTone::Calm));
    }
    rig.draw();
    pick_fleet_preset(&mut rig, "FleetPreset-fleet-preset-trouble");
    assert!(labels(&rig).is_empty());
    assert!(rig.vcx.debug_bounds("fleet-no-trouble").is_some());
    fleet_click(&mut rig, "fleet-free-ram");
    let check = |rig: &mut Rig, trouble: bool| {
        assert!(labels(rig).is_empty());
        assert_eq!(rig.vcx.debug_bounds("fleet-no-trouble").is_some(), !trouble);
        assert_eq!(
            rig.vcx.debug_bounds("fleet-no-filter-match").is_some(),
            trouble
        );
    };
    check(&mut rig, false);
    rig.remotes["remote"].publish_with(|s| health(s, Some(RuleSource::CpuTemp), FleetTone::Hot));
    rig.draw();
    check(&mut rig, true);
    rig.remotes["remote"].publish_with(|s| health(s, None, FleetTone::Calm));
    rig.draw();
    check(&mut rig, false);
}

#[gpui_kit::test]
fn fold_by_group_then_show_hot_and_capacity(cx: &mut TestAppContext) {
    let mut rig = fixture(cx, &["one", "two"]);
    rig.vcx.update(|_, cx| {
        TlSettings::update(cx, |d| {
            d.settings.local.group = Some("A".into());
            for h in &mut d.settings.hosts {
                h.group = Some("B".into());
            }
        })
    });
    for e in rig.remotes.values().chain([&rig.local]) {
        e.publish_with(|s| health(s, None, FleetTone::Calm));
    }
    rig.draw();
    fleet_click(&mut rig, "FleetGrouping");
    fleet_click(&mut rig, "FleetFoldCalm");
    assert!(labels(&rig).is_empty());
    fleet_click(&mut rig, "FleetFold-A");
    assert_eq!(labels(&rig).len(), 1);
    rig.remotes["one"].publish_with(|s| health(s, Some(RuleSource::CpuTemp), FleetTone::Hot));
    rig.draw();
    assert_eq!(labels(&rig).len(), 2);
    assert!(rig.vcx.debug_bounds("FleetFold-B").is_some());
    let state = rig.vcx.read_entity(&rig.main, |m, cx| {
        m.fleet_page.read(cx).rows(cx)[2].state.clone()
    });
    rig.vcx.update(|_, cx| {
        state.update(cx, |s, cx| {
            s.low_since = Some(cx.background_executor().now() - Duration::from_secs(22 * 60 + 58));
            cx.notify();
        })
    });
    rig.draw();
    pick_fleet_preset(&mut rig, "FleetPreset-fleet-preset-capacity");
    let rows = labels(&rig);
    assert_eq!(rows.len(), 3);
    let check_badge = |rig: &Rig, expected: &str| {
        rig.vcx.read_entity(&rig.main, |m, cx| {
            let page = m.fleet_page.read(cx);
            assert!(page.drawn_states(cx)[0].contains(expected));
            assert!(page.row_labels(cx)[0].contains(expected));
        });
    };
    check_badge(&rig, "low activity 22 min");
    advance(&mut rig, 1);
    check_badge(&rig, "low activity 22 min");
    advance(&mut rig, 1);
    check_badge(&rig, "low activity 23 min");
    fleet_click(&mut rig, "fleet-filter-low");
    assert_eq!(labels(&rig).len(), 1);
}

fn idle(engine: &FakeEngine, timestamp: u64, elapsed: u64) {
    engine.publish_with(|s| {
        fleet_cpu(s, 12.);
        s.published_ns = timestamp + elapsed * 1_000_000_000;
        let f = Arc::make_mut(s.fleet.as_mut().expect("fixture installed a fleet sample"));
        f.sample_ns = s.published_ns;
        f.units = Some(Arc::new(FleetUnits {
            workload_units: FleetDemand::default().workload_units,
            sample_ns: timestamp,
            total_matches: Some(0),
            active: Arc::default(),
        }));
    });
}

#[gpui_kit::test]
fn unit_expiry_starts_removal_and_fresh_zero_cancels_it(cx: &mut TestAppContext) {
    let mut rig = fixture(cx, &["repeat", "recover"]);
    let t = tl_model::time::now_boot_ns();
    for e in rig.remotes.values().chain([&rig.local]) {
        idle(e, t, 0);
    }
    rig.draw();
    fleet_click(&mut rig, "fleet-idle-units");
    assert_eq!(labels(&rig).len(), 3);
    for second in 1..=10 {
        advance(&mut rig, 1);
        idle(&rig.remotes["repeat"], t, second);
        rig.draw();
        if second >= 9 {
            rig.vcx.read_entity(&rig.main, |m, cx| {
                for e in m.fleet_page.read(cx).rows(cx) {
                    assert_eq!(e.state.read(cx).unit_count, (second == 9).then_some(0));
                }
            });
        }
    }
    advance(&mut rig, 5);
    idle(&rig.remotes["recover"], t + 15_000_000_000, 0);
    rig.draw();
    advance(&mut rig, 4);
    assert_eq!(labels(&rig).len(), 3);
    advance(&mut rig, 1);
    let rows = labels(&rig);
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert!(rows[0].contains("recover"));
}
