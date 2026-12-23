//! Format the values a parent row displays before deciding whether to redraw it.
use super::*;
use tl_model::fleet::{MemoryKind, RuleSource};
use tl_ui_base::fleet::{FleetDisplay, Tone};
use tl_ui_base::hosts_api::HostLinkStatus;
use tl_ui_base::i18n::tr_args;

#[derive(PartialEq)]
pub(super) struct Cell {
    pub text: SharedString,
    pub detail: SharedString,
    pub percent: Option<u8>,
}

impl Cell {
    fn new(text: impl Into<SharedString>, percent: Option<u8>) -> Self {
        let text = text.into();
        Self {
            detail: text.clone(),
            text,
            percent,
        }
    }
}

#[derive(PartialEq)]
pub(super) struct Values {
    pub cells: [Cell; 7],
    pub label: SharedString,
    pub dim: bool,
    pub connecting: bool,
}

fn reason_key(source: RuleSource) -> &'static str {
    use RuleSource::*;
    match source {
        Cpu => "shell-fleet-cpu",
        Gpu => "shell-fleet-gpu",
        Net => "fleet-network",
        Disk => "fleet-disk",
        MemPressure => "fleet-pressure",
        MemStall => "fleet-stall",
        SwapIn => "fleet-swap",
        CpuTemp => "fleet-cpu-temp",
        GpuTemp => "fleet-gpu-temp",
        CpuThrottle => "fleet-cpu-throttle",
        GpuThrottle => "fleet-gpu-throttle",
    }
}

fn missing_coverage(d: &FleetDisplay) -> bool {
    use RuleSource::*;
    let covered = |source, key: Option<&str>| {
        d.coverage
            .iter()
            .any(|(s, k)| *s == source && k.as_deref() == key)
    };
    [Cpu, CpuTemp, CpuThrottle, MemPressure, MemStall, SwapIn]
        .iter()
        .any(|s| !covered(*s, None))
        || [Net, Disk]
            .iter()
            .any(|s| !d.coverage.iter().any(|(source, _)| source == s))
        || d.devices.iter().any(|g| {
            [Gpu, GpuTemp, GpuThrottle]
                .iter()
                .any(|s| !covered(*s, Some(&g.device.key)))
        })
}

// First release of each wire format. Compatibility still requires protocol equality.
// Protocol 5 is the 1.7 example in tasklens-n1ppr.10.
fn first_engine_version(protocol: u16) -> Option<&'static str> {
    match protocol {
        1 => Some("1.1"),
        2 => Some("1.5.9"),
        3 => Some("1.6"),
        5 => Some("1.7"),
        _ => None,
    }
}

pub(super) fn primary_text(d: &FleetDisplay, age: u64, cx: &App) -> String {
    let mut text = match &d.failure {
        Some(HostLinkStatus::Incompatible { engine, needs }) => tr_args(
            cx,
            if first_engine_version(*needs).is_some() {
                "fleet-incompatible"
            } else {
                "fleet-incompatible-protocol"
            },
            &[
                ("version", engine.app_version.as_ref().into()),
                ("protocol", engine.proto.into()),
                (
                    "needs",
                    first_engine_version(*needs).unwrap_or_default().into(),
                ),
                ("required", (*needs).into()),
            ],
        )
        .to_string(),
        _ => tr(
            cx,
            match d.tone {
                Tone::Offline => "fleet-offline",
                Tone::Incompatible => "fleet-incompatible-link",
                Tone::Legacy => "fleet-legacy",
                Tone::Working => "fleet-working",
                Tone::Calm => "fleet-calm",
                Tone::Connecting => "fleet-connecting",
                Tone::Memory => "fleet-memory",
                Tone::Hot => "fleet-hot",
            },
        )
        .to_string(),
    };
    if let Some((source, key)) = &d.reason {
        text.push_str(&format!(" · {}", tr(cx, reason_key(*source))));
        if let Some(key) = key
            && let Some(g) = d.devices.iter().find(|g| g.device.key == *key)
        {
            text.push_str(&format!(" {}", g.device.index.0));
        }
    }
    if d.tone != Tone::Connecting {
        let (key, n) = if age < 60 {
            ("fleet-seconds", age)
        } else {
            ("fleet-minutes", age / 60)
        };
        text.push_str(&format!(" {}", tr_args(cx, key, &[("n", n.into())])));
    }
    text
}

