//! Overview edges, process attribution and chips for the shared status rules.

use std::sync::Arc;

use crate::overview::layout::BoxKind;
use smallvec::SmallVec;
use tl_model::ids::DeviceIdx;
use tl_model::process::{ProcFlags, ProcessRecord};
use tl_model::snapshot::ProcessSnapshot;
#[cfg(test)]
use tl_model::time::TimeNs;
#[cfg(test)]
use tl_status::cpu_hot_c;
pub use tl_status::{
    BUSY_FOR_S, BUSY_PCT, DiskReading, GAP_NS, GpuReading, HOLD_S, HOT_FOR_S, MachineState,
    PRESSURE_PSI_PCT, Reading, Rule, SATURATED_CPU_PCT, SATURATED_FOR_S, SATURATED_PSI_FULL_PCT,
    SWAP_IN_FOR_S, SWAP_IN_PPS, Source, Tone,
};

const NS: u64 = 1_000_000_000;
/// A process sweep older than this is not running: the slowest refresh is 10 s.
const SWEEP_FRESH_NS: u64 = 12 * NS;

/// The Overview box that shows this source's device.
pub fn box_kind(source: Source) -> BoxKind {
    match source {
        Source::Cpu | Source::CpuTemp | Source::CpuThrottle => BoxKind::Cpu,
        Source::MemPressure | Source::MemStall | Source::SwapIn => BoxKind::Memory,
        Source::Gpu(_) | Source::GpuTemp(_) | Source::GpuThrottle(_) => BoxKind::Gpu,
        Source::Disk(_) => BoxKind::Disk,
        Source::Net(_) => BoxKind::Net,
    }
}

/// Why the shown state is what it is.
#[derive(Clone, Debug, PartialEq)]
pub struct Reason {
    pub rule: Rule,
    /// The value at the last step: percent, °C or pages/s. NaN for a throttling flag.
    pub value: f32,
    /// How long the rule has been true, ns.
    pub for_ns: u64,
    /// The top process by the rule's resource, while a process sweep runs.
    pub process: Option<Arc<str>>,
}

/// The box kinds that get a state edge, in [`StatusRules::boxes`] order.
pub const EDGE_BOXES: [BoxKind; 5] = [
    BoxKind::Cpu,
    BoxKind::Memory,
    BoxKind::Gpu,
    BoxKind::Disk,
    BoxKind::Net,
];

#[derive(Debug, Default)]
pub struct StatusRules {
    rules: tl_status::StatusRules,
    boxes: [tl_status::Held; 5],
    reason: Option<Reason>,
}

impl StatusRules {
    pub fn due(&self, t_ns: tl_model::time::TimeNs) -> bool {
        self.rules.due(t_ns)
    }

    /// One evaluation. `processes` names the top process while a sweep runs. Returns whether
    /// the shown state, its reason or a box state changed.
    pub fn step(&mut self, r: &Reading, processes: Option<&ProcessSnapshot>) -> bool {
        let before = (
            self.rules.shown().clone(),
            self.boxes.clone(),
            self.reason.clone(),
        );
        let result = self.rules.step(r);
        if result.first {
            self.boxes = Default::default();
        }
        for (held, kind) in self.boxes.iter_mut().zip(EDGE_BOXES) {
            held.step(&result.active, |s| box_kind(s) == kind, r.t_ns);
        }
        if result.refreshed {
            self.reason = self.rules.shown().reason().map(|reason| {
                let process = processes
                    .filter(|p| {
                        p.header.validity.is_valid()
                            && !p.records.is_empty()
                            && r.t_ns.saturating_sub(p.header.observed_end) <= SWEEP_FRESH_NS
                    })
                    .and_then(|p| top_process(&p.records, reason.rule.source))
                    .map(|r| Arc::clone(&r.meta.name));
                Reason {
                    rule: reason.rule,
                    value: reason.value,
                    for_ns: reason.for_ns,
                    process,
                }
            });
        }
        // The old classifier compared against a fresh Calm state on a new clock.
        if result.first {
            return self.state() != MachineState::Calm;
        }
        before.0 != *self.rules.shown() || before.1 != self.boxes || before.2 != self.reason
    }

