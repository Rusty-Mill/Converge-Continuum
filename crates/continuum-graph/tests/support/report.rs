//! Shared reporting for the benchmark examples (Mill Board #905): environment
//! metadata, wall time and resident memory as `key=value` lines. An includer
//! also declares `mod workload` at its crate root, since `environment` takes a
//! workload `Shape`.
#![allow(dead_code)]

use crate::workload::Shape;
use std::process::Command;
use std::time::{Duration, Instant};

pub fn environment(scale: &str, shape: Shape, seed: u64) {
    report("scale", scale);
    report("components", shape.components);
    report("files_per_component", shape.files_per_component);
    report("changes", shape.changes);
    report("os", std::env::consts::OS);
    report("arch", std::env::consts::ARCH);
    let cpus = std::thread::available_parallelism().map_or(0, usize::from);
    report("cpus", cpus);
    let profile = if cfg!(debug_assertions) {
        "debug"
    } else {
        "release"
    };
    report("profile", profile);
    report("rustc", command("rustc", &["--version"]));
    // `-dirty` marks a run of uncommitted code. The ambient environment is
    // inherited on purpose: this describes whatever checkout the run is in.
    report(
        "git_head",
        command("git", &["describe", "--always", "--dirty", "--abbrev=7"]),
    );
    report("seed", seed);
}

/// First line of a command's output, or `unknown` when it cannot run.
pub fn command(program: &str, args: &[&str]) -> String {
    Command::new(program)
        .args(args)
        .output()
        .ok()
        .filter(|output| output.status.success())
        .and_then(|output| String::from_utf8(output.stdout).ok())
        .and_then(|text| text.lines().next().map(str::to_owned))
        .unwrap_or_else(|| "unknown".to_owned())
}

/// A memory figure from `/proc/self/status` (Linux only): `VmRSS:` is the
/// current resident set, `VmHWM:` its peak.
pub fn proc_status_kib(field: &str) -> String {
    let Ok(status) = std::fs::read_to_string("/proc/self/status") else {
        return "unavailable".to_owned();
    };
    status
        .lines()
        .find_map(|line| line.strip_prefix(field))
        .and_then(|rest| rest.split_whitespace().next())
        .map_or_else(|| "unavailable".to_owned(), str::to_owned)
}

pub fn timed<T>(work: impl FnOnce() -> T) -> (T, Duration) {
    let start = Instant::now();
    let value = work();
    (value, start.elapsed())
}

pub fn check(ok: bool, what: &str) -> Result<(), String> {
    if ok {
        return Ok(());
    }
    Err(what.to_owned())
}

pub fn report(key: &str, value: impl std::fmt::Display) {
    println!("{key}={value}");
}

pub fn report_time(key: &str, duration: Duration) {
    println!("{key}_ms={:.3}", duration.as_secs_f64() * 1e3);
}

pub fn report_per(key: &str, duration: Duration, count: usize) {
    let micros = duration.as_secs_f64() * 1e6 / count.max(1) as f64;
    println!("{key}_us={micros:.3}");
}
