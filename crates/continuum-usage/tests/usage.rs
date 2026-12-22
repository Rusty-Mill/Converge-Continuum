//! Real processes: this test binary re-runs itself as the measured child.

use continuum_usage::{Metered, PeakKind, Unmeasured, Usage};
use std::hint::black_box;
use std::process::{Command, ExitStatus};
use std::time::{Duration, Instant};

const ROLE: &str = "CONTINUUM_USAGE_ROLE";
const MIB: usize = 1 << 20;
const HELD: usize = 192 * MIB;
const BURN: Duration = Duration::from_millis(300);

/// Not a test of its own: the measured child, when [`ROLE`] is set.
#[test]
fn child() {
    match std::env::var(ROLE).as_deref() {
        Ok("work") => work(),
        // The work is done by a grandchild that this process waits for.
        Ok("parent") => assert!(role("work").status().expect("grandchild").success()),
        // Long enough to be in its job, and visible to a coarse CPU clock.
        Ok("fail") => {
            work();
            std::process::exit(3)
        }
        Ok("hang") => std::thread::sleep(Duration::from_secs(60)),
        _ => {}
    }
}

fn work() {
    let held = black_box(vec![1u8; HELD]);
    let started = Instant::now();
    let mut n = 0u64;
    while started.elapsed() < BURN {
        n = black_box(n.wrapping_add(1));
    }
    drop(held);
}

fn role(role: &str) -> Command {
    let mut command = Command::new(std::env::current_exe().expect("test binary"));
    command.args(["--exact", "child"]).env(ROLE, role);
    command
}

fn finish(command: &mut Command) -> (ExitStatus, Usage) {
    let mut child = Metered::spawn(command).expect("spawn");
    loop {
        if let Some(done) = child.try_wait().expect("wait") {
            return done;
        }
        std::thread::sleep(Duration::from_millis(2));
    }
}

fn assert_worked(usage: Usage) {
    let cpu = usage.cpu_us.expect("cpu").get();
    // A loaded host may give the busy loop only part of its time.
    assert!((20_000..60_000_000).contains(&cpu), "{cpu} us");
    let peak = usage.peak_bytes.expect("peak").get();
    assert!(
        peak >= HELD as u64 && peak < 8 * HELD as u64,
        "{peak} bytes"
    );
    let kind = match cfg!(windows) {
        true => PeakKind::JobCommitted,
        false => PeakKind::ProcessResident,
    };
    assert_eq!(usage.peak_kind, Some(kind));
}

#[test]
fn a_child_is_measured() {
    let (status, usage) = finish(&mut role("work"));
    assert!(status.success());
    assert_worked(usage);
}

#[test]
fn a_waited_for_grandchild_is_included() {
    let (status, usage) = finish(&mut role("parent"));
    assert!(status.success());
    assert_worked(usage);
}

#[test]
fn a_failing_child_keeps_its_code_and_is_measured() {
    let (status, usage) = finish(&mut role("fail"));
    assert_eq!(status.code(), Some(3));
    assert_worked(usage);
}

#[test]
fn killing_reaps_once_and_never_reports_a_partial_total() {
    let mut child = Metered::spawn(&mut role("hang")).expect("spawn");
    let killed = child.kill().expect("kill");
    let (status, usage) = child.try_wait().expect("wait").expect("reaped");
    assert!(!status.success());
    assert_eq!(usage, killed);
    assert_eq!(child.kill().expect("a reaped child is left alone"), killed);
    if cfg!(target_os = "linux") {
        assert_eq!(usage.cpu_us, Err(Unmeasured::Killed));
        assert_eq!(usage.peak_bytes, Err(Unmeasured::Killed));
    }
}

/// The kernel starts a child's peak at its parent's. That must not be reported
/// as the child's own.
#[cfg(target_os = "linux")]
#[test]
fn a_child_smaller_than_the_runner_has_no_peak() {
    // Well below HELD: the other tests' children must stay above this process.
    let held = black_box(vec![1u8; 32 * MIB]);
    let (status, usage) = finish(&mut Command::new("true"));
    drop(held);
    assert!(status.success());
    assert_eq!(usage.peak_bytes, Err(Unmeasured::BelowRunner));
    assert!(usage.cpu_us.is_ok(), "{usage:?}");
}