    pub fn state(&self) -> MachineState {
        self.rules.shown().state()
    }

    /// `None` while Calm.
    pub fn reason(&self) -> Option<&Reason> {
        self.reason.as_ref()
    }

    /// The state of `kind`'s device, for its edge. `TopProcs` is always Calm.
    pub fn box_state(&self, kind: BoxKind) -> MachineState {
        EDGE_BOXES
            .iter()
            .position(|k| *k == kind)
            .map_or(MachineState::Calm, |i| self.boxes[i].state())
    }
}

/// The live process that uses most of `source`'s resource, `None` when none uses any.
pub fn top_process(records: &[ProcessRecord], source: Source) -> Option<&ProcessRecord> {
    let by: fn(&ProcessRecord) -> f64 = match source {
        Source::Cpu | Source::CpuTemp | Source::CpuThrottle => |r| f64::from(r.cpu_pct),
        Source::Gpu(_) | Source::GpuTemp(_) | Source::GpuThrottle(_) => {
            |r| f64::from(r.gpu_util_pct)
        }
        Source::Disk(_) => |r| f64::from(r.io_read_bps) + f64::from(r.io_write_bps),
        Source::Net(_) => |r| f64::from(r.net_rx_bps) + f64::from(r.net_tx_bps),
        Source::MemPressure | Source::MemStall => |r| r.rss_anon_bytes as f64,
        Source::SwapIn => |r| r.swap_bytes as f64,
    };
    records
        .iter()
        .filter(|r| !r.flags.contains(ProcFlags::EXITED))
        .map(|r| (by(r), r))
        .filter(|(v, _)| v.is_finite() && *v > 0.)
        .fold(None::<(f64, &ProcessRecord)>, |best, cur| match best {
            Some(b) if b.0 >= cur.0 => Some(b),
            _ => Some(cur),
        })
        .map(|(_, r)| r)
}

/// What a chip shows.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum ChipKind {
    Uptime,
    Load,
    CpuTemp,
    GpuTemp(DeviceIdx),
    MemPressure,
    SwapIn,
    /// The hottest disk.
    DiskTemp(DeviceIdx),
}

/// One chip: its value now, its tone and the threshold its tone uses.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Chip {
    pub kind: ChipKind,
    /// Seconds for Uptime, the load average for Load, °C, percent or pages/s.
    pub value: f64,
    pub tone: Tone,
    /// The warning or danger threshold, `None` when the chip has none.
    pub threshold: Option<f32>,
}

/// A temperature chip: red at or above `hot`, neutral without one.
fn temp_chip(kind: ChipKind, t: f32, hot: Option<f32>) -> Chip {
    Chip {
        kind,
        value: f64::from(t),
        tone: if hot.is_some_and(|h| t >= h) {
            Tone::Danger
        } else {
            Tone::Neutral
        },
        threshold: hot,
    }
}

