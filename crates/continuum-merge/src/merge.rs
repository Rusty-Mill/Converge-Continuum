//! The review and merge path: gate a pull request's exact head on the
//! provider's fresh checks and independent reviews, then promote it through the
//! verified conditional promotion protocol, and link the coordinator job to
//! the operation so the merged commit can be traced back to it.

use continuum_authority::{Authority, Branch, GrantId, Permit, Target};
use continuum_coordinator::JobId;
use continuum_git::ObjectReader;
use continuum_journal::{
    Command, CommandKey, EventKind, ExpectedVersion, Journal, NewEvent, StreamId,
};
use continuum_kernel::GitObjectId;
use continuum_ports::AuthContext;
use continuum_promotion::{Cas, OperationId, Phase, Preparation, Promotions, Remote, RemoteError};
use continuum_validation::{Artifacts, Evidence, Inputs};

use crate::{
    MergeError,
    gate::{Observation, assess},
    hosting::Hosting,
    model::{Approved, PullNumber, Rules},
};

const LINK_KIND: &str = "merge.link";
const SCHEMA: u16 = 1;

/// The journal and the two projections a merge writes through.
pub struct Ledger<'a> {
    pub journal: &'a mut Journal,
    pub authority: &'a mut Authority,
    pub promotions: &'a mut Promotions,
}

/// The two outside systems: the provider (read only) and the Git remote.
pub struct Provider<'a> {
    pub hosting: &'a mut dyn Hosting,
    pub remote: &'a mut dyn Remote,
}

/// One pull request to land: the job that produced it, and everything
/// `Promotions::prepare` needs for its head. `target.candidate` must be the
/// pull request's head.
pub struct Landing<'a, A: Artifacts> {
    pub job: JobId,
    pub pull: PullNumber,
    pub target: Target,
    pub grant: GrantId,
    pub inputs: &'a Inputs,
    pub evidence: Option<&'a Evidence>,
    pub artifacts: &'a A,
}

/// A prepared merge: the promotion operation, its permit, and the approvals
/// the gate counted.
#[derive(Debug)]
pub struct Prepared {
    pub operation: OperationId,
    pub permit: Permit,
    pub approved: Approved,
}

/// From agent job to Git commit: which job's pull request became which
/// operation, and the commit the branch holds if it was confirmed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Trace {
    pub job: JobId,
    pub pull: PullNumber,
    pub operation: OperationId,
    pub head: GitObjectId,
    pub phase: Phase,
    /// The commit the remote branch was confirmed to hold; set only when
    /// `phase` is `Confirmed`.
    pub merged: Option<GitObjectId>,
}

/// The merge path under one set of [`Rules`].
#[derive(Clone, Debug)]
pub struct Merges {
    rules: Rules,
}

impl Merges {
    pub fn new(rules: Rules) -> Self {
        Self { rules }
    }

    /// Read the provider and the remote for one decision. Nothing is written.
    pub fn observe(
        provider: &mut Provider<'_>,
        target: &Target,
        pull: PullNumber,
    ) -> Result<Observation, MergeError> {
        if provider.hosting.repository() != &target.repository
            || provider.remote.repository() != &target.repository
        {
            return Err(MergeError::WrongRepository);
        }
        let pull = provider.hosting.pull(pull)?;
        let checks = provider.hosting.checks(&target.candidate)?;
        let reviews = provider.hosting.reviews(pull.number)?;
        let branch_head = provider
            .remote
            .read(&target.branch)
            .map_err(MergeError::Remote)?;
        Ok(Observation {
            pull,
            checks,
            reviews,
            branch_head,
        })
    }

    /// Gate the pull request, then prepare its head for promotion and link the
    /// job to the operation. A hold or a failed read records nothing; the
    /// authority audits its own decision whenever it is asked.
    pub fn prepare<A: Artifacts>(
        &self,
        ledger: &mut Ledger<'_>,
        auth: &AuthContext,
        provider: &mut Provider<'_>,
        objects: &mut dyn ObjectReader,
        landing: Landing<'_, A>,
    ) -> Result<Prepared, MergeError> {
        let seen = Self::observe(provider, &landing.target, landing.pull)?;
        let approved = assess(&self.rules, &landing.target, &seen).map_err(MergeError::Held)?;
        let head = landing.target.candidate.clone();
        let (operation, permit) = ledger.promotions.prepare(
            ledger.journal,
            ledger.authority,
            auth,
            objects,
            Preparation {
                target: landing.target,
                grant: landing.grant,
                inputs: landing.inputs,
                evidence: landing.evidence,
                artifacts: landing.artifacts,
            },
        )?;
        let link = Link {
            job: landing.job,
            pull: landing.pull,
            head,
        };
        write_link(ledger.journal, &operation, &link)?;
        Ok(Prepared {
            operation,
            permit,
            approved,
        })
    }

    /// Re-run the gate on fresh reads, then promote. A hold sends nothing and
    /// leaves the operation as it was: wait for checks or reviews, or cancel.
    ///
    /// If the remote already holds the candidate the gate is skipped, and the
    /// promotion runs over a [`ConfirmOnly`] remote that can never send: it
    /// confirms if the candidate is still there, and if the branch went back
    /// to the base in between, the update is refused (`Failed`) unsent.
    pub fn promote(
        &self,
        ledger: &mut Ledger<'_>,
        auth: &AuthContext,
        permit: &Permit,
        provider: &mut Provider<'_>,
        operation: &OperationId,
    ) -> Result<Phase, MergeError> {
        let link = read_link(ledger.journal, operation)?.ok_or(MergeError::Unlinked)?;
        let target = &permit.request().target;
        let seen = Self::observe(provider, target, link.pull)?;
        let landed = seen.branch_head.as_ref() == Some(&target.candidate);
        if !landed {
            assess(&self.rules, target, &seen).map_err(MergeError::Held)?;
        }
        let mut confirm_only = ConfirmOnly(&mut *provider.remote);
        let remote: &mut dyn Remote = if landed {
            &mut confirm_only
        } else {
            confirm_only.0
        };
        Ok(ledger.promotions.promote(
            ledger.journal,
            ledger.authority,
            auth,
            permit,
            remote,
            operation,
        )?)
    }

