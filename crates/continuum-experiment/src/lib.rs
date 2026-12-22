//! Bounded, offline policy experiments against the deterministic #920
//! scheduler (Mill Board #922). See `docs/policy-experiments-v1.md`.
//!
//! [`protocol`] fixes the arms, paired design and holdout workloads,
//! guardrails and rollback thresholds. [`sim`] drives the real
//! `continuum-scheduler` over a job list in simulated time. [`workloads`]
//! builds the jobs from the #919 matched workloads and the #991/#992 cohort.
//! [`run`] runs every arm on every workload, evaluates each treatment against
//! the baseline on the same workload, and expresses the results as
//! `continuum-bench` series compared with `Frozen::series`.
//!
//! [`predictor`] learns a validation cost from features known before a run, and
//! [`predictor_trial`] tests it with the same guardrails and rollback rule
//! (Mill Board #1932, `docs/cost-predictor-v1.md`).
//!
//! Nothing here touches a live scheduler, the worker pool, authority or any
//! policy in use: a verdict is a report, never a change.
#![forbid(unsafe_code)]

pub mod predictor;
pub mod predictor_trial;
pub mod protocol;
pub mod run;
pub mod sim;
pub mod workloads;