/// The chips in bar order. A chip whose value is not valid is left out.
pub fn chips(r: &Reading, out: &mut SmallVec<[Chip; 8]>) {
    out.clear();
    out.push(Chip {
        kind: ChipKind::Uptime,
        value: (r.t_ns / NS) as f64,
        tone: Tone::Neutral,
        threshold: None,
    });
    if let Some(load) = r.load1 {
        out.push(Chip {
            kind: ChipKind::Load,
            value: f64::from(load),
            tone: Tone::Neutral,
            threshold: None,
        });
    }
    if let Some(t) = r.cpu_temp_c {
        out.push(temp_chip(ChipKind::CpuTemp, t, r.cpu_hot_c));
    }
    for g in &r.gpus {
        if let Some(t) = g.temp_c {
            out.push(temp_chip(ChipKind::GpuTemp(g.idx), t, g.hot_c));
        }
    }
    if let Some(v) = r.psi_some_pct {
        out.push(Chip {
            kind: ChipKind::MemPressure,
            value: f64::from(v),
            tone: if v >= PRESSURE_PSI_PCT {
                Tone::Warning
            } else {
                Tone::Neutral
            },
            threshold: Some(PRESSURE_PSI_PCT),
        });
    }
    if let Some(v) = r.swap_in_pps {
        out.push(Chip {
            kind: ChipKind::SwapIn,
            value: f64::from(v),
            tone: if v > SWAP_IN_PPS {
                Tone::Warning
            } else {
                Tone::Neutral
            },
            threshold: Some(SWAP_IN_PPS),
        });
    }
    let hottest = r.disks.iter().filter_map(|d| Some((d, d.temp_c?))).fold(
        None::<(&DiskReading, f32)>,
        |best, cur| match best {
            Some(b) if b.1 >= cur.1 => Some(b),
            _ => Some(cur),
        },
    );
    if let Some((d, t)) = hottest {
        out.push(temp_chip(ChipKind::DiskTemp(d.idx), t, d.hot_c));
    }
}

#[cfg(test)]
mod legacy;

#[cfg(test)]
mod tests {
    use super::*;
    use tl_model::devices::{DeviceCatalog, DeviceEntry, DeviceIdentity};
    use tl_model::ids::ProcessKey;
    use tl_model::process::{GroupKind, ProcState, ProcessMeta};
    use tl_model::snapshot::ComponentHeader;
    use tl_model::time::BootId;
    use tl_model::validity::FieldValidity;
    use tl_model::validity::Validity;

    const GPU: DeviceIdx = DeviceIdx(2);

    fn calm(t_s: u64) -> Reading {
        Reading {
            t_ns: t_s * NS,
            cpu_pct: Some(10.),
            cpu_temp_c: Some(50.),
            psi_some_pct: Some(0.),
            psi_full_pct: Some(0.),
            swap_in_pps: Some(0.),
            load1: Some(1.),
            logical_cpus: 8,
            gpus: SmallVec::from_slice(&[GpuReading {
                idx: GPU,
                util_pct: Some(5.),
                temp_c: Some(40.),
                hot_c: Some(90.),
                throttling: false,
            }]),
            ..Reading::default()
        }
    }

    /// Steps `rules` once per second from `from` to `to` (inclusive) with `f` applied to a calm
    /// reading.
    fn run(rules: &mut StatusRules, from: u64, to: u64, f: impl Fn(&mut Reading)) {
        for t in from..=to {
            let mut r = calm(t);
            f(&mut r);
            rules.step(&r, None);
        }
    }

