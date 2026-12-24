//! The real `tasklens` program on a private desktop, used as a person uses it: started from the
//! command line, driven with the keyboard, and judged by what the window shows and what happens
//! to real processes. No fake engine, fixture or test hook.

#![allow(clippy::unwrap_used)]

mod desktop;

use std::os::unix::process::ExitStatusExt;
use std::time::Duration;

use desktop::{Desktop, Proc, STEP, cell, in_own_namespace, poll, set_meminfo};

/// CPU time of `pid` and of the whole PC so far, in clock ticks.
fn ticks(pid: u32) -> (u64, u64) {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).unwrap();
    // Fields 14 and 15 (utime, stime), counted after the name in brackets.
    let after = stat.rsplit_once(')').unwrap().1;
    let field = |n: usize| -> u64 { after.split_whitespace().nth(n).unwrap().parse().unwrap() };
    let all = std::fs::read_to_string("/proc/stat").unwrap();
    let total = all
        .lines()
        .next()
        .unwrap()
        .split_whitespace()
        .skip(1)
        .take(8)
        .map(|v| v.parse::<u64>().unwrap())
        .sum();
    (field(11) + field(12), total)
}

fn percent(row: &[(String, String)], label: &str) -> f64 {
    let text = cell(row, label);
    text.trim_end_matches('%')
        .trim()
        .parse()
        .unwrap_or_else(|_| panic!("{label} is {text:?} in {row:?}"))
}

/// The row of `pid` once it has a CPU share. That needs two readings; until then the cell is "…".
fn measured_row(desk: &Desktop, pid: u32) -> Vec<(String, String)> {
    let row = poll(STEP, || {
        Some(desk.row_of(pid)).filter(|r| cell(r, "CPU") != "…")
    });
    row.unwrap_or_else(|| panic!("process {pid} never got a CPU share"))
}

/// The MiB in a cell such as "191 MiB" or "1.2 GiB".
fn mib(row: &[(String, String)], label: &str) -> f64 {
    let text = cell(row, label);
    let factor = match text.split_whitespace().last() {
        Some("KiB") => 1.0 / 1024.0,
        Some("MiB") => 1.0,
        Some("GiB") => 1024.0,
        _ => panic!("{label} is {text:?} in {row:?}"),
    };
    let number = text.split_whitespace().next().unwrap();
    number.parse::<f64>().unwrap() * factor
}

/// The anonymous memory of `pid` that the kernel reports, in MiB.
fn rss_anon_mib(pid: u32) -> f64 {
    let status = std::fs::read_to_string(format!("/proc/{pid}/status")).unwrap();
    let line = status.lines().find_map(|l| l.strip_prefix("RssAnon:"));
    let kib = line.unwrap().trim().strip_suffix(" kB").unwrap();
    kib.trim().parse::<f64>().unwrap() / 1024.0
}

