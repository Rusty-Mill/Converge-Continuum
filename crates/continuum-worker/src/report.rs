//! The evidence artifacts a finished job points at.

use continuum_coordinator::{AttemptEnd, JobId, Name};

use crate::record::{Reader, Writer};

const DOMAIN: &[u8] = b"converge.continuum/worker-report\0";
/// Encoding version of [`WorkerReport`].
pub const REPORT_SCHEMA: u8 = 1;

/// What the coordinator's `succeeded` event references: which attempt, by which
/// worker, produced the recorded passing evidence under which validation key.
///
/// The evidence itself (results, log digests, runner, times) is the
/// `validation.evidence` record on stream `validation/<key hex>`; its logs are
/// journal artifacts. This report only binds the job attempt to that key.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WorkerReport {
    pub job: JobId,
    pub attempt: u8,
    pub worker: Name,
    /// SHA-256 [`continuum_validation::ValidationKey`] of the exact inputs.
    pub key: [u8; 32],
}

impl WorkerReport {
    /// Domain tag, schema byte, job id, attempt, u8-length worker, key.
    pub fn encode(&self) -> Vec<u8> {
        let worker = self.worker.as_str().as_bytes();
        let mut out = Vec::with_capacity(DOMAIN.len() + 67 + worker.len());
        out.extend_from_slice(DOMAIN);
        out.push(REPORT_SCHEMA);
        out.extend_from_slice(&self.job.0);
        out.push(self.attempt);
        // `Name` is at most 128 bytes, so its length fits a u8.
        out.push(worker.len() as u8);
        out.extend_from_slice(worker);
        out.extend_from_slice(&self.key);
        out
    }

    /// Strict inverse of [`WorkerReport::encode`]: anything else is `None`.
    pub fn decode(bytes: &[u8]) -> Option<Self> {
        let rest = bytes.strip_prefix(DOMAIN)?;
        let (&schema, rest) = rest.split_first()?;
        if schema != REPORT_SCHEMA {
            return None;
        }
        let (job, rest) = rest.split_first_chunk::<32>()?;
        let (&attempt, rest) = rest.split_first()?;
        let (&len, rest) = rest.split_first()?;
        let (worker, rest) = rest.split_at_checked(usize::from(len))?;
        let key: [u8; 32] = rest.try_into().ok()?;
        let worker = Name::new(std::str::from_utf8(worker).ok()?)?;
        Some(Self {
            job: JobId(*job),
            attempt,
            worker,
            key,
        })
    }
}

const FAILURE_DOMAIN: &[u8] = b"converge.continuum/worker-failure\0";
/// Encoding version of [`FailureReport`].
pub const FAILURE_SCHEMA: u8 = 1;

/// Why a job ended without verifying.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Unfinished {
    /// Every attempt failed or expired.
    Failed,
    /// Cancelled, by the host or because a prerequisite did not verify.
    Cancelled,
    /// Not run after a restart: its task no longer resolves to the same job,
    /// or no worker serves it.
    Withdrawn,
}

/// The evidence of a job submitted through [`crate::PoolPort`] that ended
/// without verifying: how it ended and how each attempt did.
///
/// Check results and logs of attempts that ran to the end are the
/// `validation.evidence` records on the stream `subject` names.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FailureReport {
    pub job: JobId,
    /// The coordinator job's subject: `validation/<validation key hex>`.
    pub subject: Name,
    pub ending: Unfinished,
    pub attempts: Vec<AttemptEnd>,
}

impl FailureReport {
    /// Domain tag, schema byte, job id, subject, ending, attempt count, attempts.
    pub fn encode(&self) -> Vec<u8> {
        let mut w = Writer(FAILURE_DOMAIN.to_vec());
        w.0.push(FAILURE_SCHEMA);
        w.0.extend_from_slice(&self.job.0);
        w.text(self.subject.as_str());
        w.0.push(match self.ending {
            Unfinished::Failed => 0,
            Unfinished::Cancelled => 1,
            Unfinished::Withdrawn => 2,
        });
        // At most `MAX_ATTEMPTS` (16) attempts.
        w.0.push(self.attempts.len() as u8);
        for end in &self.attempts {
            match end {
                AttemptEnd::Failed { reason } => {
                    w.0.push(0);
                    w.text(reason.as_str());
                }
                AttemptEnd::Expired => w.0.push(1),
            }
        }
        w.0
    }

    /// Strict inverse of [`FailureReport::encode`]: anything else is `None`.
    pub fn decode(bytes: &[u8]) -> Option<Self> {
        let mut r = Reader(bytes.strip_prefix(FAILURE_DOMAIN)?);
        if r.u8().ok()? != FAILURE_SCHEMA {
            return None;
        }
        let job = JobId(r.id().ok()?);
        let subject = Name::new(r.text().ok()?)?;
        let ending = match r.u8().ok()? {
            0 => Unfinished::Failed,
            1 => Unfinished::Cancelled,
            2 => Unfinished::Withdrawn,
            _ => return None,
        };
        let count = r.u8().ok()?;
        let attempts = (0..count)
            .map(|_| match r.u8().ok()? {
                0 => Some(AttemptEnd::Failed {
                    reason: Name::new(r.text().ok()?)?,
                }),
                1 => Some(AttemptEnd::Expired),
                _ => None,
            })
            .collect::<Option<_>>()?;
        r.0.is_empty().then_some(Self {
            job,
            subject,
            ending,
            attempts,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn report() -> WorkerReport {
        WorkerReport {
            job: JobId([7; 32]),
            attempt: 3,
            worker: Name::new("local/1").expect("name"),
            key: [9; 32],
        }
    }

    #[test]
    fn failures_round_trip_strictly() {
        let failure = FailureReport {
            job: JobId([7; 32]),
            subject: Name::new("validation/00").expect("name"),
            ending: Unfinished::Failed,
            attempts: vec![
                AttemptEnd::Expired,
                AttemptEnd::Failed {
                    reason: Name::new("checks-failed").expect("name"),
                },
            ],
        };
        let bytes = failure.encode();
        assert_eq!(FailureReport::decode(&bytes), Some(failure));
        for len in 0..bytes.len() {
            assert_eq!(FailureReport::decode(&bytes[..len]), None, "cut at {len}");
        }
        let long = [bytes.as_slice(), &[0]].concat();
        assert_eq!(FailureReport::decode(&long), None, "trailing byte");
        assert_eq!(FailureReport::decode(&report().encode()), None);
    }

    #[test]
    fn round_trips() {
        let r = report();
        assert_eq!(WorkerReport::decode(&r.encode()), Some(r));
    }

    #[test]
    fn decoding_is_strict() {
        let bytes = report().encode();
        let mut long = bytes.clone();
        long.push(0);
        assert_eq!(WorkerReport::decode(&long), None, "trailing byte");
        assert_eq!(WorkerReport::decode(&bytes[..bytes.len() - 1]), None);
        let mut schema = bytes.clone();
        schema[DOMAIN.len()] = 2;
        assert_eq!(WorkerReport::decode(&schema), None, "unknown schema");
        let mut domain = bytes;
        domain[0] ^= 1;
        assert_eq!(WorkerReport::decode(&domain), None, "other domain");
    }
}