    #[test]
    fn status_bar_state_rules() {
        // Busy: CPU above 80% for 30 s, not before.
        let mut rules = StatusRules::default();
        run(&mut rules, 0, 29, |r| r.cpu_pct = Some(88.));
        assert_eq!(rules.state(), MachineState::Calm, "29 s is not enough");
        run(&mut rules, 30, 30, |r| r.cpu_pct = Some(88.));
        assert_eq!(rules.state(), MachineState::Busy);
        let reason = rules.reason().expect("reason");
        assert_eq!(reason.rule.source, Source::Cpu);
        assert_eq!(reason.for_ns, 30 * NS);
        assert_eq!(rules.box_state(BoxKind::Cpu), MachineState::Busy);
        assert_eq!(rules.box_state(BoxKind::Memory), MachineState::Calm);

        // The 10 s hold: CPU drops at 31 s, the state stays Busy until 40 s.
        run(&mut rules, 31, 39, |_| {});
        assert_eq!(rules.state(), MachineState::Busy, "held");
        run(&mut rules, 40, 40, |_| {});
        assert_eq!(rules.state(), MachineState::Calm, "dropped after 10 s");

        // Saturated: CPU above 95% for 60 s; Busy comes first at 30 s.
        let mut rules = StatusRules::default();
        run(&mut rules, 0, 59, |r| r.cpu_pct = Some(98.));
        assert_eq!(rules.state(), MachineState::Busy);
        run(&mut rules, 60, 60, |r| r.cpu_pct = Some(98.));
        assert_eq!(rules.state(), MachineState::Saturated);

        // Saturated at once from memory PSI full, which outranks Pressure from PSI some.
        let mut rules = StatusRules::default();
        run(&mut rules, 0, 0, |r| {
            r.psi_full_pct = Some(2.);
            r.psi_some_pct = Some(9.);
        });
        assert_eq!(rules.state(), MachineState::Saturated);
        assert_eq!(
            rules.reason().expect("reason").rule.source,
            Source::MemStall
        );
        assert_eq!(rules.box_state(BoxKind::Memory), MachineState::Saturated);

        // Pressure: PSI some at or above 5% at once; swap-in above 500 pages/s for 10 s.
        let mut rules = StatusRules::default();
        run(&mut rules, 0, 0, |r| r.psi_some_pct = Some(5.));
        assert_eq!(rules.state(), MachineState::Pressure);
        let mut rules = StatusRules::default();
        run(&mut rules, 0, 9, |r| r.swap_in_pps = Some(800.));
        assert_eq!(rules.state(), MachineState::Calm);
        run(&mut rules, 10, 10, |r| r.swap_in_pps = Some(800.));
        assert_eq!(rules.state(), MachineState::Pressure);
        assert_eq!(rules.reason().expect("reason").rule.source, Source::SwapIn);

        // Hot: a GPU at its threshold for 30 s (the 30 s hot window); throttling at once.
        let mut rules = StatusRules::default();
        let hot = |r: &mut Reading| r.gpus[0].temp_c = Some(91.);
        run(&mut rules, 0, 29, hot);
        assert_eq!(rules.state(), MachineState::Calm, "hot window not passed");
        run(&mut rules, 30, 30, hot);
        assert_eq!(rules.state(), MachineState::Hot);
        assert_eq!(rules.box_state(BoxKind::Gpu), MachineState::Hot);
        let mut rules = StatusRules::default();
        run(&mut rules, 0, 0, |r| r.cpu_throttling = true);
        assert_eq!(rules.state(), MachineState::Hot);
        assert!(rules.reason().expect("reason").value.is_nan());

        // A dip resets a window: 20 s busy, 1 s idle, then 29 s busy is not Busy.
        let mut rules = StatusRules::default();
        run(&mut rules, 0, 19, |r| r.cpu_pct = Some(90.));
        run(&mut rules, 20, 20, |_| {});
        run(&mut rules, 21, 49, |r| r.cpu_pct = Some(90.));
        assert_eq!(rules.state(), MachineState::Calm);

        // A higher state replaces a lower one at once, inside the hold.
        let mut rules = StatusRules::default();
        run(&mut rules, 0, 0, |r| r.psi_some_pct = Some(6.));
        run(&mut rules, 1, 1, |r| {
            r.psi_some_pct = Some(6.);
            r.cpu_throttling = true;
        });
        assert_eq!(rules.state(), MachineState::Hot);
        assert_eq!(rules.box_state(BoxKind::Disk), MachineState::Calm);
        assert_eq!(rules.box_state(BoxKind::TopProcs), MachineState::Calm);
    }

    #[test]
    fn status_bar_gap_restarts_windows() {
        // CPU busy 0 to 20 s, no samples for 20 s, busy again from 40 s: the unseen time does
        // not count, so Busy comes 30 s after 40 s, not at 40 s.
        let busy = |r: &mut Reading| r.cpu_pct = Some(90.);
        let mut rules = StatusRules::default();
        run(&mut rules, 0, 20, busy);
        run(&mut rules, 40, 69, busy);
        assert_eq!(rules.state(), MachineState::Calm, "gap counted");
        run(&mut rules, 70, 70, busy);
        assert_eq!(rules.state(), MachineState::Busy);
        assert_eq!(rules.reason().expect("reason").for_ns, 30 * NS);

        // The same for the hot window, and for its box edge.
        let hot = |r: &mut Reading| r.gpus[0].temp_c = Some(95.);
        let mut rules = StatusRules::default();
        run(&mut rules, 0, 25, hot);
        run(&mut rules, 60, 60, hot);
        assert_eq!(rules.state(), MachineState::Calm);
        assert_eq!(rules.box_state(BoxKind::Gpu), MachineState::Calm);

        // A step 2 s after the last (a skipped early sample) is not a gap.
        let mut rules = StatusRules::default();
        for t in (0..=30).step_by(2) {
            let mut r = calm(t);
            busy(&mut r);
            rules.step(&r, None);
        }
        assert_eq!(rules.state(), MachineState::Busy);
    }

