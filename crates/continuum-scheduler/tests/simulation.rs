//! Seeded workloads: reproducible outcomes, fairness, starvation prevention and
//! independent-workstream progress.

mod support;

use continuum_scheduler::{Class, Decision, Policy, Priority};
use support::{Job, id, policy, req, res, simulate, workload};

const SEEDS: [u64; 6] = [1, 7, 42, 920, 2026, 0xdead_beef];

#[test]
fn same_seed_reproduces_every_decision_and_measure() {
    for seed in SEEDS {
        let jobs = workload(seed, 120, 5);
        assert_eq!(
            simulate(policy(), &jobs),
            simulate(policy(), &jobs),
            "seed {seed}"
        );
    }
    let a = simulate(policy(), &workload(1, 120, 5));
    let b = simulate(policy(), &workload(2, 120, 5));
    assert_ne!(a.log, b.log, "different seeds give different workloads");
}

#[test]
fn seeded_workloads_finish_with_reuse_and_bounded_waits() {
    for seed in SEEDS {
        let jobs = workload(seed, 120, 5);
        let out = simulate(policy(), &jobs);
        assert_eq!(out.refused, 0, "seed {seed}");
        let reused = out
            .log
            .iter()
            .filter(|(_, d)| matches!(d, Decision::Reused { .. }))
            .count();
        assert!(reused > 0, "seed {seed}: equivalent evidence reused");
        assert!(
            out.runs < jobs.len() + 20,
            "seed {seed}: duplicates avoided ({})",
            out.runs
        );
        // Aging plus the starvation hold bound every wait by the starvation
        // bound plus the time the held capacity takes to drain.
        assert!(
            out.max_wait < 40_000,
            "seed {seed}: max wait {}",
            out.max_wait
        );
    }
}

#[test]
fn every_independent_workstream_makes_progress() {
    for seed in SEEDS {
        let jobs = workload(seed, 120, 5);
        let out = simulate(policy(), &jobs);
        for ws in 0..5 {
            let name = format!("ws-{ws}");
            if jobs.iter().any(|j| j.request.workstream.as_str() == name) {
                assert!(
                    out.progress.get(&name).copied().unwrap_or(0) > 0,
                    "seed {seed} {name}"
                );
            }
        }
    }
}

/// A stream of small urgent jobs from one workstream and one large,
/// low-priority job that needs the whole budget.
fn starvation_workload() -> Vec<Job> {
    let mut jobs: Vec<Job> = (0..200)
        .map(|n| {
            let mut r = req(n, &format!("urgent-{}", n % 4));
            r.priority = Priority(9);
            Job {
                arrives: u64::from(n) * 250,
                request: r,
                runs_ms: 1_000,
                passes: true,
                aborts_once: false,
            }
        })
        .collect();
    let mut big = req(1_000, "big");
    big.demand = res(4000, 8192, 4);
    jobs.insert(
        8,
        Job {
            arrives: 2_000,
            request: big,
            runs_ms: 1_000,
            passes: true,
            aborts_once: false,
        },
    );
    jobs
}

#[test]
fn starvation_bound_admits_large_low_priority_work() {
    let jobs = starvation_workload();
    let out = simulate(policy(), &jobs);
    let wait = out.waits.get(&id(1_000)).copied();
    assert!(
        wait.is_some_and(|w| w <= policy().starvation_ms + 2_000),
        "big waited {wait:?}"
    );

    // Without the bound (and with aging too slow to matter) it starves until
    // the stream ends.
    let lax = Policy {
        starvation_ms: u64::MAX,
        aging_step_ms: u64::MAX,
        ..policy()
    };
    let out = simulate(lax, &jobs);
    let wait = out.waits.get(&id(1_000)).copied();
    assert!(
        wait.is_some_and(|w| w > 40_000),
        "big waited {wait:?} without the bound"
    );
}

#[test]
fn a_flooding_workstream_does_not_delay_another() {
    let mut jobs: Vec<Job> = (0..60)
        .map(|n| Job {
            arrives: 0,
            request: req(n, "flood"),
            runs_ms: 2_000,
            passes: true,
            aborts_once: false,
        })
        .collect();
    jobs.push(Job {
        arrives: 100,
        request: req(500, "other"),
        runs_ms: 2_000,
        passes: true,
        aborts_once: false,
    });
    let out = simulate(policy(), &jobs);
    let wait = out.waits.get(&id(500)).copied();
    // No preemption: it takes the first slot that frees, ahead of the
    // flood's backlog of 56.
    assert_eq!(wait, Some(1_900));
}

#[test]
fn development_work_progresses_while_validation_is_saturated() {
    let mut jobs: Vec<Job> = (0..40)
        .map(|n| Job {
            arrives: 0,
            request: req(n, &format!("v-{}", n % 4)),
            runs_ms: 5_000,
            passes: true,
            aborts_once: false,
        })
        .collect();
    let mut dev = req(900, "agent");
    dev.class = Class::Development;
    jobs.push(Job {
        arrives: 100,
        request: dev,
        runs_ms: 1_000,
        passes: true,
        aborts_once: false,
    });
    let out = simulate(policy(), &jobs);
    assert_eq!(out.waits.get(&id(900)).copied(), Some(0));
}
