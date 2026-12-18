//! Coordinator events, payload schema 1: big endian, length-prefixed, strict.
//!
//! One value has one encoding. Times come from the coordinator's clock, never
//! from a worker, and are left out of [`Event::identity`] so a retried report
//! is recognised as a duplicate.

use continuum_journal::ArtifactId;

use crate::model::{JobSpec, Millis, Name};

/// Payload schema written and read by this crate.
pub const SCHEMA: u16 = 1;
/// Prefix of every coordinator event kind.
pub const KIND_PREFIX: &str = "coordinator.";

/// The fence a worker report carries: attempt and the worker holding it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Fence {
    pub attempt: u8,
    pub worker: Name,
}

/// One coordinator transition, as stored in a job's journal stream.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Event {
    Submitted {
        spec: JobSpec,
        at: Millis,
    },
    Claimed {
        fence: Fence,
        at: Millis,
        expires_at: Millis,
    },
    Started {
        fence: Fence,
        at: Millis,
    },
    Renewed {
        fence: Fence,
        at: Millis,
        expires_at: Millis,
    },
    Succeeded {
        fence: Fence,
        at: Millis,
        evidence: ArtifactId,
    },
    Failed {
        fence: Fence,
        at: Millis,
        reason: Name,
    },
    Expired {
        attempt: u8,
        at: Millis,
    },
    Cancelled {
        by: Name,
        at: Millis,
    },
    Integrated {
        record: Name,
        at: Millis,
    },
}

