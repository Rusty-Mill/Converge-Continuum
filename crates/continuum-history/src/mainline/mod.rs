//! What happened to a mainline revision after it was integrated.
//!
//! A landing is one first-parent commit of the captured branch: the integrated
//! revision, whoever landed it. [`capture`] reads the landings, the branch's
//! `push` runs and the reverts named in commit messages into a pinned
//! [`Dataset`]; [`outcomes`] derives the signals, with an explicit [`Gap`]
//! wherever nothing was observed. Commit messages are parsed and dropped. See
//! `docs/mainline-outcomes-v1.md`.

mod capture;
mod dataset;
mod outcome;
mod revert;

pub use capture::{Capture, Request, capture};
pub use dataset::{Dataset, LANDINGS, Landing, MainRun, Manifest, RUNS, SCHEMA};
pub use outcome::{Breakage, Check, Gap, Outcome, Recovery, RevertedBy, outcomes};
pub use revert::{Revert, Target};
