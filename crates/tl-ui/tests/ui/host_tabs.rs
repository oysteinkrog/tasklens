//! Host tabs: one tab per host, per-host pages and page state, Ctrl+digit, the failed tooltip,
//! and windows that stay on the host they were opened from (UI-SHL-008, ADR-018 "Hosts",
//! tasklens-q4x76.27).

mod filters;

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use gpui_kit::base::Root;
use gpui_kit::{
    AnyWindowHandle, AppContext as _, Entity, Modifiers, TestAppContext, VisualTestContext,
    WindowHandle, point, px,
};
use tl_model::actions::{ActionId, ActionKind, ActionRequest, ActionTarget, Signal};
use tl_model::client::EngineClient;
use tl_model::command::{Command, KWinCommand, Tab};
use tl_model::ids::NodeId;
use tl_model::snapshot::{ComponentHeader, ProcessSnapshot, Snapshot};
use tl_model::table::{ProcessTableView, TableRow};
use tl_model::validity::Validity;
use tl_ui::app::{AppEnv, TasklensUi, UiInit};
use tl_ui::window::main::{MainWindow, main_window_title, main_window_view, open_main_window};
use tl_ui_base::action_tracker::{ToastTexts, reconnecting_refusal};
use tl_ui_base::demand::DEMAND_COALESCE;
use tl_ui_base::host::HostContext;
use tl_ui_base::hosts_api::{HostLinkStatus, HostsApi};
use tl_ui_base::hub::LinkChanged;
use tl_ui_base::registry::{GlobalRegistry, WindowKey};
use tl_ui_base::settings_global::TlSettings;
use tl_ui_kit::actions::{CancelWindowPick, StartWindowPick};
use tl_ui_kit::components::window_frame::TlSecondaryWindow;
use tl_ui_procs::pages::processes::ProcessesPage;
use tl_ui_procs::pages::processes::delegate::ProcRowId;
use tl_ui_procs::windows::props::{PropsWindow, open_process_properties};
use tl_ui_settings::settings::{HostEntry, Settings, StartTab, UiState};
use tl_ui_sys::pages::services::ServicesPage;
use tl_ui_table::table::tree_table::TreeTableDelegate as _;
use tl_ui_testkit::fake_engine::FakeEngine;

use super::common::{key, record, toasts};

type Statuses = Arc<Mutex<HashMap<String, HostLinkStatus>>>;

struct Rig {
    local: Arc<FakeEngine>,
    remotes: HashMap<&'static str, Arc<FakeEngine>>,
    statuses: Statuses,
    disconnected: Arc<Mutex<Vec<String>>>,
    vcx: VisualTestContext,
    main: Entity<MainWindow>,
}

/// A host manager over fake engines: `connect` gives each name its own engine, `status` reads
/// `statuses` (connected when not set).
fn hosts_api(
    remotes: &HashMap<&'static str, Arc<FakeEngine>>,
    statuses: &Statuses,
    disconnected: Arc<Mutex<Vec<String>>>,
) -> HostsApi {
    let engines: HashMap<String, Arc<dyn EngineClient>> = remotes
        .iter()
        .map(|(name, e)| ((*name).to_owned(), Arc::clone(e) as Arc<dyn EngineClient>))
        .collect();
    let statuses = Arc::clone(statuses);
    HostsApi {
        connect: Arc::new(move |entry: &HostEntry| {
            engines
                .get(&entry.name)
                .cloned()
                .ok_or_else(|| format!("no fake engine for {}", entry.name))
        }),
        sync: Arc::new(|_| Vec::new()),
        remove: Arc::new(move |name| {
            disconnected
                .lock()
                .expect("disconnect calls")
                .push(name.to_owned());
            true
        }),
        reconnect: Arc::new(|name: &str| Err(format!("no reconnect for {name}"))),
        test: Arc::new(|_| {
            let (tx, rx) = async_channel::bounded(1);
            let _ = tx.try_send(Ok(()));
            rx
        }),
        status: Arc::new(move |name: &str| {
            Some(
                statuses
                    .lock()
                    .expect("statuses")
                    .get(name)
                    .cloned()
                    .unwrap_or(HostLinkStatus::Connected),
            )
        }),
    }
}

