//! The whole of `dry-run` and `land`: what is read, checked, validated and sent,
//! and in which order. Outside this crate [`Runner::live`] is the only way to one.

use crate::land::{Validated, check, failed, land};
use crate::site::{SignError, ours};
use crate::{LandError, Plan, Site};
use continuum_authority::{Clock, SystemClock};
use continuum_git::GitCli;
use continuum_kernel::GitObjectId;
use continuum_merge::{Fetch, GhCli, PullNumber};
use continuum_promotion::Phase;
use continuum_shadow::Inert;
use continuum_shadow::engine::{Engine, Passed, Settings};
use continuum_shadow::intake::Subject;
use continuum_shadow::mirror::Mirror;
use continuum_shadow::record;
use continuum_shadow::sandbox::Isolation;
use std::path::{Path, PathBuf};
use std::time::Duration;

const CHECK_TIMEOUT: Duration = Duration::from_secs(45 * 60);

/// What a rehearsal validates with. A landing takes its toolchain from the
/// [`Site`] and starts with nothing built: a seed that held an old build of the
/// workspace could make checks pass for code they never saw.
#[derive(Clone, Debug)]
pub struct Tools {
    /// The directory holding `cargo` and `rustc`.
    pub toolchain: PathBuf,
    /// A target directory with third-party dependencies already built.
    pub seed: Option<PathBuf>,
}

pub struct Runner<F: Fetch> {
    pub(crate) fetch: F,
    /// Repositories are cloned from `<host>/<owner>/<name>`.
    pub(crate) host: String,
    pub(crate) isolation: Isolation,
    /// Scratch space, the mirror and the validation records.
    pub(crate) work: PathBuf,
}

impl Runner<GhCli> {
    /// GitHub itself, and always the sandbox. Only this account and root may be
    /// able to write `work`, because validation happens there.
    pub fn live(work: &Path) -> Result<Self, SignError> {
        let io = |e| SignError::Io(work.into(), e);
        let mut private = std::fs::DirBuilder::new();
        #[cfg(unix)]
        std::os::unix::fs::DirBuilderExt::mode(&mut private, 0o700);
        private.recursive(true).create(work).map_err(io)?;
        let work = work.canonicalize().map_err(io)?;
        ours(&work)?;
        Ok(Self {
            fetch: GhCli,
            host: "https://github.com".into(),
            isolation: Isolation::Sandbox,
            work,
        })
    }
}

impl<F: Fetch> Runner<F> {
    /// Everything `land` checks but the signature and activation. Writes nothing
    /// on GitHub and opens no journal.
    pub fn dry_run(
        &self,
        plan: &Plan,
        pull: PullNumber,
        head: &GitObjectId,
        tools: &Tools,
    ) -> Result<(), LandError> {
        let mirror = self.mirror(plan)?;
        self.validated(plan, pull, head, &mirror, tools, |_| {
            check(plan, pull, head, &self.fetch)
        })
    }

    /// Merge `pull` at exactly `head` under the signed and activated plan at
    /// `path`. Returns the merge commit once the branch holds it.
    pub fn land(
        &self,
        site: &Site,
        path: &Path,
        pull: PullNumber,
        head: &GitObjectId,
    ) -> Result<GitObjectId, LandError> {
        // Held from here to the end, so nothing else lands meanwhile.
        let mut book = site.signed(path).map_err(failed)?.book()?;
        let plan = book.plan().clone();
        let mirror = self.mirror(&plan)?;
        let mut objects = GitCli::open(mirror.dir()).map_err(failed)?;
        let tools = Tools {
            toolchain: site.toolchain.clone(),
            seed: None,
        };
        // An earlier merge may be unfinished. Find out before the long checks.
        book.settle(&mut objects, &self.fetch)?;
        let trace = self.validated(&plan, pull, head, &mirror, &tools, |passed| {
            let validated = Validated {
                job: passed.job,
                group: passed.group,
                inputs: passed.inputs,
                evidence: &passed.evidence,
                logs: &passed.logs,
            };
            let (objects, book) = (&mut objects, &mut book);
            land(pull, head, &validated, objects, book, &self.fetch)
        })?;
        match (trace.phase, trace.merged) {
            (Phase::Confirmed, Some(merged)) => Ok(merged),
            (phase, _) if phase.is_final() => Err(LandError::Refused(pull)),
            _ => Err(LandError::Unsettled(pull)),
        }
    }

    fn mirror(&self, plan: &Plan) -> Result<Mirror, LandError> {
        let dir = self.work.join("mirror.git");
        let remote = format!("{}/{}", self.host, plan.repository.as_str());
        Mirror::open(&dir, &remote, plan.branch.as_str()).map_err(failed)
    }

    /// Check the pull request, validate its head, and hand what passed to `then`.
    fn validated<T>(
        &self,
        plan: &Plan,
        pull: PullNumber,
        head: &GitObjectId,
        mirror: &Mirror,
        tools: &Tools,
        then: impl FnOnce(&Passed<'_>) -> Result<T, LandError>,
    ) -> Result<T, LandError> {
        check(plan, pull, head, &self.fetch)?;
        let work = &self.work;
        let settings = Settings {
            repository: plan.repository.as_str().to_owned(),
            // Each run has its own: a killed run's leases would block this one.
            work: work.join(format!("run-{}", SystemClock.now().0)),
            home: work.join("home"),
            toolchain: tools.toolchain.clone(),
            seed: tools.seed.clone(),
            isolation: self.isolation,
            // A landing leaves nothing out.
            inert: Inert::default(),
            slots: 1,
            timeout: CHECK_TIMEOUT,
            branch: Some(plan.branch.as_str().to_owned()),
        };
        let subject = Subject {
            pr: pull.0,
            head: continuum_git::hex(head),
            queued_at: None,
            merged_at: None,
            base: None,
            gate: None,
        };
        let mut engine = Engine::new(mirror, settings).map_err(failed)?;
        let recorded = engine.run(vec![subject], |r| {
            record::append(&work.join("records.jsonl"), r)
        });
        recorded.map_err(failed)?;
        let passed = engine.passed(pull.0).map_err(failed)?;
        then(&passed.ok_or(LandError::NotValidated(pull))?)
    }
}