    #[test]
    fn status_bar_disk_and_net_busy() {
        let mut rules = StatusRules::default();
        let disk = DeviceIdx(3);
        let net = DeviceIdx(5);
        run(&mut rules, 0, 30, |r| {
            r.disks.push(DiskReading {
                idx: disk,
                active_pct: Some(85.),
                temp_c: None,
                hot_c: None,
            });
            r.nets.push((net, 90.));
        });
        assert_eq!(rules.state(), MachineState::Busy);
        // The busier one names the reason.
        assert_eq!(
            rules.reason().expect("reason").rule.source,
            Source::Net(net)
        );
        assert_eq!(rules.box_state(BoxKind::Disk), MachineState::Busy);
        assert_eq!(rules.box_state(BoxKind::Net), MachineState::Busy);
        assert_eq!(rules.box_state(BoxKind::Cpu), MachineState::Calm);
    }

    #[test]
    fn status_bar_hot_needs_threshold() {
        // 97 °C without hot_c: never Hot, and its chip stays neutral.
        let mut rules = StatusRules::default();
        run(&mut rules, 0, 120, |r| {
            r.cpu_temp_c = Some(97.);
            r.cpu_hot_c = None;
        });
        assert_eq!(rules.state(), MachineState::Calm);
        assert_eq!(rules.box_state(BoxKind::Cpu), MachineState::Calm);
        let mut r = calm(0);
        r.cpu_temp_c = Some(97.);
        let mut out = SmallVec::new();
        chips(&r, &mut out);
        let chip = out
            .iter()
            .find(|c| c.kind == ChipKind::CpuTemp)
            .expect("CPU temperature chip");
        assert_eq!(chip.tone, Tone::Neutral);
        assert_eq!(chip.threshold, None);
        // With a threshold the same temperature is red, and Hot after 30 s.
        r.cpu_hot_c = Some(95.);
        chips(&r, &mut out);
        let chip = out.iter().find(|c| c.kind == ChipKind::CpuTemp).unwrap();
        assert_eq!(chip.tone, Tone::Danger);
        let mut rules = StatusRules::default();
        run(&mut rules, 0, 30, |r| {
            r.cpu_temp_c = Some(97.);
            r.cpu_hot_c = Some(95.);
        });
        assert_eq!(rules.state(), MachineState::Hot);
    }

    #[test]
    fn status_bar_chip_tones() {
        let mut r = calm(3_700);
        r.psi_some_pct = Some(5.);
        r.swap_in_pps = Some(600.);
        r.gpus[0].temp_c = Some(92.);
        r.disks.push(DiskReading {
            idx: DeviceIdx(3),
            active_pct: Some(1.),
            temp_c: Some(41.),
            hot_c: None,
        });
        r.disks.push(DiskReading {
            idx: DeviceIdx(4),
            active_pct: Some(1.),
            temp_c: Some(48.),
            hot_c: None,
        });
        let mut out = SmallVec::new();
        chips(&r, &mut out);
        let kinds: Vec<ChipKind> = out.iter().map(|c| c.kind).collect();
        assert_eq!(
            kinds,
            [
                ChipKind::Uptime,
                ChipKind::Load,
                ChipKind::CpuTemp,
                ChipKind::GpuTemp(GPU),
                ChipKind::MemPressure,
                ChipKind::SwapIn,
                ChipKind::DiskTemp(DeviceIdx(4)),
            ]
        );
        let tone = |k| out.iter().find(|c| c.kind == k).unwrap().tone;
        assert_eq!(tone(ChipKind::Uptime), Tone::Neutral);
        assert_eq!(tone(ChipKind::GpuTemp(GPU)), Tone::Danger);
        assert_eq!(tone(ChipKind::MemPressure), Tone::Warning);
        assert_eq!(tone(ChipKind::SwapIn), Tone::Warning);
        assert_eq!(tone(ChipKind::DiskTemp(DeviceIdx(4))), Tone::Neutral);
        assert_eq!(out[0].value, 3_700.);
    }