fn state_cell(state: &FleetHostState, age: u64, cx: &App) -> Cell {
    let d = state.display();
    let mut text = primary_text(d, age, cx);
    if d.link == HostLinkStatus::Connected && d.tone != Tone::Legacy {
        for (missing, key) in [
            (!d.window_complete, "fleet-partial"),
            (missing_coverage(d), "fleet-uncovered"),
        ] {
            if missing {
                text.push_str(&format!(" · {}", tr(cx, key)));
            }
        }
    }
    if let Some(since) = state.low_since {
        let minutes = cx
            .background_executor()
            .now()
            .saturating_duration_since(since)
            .as_secs()
            / 60;
        text.push_str(&format!(
            " · {}",
            tr_args(cx, "fleet-low-activity", &[("n", minutes.into())])
        ));
    }
    if let Some(HostLinkStatus::Failed(reason)) = &d.failure {
        text.push_str(&format!(" · {reason}"));
    }
    Cell::new(text, None)
}

fn gib(n: u64) -> String {
    format!("{}.{}", n / 10, n % 10)
}

fn devices(d: &FleetDisplay, device: Option<&str>, cx: &App) -> [Cell; 2] {
    if d.complete && d.installed == Some(0) {
        return [Cell::new("–", None), Cell::new("–", None)];
    }
    let unknown = tr(cx, "fleet-unknown");
    let winner = |key: &Option<Arc<str>>| {
        d.devices
            .iter()
            .find(|g| Some(&g.device.key) == key.as_ref())
    };
    let single = d
        .devices
        .iter()
        .find(|g| Some(g.device.key.as_ref()) == device);
    let pick = |key| {
        if device.is_some() {
            single
        } else {
            winner(key)
        }
    };
    let busy = pick(&d.busiest);
    let load = busy.and_then(|g| g.load);
    let mut gpu = load.map_or_else(|| unknown.to_string(), |n| format!("{n}%"));
    for card in d
        .devices
        .iter()
        .filter(|g| device.is_none_or(|k| k == g.device.key.as_ref()))
    {
        if tl_model::devices::gpu_access_error(&card.device.key).is_some() {
            if gpu == unknown.as_ref() {
                gpu.clear();
            } else {
                gpu.push_str(" · ");
            }
            gpu.push_str(&format!(
                "{} · {}",
                card.device.label,
                tr(cx, "perf-gpu-restricted")
            ));
        }
    }
    if device.is_none()
        && let Some(n) = d.installed
        && n > 1
    {
        gpu.push_str(&format!(" +{}", n - 1));
    }
    if single.is_none_or(|g| Some(g) == d.devices.last())
        && !d.complete
        && (d.installed.is_some() || !d.devices.is_empty() || d.tone != Tone::Legacy)
    {
        let missing = d
            .installed
            .unwrap_or_default()
            .saturating_sub(d.devices.len() as u32);
        let note = if missing > 0 {
            tr_args(cx, "fleet-unlisted", &[("n", missing.into())])
        } else {
            tr(cx, "fleet-incomplete")
        };
        gpu.push_str(&format!(" · {note}"));
    }
    if let Some(g) = busy
        && tl_model::devices::gpu_access_error(&g.device.key).is_none()
    {
        gpu.push_str(&format!(" · {} {}", g.device.index.0, g.device.label));
    }
    let vram = if let Some(g) = pick(&d.fullest)
        && let (Some(p), Some([used, total, free])) = (g.vram_pct, g.amounts)
    {
        let label = format!("{} {}", g.device.index.0, g.device.label);
        let mut cell = Cell::new(
            format!("{p}%  {} / {} GiB · {label}", gib(used), gib(total)),
            Some(p),
        );
        cell.detail = tr_args(
            cx,
            "fleet-vram-detail",
            &[
                ("device", label.into()),
                ("pct", p.into()),
                ("used", gib(used).into()),
                ("total", gib(total).into()),
                ("free", gib(free).into()),
            ],
        );
        cell
    } else if single.map_or_else(
        || {
            d.complete
                && !d.devices.is_empty()
                && d.devices
                    .iter()
                    .all(|g| g.device.memory_kind == MemoryKind::Shared)
        },
        |g| g.device.memory_kind == MemoryKind::Shared,
    ) {
        Cell::new(tr(cx, "fleet-shared"), None)
    } else {
        Cell::new(unknown, None)
    };
    [Cell::new(gpu, load), vram]
}

