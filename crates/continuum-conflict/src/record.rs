//! Canonical assessment record; layout in `docs/conflict-classification-v1.md`.

use crate::{
    ASSESSMENT_SCHEMA, AssessError, DETECTOR, DependencyConflict, Finding, Gap, Outcome, Pair,
    Participant, Relation,
};
use continuum_closure::{Incompatibility, Target};
use continuum_deps::{Analyzer, Metadata, Snapshot, Status};
use continuum_kernel::{ChangeId, GitObjectId, HASH_SHA256, MAX_FIELD_BYTES, MAX_ITEMS};

const DOMAIN: &[u8] = b"converge.continuum/assessment\0";

type Out = Result<(), AssessError>;

pub(crate) fn encode(
    target: &Target,
    roots: &[ChangeId],
    outcome: &Outcome,
) -> Result<Vec<u8>, AssessError> {
    let mut out = DOMAIN.to_vec();
    out.extend_from_slice(&ASSESSMENT_SCHEMA.to_be_bytes());
    out.push(HASH_SHA256);
    field(&mut out, target.repository.as_bytes())?;
    object(&mut out, &target.revision);
    list(&mut out, roots, |out, id| {
        change(out, id);
        Ok(())
    })?;
    for text in [DETECTOR.name, DETECTOR.version, DETECTOR.method] {
        field(&mut out, text.as_bytes())?;
    }
    match outcome {
        Outcome::Resolved {
            closure,
            participants,
            pairs,
        } => {
            out.push(1);
            out.extend_from_slice(closure.digest());
            list(&mut out, participants, participant)?;
            list(&mut out, pairs, pair)?;
        }
        Outcome::Unresolved(conflict) => {
            out.push(2);
            dependency(&mut out, conflict)?;
        }
    }
    Ok(out)
}

fn participant(out: &mut Vec<u8>, p: &Participant) -> Out {
    change(out, &p.change);
    match &p.evidence {
        None => out.push(0),
        Some((base, result)) => {
            out.push(1);
            snapshot(out, base)?;
            snapshot(out, result)?;
        }
    }
    out.push(match p.gap {
        None => 0,
        Some(Gap::NoEvidence) => 1,
        Some(Gap::UnattributedPaths) => 2,
    });
    Ok(())
}

fn snapshot(out: &mut Vec<u8>, s: &Snapshot) -> Out {
    object(out, &s.revision);
    match &s.metadata {
        Metadata::Observed { analyzer: a, .. } => {
            out.push(1);
            analyzer(out, a)
        }
        Metadata::Absent {
            reason,
            analyzer: a,
        } => {
            out.push(2);
            field(out, reason.as_bytes())?;
            match a {
                None => {
                    out.push(0);
                    Ok(())
                }
                Some(a) => {
                    out.push(1);
                    analyzer(out, a)
                }
            }
        }
    }
}

fn analyzer(out: &mut Vec<u8>, a: &Analyzer) -> Out {
    field(out, a.tool.as_bytes())?;
    field(out, a.version.as_bytes())?;
    list(out, &a.args, |out, arg| field(out, arg.as_bytes()))
}

fn pair(out: &mut Vec<u8>, p: &Pair) -> Out {
    change(out, &p.first);
    change(out, &p.second);
    match &p.relation {
        Relation::Concurrent => out.push(1),
        Relation::Ordered {
            dependency,
            dependent,
        } => {
            out.push(2);
            change(out, dependency);
            change(out, dependent);
        }
    }
    list(out, &p.findings, finding)
}

fn finding(out: &mut Vec<u8>, f: &Finding) -> Out {
    match f {
        Finding::OverlappingPath { path, identical } => {
            out.push(1);
            field(out, path.as_bytes())?;
            out.push(u8::from(*identical));
        }
        Finding::NestedPath { file, nested } => {
            out.push(2);
            field(out, file.as_bytes())?;
            field(out, nested.as_bytes())?;
        }
        Finding::SharedComponent {
            package,
            first,
            second,
        } => {
            out.push(3);
            field(out, package.as_bytes())?;
            out.push(status(*first));
            out.push(status(*second));
        }
    }
    Ok(())
}

fn dependency(out: &mut Vec<u8>, conflict: &DependencyConflict) -> Out {
    match conflict {
        DependencyConflict::UnknownRoot(id) => {
            out.push(1);
            change(out, id);
        }
        DependencyConflict::MissingRequired { change: c, missing } => {
            out.push(2);
            change(out, c);
            change(out, missing);
        }
        DependencyConflict::Incompatible { change: c, reason } => {
            out.push(3);
            change(out, c);
            out.push(match reason {
                Incompatibility::Repository => 1,
                Incompatibility::ObjectFormat => 2,
            });
        }
        DependencyConflict::Cycle(ids) => {
            out.push(4);
            list(out, ids, |out, id| {
                change(out, id);
                Ok(())
            })?;
        }
    }
    Ok(())
}

fn status(s: Status) -> u8 {
    match s {
        Status::Unknown => 1,
        Status::Inferred => 2,
        Status::Observed => 3,
    }
}

fn change(out: &mut Vec<u8>, id: &ChangeId) {
    out.extend_from_slice(&id.schema_version().to_be_bytes());
    out.push(id.hash_algorithm());
    out.extend_from_slice(id.digest());
}

fn object(out: &mut Vec<u8>, id: &GitObjectId) {
    out.push(id.format());
    out.extend_from_slice(id.as_bytes());
}

fn field(out: &mut Vec<u8>, bytes: &[u8]) -> Out {
    if bytes.len() > MAX_FIELD_BYTES {
        return Err(AssessError::LimitExceeded);
    }
    out.extend_from_slice(&length(bytes.len())?);
    out.extend_from_slice(bytes);
    Ok(())
}

fn list<T>(out: &mut Vec<u8>, items: &[T], mut each: impl FnMut(&mut Vec<u8>, &T) -> Out) -> Out {
    if items.len() > MAX_ITEMS {
        return Err(AssessError::LimitExceeded);
    }
    out.extend_from_slice(&length(items.len())?);
    items.iter().try_for_each(|item| each(out, item))
}

fn length(len: usize) -> Result<[u8; 4], AssessError> {
    u32::try_from(len)
        .map(u32::to_be_bytes)
        .map_err(|_| AssessError::LimitExceeded)
}