    fn record(pid: u32, name: &str, cpu: f32, gpu: f32) -> ProcessRecord {
        let name: Arc<str> = Arc::from(name);
        let user: Arc<str> = Arc::from("user");
        ProcessRecord {
            key: ProcessKey {
                start_ticks: u64::from(pid),
                boot_id: BootId(0),
                pid,
            },
            ppid: 1,
            uid: 1000,
            meta: Arc::new(ProcessMeta {
                comm: Arc::clone(&name),
                name: Arc::clone(&name),
                exe: None,
                cmdline: None,
                user,
                cgroup: None,
                app_id: None,
                icon: None,
                description: None,
                desktop_path: None,
                search_lower: name,
            }),
            group: GroupKind::Background.key(),
            state: ProcState::Sleeping,
            flags: ProcFlags::empty(),
            nice: 0,
            threads: 1,
            cpu_pct: cpu,
            rss_anon_bytes: 0,
            rss_bytes: 0,
            pss_bytes: 0,
            uss_bytes: 0,
            swap_bytes: 0,
            io_read_bps: 0.0,
            io_write_bps: 0.0,
            net_rx_bps: 0.0,
            net_tx_bps: 0.0,
            gpu_util_pct: gpu,
            gpu_mem_bytes: 0,
            euid: None,
            net_shared: false,
            cancelled_write_bps: 0.0,
            validity: FieldValidity::all(Validity::Valid),
        }
    }

    fn sweep(t_ns: TimeNs, records: Vec<ProcessRecord>) -> ProcessSnapshot {
        ProcessSnapshot {
            header: ComponentHeader {
                version: 1,
                observed_start: t_ns,
                observed_end: t_ns,
                validity: Validity::Valid,
            },
            records: Arc::from(records),
            ..ProcessSnapshot::default()
        }
    }

    #[test]
    fn status_bar_reason_names_top_process() {
        let busy_gpu = |r: &mut Reading| r.gpus[0].util_pct = Some(88.);
        let mut rules = StatusRules::default();
        run(&mut rules, 0, 29, busy_gpu);
        let mut r = calm(30);
        busy_gpu(&mut r);
        let mut exited = record(9, "gone", 0., 99.);
        exited.flags = ProcFlags::EXITED;
        let procs = sweep(
            30 * NS,
            vec![
                record(1, "firefox", 40., 3.),
                record(2, "blender", 20., 80.),
                exited,
            ],
        );
        rules.step(&r, Some(&procs));
        let reason = rules.reason().expect("reason");
        assert_eq!(reason.rule.source, Source::Gpu(GPU));
        assert_eq!(
            reason.process.as_deref(),
            Some("blender"),
            "by GPU, not CPU"
        );

        // No sweep running (the last one is 20 s old): no process.
        run(&mut rules, 31, 49, busy_gpu);
        let mut r = calm(50);
        busy_gpu(&mut r);
        rules.step(&r, Some(&procs));
        assert_eq!(rules.reason().expect("reason").process, None);
        // No process data at all.
        let mut r = calm(51);
        busy_gpu(&mut r);
        rules.step(&r, None);
        assert_eq!(rules.reason().expect("reason").process, None);
    }