impl Values {
    pub fn new(name: &str, device: Option<&str>, state: &FleetHostState, cx: &App) -> Self {
        let d = state.display();
        let unknown = tr(cx, "fleet-unknown");
        let percent = |p: Option<u8>| p.map_or_else(|| unknown.to_string(), |n| format!("{n}%"));
        let amount =
            |v: Option<u64>| v.map_or_else(|| unknown.to_string(), |n| format!("{} GiB", gib(n)));
        let [gpu, vram] = devices(d, device, cx);
        if let Some(key) = device {
            let mut cells = std::array::from_fn(|_| Cell::new("", None));
            let label = d
                .devices
                .iter()
                .find(|g| g.device.key.as_ref() == key)
                .map(|g| g.device.label.to_string())
                .unwrap_or_default();
            cells[0] = Cell::new(label, None);
            cells[Column::Gpu as usize] = gpu;
            cells[Column::Vram as usize] = vram;
            return Self::from_cells(cells, d, false, cx);
        }
        let age = if state.failure.is_some() || state.legacy_since.is_some() {
            state
                .tone_and_age(cx.background_executor().now())
                .1
                .as_secs()
                / 10
                * 10
        } else {
            d.elapsed_secs
        };
        let ram = tr_args(
            cx,
            "fleet-ram-values",
            &[
                ("load", percent(d.ram_pct).into()),
                ("used", amount(d.used_gib_tenths).into()),
                ("available", amount(d.available_gib_tenths).into()),
            ],
        );
        let units = match &d.units {
            Some((n, Some(first))) => format!("{n} · {first}"),
            Some((n, None)) => n.to_string(),
            None => unknown.to_string(),
        };
        let mut cells = [
            Cell::new(name.to_owned(), None),
            state_cell(state, age, cx),
            Cell::new(percent(d.cpu), d.cpu),
            Cell::new(ram, d.ram_pct),
            gpu,
            vram,
            Cell::new(units, None),
        ];
        if d.tone == Tone::Incompatible {
            for cell in &mut cells[2..] {
                *cell = Cell::new("", None);
            }
        } else if state.sample.is_none() {
            for cell in &mut cells[3..] {
                *cell = Cell::new(unknown.clone(), None);
            }
        }
        Self::from_cells(cells, d, d.tone == Tone::Connecting, cx)
    }

    fn from_cells(mut cells: [Cell; 7], d: &FleetDisplay, connecting: bool, cx: &App) -> Self {
        let mut labels = Vec::new();
        for (col, cell) in Column::ALL.into_iter().map(TableField).zip(&mut cells) {
            if !cell.detail.is_empty() {
                cell.detail = format!("{} {}", tr(cx, col.key()), cell.detail).into();
                labels.push(cell.detail.as_ref());
            }
        }
        Self {
            label: labels.join(", ").into(),
            cells,
            dim: d.link != HostLinkStatus::Connected,
            connecting,
        }
    }
}
