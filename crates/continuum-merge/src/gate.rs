//! The pure merge gate: is this exact candidate ready to promote for this pull
//! request? No I/O; the caller reads the provider and the remote.

use continuum_authority::Target;
use continuum_kernel::GitObjectId;
use std::collections::BTreeMap;

use crate::model::{
    Approved, CheckRun, CheckState, Hold, Login, Pull, PullState, Review, ReviewState, Rules,
};

/// Everything the gate looks at, read fresh for one decision.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Observation {
    pub pull: Pull,
    /// Check runs reported for the candidate commit.
    pub checks: Vec<CheckRun>,
    pub reviews: Vec<Review>,
    /// What the authoritative remote branch holds now.
    pub branch_head: Option<GitObjectId>,
}

/// Decide whether `target.candidate` may be promoted for `seen.pull`.
///
/// Ready only if the pull request is open, not a draft, targets the branch,
/// its head is exactly the candidate, the branch still holds the expected
/// base, every required check's latest run on the candidate succeeded, nobody's
/// latest review requests changes, and enough reviewers other than the author
/// approved the candidate itself. An approval of an earlier head does not count.
pub fn assess(rules: &Rules, target: &Target, seen: &Observation) -> Result<Approved, Vec<Hold>> {
    let mut holds = pull_holds(target, &seen.pull);
    if seen.branch_head.as_ref() != Some(&target.expected_base) {
        holds.push(Hold::BaseMoved(seen.branch_head.clone()));
    }
    holds.extend(check_holds(rules, &target.candidate, &seen.checks));
    let latest = latest_reviews(&seen.reviews);
    holds.extend(
        latest
            .values()
            .filter(|r| r.state == ReviewState::ChangesRequested)
            .map(|r| Hold::ChangesRequested(r.reviewer.clone())),
    );
    let reviews = independent_approvals(&latest, &seen.pull.author, &target.candidate);
    let need = rules.min_approvals().get();
    if reviews.len() < usize::from(need) {
        holds.push(Hold::Approvals {
            have: reviews.len(),
            need,
        });
    }
    if holds.is_empty() {
        Ok(Approved { reviews })
    } else {
        Err(holds)
    }
}

fn pull_holds(target: &Target, pull: &Pull) -> Vec<Hold> {
    let mut holds = Vec::new();
    if pull.state != PullState::Open {
        holds.push(Hold::NotOpen(pull.state));
    }
    if pull.draft {
        holds.push(Hold::Draft);
    }
    if pull.base_branch != target.branch.as_str() {
        holds.push(Hold::WrongBase(pull.base_branch.clone()));
    }
    if pull.head != target.candidate {
        holds.push(Hold::StaleHead(pull.head.clone()));
    }
    holds
}

fn check_holds(rules: &Rules, candidate: &GitObjectId, runs: &[CheckRun]) -> Vec<Hold> {
    rules
        .required_checks()
        .iter()
        .filter_map(|name| {
            let latest = runs
                .iter()
                .filter(|r| &r.name == name && &r.head == candidate)
                .max_by_key(|r| r.id);
            match latest.map(|r| &r.state) {
                None => Some(Hold::CheckMissing(name.clone())),
                Some(CheckState::Pending) => Some(Hold::CheckPending(name.clone())),
                Some(CheckState::Succeeded) => None,
                Some(CheckState::Concluded(c)) => Some(Hold::CheckFailed {
                    name: name.clone(),
                    conclusion: c.clone(),
                }),
            }
        })
        .collect()
}

/// Each reviewer's latest approving, change-requesting or dismissed review.
/// Comments do not change a reviewer's standing.
fn latest_reviews(reviews: &[Review]) -> BTreeMap<&Login, &Review> {
    let mut latest: BTreeMap<&Login, &Review> = BTreeMap::new();
    let mut ordered: Vec<&Review> = reviews
        .iter()
        .filter(|r| r.state != ReviewState::Commented)
        .collect();
    ordered.sort_by_key(|r| r.id);
    for review in ordered {
        latest.insert(&review.reviewer, review);
    }
    latest
}