    #[test]
    fn cpu_hot_c_reads_the_engine_sensor() {
        let sensor = |idx: u16, chip: &str, label: &str, hot: Option<f32>| DeviceEntry {
            idx: DeviceIdx(idx),
            identity: DeviceIdentity::Sensor {
                chip: Arc::from(chip),
                label: Arc::from(label),
            },
            generation: 0,
            display_name: Arc::from(label),
            present: true,
            parent: None,
            persistent_key: Arc::from(""),
            net_kind: None,
            hot_c: hot,
        };
        let catalog = |entries: Vec<DeviceEntry>| DeviceCatalog {
            version: 1,
            entries: Arc::from(entries),
        };
        let c = catalog(vec![
            sensor(10, "nvme", "Composite", Some(85.)),
            sensor(11, "coretemp", "Core 0", Some(80.)),
            sensor(12, "coretemp", "Package id 0", Some(100.)),
        ]);
        assert_eq!(cpu_hot_c(&c), Some(100.));
        // k10temp comes before coretemp; k10temp without the files has no threshold.
        let c = catalog(vec![
            sensor(11, "coretemp", "Package id 0", Some(100.)),
            sensor(13, "k10temp", "Tctl", None),
        ]);
        assert_eq!(cpu_hot_c(&c), None);
        assert_eq!(
            cpu_hot_c(&catalog(vec![sensor(1, "nvme", "x", Some(1.))])),
            None
        );
    }

    #[test]
    fn matches_original_classifier_on_every_step() {
        let mut old = legacy::StatusRules::default();
        let mut new = StatusRules::default();
        let reason = |r: &Reason| (r.rule, r.value.to_bits(), r.for_ns, r.process.clone());
        let mut compare = |r: Reading, procs: Option<&ProcessSnapshot>| {
            let t = r.t_ns;
            assert_eq!(old.due(t), new.due(t), "due at {t}");
            assert_eq!(old.step(&r, procs), new.step(&r, procs), "change at {t}");
            assert_eq!(old.state(), new.state(), "state at {t}");
            assert_eq!(
                old.reason().map(reason),
                new.reason().map(reason),
                "reason at {t}"
            );
            for kind in EDGE_BOXES {
                assert_eq!(old.box_state(kind), new.box_state(kind), "{kind:?} at {t}");
            }
        };
        let procs = sweep(
            30 * NS,
            vec![record(1, "cpu", 95., 1.), record(2, "gpu", 1., 95.)],
        );
        for t in 0..=85 {
            let mut r = calm(t);
            if t <= 65 {
                r.cpu_pct = Some(96.);
                r.gpus[0].util_pct = Some(96.);
                r.gpus[0].temp_c = Some(90.);
                r.cpu_temp_c = Some(90.);
                r.cpu_hot_c = Some(90.);
                r.disks.push(DiskReading {
                    idx: DeviceIdx(3),
                    active_pct: Some(99.),
                    temp_c: None,
                    hot_c: None,
                });
                r.nets.push((DeviceIdx(4), 98.));
                r.swap_in_pps = Some(501.);
            }
            if t == 61 || t == 80 {
                r.psi_full_pct = Some(2.);
            }
            if t == 25 {
                r.psi_some_pct = Some(5.);
            }
            compare(r, (t >= 30).then_some(&procs));
        }
        // Clock reset, equal timestamps, a held throttle with a missing sweep,
        // then gaps on both sides of the reset threshold.
        compare(calm(5), None);
        for t in (5..=36).chain(39..=42).chain(46..=110) {
            let mut r = calm(t);
            r.cpu_throttling = t == 5;
            r.gpus[0].throttling = t == 16;
            r.cpu_pct = Some(if t < 10 { 95. } else { 96. });
            r.gpus[0].util_pct = Some(80.);
            r.swap_in_pps = Some(500.);
            let fresh = sweep(t * NS, vec![record(3, "worker", 55., 44.)]);
            compare(r, (t == 5 || t == 16 || t == 76).then_some(&fresh));
        }
    }
}