/// Flow F2: the Processes tab shows the processes that run, with the CPU share and the memory
/// the kernel gives.
#[test]
fn processes_tab_shows_running_processes_with_cpu_and_memory() {
    in_own_namespace(
        "processes_tab_shows_running_processes_with_cpu_and_memory",
        false,
        || {
            let desk = Desktop::start();
            let busy = desk.named("tlbusy", "yes", &[]);
            let idle = desk.named("tlidle", "sleep", &["600"]);
            // Holds 200 MB of text in a variable.
            let fill = "x=$(head -c 200000000 /dev/zero | tr '\\0' a); sleep 600; echo ${#x}";
            let big = desk.named("tlbig", "bash", &["-c", fill]);
            let _app = desk.program("tasklens", &["--tab", "processes"]);
            desk.focus_window("^tasklens");

            let row = measured_row(&desk, idle.pid());
            assert_eq!(cell(&row, "Name"), "tlidle", "{row:?}");
            assert_eq!(percent(&row, "CPU"), 0.0, "an idle process: {row:?}");

            // One reading can fall on a moment when other work took the CPU, so several count.
            let mut seen = Vec::new();
            let near = poll(STEP, || {
                let before = ticks(busy.pid());
                std::thread::sleep(Duration::from_secs(2));
                let row = measured_row(&desk, busy.pid());
                let after = ticks(busy.pid());
                assert_eq!(cell(&row, "Name"), "tlbusy", "{row:?}");
                let kernel = (after.0 - before.0) as f64 * 100.0 / (after.1 - before.1) as f64;
                let shown = percent(&row, "CPU");
                seen.push((shown, kernel));
                (kernel > 0.5 && (shown - kernel).abs() < kernel * 0.35).then_some(())
            });
            assert!(near.is_some(), "CPU % (shown, from the kernel): {seen:?}");

            let mut seen = Vec::new();
            let near = poll(STEP, || {
                let row = desk.row_of(big.pid());
                assert_eq!(cell(&row, "Name"), "tlbig", "{row:?}");
                let (shown, kernel) = (mib(&row, "Memory"), rss_anon_mib(big.pid()));
                seen.push((shown, kernel));
                (kernel > 150.0 && (shown - kernel).abs() < kernel * 0.06).then_some(())
            });
            assert!(near.is_some(), "MiB (shown, from the kernel): {seen:?}");
        },
    );
}

/// Flow F3: End task ends the selected process and nothing else.
#[test]
fn end_task_ends_the_selected_process_only() {
    in_own_namespace("end_task_ends_the_selected_process_only", false, || {
        let desk = Desktop::start();
        // Three alike, so that ending the one before or after the right one is noticed.
        let mut procs: Vec<Proc> = (0..3)
            .map(|i| desk.named(&format!("tlvictim{i}"), "sleep", &["600"]))
            .collect();
        let mut app = desk.program("tasklens", &["--tab", "processes"]);
        desk.focus_window("^tasklens");

        let row = desk.row_of(procs[1].pid());
        assert_eq!(cell(&row, "Name"), "tlvictim1", "{row:?}");
        desk.key("Delete");

        let status = procs[1].wait(Duration::from_secs(15));
        let status = status.expect("Delete did not end the selected process");
        assert_eq!(status.signal(), Some(15), "ended by {status}");
        std::thread::sleep(Duration::from_secs(2));
        assert!(procs[0].running(), "the process before it ended too");
        assert!(procs[2].running(), "the process after it ended too");
        assert!(app.running(), "tasklens ended");
        // The window goes on working on the ones that are left.
        assert_eq!(cell(&desk.row_of(procs[2].pid()), "Name"), "tlvictim2");
    });
}

/// Flow F5: when memory runs out the watcher opens the rescue window, and a process can be ended
/// from it. Only the memory figure is made up: a real shortage would hit the whole PC.
#[test]
fn rescue_window_opens_when_memory_runs_out_and_ends_a_process() {
    in_own_namespace(
        "rescue_window_opens_when_memory_runs_out_and_ends_a_process",
        true,
        || {
            const TITLE: &str = "^tasklens - Low memory$";
            set_meminfo(50);
            let desk = Desktop::start();
            let mut hog = desk.named("tlhog", "sleep", &["600"]);
            let mut other = desk.named("tlother", "sleep", &["600"]);
            let _watch = desk.program("tasklens-watch", &[]);
            // Longer than the watcher's 5 s between two looks at the memory.
            std::thread::sleep(Duration::from_secs(8));
            assert!(
                desk.windows("tasklens").is_empty(),
                "a window with half the memory free"
            );

            set_meminfo(1);
            desk.focus_window(TITLE);
            desk.type_text("tlhog");
            std::thread::sleep(Duration::from_secs(3));
            // From the filter to the list, its first row, End task.
            desk.key("Tab");
            desk.key("Down");
            desk.key("Delete");
            let status = hog.wait(Duration::from_secs(15));
            assert!(status.is_some(), "the rescue window did not end tlhog");
            assert!(other.running(), "a process that was not chosen ended too");
        },
    );
}