fn independent_approvals(
    latest: &BTreeMap<&Login, &Review>,
    author: &Login,
    candidate: &GitObjectId,
) -> Vec<Review> {
    latest
        .values()
        .filter(|r| r.state == ReviewState::Approved)
        .filter(|r| &r.reviewer != author && &r.commit == candidate)
        .map(|r| (*r).clone())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::PullNumber;
    use continuum_authority::Branch;
    use continuum_ports::{GroupDefinition, RepositoryId, TransactionId, Version};
    use std::num::NonZeroU8;

    fn oid(byte: u8) -> GitObjectId {
        GitObjectId::Sha1([byte; 20])
    }

    fn login(name: &str) -> Login {
        Login::new(name).expect("login")
    }

    fn target() -> Target {
        Target {
            repository: RepositoryId::new("repo").expect("repo"),
            branch: Branch::new("main").expect("branch"),
            expected_base: oid(1),
            candidate: oid(2),
            group: GroupDefinition::new(vec![(
                TransactionId::new("T-1").expect("tx"),
                Version::new(1).expect("version"),
            )])
            .expect("group"),
        }
    }

    fn rules() -> Rules {
        Rules::new(["ci".to_owned()].into(), NonZeroU8::MIN).expect("rules")
    }

    fn run(id: u64, head: u8, state: CheckState) -> CheckRun {
        CheckRun {
            id,
            name: "ci".into(),
            head: oid(head),
            state,
        }
    }

    fn review(id: u64, who: &str, commit: u8, state: ReviewState) -> Review {
        Review {
            id,
            reviewer: login(who),
            commit: oid(commit),
            state,
        }
    }

    fn ready() -> Observation {
        Observation {
            pull: Pull {
                number: PullNumber(7),
                state: PullState::Open,
                draft: false,
                author: login("bot"),
                base_branch: "main".into(),
                head: oid(2),
            },
            checks: vec![run(1, 2, CheckState::Succeeded)],
            reviews: vec![review(1, "alice", 2, ReviewState::Approved)],
            branch_head: Some(oid(1)),
        }
    }

    fn holds(seen: &Observation) -> Vec<Hold> {
        assess(&rules(), &target(), seen).expect_err("held")
    }

    #[test]
    fn an_exact_head_with_green_checks_and_an_independent_approval_is_ready() {
        let approved = assess(&rules(), &target(), &ready()).expect("ready");
        assert_eq!(approved.reviews.len(), 1);
    }

    #[test]
    fn rules_need_a_named_check() {
        assert!(Rules::new(Default::default(), NonZeroU8::MIN).is_none());
        assert!(Rules::new([" ".to_owned()].into(), NonZeroU8::MIN).is_none());
    }

    #[test]
    fn a_stale_head_holds_and_its_old_approval_does_not_count() {
        // The pull request moved on: its new head is not the candidate, and the
        // candidate has no check run.
        let mut seen = ready();
        seen.pull.head = oid(3);
        seen.checks = vec![run(1, 3, CheckState::Succeeded)];
        assert_eq!(
            holds(&seen),
            vec![Hold::StaleHead(oid(3)), Hold::CheckMissing("ci".into())]
        );
        // An approval of an earlier head does not count for the candidate.
        let mut seen = ready();
        seen.reviews = vec![review(1, "alice", 9, ReviewState::Approved)];
        assert_eq!(holds(&seen), vec![Hold::Approvals { have: 0, need: 1 }]);
    }

    #[test]
    fn a_moved_or_deleted_base_holds() {
        let mut seen = ready();
        seen.branch_head = Some(oid(5));
        assert_eq!(holds(&seen), vec![Hold::BaseMoved(Some(oid(5)))]);
        seen.branch_head = None;
        assert_eq!(holds(&seen), vec![Hold::BaseMoved(None)]);
    }

    #[test]
    fn the_latest_run_of_each_required_check_decides() {
        let mut seen = ready();
        seen.checks = vec![
            run(1, 2, CheckState::Succeeded),
            run(2, 2, CheckState::Concluded("failure".into())),
        ];
        assert_eq!(
            holds(&seen),
            vec![Hold::CheckFailed {
                name: "ci".into(),
                conclusion: "failure".into()
            }]
        );
        seen.checks.push(run(3, 2, CheckState::Pending));
        assert_eq!(holds(&seen), vec![Hold::CheckPending("ci".into())]);
        seen.checks.push(run(4, 2, CheckState::Succeeded));
        assert!(assess(&rules(), &target(), &seen).is_ok());
        // Neutral and skipped fail closed; runs on other commits never count.
        seen.checks = vec![
            run(1, 9, CheckState::Succeeded),
            run(2, 2, CheckState::Concluded("skipped".into())),
        ];
        assert!(matches!(&holds(&seen)[..], [Hold::CheckFailed { .. }]));
    }

    #[test]
    fn approvals_must_be_independent_current_and_unopposed() {
        let mut seen = ready();
        seen.reviews = vec![review(1, "BOT", 2, ReviewState::Approved)];
        assert_eq!(holds(&seen), vec![Hold::Approvals { have: 0, need: 1 }]);

        seen.reviews = vec![
            review(1, "alice", 2, ReviewState::Approved),
            review(2, "carol", 2, ReviewState::ChangesRequested),
        ];
        assert_eq!(holds(&seen), vec![Hold::ChangesRequested(login("carol"))]);

        // A later approval replaces a change request; a comment does not.
        seen.reviews
            .push(review(3, "carol", 2, ReviewState::Approved));
        seen.reviews
            .push(review(4, "carol", 2, ReviewState::Commented));
        assert_eq!(
            assess(&rules(), &target(), &seen)
                .expect("ready")
                .reviews
                .len(),
            2
        );
        // A dismissed approval no longer counts.
        seen.reviews = vec![
            review(1, "alice", 2, ReviewState::Approved),
            review(2, "alice", 2, ReviewState::Dismissed),
        ];
        assert_eq!(holds(&seen), vec![Hold::Approvals { have: 0, need: 1 }]);
    }

    #[test]
    fn closed_merged_draft_and_wrong_base_hold() {
        let mut seen = ready();
        seen.pull.state = PullState::Merged;
        seen.pull.draft = true;
        seen.pull.base_branch = "release".into();
        assert_eq!(
            holds(&seen),
            vec![
                Hold::NotOpen(PullState::Merged),
                Hold::Draft,
                Hold::WrongBase("release".into())
            ]
        );
    }
}
