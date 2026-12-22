//! Read-only ingestion of historical GitHub PR, merge-queue and Actions
//! evidence into pinned, reproducible datasets.
//!
//! [`capture::capture`] lists a cohort of merged PRs through a [`capture::Fetch`]
//! port, projects each PR's timeline and linked workflow runs onto
//! [`model::Pr`] and [`model::Run`], and pins every raw response's digest in a
//! [`dataset::Manifest`]. [`metrics`] defines each measure with explicit
//! missingness; [`report::render`] aggregates them deterministically.
//! [`mainline`] captures what happened to each revision after it landed (main
//! CI, reverts, recovery) as a separate dataset. Nothing here writes to GitHub.
//! See `docs/history-ingest-v1.md` and `docs/mainline-outcomes-v1.md`.
#![forbid(unsafe_code)]

pub mod capture;
pub mod dataset;
pub mod gh;
pub mod github;
pub mod mainline;
pub mod metrics;
pub mod model;
pub mod raw;
pub mod report;
pub mod time;
