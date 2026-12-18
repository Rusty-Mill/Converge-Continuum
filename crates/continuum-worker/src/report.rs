//! The evidence artifact a verified job points at.

use continuum_coordinator::{JobId, Name};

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
