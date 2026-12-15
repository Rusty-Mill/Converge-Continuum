//! `Intelligence` behind the `continuum_ports::IntelligencePort` contract.
//!
//! The caller's scope is derived from its `AuthContext` (`ReadIntelligence`
//! grants), never supplied by the caller; one page at the hard caps is served.

use continuum_conflict::{Kind, Pair};
use continuum_graph::NodeId;
use continuum_impact::QueryError;
use continuum_kernel::ChangeId;
use continuum_ports::{
    Answer as PortAnswer, Applied, AuthContext, CONTRACT, ConflictClass, ContractVersion,
    EvidenceRef, Finding, IntelPage, IntelQuery, IntelligencePort, Permission, PortError,
    RepositoryId, SourceRevision, Subject,
};

use crate::{
    Budget, IntelError, Intelligence, Item, MAX_DEPTH, MAX_NODES, MAX_PAGE, Request, Scope,
};

fn class(kind: Kind) -> ConflictClass {
    match kind {
        Kind::Independent => ConflictClass::Independent,
        Kind::StructuralDependency => ConflictClass::StructuralDependency,
        Kind::Structural => ConflictClass::Structural,
        Kind::Dependency => ConflictClass::Dependency,
        Kind::SemanticRisk => ConflictClass::SemanticRisk,
        Kind::Unknown => ConflictClass::Unknown,
    }
}

fn conflicts(pair: &Pair, queried: &ChangeId) -> Vec<Finding> {
    let with = match &pair.first == queried {
        true => pair.second.clone(),
        false => pair.first.clone(),
    };
    pair.kinds
        .iter()
        .map(|k| Finding::Conflict {
            with: with.clone(),
            class: class(*k),
        })
        .collect()
}

/// Port findings for one item. Deferred optionals, order steps and edge evidence
/// have no port finding in contract 1.0 and are left out.
fn findings(item: &Item, queried: &ChangeId) -> Vec<Finding> {
    match item {
        Item::Interface(f) => vec![Finding::Interface(f.node.to_string())],
        Item::Dependent(f) => match &f.node {
            NodeId::Change(id) => vec![Finding::Dependent(id.clone())],
            other => vec![Finding::Interface(other.to_string())],
        },
        Item::Upstream(id) => vec![Finding::Upstream(id.clone())],
        Item::Pair(pair) => conflicts(pair, queried),
        _ => vec![],
    }
}

fn port_error(error: IntelError) -> PortError {
    match error {
        IntelError::Query(QueryError::NotAMember(id)) => PortError::NotFound(Subject::Change(id)),
        IntelError::Query(e) => PortError::Invalid(e.to_string()),
        other => PortError::Unavailable {
            applied: Applied::No,
            detail: other.to_string(),
        },
    }
}

impl IntelligencePort for Intelligence<'_> {
    fn contract(&self) -> ContractVersion {
        CONTRACT
    }

    fn query(
        &self,
        auth: &AuthContext,
        repository: &RepositoryId,
        query: &IntelQuery,
    ) -> Result<PortAnswer<IntelPage>, PortError> {
        auth.require(Permission::ReadIntelligence, repository)?;
        let target = self.closure.target();
        if target.repository != repository.as_str() {
            return Err(PortError::Invalid(
                "this snapshot serves another repository".into(),
            ));
        }
        let (request, queried) = match query {
            IntelQuery::Impact(c) => (Request::Impact(c.clone()), c),
            IntelQuery::Dependencies(c) => (Request::Dependencies(c.clone()), c),
            IntelQuery::Conflicts(c) => (Request::Conflicts(Some(c.clone())), c),
        };
        let budget = Budget::new(MAX_DEPTH, MAX_NODES, MAX_PAGE).map_err(port_error)?;
        let answer = Intelligence::query(self, &Scope::granted(auth), request, budget)
            .map_err(port_error)?;
        let mut evidence = vec![EvidenceRef(*answer.closure.digest())];
        evidence.extend(answer.assessment.iter().map(|a| EvidenceRef(*a.digest())));
        let findings: Vec<Finding> = answer
            .items
            .iter()
            .flat_map(|i| findings(i, queried))
            .collect();
        // A pair classified Unknown is something that could not be determined, too.
        let undetermined = findings.iter().any(|f| {
            matches!(
                f,
                Finding::Conflict {
                    class: ConflictClass::Unknown,
                    ..
                }
            )
        });
        let complete =
            !answer.partial && answer.next.is_none() && answer.unknowns.is_empty() && !undetermined;
        Ok(PortAnswer {
            value: IntelPage { findings, complete },
            revision: SourceRevision {
                repository: repository.clone(),
                revision: target.revision.clone(),
            },
            evidence,
            contract: CONTRACT,
        })
    }
}