    /// The job, pull request and merged commit behind an operation, if it was
    /// prepared through this path.
    pub fn trace(
        journal: &Journal,
        promotions: &Promotions,
        operation: &OperationId,
    ) -> Result<Option<Trace>, MergeError> {
        let Some(link) = read_link(journal, operation)? else {
            return Ok(None);
        };
        let op = promotions
            .get(operation)
            .ok_or(MergeError::Corrupt("link without operation"))?;
        let merged = (op.phase == Phase::Confirmed).then(|| op.intent.target.candidate.clone());
        Ok(Some(Trace {
            job: link.job,
            pull: link.pull,
            operation: *operation,
            head: link.head,
            phase: op.phase.clone(),
            merged,
        }))
    }
}

/// A remote that reads but never updates: the gate did not run, so nothing
/// may be sent.
struct ConfirmOnly<'a>(&'a mut dyn Remote);

impl Remote for ConfirmOnly<'_> {
    fn repository(&self) -> &continuum_ports::RepositoryId {
        self.0.repository()
    }
    fn read(&mut self, branch: &Branch) -> Result<Option<GitObjectId>, RemoteError> {
        self.0.read(branch)
    }
    fn compare_and_swap(&mut self, _: &Branch, _: &GitObjectId, _: &GitObjectId) -> Cas {
        Cas::NotSent("confirm only: the merge gate did not pass".into())
    }
}

/// The job and pull request an operation was prepared for. Written once, as
/// the only event of stream `merge/<operation id>`.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Link {
    job: JobId,
    pull: PullNumber,
    head: GitObjectId,
}

impl Link {
    fn encode(&self) -> Vec<u8> {
        let head = self.head.as_bytes();
        let mut out = Vec::with_capacity(32 + 8 + 1 + head.len());
        out.extend_from_slice(&self.job.0);
        out.extend_from_slice(&self.pull.0.to_be_bytes());
        out.push(self.head.format());
        out.extend_from_slice(head);
        out
    }

    fn decode(bytes: &[u8]) -> Option<Self> {
        let (job, rest) = bytes.split_first_chunk::<32>()?;
        let (pull, rest) = rest.split_first_chunk::<8>()?;
        let (&format, head) = rest.split_first()?;
        let head = match (format, head.len()) {
            (1, 20) => GitObjectId::Sha1(head.try_into().ok()?),
            (2, 32) => GitObjectId::Sha256(head.try_into().ok()?),
            _ => return None,
        };
        Some(Self {
            job: JobId(*job),
            pull: PullNumber(u64::from_be_bytes(*pull)),
            head,
        })
    }
}

fn stream(operation: &OperationId) -> Result<StreamId, MergeError> {
    StreamId::new(format!("merge/{}", operation.hex())).map_err(|_| MergeError::Corrupt("stream"))
}

/// Append the link once. An identical retry replays; a different job or pull
/// request for the same operation is refused.
fn write_link(
    journal: &mut Journal,
    operation: &OperationId,
    link: &Link,
) -> Result<(), MergeError> {
    if let Some(existing) = read_link(journal, operation)? {
        return if &existing == link {
            Ok(())
        } else {
            Err(MergeError::LinkConflict)
        };
    }
    let command = Command {
        key: CommandKey::new(format!("merge/{}/link", operation.hex()))
            .map_err(|_| MergeError::Corrupt("command key"))?,
        stream: stream(operation)?,
        expected: ExpectedVersion::NoStream,
        events: vec![NewEvent {
            kind: EventKind::new(LINK_KIND).map_err(|_| MergeError::Corrupt("kind"))?,
            schema: SCHEMA,
            artifacts: Vec::new(),
            payload: link.encode(),
        }],
    };
    journal.append(command)?;
    Ok(())
}

fn read_link(journal: &Journal, operation: &OperationId) -> Result<Option<Link>, MergeError> {
    let events = journal.read_stream(&stream(operation)?, 0, 1)?;
    let Some(event) = events.first() else {
        return Ok(None);
    };
    if event.kind.as_str() != LINK_KIND || event.schema != SCHEMA {
        return Err(MergeError::Corrupt("link kind or schema"));
    }
    Link::decode(&event.payload)
        .map(Some)
        .ok_or(MergeError::Corrupt("link payload"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn links_round_trip_and_refuse_bad_bytes() {
        for head in [GitObjectId::Sha1([7; 20]), GitObjectId::Sha256([8; 32])] {
            let link = Link {
                job: JobId([1; 32]),
                pull: PullNumber(42),
                head,
            };
            assert_eq!(Link::decode(&link.encode()), Some(link.clone()));
            let mut bytes = link.encode();
            bytes.push(0);
            assert_eq!(Link::decode(&bytes), None, "trailing byte");
            bytes.truncate(40);
            assert_eq!(Link::decode(&bytes), None, "truncated");
        }
    }
}