impl Event {
    pub fn kind(&self) -> &'static str {
        match self {
            Self::Submitted { .. } => "coordinator.submitted",
            Self::Claimed { .. } => "coordinator.claimed",
            Self::Started { .. } => "coordinator.started",
            Self::Renewed { .. } => "coordinator.renewed",
            Self::Succeeded { .. } => "coordinator.succeeded",
            Self::Failed { .. } => "coordinator.failed",
            Self::Expired { .. } => "coordinator.expired",
            Self::Cancelled { .. } => "coordinator.cancelled",
            Self::Integrated { .. } => "coordinator.integrated",
        }
    }

    pub fn at(&self) -> Millis {
        match self {
            Self::Submitted { at, .. }
            | Self::Claimed { at, .. }
            | Self::Started { at, .. }
            | Self::Renewed { at, .. }
            | Self::Succeeded { at, .. }
            | Self::Failed { at, .. }
            | Self::Expired { at, .. }
            | Self::Cancelled { at, .. }
            | Self::Integrated { at, .. } => *at,
        }
    }

    /// Artifacts the journal must hold before this event commits.
    pub fn artifacts(&self) -> Vec<ArtifactId> {
        match self {
            Self::Succeeded { evidence, .. } => vec![*evidence],
            _ => Vec::new(),
        }
    }

    /// The transition's identity without clock readings: two calls with equal
    /// identity on one job are one transition. Renewals keep their times, since
    /// each extends the lease anew.
    pub fn identity(&self) -> Vec<u8> {
        let mut w = Writer(self.kind().as_bytes().to_vec());
        w.0.push(0);
        match self {
            Self::Submitted { spec, .. } => w.spec(spec),
            Self::Claimed { fence, .. } | Self::Started { fence, .. } => w.fence(fence),
            Self::Renewed { .. } => w.0.extend(self.encode()),
            Self::Succeeded {
                fence, evidence, ..
            } => {
                w.fence(fence);
                w.0.extend_from_slice(&evidence.0);
            }
            Self::Failed { fence, reason, .. } => {
                w.fence(fence);
                w.name(reason);
            }
            Self::Expired { attempt, .. } => w.0.push(*attempt),
            Self::Cancelled { .. } | Self::Integrated { .. } => {}
        }
        w.0
    }

    pub fn encode(&self) -> Vec<u8> {
        let mut w = Writer(Vec::new());
        match self {
            Self::Submitted { spec, at } => {
                w.spec(spec);
                w.time(*at);
            }
            Self::Claimed {
                fence,
                at,
                expires_at,
            }
            | Self::Renewed {
                fence,
                at,
                expires_at,
            } => {
                w.fence(fence);
                w.time(*at);
                w.time(*expires_at);
            }
            Self::Started { fence, at } => {
                w.fence(fence);
                w.time(*at);
            }
            Self::Succeeded {
                fence,
                at,
                evidence,
            } => {
                w.fence(fence);
                w.time(*at);
                w.0.extend_from_slice(&evidence.0);
            }
            Self::Failed { fence, at, reason } => {
                w.fence(fence);
                w.time(*at);
                w.name(reason);
            }
            Self::Expired { attempt, at } => {
                w.0.push(*attempt);
                w.time(*at);
            }
            Self::Cancelled { by: name, at } | Self::Integrated { record: name, at } => {
                w.name(name);
                w.time(*at);
            }
        }
        w.0
    }

    /// `None` for a kind this crate does not write; `Some(Err)` for a bad payload.
    pub fn decode(kind: &str, schema: u16, bytes: &[u8]) -> Option<Result<Self, &'static str>> {
        let mut r = Reader(bytes);
        let event = match kind {
            "coordinator.submitted" => r.spec().and_then(|spec| {
                Ok(Self::Submitted {
                    spec,
                    at: r.time()?,
                })
            }),
            "coordinator.claimed" => r.fence().and_then(|fence| {
                Ok(Self::Claimed {
                    fence,
                    at: r.time()?,
                    expires_at: r.time()?,
                })
            }),
            "coordinator.renewed" => r.fence().and_then(|fence| {
                Ok(Self::Renewed {
                    fence,
                    at: r.time()?,
                    expires_at: r.time()?,
                })
            }),
            "coordinator.started" => r.fence().and_then(|fence| {
                Ok(Self::Started {
                    fence,
                    at: r.time()?,
                })
            }),
            "coordinator.succeeded" => r.fence().and_then(|fence| {
                Ok(Self::Succeeded {
                    fence,
                    at: r.time()?,
                    evidence: ArtifactId(r.array()?),
                })
            }),
            "coordinator.failed" => r.fence().and_then(|fence| {
                Ok(Self::Failed {
                    fence,
                    at: r.time()?,
                    reason: r.name()?,
                })
            }),
            "coordinator.expired" => r.byte().and_then(|attempt| {
                Ok(Self::Expired {
                    attempt,
                    at: r.time()?,
                })
            }),
            "coordinator.cancelled" => r
                .name()
                .and_then(|by| Ok(Self::Cancelled { by, at: r.time()? })),
            "coordinator.integrated" => r.name().and_then(|record| {
                Ok(Self::Integrated {
                    record,
                    at: r.time()?,
                })
            }),
            _ => return None,
        };
        Some(match (schema, event) {
            (SCHEMA, Ok(_)) if !r.0.is_empty() => Err("trailing bytes"),
            (SCHEMA, event) => event,
            _ => Err("unknown schema"),
        })
    }
}

struct Writer(Vec<u8>);

impl Writer {
    fn name(&mut self, name: &Name) {
        self.0.push(name.as_str().len() as u8);
        self.0.extend_from_slice(name.as_str().as_bytes());
    }

    fn time(&mut self, at: Millis) {
        self.0.extend_from_slice(&at.0.to_be_bytes());
    }

    fn fence(&mut self, fence: &Fence) {
        self.0.push(fence.attempt);
        self.name(&fence.worker);
    }

    fn spec(&mut self, spec: &JobSpec) {
        self.name(&spec.subject);
        self.name(&spec.work);
        self.0.push(spec.max_attempts);
    }
}

struct Reader<'a>(&'a [u8]);