fn boot(cx: &mut TestAppContext, names: &[&'static str]) -> Rig {
    boot_with(cx, names, StartTab::Processes, UiState::default())
}

fn boot_with(
    cx: &mut TestAppContext,
    names: &[&'static str],
    start_tab: StartTab,
    state: UiState,
) -> Rig {
    let local = FakeEngine::new();
    let client: Arc<dyn EngineClient> = local.clone();
    let remotes: HashMap<&'static str, Arc<FakeEngine>> =
        names.iter().map(|n| (*n, FakeEngine::new())).collect();
    let statuses: Statuses = Arc::default();
    let (_tx, rx) = async_channel::bounded(4);
    let mut settings = Settings::default();
    settings.general.start_tab = start_tab;
    settings.hosts = names
        .iter()
        .map(|n| HostEntry {
            name: (*n).to_owned(),
            target: format!("me@{n}"),
            ..HostEntry::default()
        })
        .collect();
    let mut env = AppEnv::test();
    let disconnected = Arc::default();
    env.hosts = Some(hosts_api(&remotes, &statuses, Arc::clone(&disconnected)));
    let init = UiInit {
        settings,
        state,
        themes_json: None,
        persist: Box::new(|_, _| {}),
        persist_themes: Box::new(|_| {}),
        app_requests: rx,
        startup_toasts: Vec::new(),
        env,
    };
    cx.update(|cx| {
        TasklensUi::init(cx, client, init);
        tl_ui_base::i18n::init_strings(cx, "en-US");
        cx.set_reduce_motion(true);
    });
    cx.run_until_parked();
    let handle = cx.update(open_main_window).expect("the main window opens");
    let mut vcx = VisualTestContext::from_window(handle.into(), cx);
    vcx.update(|window, _| window.activate_window());
    vcx.simulate_resize(gpui_kit::size(px(1280.), px(800.)));
    vcx.run_until_parked();
    let main = vcx.update(|_, cx| main_window_view(cx).expect("main window open"));
    let mut rig = Rig {
        local,
        remotes,
        statuses,
        disconnected,
        vcx,
        main,
    };
    rig.draw();
    rig
}

impl Rig {
    fn draw(&mut self) {
        self.vcx.run_until_parked();
        self.vcx.update(|window, cx| window.simulate_next_frame(cx));
        self.vcx.update(|window, cx| window.draw(cx).clear(cx));
    }

    /// Lets the demand aggregators send what they hold.
    fn settle(&mut self) {
        self.vcx.executor().advance_clock(DEMAND_COALESCE * 2);
        self.draw();
    }

    fn assert_hidden(&self, hidden: bool) {
        self.vcx.read_entity(&self.main, |main, cx| {
            assert_eq!(
                main.host()
                    .hub()
                    .expect("shown host hub")
                    .read(cx)
                    .is_hidden(),
                hidden
            );
        });
    }

    /// Leave a snapshot pending past the hub's one-second visibility timeout.
    fn hide(&mut self, shown: &FakeEngine) {
        self.vcx.update(|window, cx| window.simulate_next_frame(cx));
        self.assert_hidden(false);
        shown.publish_with(|s| Arc::make_mut(&mut s.processes).header.version += 1);
        self.vcx.run_until_parked();
        self.vcx
            .executor()
            .advance_clock(Duration::from_millis(1500));
        self.settle_hidden();
    }

    fn settle_hidden(&mut self) {
        self.vcx.run_until_parked();
        self.vcx.executor().advance_clock(DEMAND_COALESCE * 2);
        self.vcx.run_until_parked();
        self.assert_hidden(true);
    }

    fn show(&mut self) {
        self.vcx.update(|window, cx| window.simulate_next_frame(cx));
        self.settle();
        self.assert_hidden(false);
    }

    fn select_host(&mut self, index: usize) {
        self.main.update_in(&mut self.vcx, |m, window, cx| {
            m.select_host(index, window, cx)
        });
        self.draw();
    }

    fn select_tab(&mut self, tab: Tab) {
        self.main
            .update_in(&mut self.vcx, |m, window, cx| m.select_tab(tab, window, cx));
        self.draw();
    }

    fn shown(&mut self) -> usize {
        self.vcx
            .read_entity(&self.main, |m, _| m.shown_host_index())
    }

    fn active_tab(&mut self) -> Tab {
        self.vcx.read_entity(&self.main, |m, _| m.active_tab())
    }

    fn shown_name(&mut self) -> Option<Arc<str>> {
        self.vcx
            .read_entity(&self.main, |m, _| m.host().remote_name().cloned())
    }

    fn filter_text(&mut self, tab: Tab) -> String {
        self.vcx.update(|_, cx| {
            let filter = self.main.read(cx).filter_box().clone();
            filter.read(cx).text(tab).to_string()
        })
    }

    fn type_filter(&mut self, text: &str) {
        let filter = self
            .vcx
            .read_entity(&self.main, |m, _| m.filter_box().clone());
        for ch in text.chars() {
            filter.update_in(&mut self.vcx, |f, window, cx| {
                f.begin_typing(ch, window, cx)
            });
        }
        self.draw();
    }

    fn page<T: 'static>(&mut self, tab: Tab) -> Option<Entity<T>> {
        self.vcx
            .read_entity(&self.main, |m, _| m.page_entity::<T>(tab))
    }

    /// Sends an End task on `pid` through `host`'s tracker, as a page does.
    fn end_task(&mut self, host: &HostContext, pid: u32) -> Option<ActionId> {
        let tracker = host.tracker().expect("tracker").clone();
        let queue = self
            .vcx
            .read_entity(&self.main, |m, _| m.toasts().downgrade());
        let request = ActionRequest {
            id: ActionId(0),
            kind: ActionKind::Signal(Signal::Term),
            targets: [ActionTarget::Process(key(pid))].into_iter().collect(),
            privileged: false,
        };
        let id = self.vcx.update(|_, cx| {
            tracker.update(cx, |t, cx| {
                t.track_or_toast(request, queue, ToastTexts::new("Ended", "Not ended."), cx)
            })
        });
        self.draw();
        id
    }

    /// The actions `engine` received.
    fn actions(engine: &FakeEngine) -> usize {
        engine
            .commands()
            .iter()
            .filter(|c| matches!(c, Command::Action(_)))
            .count()
    }

    fn banner(&mut self) -> Option<String> {
        self.vcx.read_entity(&self.main, |m, _| {
            m.reconnect_banner().map(ToString::to_string)
        })
    }

    /// Runs the hubs' 500 ms link check.
    fn tick(&mut self) {
        self.vcx
            .executor()
            .advance_clock(Duration::from_millis(600));
        self.draw();
    }

    fn bar_draws(&self) -> (u64, u64) {
        self.vcx.read_entity(&self.main, |m, cx| {
            (
                m.titlebar_view().read(cx).draws,
                m.host_tabs_view().read(cx).draws,
            )
        })
    }

    fn tab_views(&self) -> Vec<tl_ui::window::host_tabs::DrawnHostTab> {
        self.vcx
            .read_entity(&self.main, |m, cx| m.host_tabs_view().read(cx).drawn(cx))
    }

    /// The host tabs as last drawn: (label, selected, tooltip).
    fn drawn_tabs(&mut self) -> Vec<(String, bool, Option<String>)> {
        self.vcx.update(|_, cx| {
            let tabs = self.main.read(cx).host_tabs_view().clone();
            tabs.read(cx)
                .drawn(cx)
                .iter()
                .map(|t| {
                    (
                        t.label.to_string(),
                        t.selected,
                        t.tooltip.as_ref().map(ToString::to_string),
                    )
                })
                .collect()
        })
    }
}

/// UI-SHL-008: with one host nothing changes. No host tabs, and Ctrl+2 still selects the
/// second page tab.
#[gpui_kit::test]
fn host_tabs_hidden_with_one_host(cx: &mut TestAppContext) {
    let mut rig = boot(cx, &[]);
    assert_eq!(rig.vcx.read_entity(&rig.main, |m, _| m.host_count()), 1);
    assert!(rig.drawn_tabs().is_empty());
    assert!(rig.vcx.read_entity(&rig.main, |m, cx| {
        m.host_tabs_view().read(cx).tabs().is_empty()
    }));
    assert_eq!(rig.active_tab(), Tab::Processes);
    rig.vcx.simulate_keystrokes("ctrl-2");
    rig.draw();
    assert_eq!(rig.active_tab(), Tab::Performance);
    assert_eq!(rig.shown(), 0);
}

/// Two remote hosts: tabs local first, then in `[[hosts]]` order. Each host keeps its own main
/// tab, filter and page entities; pages are built the first time a host is shown.
#[gpui_kit::test]
fn host_tabs_switch_keeps_page_state(cx: &mut TestAppContext) {
    let mut rig = boot(cx, &["home", "office"]);
    let tabs = rig.drawn_tabs();
    assert_eq!(tabs.len(), 3);
    assert!(tabs[0].1, "the local host is shown first: {tabs:?}");
    assert!(tabs[1].0.starts_with("home"), "{tabs:?}");
    assert!(tabs[2].0.starts_with("office"), "{tabs:?}");
    assert_eq!(rig.shown_name(), None);
    let local_processes = rig.page::<ProcessesPage>(Tab::Processes).expect("built");

    // Local: filter "fire" on Processes.
    rig.type_filter("fire");
    assert_eq!(rig.filter_text(Tab::Processes), "fire");

    // home: its own Processes page, an empty filter. Move to Services and filter "ssh".
    rig.select_host(1);
    assert_eq!(rig.shown(), 1);
    assert_eq!(rig.shown_name().as_deref(), Some("home"));
    assert_eq!(rig.active_tab(), Tab::Processes);
    assert_eq!(rig.filter_text(Tab::Processes), "");
    let home_processes = rig
        .page::<ProcessesPage>(Tab::Processes)
        .expect("built on show");
    assert_ne!(home_processes, local_processes);
    assert!(rig.drawn_tabs()[1].1, "home is selected");
    let title = rig
        .vcx
        .read_entity(&rig.main, |m, _| main_window_title(m.host()));
    assert_eq!(title, "tasklens - home");
    rig.vcx.update(|_, cx| {
        let shown = HostContext::shown(cx);
        assert_eq!(shown.remote_name().map(|n| &**n), Some("home"));
    });
    rig.select_tab(Tab::Services);
    rig.type_filter("ssh");
    let home_services = rig.page::<ServicesPage>(Tab::Services).expect("built");
    // The home pages ask the home engine, not the local one.
    rig.settle();
    assert!(
        rig.remotes["home"]
            .demands()
            .iter()
            .any(|d| d.services && d.any_surface_visible),
        "home got the Services demand"
    );

    // office was never shown: nothing is built for it.
    // Back to local: Processes with "fire", the same page entity.
    rig.select_host(0);
    assert_eq!(rig.shown_name(), None);
    assert_eq!(rig.active_tab(), Tab::Processes);
    assert_eq!(rig.filter_text(Tab::Processes), "fire");
    assert_eq!(
        rig.page::<ProcessesPage>(Tab::Processes),
        Some(local_processes.clone())
    );
    assert_eq!(rig.page::<ServicesPage>(Tab::Services), None);

    // Back to home: Services with "ssh", the same page entities.
    rig.select_host(1);
    assert_eq!(rig.active_tab(), Tab::Services);
    assert_eq!(rig.filter_text(Tab::Services), "ssh");
    assert_eq!(rig.filter_text(Tab::Processes), "");
    assert_eq!(rig.page::<ServicesPage>(Tab::Services), Some(home_services));
    assert_eq!(
        rig.page::<ProcessesPage>(Tab::Processes),
        Some(home_processes)
    );

    // office: built on its first show, on the tab shown at that moment.
    rig.select_host(2);
    assert_eq!(rig.shown_name().as_deref(), Some("office"));
    assert_eq!(rig.active_tab(), Tab::Services);
    assert_eq!(rig.filter_text(Tab::Services), "");
    assert!(rig.page::<ProcessesPage>(Tab::Processes).is_none());
}

/// Ctrl+1 to Ctrl+9 pick hosts in tab order while there is more than one host; Alt+digit
/// still picks page tabs.
#[gpui_kit::test]
fn host_tabs_ctrl_digit(cx: &mut TestAppContext) {
    let mut rig = boot(cx, &["home", "office"]);
    rig.vcx.simulate_keystrokes("ctrl-3");
    rig.draw();
    assert_eq!(rig.shown(), 2);
    assert_eq!(rig.active_tab(), Tab::Processes);
    rig.vcx.simulate_keystrokes("ctrl-2");
    rig.draw();
    assert_eq!(rig.shown(), 1);
    // No fourth host: nothing changes.
    rig.vcx.simulate_keystrokes("ctrl-9");
    rig.draw();
    assert_eq!(rig.shown(), 1);
    rig.vcx.simulate_keystrokes("alt-2");
    rig.draw();
    assert_eq!(rig.active_tab(), Tab::Performance);
    assert_eq!(rig.shown(), 1);
    rig.vcx.simulate_keystrokes("ctrl-1");
    rig.draw();
    assert_eq!(rig.shown(), 0);
    assert_eq!(rig.active_tab(), Tab::Processes);
}

/// The shown machine is saved as `last_host` (empty for this PC), and a window that opens with
/// `start_tab = "last_used"` shows that machine on the saved tab (owner request 2026-12-03).
#[gpui_kit::test]
fn host_tabs_last_host_saved_and_restored(cx: &mut TestAppContext) {
    let mut rig = boot(cx, &["home", "office"]);
    let last_host = |rig: &mut Rig| {
        rig.vcx
            .update(|_, cx| TlSettings::state(cx).tabs.last_host.clone())
    };
    assert_eq!(last_host(&mut rig), "");
    rig.vcx.simulate_keystrokes("ctrl-3");
    rig.draw();
    assert_eq!(last_host(&mut rig), "office");
    rig.vcx.simulate_keystrokes("ctrl-1");
    rig.draw();
    assert_eq!(last_host(&mut rig), "");
}

/// A new start on the saved machine and tab. The name matches without regard to case.
#[gpui_kit::test]
fn host_tabs_start_on_last_host(cx: &mut TestAppContext) {
    let mut state = UiState::default();
    state.tabs.last_host = "OFFICE".to_owned();
    state.tabs.last_tab = Tab::Performance;
    let mut rig = boot_with(cx, &["home", "office"], StartTab::LastUsed, state);
    assert_eq!(rig.shown(), 2);
    assert_eq!(rig.active_tab(), Tab::Performance);
}

/// A fixed start tab opens on this PC.
#[gpui_kit::test]
fn host_tabs_fixed_start_tab_opens_on_this_pc(cx: &mut TestAppContext) {
    let mut state = UiState::default();
    state.tabs.last_host = "office".to_owned();
    let mut rig = boot_with(cx, &["home", "office"], StartTab::Processes, state);
    assert_eq!(rig.shown(), 0);
}

/// A saved machine that is no longer in the list falls back to this PC.
#[gpui_kit::test]
fn host_tabs_missing_last_host_opens_on_this_pc(cx: &mut TestAppContext) {
    let mut state = UiState::default();
    state.tabs.last_host = "gone".to_owned();
    let mut rig = boot_with(cx, &["home", "office"], StartTab::LastUsed, state);
    assert_eq!(rig.shown(), 0);
}

/// The tooltip keeps the last failure during retries.
#[gpui_kit::test]
fn host_tab_failed_tooltip(cx: &mut TestAppContext) {
    let mut rig = boot(cx, &["home", "office"]);
    rig.local.publish_with(|s| legacy_cpu(s, 12.));
    rig.remotes["home"].publish_with(|s| legacy_cpu(s, 18.));
    rig.draw();
    rig.statuses.lock().expect("statuses").insert(
        "office".into(),
        HostLinkStatus::Failed(Arc::from("ssh needs a key for office")),
    );
    rig.vcx.executor().advance_clock(Duration::from_millis(600));
    rig.draw();
    let tabs = rig.drawn_tabs();
    assert!(tabs[1].2.as_ref().unwrap().contains("CPU"));
    assert!(
        tabs[2]
            .2
            .as_ref()
            .unwrap()
            .contains("ssh needs a key for office")
    );
    assert_eq!(rig.tab_views()[2].glyph, Some("×"));
    rig.statuses
        .lock()
        .unwrap()
        .insert("office".into(), HostLinkStatus::Connecting);
    rig.tick();
    let retry = rig.tab_views();
    let text = retry[2].tooltip.as_ref().unwrap();
    assert!(text.contains("connecting") && text.contains("ssh needs a key for office"));
    rig.tick();
    assert_eq!(rig.tab_views(), retry);
    rig.vcx.update(|_, cx| cx.set_reduce_motion(false));
    rig.draw();
    let before = rig.tab_views();
    let bars = rig.bar_draws();
    rig.tick();
    assert_eq!(rig.bar_draws(), bars);
    let after = rig.tab_views();
    assert_eq!(before[..2], after[..2]);
    assert_ne!(before[2].pulse_low, after[2].pulse_low);
}

/// The same ProcessKey on the local host and on home opens two Properties windows, one per
/// host: the second open does not focus the first host's window.
#[gpui_kit::test]
fn host_tabs_same_process_key_on_two_hosts_opens_two_windows(cx: &mut TestAppContext) {
    let mut rig = boot(cx, &["home"]);
    let pid = 4321;
    let publish = |engine: &Arc<FakeEngine>| {
        engine.publish_with(|s| {
            s.processes = Arc::new(ProcessSnapshot {
                header: ComponentHeader {
                    version: 1,
                    validity: Validity::Valid,
                    ..ComponentHeader::default()
                },
                records: vec![record(pid)].into(),
                ..ProcessSnapshot::default()
            });
        });
    };
    publish(&rig.local);
    publish(&rig.remotes["home"]);
    rig.draw();
    let local = rig.vcx.read_entity(&rig.main, |m, _| m.host().clone());
    rig.vcx
        .update(|_, cx| open_process_properties(&local, key(pid), cx));
    rig.draw();
    rig.select_host(1);
    let home = rig.vcx.read_entity(&rig.main, |m, _| m.host().clone());
    assert!(!home.same_host(&local));
    rig.vcx
        .update(|_, cx| open_process_properties(&home, key(pid), cx));
    rig.draw();

    let (local_window, home_window) = rig.vcx.update(|_, cx| {
        let registry = cx.global::<GlobalRegistry>().0.clone();
        let registry = registry.read(cx);
        let local_key = WindowKey::Properties(key(pid)).on_host(local.remote_name());
        let home_key = WindowKey::Properties(key(pid)).on_host(home.remote_name());
        assert_eq!(local_key, WindowKey::Properties(key(pid)));
        assert_ne!(local_key, home_key);
        assert_eq!(
            registry.count(tl_ui_base::registry::CapClass::ProcessProps),
            2
        );
        (
            registry.get(&local_key).expect("the local window"),
            registry.get(&home_key).expect("the home window"),
        )
    });
    assert_ne!(local_window.window_id(), home_window.window_id());
    rig.vcx.update(|_, cx| {
        let local_props = PropsWindow::find(local_window, cx).expect("local props");
        let home_props = PropsWindow::find(home_window, cx).expect("home props");
        assert_eq!(local_props.read(cx).host().remote_name(), None);
        assert_eq!(
            home_props.read(cx).host().remote_name().map(|n| &**n),
            Some("home")
        );
    });
}

/// A Properties window opened on home stays on home after the main window shows another host:
/// its host, its title and its demand do not follow the tab.
#[gpui_kit::test]
fn host_tabs_properties_window_stays_on_its_host(cx: &mut TestAppContext) {
    let mut rig = boot(cx, &["home", "office"]);
    rig.select_host(1);
    let pid = 4321;
    rig.remotes["home"].publish_with(|s| {
        s.processes = Arc::new(ProcessSnapshot {
            header: ComponentHeader {
                version: 1,
                validity: Validity::Valid,
                ..ComponentHeader::default()
            },
            records: vec![record(pid)].into(),
            ..ProcessSnapshot::default()
        });
    });
    rig.draw();
    let host = rig.vcx.read_entity(&rig.main, |m, _| m.host().clone());
    rig.vcx
        .update(|_, cx| open_process_properties(&host, key(pid), cx));
    rig.draw();
    let handle: AnyWindowHandle = rig
        .vcx
        .update(|_, cx| {
            let registry = cx.global::<GlobalRegistry>().0.clone();
            let window_key = WindowKey::Properties(key(pid)).on_host(host.remote_name());
            registry.read(cx).get(&window_key)
        })
        .expect("the properties window opens on home");
    let props = rig
        .vcx
        .update(|_, cx| PropsWindow::find(handle, cx))
        .expect("props window");

    rig.select_host(0);
    assert_eq!(rig.shown_name(), None);
    rig.vcx.update(|_, cx| {
        let p = props.read(cx);
        assert_eq!(p.host().remote_name().map(|n| &**n), Some("home"));
        assert!(p.host().same_host(&host));
        assert!(!p.host().same_host(&HostContext::shown(cx)));
    });
    let title = rig.vcx.update(|_, cx| {
        let frame = TlSecondaryWindow::<PropsWindow>::find(
            WindowHandle::<Root>::new(handle.window_id()),
            cx,
        )
        .expect("props frame");
        frame.read(cx).title().to_string()
    });
    assert!(title.ends_with(" - home"), "{title}");
    // Its detail demand goes to home's engine, never to the local one.
    rig.settle();
    assert!(
        rig.remotes["home"]
            .demands()
            .iter()
            .any(|d| d.details.iter().any(|t| format!("{t:?}").contains("4321"))),
        "home got the Properties detail demand"
    );
    assert!(
        rig.local
            .demands()
            .iter()
            .all(|d| d.details.iter().all(|t| !format!("{t:?}").contains("4321"))),
        "the local engine never got it"
    );
}

/// One process row for `pid`: its record and the table row that shows it, built for the
/// page's table query `generation` (a view for another one is not shown).
fn with_process_row(s: &mut Snapshot, pid: u32, generation: u64) {
    let header = ComponentHeader {
        version: s.processes.header.version + 1,
        validity: Validity::Valid,
        ..ComponentHeader::default()
    };
    s.processes = Arc::new(ProcessSnapshot {
        header,
        records: vec![record(pid)].into(),
        ..ProcessSnapshot::default()
    });
    s.table = Arc::new(ProcessTableView {
        header,
        query_generation: generation,
        rows: vec![TableRow {
            node: NodeId::Process(key(pid)),
            depth: 0,
            expanded: false,
            has_children: false,
            record: Some(0),
            group: None,
            descendants: 0,
            subtree: None,
        }]
        .into(),
        ..ProcessTableView::default()
    });
}

/// UI-SHL-008, ADR-018 Reconnect: when home's connection drops, its pages keep the last data at
/// 60% opacity under "Reconnecting to home" and every action is off until the first snapshot of
/// the next session. A mouse click on the page does not reach it, Delete on the focused table
/// is refused with a toast, and a direct command (window picking) is not sent. An action sent
/// in the lost session ends as outcome unknown. The local host and office stay live.
#[gpui_kit::test]
fn host_tab_reconnect_disables_actions(cx: &mut TestAppContext) {
    let mut rig = boot(cx, &["home", "office"]);
    let pid = 4321;
    rig.select_host(1);
    let home = rig.vcx.read_entity(&rig.main, |m, _| m.host().clone());
    let local = rig.vcx.update(|_, cx| HostContext::local(cx));
    let office = rig.vcx.update(|_, cx| {
        tl_ui_base::host::HostRegistry::tabs(cx)
            .into_iter()
            .find(|t| &*t.name == "office")
            .expect("office")
            .host
    });
    assert_eq!(rig.banner(), None);
    assert_eq!(
        rig.vcx.read_entity(&rig.main, |m, _| m.reconnect_cover()),
        None
    );
    assert!(rig.vcx.debug_bounds("MainWindowReconnect").is_none());

    let page = rig
        .page::<ProcessesPage>(Tab::Processes)
        .expect("home's Processes page");
    let table = rig.vcx.read_entity(&page, |p, _| p.table().clone());
    let row = ProcRowId::Process(key(pid));
    let publish_row = |rig: &mut Rig| {
        let generation = rig
            .vcx
            .read_entity(&table, |t, _| t.delegate.query().generation());
        rig.remotes["home"].publish_with(|s| with_process_row(s, pid, generation));
        rig.draw();
    };
    publish_row(&mut rig);
    let body = rig
        .vcx
        .debug_bounds("TlTreeTable-body")
        .expect("table body");
    // Below the only row: a press there clears the selection and focuses the table.
    let below = point(body.origin.x + px(40.), body.bottom() - px(8.));
    let select = |rig: &mut Rig| {
        rig.vcx.update(|window, cx| {
            table.update(cx, |t, cx| {
                t.selection.click(row);
                cx.notify();
            });
            page.update(cx, |p, cx| p.focus_table(window, cx));
        });
        rig.draw();
    };
    let selected = |rig: &mut Rig| rig.vcx.read_entity(&table, |t, _| t.selection.len());
    let picks = |engine: &FakeEngine| {
        engine
            .commands()
            .iter()
            .filter(|c| matches!(c, Command::KWin(KWinCommand::Pick { .. })))
            .count()
    };

    // Live: a click below the row reaches the page and clears the selection.
    select(&mut rig);
    assert_eq!(selected(&mut rig), 1);
    rig.vcx.simulate_click(below, Modifiers::none());
    rig.draw();
    assert_eq!(selected(&mut rig), 0, "live, the click reaches the table");

    // Live: Delete on the focused table sends End task to home, which waits for its result.
    select(&mut rig);
    let shown = rig
        .vcx
        .read_entity(&table, |t, _| t.delegate.row_index(row));
    assert!(shown.is_some(), "the process row is in home's table");
    let captured = rig
        .vcx
        .update(|_, cx| page.read(cx).capture_targets(None, cx).items.len());
    assert_eq!(captured, 1, "the selection captures the row");
    rig.vcx.simulate_keystrokes("delete");
    rig.draw();
    assert_eq!(
        Rig::actions(&rig.remotes["home"]),
        1,
        "toasts {:?}, focused {:?}",
        toasts(&mut rig.vcx),
        rig.vcx.update(|window, cx| window.focused(cx).is_some())
    );
    let tracker = home.tracker().expect("tracker").clone();
    assert_eq!(rig.vcx.read_entity(&tracker, |t, _| t.pending_len()), 1);

    // The connection drops: the client's generation goes up at once, no snapshot follows.
    rig.statuses
        .lock()
        .expect("statuses")
        .insert("home".into(), HostLinkStatus::Connecting);
    rig.remotes["home"].bump_generation();
    rig.tick();
    assert_eq!(rig.banner().as_deref(), Some("Reconnecting to home"));
    let page_bounds = rig.vcx.debug_bounds("MainWindowPage").expect("page");
    let cover = rig.vcx.debug_bounds("MainWindowReconnect").expect("cover");
    assert_eq!(cover, page_bounds, "the cover lies over the whole page");
    // The page is dimmed: the cover is the window background at 40% alpha, so the page shows
    // through at 60%.
    let (dim, window_bg) = rig
        .vcx
        .read_entity(&rig.main, |m, _| m.reconnect_cover())
        .expect("the cover is drawn");
    assert_eq!(
        (dim.h, dim.s, dim.l),
        (window_bg.h, window_bg.s, window_bg.l)
    );
    assert!((dim.a - window_bg.a * 0.4).abs() < 1e-4, "{dim:?}");
    // The last data is still there.
    let rows = rig.vcx.update(|_, cx| {
        let hub = home.hub().expect("hub").read(cx);
        hub.current().processes.records.len()
    });
    assert_eq!(rows, 1);
    // The action from the lost session ended once, as outcome unknown.
    assert_eq!(rig.vcx.read_entity(&tracker, |t, _| t.pending_len()), 0);
    let pushed = |rig: &mut Rig| {
        rig.vcx.read_entity(&tracker, |t, _| {
            t.pushed()
                .iter()
                .map(|p| p.text.to_string())
                .collect::<Vec<_>>()
        })
    };
    let lost = pushed(&mut rig);
    assert!(
        lost.iter().any(|t| t == "Outcome unknown"),
        "the lost action: {lost:?}"
    );

    // A mouse click on the page stops at the cover: the selection stays.
    select(&mut rig);
    assert!(cover.contains(&below));
    rig.vcx.simulate_click(below, Modifiers::none());
    rig.draw();
    assert_eq!(selected(&mut rig), 1, "the click did not reach the table");

    // Delete on the focused table is refused on home, and says why.
    rig.vcx.simulate_keystrokes("delete");
    rig.draw();
    assert_eq!(Rig::actions(&rig.remotes["home"]), 1);
    assert_eq!(
        pushed(&mut rig).last().map(String::as_str),
        Some("Not sent while reconnecting to home.")
    );
    // So is an action from code outside the page.
    assert_eq!(rig.end_task(&home, pid), None);
    assert_eq!(Rig::actions(&rig.remotes["home"]), 1);

    // A command sent without the tracker is not sent either: window picking. Its toast joins
    // the two refusals above, so the count goes up.
    let refusals = |rig: &mut Rig| {
        toasts(&mut rig.vcx)
            .into_iter()
            .find(|t| t.starts_with("Not sent while reconnecting to home."))
    };
    assert_eq!(
        refusals(&mut rig).as_deref(),
        Some("Not sent while reconnecting to home. (×2)")
    );
    rig.vcx.dispatch_action(StartWindowPick);
    rig.draw();
    assert_eq!(picks(&rig.remotes["home"]), 0);
    assert_eq!(
        refusals(&mut rig).as_deref(),
        Some("Not sent while reconnecting to home. (×3)")
    );

    // The other hosts are live: their actions go out.
    assert!(rig.end_task(&local, pid).is_some());
    assert_eq!(Rig::actions(&rig.local), 1);
    assert!(rig.end_task(&office, pid).is_some());
    assert_eq!(Rig::actions(&rig.remotes["office"]), 1);
    rig.select_host(0);
    assert_eq!(rig.banner(), None);
    rig.select_host(2);
    assert_eq!(rig.banner(), None);
    assert!(rig.vcx.debug_bounds("MainWindowReconnect").is_none());
    rig.vcx.dispatch_action(StartWindowPick);
    rig.draw();
    assert_eq!(picks(&rig.remotes["office"]), 1, "office still picks");
    rig.vcx.dispatch_action(CancelWindowPick);
    rig.draw();

    // Back on home: still reconnecting. The first snapshot of the next session ends it.
    rig.select_host(1);
    assert_eq!(rig.banner().as_deref(), Some("Reconnecting to home"));
    let mut fresh = tl_ui_testkit::fake_engine::empty_snapshot();
    fresh.sequence = 1;
    rig.statuses
        .lock()
        .expect("statuses")
        .insert("home".into(), HostLinkStatus::Connected);
    rig.remotes["home"].restart(fresh);
    rig.draw();
    assert_eq!(rig.banner(), None);
    assert_eq!(
        rig.vcx.read_entity(&rig.main, |m, _| m.reconnect_cover()),
        None
    );
    assert!(rig.vcx.debug_bounds("MainWindowReconnect").is_none());
    // Clicks and keys reach the page again.
    publish_row(&mut rig);
    select(&mut rig);
    rig.vcx.simulate_click(below, Modifiers::none());
    rig.draw();
    assert_eq!(selected(&mut rig), 0, "the click reaches the table again");
    select(&mut rig);
    rig.vcx.simulate_keystrokes("delete");
    rig.draw();
    assert_eq!(Rig::actions(&rig.remotes["home"]), 2);
}

/// ADR-018 rule 4: the tracker ends a lost session's requests on first sight of a newer
/// generation, not on a link-down event. Home drops and reconnects inside one 500 ms check, so
/// the hub never reports the link stale. The End task sent in the old session still ends as
/// outcome unknown as soon as the next session's first snapshot is installed.
#[gpui_kit::test]
fn host_tab_fast_reconnect_ends_lost_actions(cx: &mut TestAppContext) {
    let mut rig = boot(cx, &["home"]);
    rig.select_host(1);
    let home = rig.vcx.read_entity(&rig.main, |m, _| m.host().clone());
    let hub = home.hub().expect("hub").clone();
    let links = Arc::new(Mutex::new(Vec::new()));
    let seen = Arc::clone(&links);
    rig.vcx.update(|_, cx| {
        cx.subscribe(&hub, move |_, ev: &LinkChanged, _| {
            seen.lock().expect("links").push(ev.live);
        })
        .detach();
    });

    assert!(rig.end_task(&home, 4321).is_some());
    assert_eq!(Rig::actions(&rig.remotes["home"]), 1);
    let tracker = home.tracker().expect("tracker").clone();
    assert_eq!(rig.vcx.read_entity(&tracker, |t, _| t.pending_len()), 1);

    // The drop raises the generation. No snapshot and no 500 ms check yet: nothing has shown
    // the tracker the newer generation, so the request is still pending.
    rig.remotes["home"].bump_generation();
    rig.draw();
    assert_eq!(rig.vcx.read_entity(&tracker, |t, _| t.pending_len()), 1);

    // The next session's first snapshot arrives before the check.
    let mut fresh = tl_ui_testkit::fake_engine::empty_snapshot();
    fresh.sequence = 1;
    rig.remotes["home"].restart(fresh);
    rig.draw();
    assert!(
        links.lock().expect("links").is_empty(),
        "no link event fired"
    );
    rig.vcx.read_entity(&hub, |hub, _| {
        assert!(hub.is_live() && hub.session_current())
    });
    assert_eq!(rig.vcx.read_entity(&tracker, |t, _| t.pending_len()), 0);
    let pushed = rig.vcx.read_entity(&tracker, |t, _| {
        t.pushed()
            .iter()
            .map(|p| p.text.to_string())
            .collect::<Vec<_>>()
    });
    assert_eq!(
        pushed.iter().filter(|t| *t == "Outcome unknown").count(),
        1,
        "the lost action ended once: {pushed:?}"
    );

    // A late 500 ms check finds the session current: no link event, nothing more ends.
    rig.tick();
    assert!(links.lock().expect("links").is_empty());
    assert_eq!(
        rig.vcx.read_entity(&tracker, |t, _| t.pushed().len()),
        pushed.len()
    );

    // The new session sends.
    assert!(rig.end_task(&home, 4321).is_some());
    assert_eq!(Rig::actions(&rig.remotes["home"]), 2);
    assert_eq!(rig.vcx.read_entity(&tracker, |t, _| t.pending_len()), 1);
}

/// ADR-018 rule 4: a refused send is a sighting too. Home drops, and before any snapshot, link
/// event or 500 ms check, an End task is refused. The tracker has seen the newer generation, so
/// the request sent in the old session ends as outcome unknown at once. The same holds for a
/// direct send refused by `reconnecting_refusal`.
#[gpui_kit::test]
fn host_tab_refused_send_ends_lost_actions(cx: &mut TestAppContext) {
    let mut rig = boot(cx, &["home"]);
    rig.select_host(1);
    let home = rig.vcx.read_entity(&rig.main, |m, _| m.host().clone());
    let tracker = home.tracker().expect("tracker").clone();
    let outcome_unknown = |rig: &mut Rig| {
        rig.vcx.read_entity(&tracker, |t, _| {
            t.pushed()
                .iter()
                .filter(|p| p.text.as_ref() == "Outcome unknown")
                .count()
        })
    };

    // Tracked send, refused while reconnecting.
    assert!(rig.end_task(&home, 4321).is_some());
    assert_eq!(rig.vcx.read_entity(&tracker, |t, _| t.pending_len()), 1);
    rig.remotes["home"].bump_generation();
    assert_eq!(rig.vcx.read_entity(&tracker, |t, _| t.pending_len()), 1);
    assert!(
        rig.end_task(&home, 4321).is_none(),
        "refused while reconnecting"
    );
    assert_eq!(
        Rig::actions(&rig.remotes["home"]),
        1,
        "nothing more was sent"
    );
    assert_eq!(rig.vcx.read_entity(&tracker, |t, _| t.pending_len()), 0);
    assert_eq!(
        outcome_unknown(&mut rig),
        1,
        "the lost action ended at once"
    );

    // The next session sends again.
    let mut fresh = tl_ui_testkit::fake_engine::empty_snapshot();
    fresh.sequence = 1;
    rig.remotes["home"].restart(fresh);
    rig.draw();
    assert!(rig.end_task(&home, 4321).is_some());
    assert_eq!(rig.vcx.read_entity(&tracker, |t, _| t.pending_len()), 1);

    // Direct send, refused while reconnecting.
    rig.remotes["home"].bump_generation();
    assert_eq!(rig.vcx.read_entity(&tracker, |t, _| t.pending_len()), 1);
    let refusal = rig.vcx.update(|_, cx| reconnecting_refusal(&home, cx));
    assert!(refusal.is_some(), "the direct send is refused");
    assert_eq!(rig.vcx.read_entity(&tracker, |t, _| t.pending_len()), 0);
    assert_eq!(
        outcome_unknown(&mut rig),
        2,
        "the second lost action ended at once"
    );
}

fn fleet_cpu(s: &mut Snapshot, value: f32) {
    s.fleet = Some(Arc::new(tl_model::fleet::FleetSnapshot {
        header: ComponentHeader {
            version: s.sequence,
            validity: Validity::Valid,
            ..Default::default()
        },
        engine_instance: 1,
        machine_id: "home".into(),
        boot_id: s.boot_id,
        sample_ns: s.sequence,
        cpu_pct: Some(value),
        ram_total_bytes: None,
        ram_used_bytes: None,
        ram_available_bytes: None,
        installed_count: None,
        inventory_complete: false,
        devices: Arc::default(),
        health: None,
        units: None,
    }));
}

fn legacy_cpu(s: &mut Snapshot, value: f32) {
    use tl_model::devices::{DeviceCatalog, DeviceEntry, DeviceIdentity};
    use tl_model::ids::{DeviceIdx, MetricId, SeriesId};
    use tl_model::series::{Sample, SeriesView};
    s.devices = Arc::new(DeviceCatalog {
        version: 1,
        entries: Arc::from([DeviceEntry {
            idx: DeviceIdx(0),
            identity: DeviceIdentity::CpuPackage,
            generation: 0,
            display_name: "cpu".into(),
            present: true,
            parent: None,
            persistent_key: "".into(),
            net_kind: None,
            hot_c: None,
        }]),
    });
    let series = Arc::make_mut(&mut s.series);
    series.header.version = s.sequence;
    series.series = Arc::from([Arc::new(SeriesView {
        id: SeriesId {
            device: DeviceIdx(0),
            metric: MetricId::CPU_TOTAL,
        },
        version: s.sequence,
        period_ns: 1_000_000_000,
        samples: Arc::from([Sample::valid(1, value), Sample::gap(2)]),
    })]);
}

fn reconnect_fleet(engine: &FakeEngine) {
    engine.set_capabilities(tl_model::remote_proto::Capabilities::ALL);
    engine.restart(tl_ui_testkit::fake_engine::empty_snapshot());
}

#[gpui_kit::test]
fn tab_cpu_follows_each_session_on_both_sides_of_a_switch(cx: &mut TestAppContext) {
    let mut rig = boot(cx, &["home"]);
    let home = rig.remotes["home"].clone();
    reconnect_fleet(&home);
    rig.draw();
    for (shown, local_cpu, home_cpu) in [(0, 23, 45), (1, 24, 46), (0, 25, 47)] {
        rig.select_host(shown);
        rig.local
            .publish_with(|s| legacy_cpu(s, local_cpu as f32 + 0.1));
        home.publish_with(|s| {
            if shown == 1 {
                legacy_cpu(s, 99.);
            }
            fleet_cpu(s, home_cpu as f32 - 0.2);
        });
        rig.draw();
        let tabs = rig.tab_views();
        assert_eq!(tabs[1].label.as_ref(), "home");
        assert_eq!(tabs[0].bars[0], Some(local_cpu));
        assert_eq!(tabs[1].bars[0], Some(home_cpu));
    }
}

#[gpui_kit::test]
fn tab_demand_tracks_pages_visibility_and_removal(cx: &mut TestAppContext) {
    use tl_model::demand::{CpuDemand, Demand};

    let mut rig = boot(cx, &["home"]);
    let home = rig.remotes["home"].clone();
    let local = rig.local.clone();
    let last = |engine: &FakeEngine| engine.demands().pop().expect("sent demand");
    let background = Demand {
        device_history: true,
        ..Default::default()
    };
    let legacy = Demand {
        any_surface_visible: true,
        cpu: CpuDemand::Total,
        ..background.clone()
    };
    rig.settle();
    assert_eq!(last(&home), legacy);
    reconnect_fleet(&home);
    rig.draw();
    rig.settle();
    assert_eq!(
        last(&home),
        Demand {
            fleet: Some(Default::default()),
            ..background.clone()
        }
    );
    rig.vcx
        .update(|_, cx| TlSettings::update(cx, |d| d.settings.fleet.low_activity.for_minutes = 42));
    rig.draw();
    rig.settle();
    let mut fleet = tl_model::fleet::FleetDemand {
        for_minutes: 42,
        ..Default::default()
    };
    assert_eq!(last(&home).fleet, Some(fleet.clone()));
    let hub = rig.vcx.update(|_, cx| {
        tl_ui_base::host::HostRegistry::tabs(cx)[1]
            .host
            .hub()
            .unwrap()
            .clone()
    });
    let send_zero = |request: &tl_model::fleet::FleetDemand| {
        home.publish_with(|s| {
            fleet_cpu(s, 10.0);
            s.published_ns = tl_model::time::now_boot_ns();
            let summary = Arc::make_mut(s.fleet.as_mut().unwrap());
            summary.sample_ns = s.published_ns;
            summary.units = Some(Arc::new(tl_model::fleet::FleetUnits {
                workload_units: request.workload_units.clone(),
                sample_ns: summary.sample_ns,
                total_matches: Some(0),
                active: Arc::default(),
            }));
        });
    };
    let idle = |rig: &Rig| {
        rig.vcx
            .read_entity(&hub, |hub, cx| hub.unit_coverage(cx).no_running_workload())
    };
    let previous = fleet.clone();
    send_zero(&previous);
    rig.draw();
    assert!(idle(&rig));
    rig.vcx.update(|_, cx| {
        TlSettings::update(cx, |d| {
            d.settings.fleet.workload_units =
                serde_json::from_str(r#"[{"slice":"jobs.slice","unit_glob":"run-*"}]"#).unwrap();
        })
    });
    rig.settle();
    assert!(!idle(&rig));
    send_zero(&previous);
    rig.draw();
    assert!(!idle(&rig), "old filters in flight");
    fleet.workload_units = Arc::from([("jobs.slice".into(), "run-*".into())]);
    send_zero(&fleet);
    rig.draw();
    assert!(idle(&rig));
    let fleet_only = Demand {
        fleet: Some(fleet.clone()),
        ..background.clone()
    };
    assert_eq!(last(&home), fleet_only);
    assert!(last(&local).process_table);

    rig.select_host(1);
    rig.select_tab(Tab::Services);
    rig.settle();
    assert_eq!(last(&local), legacy);
    assert!(last(&home).services && !last(&home).process_table);
    assert_eq!(last(&home).fleet, Some(fleet.clone()));

    rig.hide(&home);
    let sent = || (local.demands().len(), home.demands().len());
    let at_hide = sent();
    assert_eq!(last(&local), background);
    assert_eq!(last(&home), background);
    rig.vcx
        .update(|_, cx| TlSettings::update(cx, |d| d.settings.fleet.low_activity.for_minutes = 27));
    rig.settle_hidden();
    assert_eq!(last(&local), background);
    assert_eq!(last(&home), background);

    // The parked host gains fleet support while the shown hub is still hidden.
    reconnect_fleet(&local);
    rig.settle_hidden();
    assert_eq!(last(&local), background);
    assert_eq!(last(&home), background);

    assert_eq!(sent(), at_hide, "no transient requests while hidden");
    rig.vcx.update(|_, cx| {
        assert_eq!(
            HostContext::local_hub(cx)
                .expect("local host hub")
                .read(cx)
                .generation(),
            local.generation()
        );
    });

    rig.show();
    let fleet = tl_model::fleet::FleetDemand {
        for_minutes: 27,
        ..fleet
    };
    let fleet_only = Demand {
        fleet: Some(fleet.clone()),
        ..background
    };
    assert_eq!(last(&local), fleet_only);
    assert!(last(&home).services);
    assert_eq!(last(&home).fleet, Some(fleet));

    rig.select_host(0);
    rig.settle();
    assert!(last(&local).process_table && !last(&local).services);
    assert_eq!(last(&home), fleet_only);
    rig.select_host(1);
    rig.settle();
    assert!(last(&home).services);
    assert_eq!(last(&local), fleet_only);
    rig.vcx
        .update(|_, cx| TlSettings::update(cx, |d| d.settings.hosts.clear()));
    rig.draw();
    rig.settle();
    assert_eq!(rig.shown(), 0);
    assert!(last(&local).process_table && last(&local).fleet.is_none());
    assert!(rig.vcx.read_entity(&rig.main, |m, cx| {
        m.host_tabs_view().read(cx).tabs().is_empty()
    }));
}

#[gpui_kit::test]
fn tab_demand_leaves_tray_and_recording_alone(cx: &mut TestAppContext) {
    use tl_model::demand::{Demand, TrayDemand};

    let mut rig = boot(cx, &["home"]);
    let local = rig.local.clone();
    reconnect_fleet(&local);
    rig.draw();
    let independent = Demand {
        recording: true,
        tray: TrayDemand {
            icons_shown: true,
            memory: true,
            ..Default::default()
        },
        ..Default::default()
    };
    let source = rig.main.entity_id();
    rig.vcx.update(|_, cx| {
        HostContext::local(cx)
            .demand()
            .unwrap()
            .update(cx, |d, cx| {
                d.set(source, None, independent.clone(), cx);
            });
    });
    let last = || local.demands().pop().unwrap();
    rig.select_host(1);
    rig.settle();
    let tray_only = Demand {
        any_surface_visible: true,
        device_history: true,
        ..independent
    };
    let with_tab = Demand {
        fleet: Some(Default::default()),
        ..tray_only.clone()
    };
    assert_eq!(last(), with_tab);
    let home = rig.remotes["home"].clone();
    // Complete the initial connection before withholding frames from the window.
    home.publish_with(|s| legacy_cpu(s, 12.));
    rig.draw();
    rig.hide(&home);
    assert_eq!(last(), tray_only);
    rig.show();
    assert_eq!(last(), with_tab);
    for enabled in [false, true] {
        rig.vcx
            .update(|_, cx| TlSettings::update(cx, |d| d.settings.hosts[0].enabled = enabled));
        rig.draw();
        rig.settle();
        let d = last();
        assert_eq!(d.fleet.is_some(), enabled);
        assert!(d.recording && d.tray.memory && d.process_table);
    }
    local.set_capabilities(Default::default());
    local.restart(tl_ui_testkit::fake_engine::empty_snapshot());
    rig.draw();
    rig.select_host(1);
    rig.settle();
    assert_eq!(
        last(),
        Demand {
            cpu: tl_model::demand::CpuDemand::Total,
            ..tray_only
        }
    );
}

impl Rig {
    fn press(&mut self, keys: &str) {
        self.vcx.simulate_keystrokes(keys);
        self.draw();
    }

    fn assert_all(&mut self, count: usize) {
        self.vcx.update(|window, cx| {
            let main = self.main.read(cx);
            let page = main.fleet_page.read(cx);
            assert!(page.focus.is_focused(window));
            assert_eq!(page.rows(cx).len(), count);
            assert_eq!(
                main.host_tabs_view().read(cx).selected(),
                &tl_ui::window::host_tabs::WindowSelection::All
            );
            assert!(!main.is_compact());
            assert!(TlSettings::state(cx).tabs.show_all_hosts);
        });
    }
}

#[gpui_kit::test]
fn all_keys_focus_and_compact(cx: &mut TestAppContext) {
    let mut rig = boot(cx, &["home", "office"]);
    let local_focus = rig.vcx.update(|window, cx| window.focused(cx).unwrap());
    for (index, key) in ["ctrl-1", "ctrl-2", "ctrl-3"].into_iter().enumerate() {
        rig.press("ctrl-shift-a");
        rig.assert_all(3);
        rig.press("f11");
        rig.assert_all(3);
        assert!(rig.drawn_tabs().iter().all(|(_, selected, _)| !selected));
        rig.press(key);
        assert_eq!(rig.shown(), index);
        assert!(rig.drawn_tabs()[index].1);
        if index == 0 {
            rig.vcx
                .update(|window, _| assert!(local_focus.is_focused(window)));
        }
    }
    rig.press("f11");
    assert!(rig.vcx.read_entity(&rig.main, |m, _| m.is_compact()));
    assert_eq!(rig.active_tab(), Tab::Performance);
    rig.press("ctrl-shift-a");
    rig.assert_all(3);
    rig.press("ctrl-1");
    assert_eq!(rig.active_tab(), Tab::Processes);
    rig.press("ctrl-3");
    assert_eq!(rig.active_tab(), Tab::Performance);
}

#[gpui_kit::test]
fn all_restores_with_a_fixed_start_tab(cx: &mut TestAppContext) {
    let mut state = UiState::default();
    state.tabs.show_all_hosts = true;
    state.tabs.last_host = "home".into();
    state.tabs.last_tab = Tab::Performance;
    let mut rig = boot_with(cx, &["home"], StartTab::Services, state);
    rig.assert_all(2);
    assert_eq!(rig.shown(), 1);
    rig.press("ctrl-2");
    assert_eq!(rig.active_tab(), Tab::Services);
}

#[gpui_kit::test]
fn all_restore_and_membership(cx: &mut TestAppContext) {
    let mut state = UiState::default();
    state.tabs.show_all_hosts = true;
    state.tabs.last_host = "home".into();
    let mut rig = boot_with(cx, &["home", "office"], StartTab::LastUsed, state);
    rig.assert_all(3);
    assert_eq!(rig.shown(), 1);
    let enable = |rig: &mut Rig, i: usize, enabled: bool| {
        rig.vcx
            .update(|_, cx| TlSettings::update(cx, |d| d.settings.hosts[i].enabled = enabled));
        rig.draw();
    };
    enable(&mut rig, 1, false);
    rig.assert_all(2);
    enable(&mut rig, 1, true);
    rig.assert_all(3);
    enable(&mut rig, 0, false);
    rig.assert_all(2);
    enable(&mut rig, 1, false);
    assert_eq!(rig.shown(), 0);
    rig.press("ctrl-shift-a");
    rig.vcx.update(|window, cx| {
        assert!(!TlSettings::state(cx).tabs.show_all_hosts);
        assert!(
            !rig.main
                .read(cx)
                .fleet_page
                .read(cx)
                .focus
                .is_focused(window)
        );
    });
    rig.settle();
    assert!(rig.local.demands().last().unwrap().process_table);
}

#[gpui_kit::test]
fn all_disables_host_actions_and_context_menu(cx: &mut TestAppContext) {
    use tl_ui_kit::actions::{DisconnectHost, RemoveHost};
    let mut rig = boot(cx, &["home"]);
    rig.type_filter("abc");
    rig.select_host(1);
    rig.select_tab(Tab::Services);
    let home = rig.remotes["home"].clone();
    let refreshes = || {
        home.commands()
            .iter()
            .filter(|cmd| matches!(cmd, Command::RefreshNow(_)))
            .count()
    };
    rig.press("ctrl-shift-a");
    let before = refreshes();
    rig.press("alt-2 ctrl-tab ctrl-f f5 escape");
    assert_eq!(refreshes(), before);
    rig.vcx.update(|window, cx| {
        window.dispatch_action(Box::new(DisconnectHost("home".into())), cx);
    });
    rig.draw();
    assert!(
        rig.disconnected
            .lock()
            .expect("disconnect calls")
            .is_empty()
    );
    rig.vcx.update(|window, cx| {
        assert!(TlSettings::settings(cx).hosts[0].enabled);
        window.dispatch_action(Box::new(RemoveHost("home".into())), cx);
        let tabs = rig.main.read(cx).host_tabs_view().clone();
        tabs.update(cx, |t, cx| {
            t.open_menu(&"home".into(), point(px(10.), px(10.)), window, cx)
        });
        assert!(!tl_ui_kit::components::menu::context_menu_open(window, cx));
    });
    rig.draw();
    rig.assert_all(2);
    rig.press("ctrl-2");
    assert_eq!(rig.active_tab(), Tab::Services);
    rig.press("f5");
    assert!(refreshes() > before);
    rig.press("ctrl-1");
    assert_eq!(rig.active_tab(), Tab::Processes);
    assert_eq!(rig.filter_text(Tab::Processes), "abc");
}

#[gpui_kit::test]
fn fleet_heat_render_budget(cx: &mut TestAppContext) {
    let names = [
        "a", "b", "c", "d", "e", "f", "g", "h", "i", "j", "k", "l", "m", "n",
    ];
    let mut rig = boot(cx, &names);
    rig.vcx
        .simulate_resize(gpui_kit::size(px(2400.), px(1000.)));
    let engines: Vec<_> = std::iter::once(rig.local.clone())
        .chain(names.map(|name| rig.remotes[name].clone()))
        .collect();
    for engine in &engines {
        reconnect_fleet(engine);
        engine.publish_with(|s| fleet_cpu(s, 10.));
    }
    rig.draw();
    rig.press("ctrl-shift-a");
    rig.settle();
    fleet_click(&mut rig, "FleetHeat");
    let counts = |rig: &Rig| {
        rig.vcx.read_entity(&rig.main, |main, cx| {
            let page = main.fleet_page.read(cx);
            assert!(page.preset().heat);
            (page.draws, page.drawn_rows(cx))
        })
    };
    let (page, mut rows) = counts(&rig);
    let mut tabs = rig.tab_views();
    assert_eq!(rows.len(), 15);
    assert_eq!(tabs.len(), 15);
    for tick in 1..=60 {
        // Every third sample changes only the sequence and sample time.
        let changed = tick % 3 != 0;
        let value = 10 + tick - tick / 3;
        for engine in &engines {
            engine.publish_with(|s| fleet_cpu(s, value as f32));
        }
        rig.draw();
        let (now, next) = counts(&rig);
        let current = rig.tab_views();
        assert_eq!(now, page);
        for i in 0..15 {
            assert_eq!(next[i].1.as_ref(), format!("{value}%"));
            assert_eq!(next[i].0, rows[i].0 + u64::from(changed));
            assert_eq!(current[i].draws, tabs[i].draws + u64::from(changed));
        }
        rows = next;
        tabs = current;
    }
}

#[gpui_kit::test]
fn all_only_requests_fleet_and_samples_do_not_render_page(cx: &mut TestAppContext) {
    use tl_model::demand::Demand;
    let mut rig = boot(cx, &["home", "office"]);
    let engines = [
        rig.local.clone(),
        rig.remotes["home"].clone(),
        rig.remotes["office"].clone(),
    ];
    for engine in &engines {
        reconnect_fleet(engine);
    }
    rig.draw();
    rig.press("ctrl-shift-a");
    rig.settle();
    let check = || {
        for engine in &engines {
            assert_eq!(
                engine.demands().pop().unwrap(),
                Demand {
                    device_history: true,
                    fleet: Some(Default::default()),
                    ..Default::default()
                }
            );
        }
    };
    check();
    rig.press("f11");
    rig.settle();
    check();
    let count = |rig: &mut Rig| {
        rig.vcx
            .read_entity(&rig.main, |m, cx| m.fleet_page.read(cx).draws)
    };
    let drawn = |rig: &mut Rig| {
        rig.vcx
            .read_entity(&rig.main, |m, cx| m.fleet_page.read(cx).drawn_rows(cx))
    };
    let before = count(&mut rig);
    assert!(before > 0);
    let initial = drawn(&mut rig);
    let tabs = rig.tab_views();
    let bars = rig.bar_draws();
    assert!(bars.0 > 0 && bars.1 > 0);
    assert_eq!(initial.len(), engines.len());
    for value in 1..=60 {
        engines[1].publish_with(|s| fleet_cpu(s, value as f32));
        rig.draw();
        let rows = drawn(&mut rig);
        let current = rig.tab_views();
        assert_eq!(tabs[0], current[0]);
        assert_eq!(tabs[2], current[2]);
        assert_eq!(current[1].draws, tabs[1].draws + value);
        assert_eq!(rows[0], initial[0]);
        assert_eq!(rows[2], initial[2]);
        assert_eq!(rows[1].0, initial[1].0 + value);
        assert_eq!(rows[1].1.as_ref(), format!("{value}%"));
    }
    let previous = drawn(&mut rig);
    let prior_tabs = rig.tab_views();
    engines[1].publish_with(|s| fleet_cpu(s, 60.2));
    rig.draw();
    assert_eq!(drawn(&mut rig), previous);
    assert_eq!(rig.tab_views(), prior_tabs);
    assert_eq!(count(&mut rig), before);
    assert_eq!(rig.bar_draws(), bars);
    let selection = selected(&rig);
    // Mouse down focuses the checkbox and refreshes the window. The mode changes on release.
    let at = rig.vcx.debug_bounds("FleetHeat").unwrap().center();
    rig.vcx
        .simulate_mouse_down(at, gpui_kit::MouseButton::Left, Modifiers::none());
    rig.draw();
    let heat = |r: &Rig| {
        r.vcx
            .read_entity(&r.main, |m, cx| m.fleet_page.read(cx).preset().heat)
    };
    assert!(!heat(&rig));
    let before = count(&mut rig);
    let previous = drawn(&mut rig);
    rig.vcx
        .simulate_mouse_up(at, gpui_kit::MouseButton::Left, Modifiers::none());
    rig.draw();
    assert!(heat(&rig));
    assert_eq!(selected(&rig), selection);
    assert_eq!(count(&mut rig), before + 1);
    let heated = drawn(&mut rig);
    for (row, old) in heated.iter().zip(&previous) {
        assert_eq!(row.0, old.0 + 1);
        assert_eq!(row.1, old.1);
    }
    let heat_tabs = rig.tab_views();
    let heat_bars = rig.bar_draws();
    for value in 1..=60 {
        engines[1].publish_with(|s| fleet_cpu(s, value as f32));
        rig.draw();
        let rows = drawn(&mut rig);
        let current = rig.tab_views();
        assert_eq!(rows[0], heated[0]);
        assert_eq!(rows[2], heated[2]);
        assert_eq!(rows[1].0, heated[1].0 + value);
        assert_eq!(rows[1].1.as_ref(), format!("{value}%"));
        assert_eq!(current[0], heat_tabs[0]);
        assert_eq!(current[2], heat_tabs[2]);
        assert_eq!(current[1].draws, heat_tabs[1].draws + value);
    }
    let previous = drawn(&mut rig);
    engines[1].publish_with(|s| fleet_cpu(s, 60.2));
    rig.draw();
    assert_eq!(drawn(&mut rig), previous);
    assert_eq!(count(&mut rig), before + 1);
    assert_eq!(rig.bar_draws(), heat_bars);
    rig.hide(&engines[0]);
    for engine in &engines {
        assert!(engine.demands().last().unwrap().fleet.is_none());
    }
    rig.show();
    check();
}

#[gpui_kit::test]
fn all_keeps_offline_rows_and_renamed_host_identity(cx: &mut TestAppContext) {
    use tl_ui_base::engine_link::{EngineLinkState, set_state};
    let mut rig = boot(cx, &["home", "office"]);
    rig.press("ctrl-shift-a");
    let ids = |rig: &mut Rig| {
        rig.vcx.read_entity(&rig.main, |m, cx| {
            m.fleet_page
                .read(cx)
                .rows(cx)
                .iter()
                .map(|row| (row.id.clone(), row.state.entity_id()))
                .collect::<Vec<_>>()
        })
    };
    let original = ids(&mut rig);
    rig.vcx.update(|_, cx| {
        set_state(EngineLinkState::NoEngine, cx);
        TlSettings::update(cx, |d| d.settings.local.name = "desk".into());
    });
    for name in ["home", "office"] {
        rig.statuses
            .lock()
            .unwrap()
            .insert(name.into(), HostLinkStatus::Failed("offline".into()));
    }
    for engine in [&rig.local, &rig.remotes["home"], &rig.remotes["office"]] {
        engine.publish_with(|s| legacy_cpu(s, 42.));
    }
    rig.draw();
    rig.assert_all(3);
    assert_eq!(ids(&mut rig), original);
    rig.vcx.read_entity(&rig.main, |m, cx| {
        let rows = m.fleet_page.read(cx).rows(cx);
        assert_eq!(&*rows[0].name, "desk");
        for row in rows {
            assert!(matches!(row.state.read(cx).link, HostLinkStatus::Failed(_)));
        }
    });
}

fn selected(rig: &Rig) -> Option<String> {
    rig.vcx.read_entity(&rig.main, |m, cx| {
        m.fleet_page.read(cx).selected_host().map(str::to_owned)
    })
}

fn fleet_ids(rig: &Rig) -> Vec<Arc<str>> {
    rig.vcx.read_entity(&rig.main, |m, cx| {
        m.fleet_page
            .read(cx)
            .rows(cx)
            .iter()
            .map(|r| r.id.clone())
            .collect()
    })
}

fn fleet_click(rig: &mut Rig, selector: &'static str) {
    let at = rig
        .vcx
        .debug_bounds(selector)
        .expect("fleet control")
        .center();
    rig.vcx.simulate_click(at, Modifiers::none());
    rig.draw();
}

#[gpui_kit::test]
fn fleet_cpu_sort_keeps_configured_group_order(cx: &mut TestAppContext) {
    let mut rig = boot(cx, &["first", "second", "third"]);
    rig.press("ctrl-shift-a");
    rig.settle();
    rig.vcx.update(|_, cx| {
        TlSettings::update(cx, |d| {
            for (host, role) in d.settings.hosts.iter_mut().zip(["Zulu", "Alpha", "Zulu"]) {
                host.group = Some(role.into());
            }
        })
    });
    for name in ["first", "second", "third"] {
        reconnect_fleet(&rig.remotes[name]);
    }
    rig.draw();
    for (name, value) in [("first", 20.), ("second", 90.), ("third", 50.)] {
        rig.remotes[name].publish_with(|s| fleet_cpu(s, value));
    }
    rig.draw();
    let ids = fleet_ids(&rig);
    let rows = ids
        .iter()
        .map(|id| -> &'static str { format!("FleetRow-{id}-host").leak() })
        .collect::<Vec<_>>();
    let headers = ids
        .iter()
        .map(|id| -> &'static str { format!("FleetGroup-{id}").leak() })
        .collect::<Vec<_>>();
    fleet_click(&mut rig, "FleetGrouping");
    let y = |rig: &mut Rig, key: &'static str| rig.vcx.debug_bounds(key).expect(key).origin.y;
    let first = y(&mut rig, headers[1]);
    let second = y(&mut rig, headers[2]);
    assert!(first < second);
    fleet_click(&mut rig, "TlTreeTableHeader-label-shell-fleet-cpu");
    assert_eq!(y(&mut rig, headers[3]), first);
    assert_eq!(y(&mut rig, headers[2]), second);
    let positions =
        [rows[3], rows[1], headers[2], rows[2], headers[0], rows[0]].map(|key| y(&mut rig, key));
    assert!(positions.windows(2).all(|p| p[0] < p[1]), "{positions:?}");
}

#[gpui_kit::test]
fn fleet_role_groups_follow_edits_and_presets(cx: &mut TestAppContext) {
    let mut rig = boot(cx, &["first", "second", "third"]);
    rig.press("ctrl-shift-a");
    let ids = fleet_ids(&rig);
    let rows = ids
        .iter()
        .map(|id| -> &'static str { format!("FleetRow-{id}-host").leak() })
        .collect::<Vec<_>>();
    let headers = ids
        .iter()
        .map(|id| -> &'static str { format!("FleetGroup-{id}").leak() })
        .collect::<Vec<_>>();
    rig.vcx.update(|_, cx| {
        TlSettings::update(cx, |d| {
            d.settings.local.group = Some("Zulu".into());
            d.settings.hosts[1].group = Some("Alpha".into());
            d.settings.hosts[2].group = Some("Zulu".into());
        })
    });
    rig.draw();
    assert!(rig.vcx.debug_bounds(headers[0]).is_none());
    rig.vcx.read_entity(&rig.main, |m, cx| {
        let labels = m.fleet_page.read(cx).row_labels(cx);
        assert!(labels[0].contains("(Zulu)"));
        assert!(labels[2].contains("second (Alpha)"));
    });
    fleet_click(&mut rig, "FleetGrouping");
    let check = |rig: &mut Rig, order: &[&'static str]| {
        let y = order
            .iter()
            .map(|key| rig.vcx.debug_bounds(key).expect(key).origin.y)
            .collect::<Vec<_>>();
        assert!(y.windows(2).all(|pair| pair[0] < pair[1]), "{y:?}");
    };
    check(
        &mut rig,
        &[
            headers[0], rows[0], rows[3], headers[2], rows[2], headers[1], rows[1],
        ],
    );
    assert!(rig.vcx.debug_bounds(headers[3]).is_none());
    rig.vcx.update(|_, cx| {
        TlSettings::update(cx, |d| d.settings.hosts[2].group = Some("Alpha".into()))
    });
    rig.draw();
    assert_eq!(fleet_ids(&rig), ids);
    check(
        &mut rig,
        &[
            headers[0], rows[0], headers[2], rows[2], rows[3], headers[1], rows[1],
        ],
    );
    pick_fleet_preset(&mut rig, "FleetPreset-fleet-preset-capacity");
    assert!(rig.vcx.debug_bounds(headers[0]).is_none());
    pick_fleet_preset(&mut rig, "FleetPreset-fleet-preset-overview");
    assert!(rig.vcx.debug_bounds(headers[0]).is_some());
    rig.vcx
        .update(|_, cx| TlSettings::update(cx, |d| d.settings.local.group = None));
    rig.draw();
    check(
        &mut rig,
        &[headers[2], rows[2], rows[3], headers[0], rows[0], rows[1]],
    );
}

#[gpui_kit::test]
fn fleet_selection_after_removal(cx: &mut TestAppContext) {
    let mut rig = boot(cx, &["first", "last"]);
    rig.press("ctrl-shift-a");
    let ids = fleet_ids(&rig);
    rig.press("down");
    assert_eq!(selected(&rig).as_deref(), Some(ids[1].as_ref()));
    for (index, target) in [(0, 2), (1, 0)] {
        rig.vcx
            .update(|_, cx| TlSettings::update(cx, |d| d.settings.hosts[index].enabled = false));
        rig.draw();
        assert_eq!(selected(&rig).as_deref(), Some(ids[target].as_ref()));
    }
}

fn pick_fleet_preset(rig: &mut Rig, item: &'static str) {
    fleet_click(rig, "TlSelect-FleetPreset");
    fleet_click(rig, item);
}

#[gpui_kit::test]
fn fleet_preset_menu_restores_sort_and_resets(cx: &mut TestAppContext) {
    use tl_ui_settings::fleet::{FleetColumn, FleetSort, PresetId};
    let mut rig = boot(cx, &["first", "second"]);
    rig.press("ctrl-shift-a");
    rig.settle();
    for name in ["first", "second"] {
        reconnect_fleet(&rig.remotes[name]);
    }
    rig.draw();
    rig.remotes["first"].publish_with(|s| fleet_cpu(s, 20.));
    rig.remotes["second"].publish_with(|s| fleet_cpu(s, 80.));
    rig.draw();
    let rows: Vec<&'static str> = fleet_ids(&rig)
        .iter()
        .map(|id| -> &'static str { format!("FleetRow-{id}-host").leak() })
        .collect();
    let assert_order = |r: &mut Rig, order: [usize; 3]| {
        let y = order.map(|i| r.vcx.debug_bounds(rows[i]).expect("visible host").origin.y);
        assert!(
            y[0] < y[1] && y[1] < y[2],
            "expected {order:?}, got y positions {y:?}"
        );
    };
    let layout = |r: &Rig| {
        r.vcx
            .read_entity(&r.main, |m, cx| m.fleet_page.read(cx).preset().clone())
    };
    assert_eq!(layout(&rig), PresetId::Overview.layout());
    assert_order(&mut rig, [0, 1, 2]);
    fleet_click(&mut rig, "TlTreeTableHeader-label-shell-fleet-cpu");
    fleet_click(&mut rig, "FleetHeat");
    let edited = layout(&rig);
    assert!(edited.heat);
    assert_eq!(
        edited.sort,
        FleetSort::Column {
            column: FleetColumn::Cpu,
            ascending: false
        }
    );
    assert_order(&mut rig, [2, 1, 0]);
    pick_fleet_preset(&mut rig, "FleetPreset-fleet-preset-trouble");
    assert_eq!(layout(&rig), PresetId::Trouble.layout());
    pick_fleet_preset(&mut rig, "FleetPreset-fleet-preset-capacity");
    assert_eq!(layout(&rig), PresetId::Capacity.layout());
    assert_order(&mut rig, [0, 1, 2]);
    pick_fleet_preset(&mut rig, "FleetPreset-fleet-preset-gpu");
    assert_eq!(layout(&rig), PresetId::Gpu.layout());
    assert_order(&mut rig, [0, 1, 2]);
    pick_fleet_preset(&mut rig, "FleetPreset-fleet-preset-overview");
    assert_eq!(layout(&rig), edited);
    assert_order(&mut rig, [2, 1, 0]);
    pick_fleet_preset(&mut rig, "FleetPreset-reset");
    assert_eq!(layout(&rig), PresetId::Overview.layout());
    assert_order(&mut rig, [0, 1, 2]);
}

#[gpui_kit::test]
fn fleet_sort_once_and_open_by_id(cx: &mut TestAppContext) {
    let mut rig = boot(cx, &["first", "second"]);
    rig.press("ctrl-shift-a");
    rig.settle();
    let ids = fleet_ids(&rig);
    for name in ["first", "second"] {
        reconnect_fleet(&rig.remotes[name]);
    }
    rig.draw();
    rig.remotes["first"].publish_with(|s| fleet_cpu(s, 30.1));
    rig.remotes["second"].publish_with(|s| fleet_cpu(s, 30.2));
    rig.draw();
    let header = "TlTreeTableHeader-label-shell-fleet-cpu";
    fleet_click(&mut rig, header);
    let labels = |r: &Rig| {
        r.vcx
            .read_entity(&r.main, |m, cx| m.fleet_page.read(cx).row_labels(cx))
    };
    assert!(labels(&rig)[0].contains("second"));
    rig.press("up");
    assert_eq!(selected(&rig).as_deref(), Some(ids[1].as_ref()));
    let row: &str = format!("FleetRow-{}-host", ids[1]).leak();
    let y = rig.vcx.debug_bounds(row).unwrap().origin.y;
    for n in 1..=60 {
        rig.remotes["first"].publish_with(|s| fleet_cpu(s, n as f32));
        rig.draw();
        assert!(labels(&rig)[0].contains("second"));
        assert_eq!(rig.vcx.debug_bounds(row).unwrap().origin.y, y);
        assert_eq!(selected(&rig).as_deref(), Some(ids[1].as_ref()));
    }
    fleet_click(&mut rig, header);
    assert!(labels(&rig)[0].contains("second"));
    rig.press("up");
    rig.press("enter");
    assert_eq!(rig.shown(), 2);
    rig.press("ctrl-shift-a");
    assert_eq!(selected(&rig).as_deref(), Some(ids[2].as_ref()));
    let position = rig.vcx.debug_bounds(row).unwrap().center();
    rig.vcx
        .simulate_mouse_down(position, gpui_kit::MouseButton::Left, Modifiers::none());
    rig.vcx.simulate_event(gpui_kit::MouseUpEvent {
        position,
        button: gpui_kit::MouseButton::Left,
        modifiers: Modifiers::none(),
        click_count: 2,
    });
    rig.draw();
    assert_eq!(rig.shown(), 1);
}

fn fleet_cards(s: &mut Snapshot, cpu: f32, count: u32, order: &[u16]) {
    use tl_model::fleet::{FleetGpu, MemoryKind};
    fleet_cpu(s, cpu);
    let f = Arc::make_mut(s.fleet.as_mut().expect("fleet_cpu installed a sample"));
    f.inventory_complete = count as usize == order.len();
    f.installed_count = Some(count);
    f.devices = order
        .iter()
        .map(|&i| FleetGpu {
            key: format!("key{i}").into(),
            index: tl_model::ids::DeviceIdx(i),
            label: format!("card{i}").into(),
            utilization_pct: Some(90. - f32::from(i) * 10.),
            memory_kind: MemoryKind::Dedicated,
            vram_used_bytes: Some((u64::from(i) + 1) << 30),
            vram_total_bytes: Some(8 << 30),
        })
        .collect::<Vec<_>>()
        .into();
}

#[gpui_kit::test]
fn fleet_heat_paints_metrics_and_restores_meters(cx: &mut TestAppContext) {
    use gpui_kit::Background;
    use tl_ui_base::theme::{current, derived::heat};

    let mut rig = boot(cx, &["home", "missing"]);
    rig.vcx.simulate_resize(gpui_kit::size(px(1700.), px(800.)));
    rig.press("ctrl-shift-a");
    rig.settle();
    for engine in rig.remotes.values() {
        reconnect_fleet(engine);
    }
    rig.draw();
    rig.remotes["home"].publish_with(|s| {
        fleet_cards(s, 42., 1, &[3]);
        let f = Arc::make_mut(s.fleet.as_mut().unwrap());
        f.ram_total_bytes = Some(16 << 30);
        f.ram_used_bytes = Some(4 << 30);
        f.ram_available_bytes = Some(9 << 30);
    });
    rig.remotes["missing"].publish_with(|s| {
        fleet_cards(s, 0., 0, &[]);
        Arc::make_mut(s.fleet.as_mut().unwrap()).cpu_pct = None;
    });
    rig.draw();
    let ids = fleet_ids(&rig);
    let cells = [
        ("cpu", 42., "42%"),
        ("ram", 25., "25% · 4.0 GiB used · 9.0 GiB available"),
        ("gpu", 60., "60% · 3 card3"),
        ("vram", 50., "50%  4.0 / 8.0 GiB · 3 card3"),
    ]
    .map(|(key, pct, text)| {
        let cell =
            |i: usize| -> &'static str { format!("FleetCell-{}-shell-fleet-{key}", ids[i]).leak() };
        let label: &'static str = format!("FleetValue-{}-shell-fleet-{key}-{text}", ids[1]).leak();
        (cell(1), cell(2), label, pct)
    });
    for (step, heated) in [false, true, false].into_iter().enumerate() {
        if step > 0 {
            fleet_click(&mut rig, "FleetHeat");
        }
        for (key, missing, label, pct) in cells {
            let cell = rig.vcx.debug_bounds(key).expect(key);
            let empty = rig.vcx.debug_bounds(missing).expect(missing);
            let value = rig.vcx.debug_bounds(label).expect(label);
            assert!(
                value.size.width > px(0.) && cell.contains(&value.center()),
                "{label}"
            );
            rig.vcx.update(|window, cx| {
                let theme = current(cx);
                let scale = window.scale_factor();
                let quads = window.painted_quads();
                let inside = cell.dilate(px(1.)).scale(scale);
                let unavailable = empty.dilate(px(1.)).scale(scale);
                assert!(
                    !quads
                        .iter()
                        .any(|q| q.bounds.is_contained_within(&unavailable)),
                    "{missing}"
                );
                let painted: Vec<_> = quads
                    .iter()
                    .filter(|q| q.bounds.is_contained_within(&inside))
                    .collect();
                if heated {
                    let intensity = TlSettings::settings(cx).appearance.heat_intensity_pct;
                    let expected = heat(theme.window_bg, theme.value_heat, pct, 100., intensity);
                    assert_eq!(painted.len(), 1, "{key}");
                    assert_eq!(painted[0].background, Background::from(expected), "{key}");
                    assert!(
                        cell.dilate(px(-1.))
                            .scale(scale)
                            .is_contained_within(&painted[0].bounds)
                    );
                } else {
                    assert_eq!(painted.len(), 2, "{key}");
                    for color in [theme.divider, theme.accent] {
                        assert!(
                            painted
                                .iter()
                                .any(|q| q.background == Background::from(color)),
                            "{key}"
                        );
                    }
                }
            });
        }
    }
}

#[gpui_kit::test]
fn fleet_scrolled_device_survives_preset_sort_and_inventory_changes(cx: &mut TestAppContext) {
    use gpui_kit::{ScrollDelta, ScrollWheelEvent, TouchPhase};
    use tl_ui::window::fleet::ApplyFleetTablePreset;
    let hosts = ["pair", "fast", "third", "fourth", "fifth", "sixth"];
    let mut rig = boot(cx, &hosts);
    rig.press("ctrl-shift-a");
    rig.settle();
    for host in hosts {
        reconnect_fleet(&rig.remotes[host]);
    }
    rig.draw();
    let cards = [0, 1, 2, 3, 4, 5, 6, 7];
    for (host, cpu) in hosts.into_iter().zip([70., 90., 40., 30., 20., 10.]) {
        rig.remotes[host].publish_with(|s| fleet_cards(s, cpu, 8, &cards));
    }
    rig.draw();
    let preset = |rig: &mut Rig, sort| {
        rig.vcx.dispatch_action(ApplyFleetTablePreset {
            sort,
            low_first: false,
            expand_all: true,
        });
        rig.draw();
    };
    preset(&mut rig, None);
    rig.press("down");
    let id = fleet_ids(&rig)[1].clone();
    let child: &str = format!("FleetRow-{id}-key7").leak();
    let parent: &str = format!("FleetRow-{id}-host").leak();
    let viewport = rig.vcx.debug_bounds("FleetRows").unwrap();
    let y = viewport.origin.y - px(7.);
    let delta = y - rig.vcx.debug_bounds(child).unwrap().origin.y;
    assert!(delta < px(-200.));
    rig.vcx.simulate_event(ScrollWheelEvent {
        position: viewport.center(),
        delta: ScrollDelta::Pixels(point(px(0.), delta)),
        modifiers: Modifiers::none(),
        touch_phase: TouchPhase::Moved,
    });
    rig.draw();
    let check = |rig: &mut Rig, selector: &'static str| {
        assert_eq!(rig.vcx.debug_bounds(selector).unwrap().origin.y, y);
        assert_eq!(selected(rig).as_deref(), Some(id.as_ref()));
    };
    check(&mut rig, child);
    preset(&mut rig, Some(("shell-fleet-cpu".into(), false)));
    check(&mut rig, child);
    let first = |rig: &Rig| {
        rig.vcx.read_entity(&rig.main, |m, cx| {
            m.fleet_page.read(cx).row_labels(cx)[0].clone()
        })
    };
    assert!(first(&rig).contains("fast"));
    rig.remotes["fast"].publish_with(|s| fleet_cards(s, 1., 8, &cards));
    rig.draw();
    assert!(first(&rig).contains("fast"));
    check(&mut rig, child);
    // Remove all eight rows above this host, then one sibling above the anchor.
    rig.remotes["fast"].publish_with(|s| fleet_cards(s, 1., 0, &[]));
    rig.draw();
    check(&mut rig, child);
    rig.remotes["pair"].publish_with(|s| fleet_cards(s, 70., 7, &cards[1..]));
    rig.draw();
    check(&mut rig, child);
    rig.remotes["pair"].publish_with(|s| fleet_cards(s, 70., 8, &cards));
    rig.draw();
    check(&mut rig, child);
    rig.press("left");
    check(&mut rig, parent);
}

#[gpui_kit::test]
fn fleet_device_disclosure(cx: &mut TestAppContext) {
    let mut rig = boot(cx, &["pair"]);
    rig.press("ctrl-shift-a");
    rig.settle();
    let id = fleet_ids(&rig)[1].clone();
    reconnect_fleet(&rig.remotes["pair"]);
    rig.draw();
    let publish = |rig: &mut Rig, count: u32, order: &[u16]| {
        rig.remotes["pair"].publish_with(|s| fleet_cards(s, 25., count, order));
        rig.draw();
    };
    let rows = |r: &Rig| {
        r.vcx
            .read_entity(&r.main, |m, cx| m.fleet_page.read(cx).row_labels(cx))
    };
    publish(&mut rig, 2, &[0, 1]);
    rig.press("down");
    rig.press("right");
    let pair = rows(&rig);
    assert_eq!(pair.len(), 4);
    assert!(
        pair[2].contains("90%") && pair[2].contains("card0") && pair[2].contains("1.0 GiB used")
    );
    assert!(
        pair[3].contains("80%") && pair[3].contains("card1") && pair[3].contains("2.0 GiB used")
    );
    publish(&mut rig, 2, &[1, 0]);
    assert_eq!(rows(&rig), pair);
    publish(&mut rig, 1, &[1]);
    assert_eq!(rows(&rig)[2], pair[3]);
    rig.press("left");
    assert_eq!(rows(&rig).len(), 2);
    publish(&mut rig, 10, &[0, 1, 2, 3, 4, 5, 6, 7]);
    let toggle: &str = format!("FleetDisclosure-{id}").leak();
    fleet_click(&mut rig, toggle);
    let expanded = rows(&rig);
    assert_eq!(expanded.len(), 10);
    assert!(expanded[1].contains("+9") && expanded[1].contains("+2 not listed"));
    assert!(expanded[9].contains("+2 not listed"));
    fleet_click(&mut rig, toggle);
    assert_eq!(rows(&rig).len(), 2);
    assert_eq!(selected(&rig).as_deref(), Some(id.as_ref()));
    rig.assert_all(2);
}

#[gpui_kit::test]
fn all_six_host_table(cx: &mut TestAppContext) {
    use tl_model::fleet::{FleetDemand, FleetGpu, FleetUnit, FleetUnits, MemoryKind};
    use tl_model::ids::DeviceIdx;
    use tl_model::remote_proto::BootPrefix;
    let mut rig = boot(cx, &["offline", "legacy", "old", "pair", "cpu"]);
    rig.press("ctrl-shift-a");
    rig.settle();
    for host in ["pair", "cpu"] {
        reconnect_fleet(&rig.remotes[host]);
    }
    rig.draw();
    {
        let mut statuses = rig.statuses.lock().unwrap();
        statuses.insert("offline".into(), HostLinkStatus::Failed("timeout".into()));
        statuses.insert(
            "old".into(),
            HostLinkStatus::Incompatible {
                engine: BootPrefix {
                    proto: 4,
                    app_version: "1.6.8".into(),
                    flags: 0,
                },
                needs: 5,
            },
        );
    }
    for host in ["offline", "legacy", "old"] {
        rig.remotes[host].publish_with(|s| legacy_cpu(s, 23.));
    }
    let publish = |s: &mut Snapshot, value| {
        fleet_cpu(s, value);
        s.published_ns = tl_model::time::now_boot_ns();
        let f = Arc::make_mut(s.fleet.as_mut().unwrap());
        f.sample_ns = s.published_ns;
        f.ram_total_bytes = Some(16 << 30);
        f.ram_used_bytes = Some(4 << 30);
        f.ram_available_bytes = Some(9 << 30);
        f.inventory_complete = true;
        f.installed_count = Some(2);
        let device = |index, label: &str, pct, used| FleetGpu {
            key: label.into(),
            index: DeviceIdx(index),
            label: label.into(),
            utilization_pct: Some(pct),
            memory_kind: MemoryKind::Dedicated,
            vram_used_bytes: Some(used),
            vram_total_bytes: Some(8 << 30),
        };
        f.devices = Arc::from([
            device(0, "Alpha", 95., 1 << 30),
            device(1, "Beta", 10., 6 << 30),
        ]);
        f.units = Some(Arc::new(FleetUnits {
            workload_units: FleetDemand::default().workload_units,
            sample_ns: f.sample_ns,
            total_matches: Some(1),
            active: Arc::from([FleetUnit {
                name: "job-1.service".into(),
                slice: "builds.slice".into(),
                active_since_ns: 0,
                cpu_time_ns: None,
            }]),
        }));
    };
    rig.remotes["pair"].publish_with(|s| publish(s, 42.));
    rig.remotes["cpu"].publish_with(|s| {
        fleet_cpu(s, 0.);
        let f = Arc::make_mut(s.fleet.as_mut().unwrap());
        f.inventory_complete = true;
        f.installed_count = Some(0);
    });
    rig.draw();
    let labels = |rig: &Rig| {
        rig.vcx
            .read_entity(&rig.main, |m, cx| m.fleet_page.read(cx).row_labels(cx))
    };
    let counts = |rig: &Rig| {
        rig.vcx
            .read_entity(&rig.main, |m, cx| m.fleet_page.read(cx).drawn_rows(cx))
    };
    let rows = labels(&rig);
    let tabs = rig.tab_views();
    assert_eq!(tabs[3].glyph, Some("≠"));
    assert!(tabs[3].bars.is_empty());
    assert_eq!(tabs[4].bars, [Some(42), Some(25), Some(95), Some(75)]);
    let tip = tabs[4].tooltip.as_ref().unwrap();
    assert!(tip.contains("GPU Alpha 95%") && tip.contains("VRAM Beta 75%"));
    assert_eq!(tabs[5].bars, [Some(0), None]);
    assert_eq!(rows.len(), 6);
    for (i, expected) in [
        (1, "offline 0 s · timeout"),
        (2, "update engine"),
        (2, "CPU 23%"),
        (2, "RAM unknown"),
        (3, "engine 1.6.8, needs 1.7 (protocol 4, needs 5)"),
        (4, "RAM 25% · 4.0 GiB used · 9.0 GiB available"),
        (4, "GPU 95% +1 · 0 Alpha"),
        (
            4,
            "VRAM 1 Beta · 75% · 6.0 GiB used / 8.0 GiB total · 2.0 GiB free",
        ),
        (4, "Workload 1 · job-1.service"),
        (5, "CPU 0%"),
        (5, "GPU –"),
        (5, "VRAM –"),
        (5, "Workload unknown"),
    ] {
        assert!(
            rows[i].contains(expected),
            "{expected} missing from {}",
            rows[i]
        );
    }
    assert!(!rows[3].contains("CPU"));
    let tree: serde_json::Value = rig.vcx.update(|window, cx| {
        window.activate_test_accessibility();
        window.draw(cx).clear(cx);
        serde_json::from_str(
            &window
                .debug_a11y_tree_json()
                .expect("active AccessKit tree"),
        )
        .unwrap()
    });
    let nodes = tree["nodes"].as_object().unwrap();
    assert!(
        nodes
            .values()
            .any(|node| node["aria"]["role"] == "Tab" && node["aria"]["label"] == tip.as_ref()),
        "accessible tab with both GPU labels"
    );
    let pair = nodes
        .values()
        .find(|node| node["aria"]["role"] == "Row" && node["aria"]["label"] == rows[4].as_ref())
        .expect("accessible host row");
    let meters: Vec<_> = pair["children"]
        .as_array()
        .unwrap()
        .iter()
        .map(|id| &nodes[id.as_str().unwrap()]["aria"])
        .filter(|aria| aria["role"] == "Meter")
        .collect();
    assert_eq!(meters.len(), 4);
    for (meter, (label, value)) in meters.iter().zip([
        ("CPU 42%", 42.),
        ("RAM 25% · 4.0 GiB used · 9.0 GiB available", 25.),
        ("GPU 95% +1 · 0 Alpha", 95.),
        (
            "VRAM 1 Beta · 75% · 6.0 GiB used / 8.0 GiB total · 2.0 GiB free",
            75.,
        ),
    ]) {
        assert_eq!(meter["label"], label);
        assert_eq!(meter["numeric_value"], value);
        assert_eq!(meter["min_numeric_value"], 0.);
        assert_eq!(meter["max_numeric_value"], 100.);
    }
    let mut expected = counts(&rig);
    rig.remotes["pair"].publish_with(|s| publish(s, 43.));
    rig.draw();
    expected[4].0 += 1;
    expected[4].1 = "43%".into();
    assert_eq!(counts(&rig), expected);
    rig.remotes["pair"].publish_with(|s| {
        publish(s, 43.);
        let f = Arc::make_mut(s.fleet.as_mut().unwrap());
        f.inventory_complete = false;
        f.installed_count = Some(4);
    });
    rig.draw();
    assert!(labels(&rig)[4].contains("+3 · +2 not listed"));
    rig.vcx.executor().advance_clock(Duration::from_secs(10));
    rig.draw();
    assert!(labels(&rig)[4].contains("Workload unknown"));
    assert!(labels(&rig)[1].contains("offline 10 s"));
    rig.vcx.executor().advance_clock(Duration::from_secs(170));
    rig.draw();
    assert!(labels(&rig)[1].contains("offline 3 min"));
}

#[gpui_kit::test]
fn fleet_connecting_pulse_survives_frequent_updates(cx: &mut TestAppContext) {
    use gpui_kit::Background;
    use tl_ui_base::theme::current;

    let mut rig = boot(cx, &["home"]);
    rig.press("ctrl-shift-a");
    rig.settle();
    rig.remotes["home"].publish_with(|s| legacy_cpu(s, 42.));
    rig.draw();
    let state = rig.vcx.read_entity(&rig.main, |m, cx| {
        m.fleet_page.read(cx).rows(cx)[1].state.clone()
    });
    let top = rig
        .vcx
        .debug_bounds("FleetPage")
        .expect("fleet page")
        .origin
        .y;
    let painted = |rig: &mut Rig| {
        rig.vcx.update(|window, cx| {
            let theme = current(cx);
            let quads = window.painted_quads();
            let count = |color| {
                quads
                    .iter()
                    .filter(|q| {
                        q.bounds.origin.y.0 >= f32::from(top) * window.scale_factor()
                            && q.background == Background::from(color)
                    })
                    .count()
            };
            (
                count(theme.accent.opacity(0.6)),
                count(theme.status.warning.opacity(0.35)),
            )
        })
    };
    let connected = painted(&mut rig);
    rig.vcx.update(|_, cx| cx.set_reduce_motion(false));
    rig.statuses
        .lock()
        .unwrap()
        .insert("home".into(), HostLinkStatus::Connecting);
    rig.remotes["home"].publish_with(|s| legacy_cpu(s, 77.));
    rig.draw();
    let reconnecting = painted(&mut rig);
    assert_eq!(
        reconnecting.0,
        connected.0 + 1,
        "the retained meter dims to 60%"
    );
    for tick in 1..=10 {
        rig.vcx.executor().advance_clock(Duration::from_millis(100));
        rig.remotes["home"].publish_with(|s| legacy_cpu(s, 77.));
        // Identical retained readings normally suppress the notification.
        rig.vcx
            .update(|_, cx| state.update(cx, |_, cx| cx.notify()));
        rig.draw();
        rig.vcx.read_entity(&rig.main, |m, cx| {
            let page = m.fleet_page.read(cx);
            assert_eq!(page.drawn_rows(cx)[1].1.as_ref(), "42%");
        });
        let count = painted(&mut rig).1;
        if (5..10).contains(&tick) {
            assert!(count > reconnecting.1, "pulse at tick {tick}");
        } else {
            assert_eq!(count, reconnecting.1, "pulse at tick {tick}");
        }
    }
}

#[gpui_kit::test]
fn restricted_gpu_fleet_cell_has_no_percentage(cx: &mut TestAppContext) {
    use tl_model::fleet::{FleetGpu, MemoryKind};
    let mut rig = boot(cx, &["home"]);
    rig.press("ctrl-shift-a");
    rig.settle();
    reconnect_fleet(&rig.remotes["home"]);
    rig.draw();
    rig.remotes["home"].publish_with(|s| {
        fleet_cpu(s, 42.);
        let f = Arc::make_mut(s.fleet.as_mut().unwrap());
        f.inventory_complete = true;
        f.installed_count = Some(1);
        f.devices = Arc::from([FleetGpu {
            key: tl_model::devices::restricted_gpu_key("0000:01:00.0"),
            label: "NVIDIA GeForce RTX 4060".into(),
            index: tl_model::ids::DeviceIdx(0),
            memory_kind: MemoryKind::Unknown,
            utilization_pct: None,
            vram_used_bytes: None,
            vram_total_bytes: None,
        }]);
    });
    rig.draw();
    let rows = rig
        .vcx
        .read_entity(&rig.main, |m, cx| m.fleet_page.read(cx).row_labels(cx));
    assert!(
        rows[1].contains("GPU NVIDIA GeForce RTX 4060 · no permission to read usage, VRAM unknown"),
        "{rows:?}"
    );
}

#[gpui_kit::test]
fn shared_gpu_tab_keeps_unknown_load(cx: &mut TestAppContext) {
    use tl_model::fleet::{FleetGpu, MemoryKind};
    let mut rig = boot(cx, &["home"]);
    reconnect_fleet(&rig.remotes["home"]);
    rig.draw();
    rig.remotes["home"].publish_with(|s| {
        fleet_cpu(s, 42.);
        let f = Arc::make_mut(s.fleet.as_mut().unwrap());
        f.inventory_complete = true;
        f.installed_count = Some(1);
        f.devices = Arc::from([FleetGpu {
            key: "shared".into(),
            label: "Integrated".into(),
            index: tl_model::ids::DeviceIdx(0),
            memory_kind: MemoryKind::Shared,
            utilization_pct: None,
            vram_used_bytes: None,
            vram_total_bytes: None,
        }]);
    });
    rig.draw();
    assert_eq!(rig.tab_views()[1].bars, [Some(42), None, None]);
    assert!(
        rig.tab_views()[1]
            .tooltip
            .as_ref()
            .unwrap()
            .contains("GPU Integrated unknown")
    );
}

#[gpui_kit::test]
fn host_overflow_keeps_all_and_the_selected_host(cx: &mut TestAppContext) {
    let mut rig = boot(
        cx,
        &[
            "long-host-name-number-one",
            "long-host-name-number-two",
            "long-host-name-number-three",
            "long-host-name-number-four",
            "long-host-name-number-five",
            "long-host-name-number-six",
            "long-host-name-number-seven",
        ],
    );
    rig.vcx.simulate_resize(gpui_kit::size(px(1280.), px(800.)));
    assert_eq!(
        rig.vcx.update(|window, _| window.viewport_size().width),
        px(1280.)
    );
    rig.vcx.update(|_, cx| {
        TlSettings::update(cx, |d| {
            d.settings.local.name = "long-local-host-name".into()
        })
    });
    rig.settle();
    rig.press("ctrl-8");
    rig.settle();
    let tabs = rig.tab_views();
    assert!(tabs.len() < 8);
    let last = tabs.last().unwrap();
    assert!(last.selected);
    assert_eq!(last.label.as_ref(), "long-host-name-number-seven");
    let all = rig.vcx.debug_bounds("HostTabAll").unwrap();
    let more = rig.vcx.debug_bounds("HostTabOverflow").unwrap();
    let active = rig.vcx.debug_bounds("HostTab7").unwrap();
    let spacer = rig
        .vcx
        .debug_bounds("TitleBarDrag")
        .or_else(|| rig.vcx.debug_bounds("TitleBarSpacer"))
        .unwrap();
    let pin = rig.vcx.debug_bounds("TitleBarPin").unwrap();
    let strip = rig.vcx.debug_bounds("HostTabs").unwrap();
    assert!(spacer.right() <= strip.left() && strip.right() <= pin.left());
    for control in [all, active, more] {
        assert!(control.size.width > px(0.) && control.size.height > px(0.));
        assert!(control.left() >= strip.left() && control.right() <= strip.right());
        assert!(control.top() >= strip.top() && control.bottom() <= strip.bottom());
    }
    assert!(all.right() <= active.left() && active.right() <= more.left());
    rig.vcx.simulate_click(all.center(), Modifiers::none());
    rig.settle();
    rig.assert_all(8);
    let first = rig.vcx.debug_bounds("HostTab0").unwrap();
    rig.vcx.simulate_click(first.center(), Modifiers::none());
    rig.settle();
    assert_eq!(rig.shown(), 0);
    assert!(rig.tab_views()[0].selected);
}

#[gpui_kit::test]
fn capacity_table_without_workloads_polls_and_shows_failures(cx: &mut TestAppContext) {
    use std::{fs, time::Instant};
    use tl_ui_settings::fleet::WorkloadSource;

    let mut rig = boot(cx, &["home"]);
    rig.select_tab(Tab::Information);
    let information = rig
        .page::<tl_ui::pages::information::InformationPage>(Tab::Information)
        .unwrap();
    cx.executor().allow_parking();
    let dir = tempfile::tempdir().unwrap();
    let calls = dir.path().join("calls");
    let fixture = dir.path().join("snapshot");
    fs::write(
        &fixture,
        include_str!("../../../tl-queue/tests/fixtures/jobd-snapshot-fixture.json"),
    )
    .unwrap();
    let command = vec![
        "/usr/bin/python3".into(),
        "-c".into(),
        r#"import json, pathlib, sys, time
directory = pathlib.Path(sys.argv[1])
with (directory / 'calls').open('a') as calls:
    calls.write('poll\n')
if (directory / 'down').exists():
    print('{"schema_version":1,"jobd_up":false,"error":"down"}')
    sys.exit(3)
snapshot = json.loads((directory / 'snapshot').read_text())
snapshot['observed_at'] = int(time.time())
print(json.dumps(snapshot))"#
            .into(),
        dir.path().display().to_string(),
    ];
    rig.vcx.update(|_, cx| {
        TlSettings::update(cx, |data| {
            data.settings.fleet.workload_sources.push(WorkloadSource {
                id: "office".into(),
                command,
                refresh_seconds: 1,
                timeout_seconds: 2,
            });
        })
    });
    rig.draw();
    assert!(!calls.exists());

    rig.press("ctrl-shift-a");
    rig.assert_all(2);
    reconnect_fleet(&rig.local);
    reconnect_fleet(&rig.remotes["home"]);
    rig.settle();
    let wait = |rig: &mut Rig, fresh: bool| {
        let until = Instant::now() + Duration::from_secs(8);
        loop {
            rig.vcx.run_until_parked();
            if rig.vcx.read_entity(&rig.main, |main, cx| {
                let page = main.fleet_page.read(cx);
                let state = page.queues.read(cx);
                // The wall clock can expire the snapshot before the failed poll
                // wakes the UI. Wait for the failure message as well.
                (fresh || !page.queue_messages(cx).is_empty())
                    && state.queues().any(|(_, q)| {
                        q.last_good().is_some() && q.fresh(Instant::now()).is_some() == fresh
                    })
            }) {
                break;
            }
            assert!(Instant::now() < until, "queue did not change availability");
            std::thread::sleep(Duration::from_millis(10));
        }
        rig.draw();
        rig.vcx.read_entity(&rig.main, |main, cx| {
            main.fleet_page.read(cx).queue_messages(cx).to_vec()
        })
    };
    let count = || fs::read_to_string(&calls).unwrap().lines().count();
    assert_eq!(wait(&mut rig, true).len(), 1);
    // Drive the same subscription as the frame timeout. The demand test above
    // covers timeout detection without the provider's wall-clock callbacks.
    let visibility = |rig: &mut Rig, hidden| {
        rig.vcx.update(|_, cx| {
            let main = rig.main.read(cx);
            let hub = main.host().hub().unwrap().clone();
            let queues = main.fleet_page.read(cx).queues.clone();
            hub.update(cx, |_, cx| {
                cx.emit(tl_ui_base::hub::HiddenChanged { hidden })
            });
            queues
        })
    };
    let queues = visibility(&mut rig, true);
    rig.vcx.run_until_parked();
    assert!(!rig.vcx.read_entity(&queues, |state, _| state.is_visible()));
    let hidden = count();
    // The provider uses wall time, independent of the GPUI test clock.
    std::thread::sleep(Duration::from_millis(2250));
    assert_eq!(count(), hidden);
    visibility(&mut rig, false);
    assert_eq!(wait(&mut rig, true).len(), 1);
    assert!(rig.vcx.read_entity(&queues, |state, _| state.is_visible()));
    assert!(count() > hidden);
    eprintln!(
        "queue polls before hide {hidden}, hidden 0, after show {}",
        count() - hidden
    );
    rig.vcx.update(|_, cx| {
        TlSettings::update(cx, |data| {
            use tl_ui_settings::fleet::PresetId;
            let presets = &mut data.settings.fleet.presets;
            presets.selected = PresetId::Capacity;
            presets.edit().parts.workloads = false;
            presets.selected = PresetId::Overview;
            presets.edit().parts.table = false;
        });
    });
    pick_fleet_preset(&mut rig, "FleetPreset-fleet-preset-capacity");
    assert!(wait(&mut rig, true).is_empty());
    assert!(rig.vcx.debug_bounds("FleetQueueLine").is_none());
    assert!(rig.vcx.debug_bounds("FleetRows").is_some());
    pick_fleet_preset(&mut rig, "FleetPreset-fleet-preset-overview");
    assert!(rig.vcx.debug_bounds("FleetQueueLine").is_some());
    assert!(rig.vcx.debug_bounds("FleetRows").is_none());
    pick_fleet_preset(&mut rig, "FleetPreset-reset");
    let line = rig.vcx.debug_bounds("FleetQueueLine").unwrap();
    let table = rig.vcx.debug_bounds("FleetRows").unwrap();
    let panel = rig.vcx.debug_bounds("FleetWorkloads").unwrap();
    assert!(line.bottom() <= table.top() && table.bottom() <= panel.top());
    pick_fleet_preset(&mut rig, "FleetPreset-fleet-preset-capacity");
    assert!(rig.vcx.debug_bounds("FleetWorkloads").is_none());
    assert!(rig.vcx.debug_bounds("FleetQueueLine").is_none());
    let diagnostics = rig
        .vcx
        .read_entity(&information, |page, _| page.copy_all_text());
    assert!(!diagnostics.is_empty());
    assert!(!diagnostics.contains("FAKE_CREDENTIAL_FOR_TESTS"));
    assert!(!diagnostics.contains("/home/fixture/private"));
    fs::write(dir.path().join("down"), "").unwrap();
    let messages = wait(&mut rig, false);
    assert_eq!(messages.len(), 1);
    assert!(messages[0].starts_with("office · Queue unavailable · Last updated "));
    assert!(messages[0].ends_with(" s ago"));
    assert!(count() >= 2);
    rig.press("ctrl-1");
    let stopped = count();
    std::thread::sleep(Duration::from_millis(1250));
    assert_eq!(count(), stopped);
}
