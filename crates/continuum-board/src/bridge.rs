//! Between board cards and coordinator jobs. Pure.
//!
//! A job's subject names the card it works for, by the card's board id, so the
//! link is the board's own identity and nothing is minted for it. Runtime state
//! goes back to the card as comment text; job phases are never mapped onto
//! board columns.

use crate::model::{CardId, CommentKind};
use continuum_coordinator::{Job, JobSpec, Name, Phase};

/// Subject prefix of a job that works for a Mill Board card.
pub const SUBJECT_PREFIX: &str = "mill-board/card/";

/// The spec of a job that does `work` for `card`.
///
/// Fails only if `max_attempts` is out of range.
pub fn job_spec(card: &CardId, work: Name, max_attempts: u8) -> Option<JobSpec> {
    let subject = Name::new(format!("{SUBJECT_PREFIX}{card}"))?;
    let spec = JobSpec {
        subject,
        work,
        max_attempts,
    };
    spec.valid().then_some(spec)
}

/// The card a job works for, if its subject names one.
pub fn card_of(job: &JobSpec) -> Option<CardId> {
    job.subject
        .as_str()
        .strip_prefix(SUBJECT_PREFIX)
        .and_then(CardId::parse)
}

/// The comment that reports a job's settled phase on its card, or `None`
/// while the job is still queued or running (nothing settled to report).
pub fn report(job: &Job) -> Option<(CommentKind, String)> {
    let head = format!("Converge job {} ({})", job.id, job.spec.work);
    let line = match &job.phase {
        Phase::Queued | Phase::Claimed(_) | Phase::Executing(_) => return None,
        Phase::Verified { evidence } => {
            format!("{head} verified, evidence artifact {evidence}. Not an authorization.")
        }
        Phase::Integrated { evidence, record } => {
            format!("{head} integrated by {record}, evidence artifact {evidence}.")
        }
        Phase::Failed => {
            return Some((
                CommentKind::Blocker,
                format!("{head} failed after {} attempts.", job.attempts),
            ));
        }
        Phase::Cancelled => format!("{head} cancelled."),
    };
    Some((CommentKind::Note, line))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn card() -> CardId {
        CardId::parse("e21dbcdb-f13e-4764-97d8-93074f2b1b70").expect("id")
    }

    fn work() -> Name {
        Name::new("validate:workspace-tests").expect("name")
    }

    #[test]
    fn the_subject_round_trips_the_card_id() {
        let spec = job_spec(&card(), work(), 3).expect("spec");
        assert_eq!(card_of(&spec), Some(card()));
        assert_eq!(job_spec(&card(), work(), 0), None);
    }

    #[test]
    fn a_job_for_something_else_names_no_card() {
        let spec = JobSpec {
            subject: Name::new("group/abc@1").expect("name"),
            work: work(),
            max_attempts: 1,
        };
        assert_eq!(card_of(&spec), None);
    }
}