impl Reader<'_> {
    fn take(&mut self, n: usize) -> Result<&[u8], &'static str> {
        if self.0.len() < n {
            return Err("truncated");
        }
        let (head, rest) = self.0.split_at(n);
        self.0 = rest;
        Ok(head)
    }

    fn byte(&mut self) -> Result<u8, &'static str> {
        Ok(self.take(1)?[0])
    }

    fn array<const N: usize>(&mut self) -> Result<[u8; N], &'static str> {
        let mut out = [0u8; N];
        out.copy_from_slice(self.take(N)?);
        Ok(out)
    }

    fn time(&mut self) -> Result<Millis, &'static str> {
        Ok(Millis(u64::from_be_bytes(self.array()?)))
    }

    fn name(&mut self) -> Result<Name, &'static str> {
        let len = self.byte()? as usize;
        let bytes = self.take(len)?;
        let text = std::str::from_utf8(bytes).map_err(|_| "name not UTF-8")?;
        Name::new(text).ok_or("invalid name")
    }

    fn fence(&mut self) -> Result<Fence, &'static str> {
        Ok(Fence {
            attempt: self.byte()?,
            worker: self.name()?,
        })
    }

    fn spec(&mut self) -> Result<JobSpec, &'static str> {
        Ok(JobSpec {
            subject: self.name()?,
            work: self.name()?,
            max_attempts: self.byte()?,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn name(s: &str) -> Name {
        Name::new(s).expect("name")
    }

    fn all() -> Vec<Event> {
        let fence = Fence {
            attempt: 2,
            worker: name("w1"),
        };
        let spec = JobSpec {
            subject: name("group/a@1"),
            work: name("validate"),
            max_attempts: 3,
        };
        vec![
            Event::Submitted {
                spec,
                at: Millis(1),
            },
            Event::Claimed {
                fence: fence.clone(),
                at: Millis(2),
                expires_at: Millis(9),
            },
            Event::Started {
                fence: fence.clone(),
                at: Millis(3),
            },
            Event::Renewed {
                fence: fence.clone(),
                at: Millis(4),
                expires_at: Millis(12),
            },
            Event::Succeeded {
                fence: fence.clone(),
                at: Millis(5),
                evidence: ArtifactId([7; 32]),
            },
            Event::Failed {
                fence,
                at: Millis(6),
                reason: name("exit-101"),
            },
            Event::Expired {
                attempt: 1,
                at: Millis(7),
            },
            Event::Cancelled {
                by: name("nano"),
                at: Millis(8),
            },
            Event::Integrated {
                record: name("promotion/x"),
                at: Millis(9),
            },
        ]
    }

    #[test]
    fn round_trips_and_is_strict() {
        for event in all() {
            let bytes = event.encode();
            assert_eq!(
                Event::decode(event.kind(), SCHEMA, &bytes),
                Some(Ok(event.clone()))
            );
            let mut longer = bytes.clone();
            longer.push(0);
            assert_eq!(
                Event::decode(event.kind(), SCHEMA, &longer),
                Some(Err("trailing bytes"))
            );
            assert!(matches!(
                Event::decode(event.kind(), SCHEMA, &bytes[..bytes.len() - 1]),
                Some(Err(_))
            ));
            assert_eq!(
                Event::decode(event.kind(), 2, &bytes),
                Some(Err("unknown schema"))
            );
        }
        assert_eq!(Event::decode("other.kind", SCHEMA, &[]), None);
    }

    #[test]
    fn identity_ignores_report_times() {
        let fence = Fence {
            attempt: 1,
            worker: name("w"),
        };
        let a = Event::Succeeded {
            fence: fence.clone(),
            at: Millis(1),
            evidence: ArtifactId([1; 32]),
        };
        let b = Event::Succeeded {
            fence: fence.clone(),
            at: Millis(2),
            evidence: ArtifactId([1; 32]),
        };
        let c = Event::Succeeded {
            fence,
            at: Millis(1),
            evidence: ArtifactId([2; 32]),
        };
        assert_eq!(a.identity(), b.identity());
        assert_ne!(a.identity(), c.identity());
    }
}
