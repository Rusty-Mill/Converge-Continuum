//! Orchestrates a replay of a continuum-history cohort against its mainline.

use crate::engine::{Engine, Published, Trial, Verdict, Without};
use crate::plan::{self, Case};
use crate::record::{ChangeRecord, Gap, Replay, Timing, TrialRecord};
use crate::repo::{Repo, Revision};
use continuum_history::dataset::{Dataset, sha256};
use continuum_kernel::ChangeId;
use serde_json::{Map, Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

/// What to replay.
#[derive(Clone, Debug)]
pub struct Options {
    /// Repository key recorded on every change and closure.
    pub repository: String,
    /// The mainline reference whose first-parent history is replayed against.
    pub mainline: String,
    /// At most this many revisions per single change, evenly spaced, both ends kept.
    pub max_revisions: usize,
    /// Identical runs of every trial; their outcomes and identities must match.
    pub runs: u64,
}

/// One cohort PR located on the mainline.
#[derive(Clone, Debug)]
struct Located {
    pr: u64,
    head: String,
    merge: String,
    base: String,
    /// False when the merge base is off the first-parent chain (for example
    /// another PR's head); `base_index` is then the first mainline revision containing it.
    base_on_mainline: bool,
    /// Mainline positions of the merge base and of the revision just before the merge.
    base_index: usize,
    merge_index: usize,
    /// The merge commit's second parent is exactly this head.
    exact_merge: bool,
    /// When the PR was opened and merged, from the history dataset.
    open: Option<(i64, i64)>,
}

struct Subject<'a> {
    name: String,
    case: Case,
    prs: Vec<u64>,
    roots: Vec<ChangeId>,
    hidden: Vec<ChangeId>,
    revisions: Vec<usize>,
    base_index: usize,
    merge_index: usize,
    single: Option<(&'a Located, &'a Published)>,
    /// For pairs: each member PR and the paths its change touches.
    pair: Option<[(u64, &'a BTreeSet<String>); 2]>,
}

/// Replays `history` against the mainline of `repo`. `scratch` holds the change store.
pub fn run(
    history: &Dataset,
    history_digest: &str,
    repo: Repo,
    scratch: &Path,
    opt: &Options,
) -> Result<Replay, String> {
    let mut engine = Engine::open(repo, scratch, &opt.repository)?;
    let mainline = engine.repo().first_parent(&opt.mainline)?;
    let position: BTreeMap<&str, usize> = mainline
        .iter()
        .enumerate()
        .map(|(i, r)| (r.commit.as_str(), i))
        .collect();
    let (located, mut gaps) = locate(engine.repo(), history, &mainline, &position)?;
    let stacks_found = stacking(engine.repo(), history, &located)?;
    let deps: BTreeMap<u64, u64> = stacks_found.iter().map(|(pr, (d, _))| (*pr, *d)).collect();

    let mut changes = Vec::new();
    let mut singles: BTreeMap<u64, Published> = BTreeMap::new();
    for l in located.values() {
        let p = engine.publish(l.pr, &l.base, &l.head, &[])?;
        let mut record = change_record(l.pr, "single", &l.base, &l.head, &p);
        record.base_on_mainline = l.base_on_mainline;
        changes.push(record);
        singles.insert(l.pr, p);
    }
    let mut stacked: BTreeMap<u64, Published> = BTreeMap::new();
    let mut chained: BTreeSet<u64> = BTreeSet::new();
    for pr in order_stacks(&deps) {
        let dep = deps[&pr];
        // The dependency's stacked variant only if it ends at the head this PR sits on.
        let chain = stacks_found
            .get(&dep)
            .is_some_and(|(_, h)| *h == located[&dep].head);
        if chain {
            chained.insert(dep);
        }
        let dep_change = if chain {
            stacked.get(&dep)
        } else {
            singles.get(&dep)
        }
        .ok_or("dependency not published")?;
        let dep_id = dep_change.change.id().clone();
        let (base, head) = (located[&dep].head.clone(), stacks_found[&pr].1.clone());
        let p = engine.publish(pr, &base, &head, &[dep_id])?;
        let mut record = change_record(pr, "stacked", &base, &head, &p);
        record.base_on_mainline = false;
        changes.push(record);
        stacked.insert(pr, p);
    }

    let mut subjects = Vec::new();
    for l in located.values() {
        let p = &singles[&l.pr];
        subjects.push(Subject {
            name: format!("pr:{}", l.pr),
            case: Case::Single,
            prs: vec![l.pr],
            roots: vec![p.change.id().clone()],
            hidden: Vec::new(),
            revisions: plan::sample(l.base_index, l.merge_index, opt.max_revisions),
            base_index: l.base_index,
            merge_index: l.merge_index,
            single: Some((l, p)),
            pair: None,
        });
    }
    subjects.extend(pairs(&mut engine, &located, &singles, &deps, &mainline)?);
    subjects.extend(stacks(&located, &stacked, &deps, &chained));

    let owners: BTreeMap<ChangeId, u64> = singles
        .iter()
        .chain(stacked.iter())
        .map(|(pr, p)| (p.change.id().clone(), *pr))
        .collect();
    let head_times = head_times(engine.repo(), &changes)?;
    let mut trials = Vec::new();
    let mut timings = Vec::new();
    for s in &subjects {
        for &index in &s.revisions {
            let revision = &mainline[index].commit;
            let view = Without {
                store: engine.store(),
                hidden: &s.hidden,
            };
            let mut first: Option<Trial> = None;
            for run in 1..=opt.runs {
                let t = engine.trial(&view, &s.roots, revision)?;
                timings.push(Timing {
                    subject: s.name.clone(),
                    revision: revision.clone(),
                    run,
                    resolve_us: t.resolve_us,
                    apply_us: t.apply_us,
                });
                match &first {
                    None => first = Some(t),
                    Some(f) if same(f, &t) => {}
                    Some(_) => return Err(format!("{} at {revision}: runs disagree", s.name)),
                }
            }
            let t = first.ok_or("no runs")?;
            let mut record = trial_record(&mut engine, s, index, revision, &t, &owners)?;
            let latest = s
                .roots
                .iter()
                .chain(&t.members)
                .filter_map(|id| head_times.get(&id.to_string()))
                .max();
            record.head_after_revision =
                latest.is_some_and(|&at| at > mainline[index].committed_at);
            trials.push(record);
        }
    }
    // Publishing again must return the identical changes.
    for c in &changes {
        let deps: Vec<ChangeId> = match c.variant.as_str() {
            "stacked" => stacked[&c.pr]
                .change
                .manifest()
                .dependencies()
                .iter()
                .map(|d| d.change.clone())
                .collect(),
            _ => Vec::new(),
        };
        let again = engine.publish(c.pr, &c.base, &c.head, &deps)?;
        if again.change.id().to_string() != c.change {
            return Err(format!("PR #{}: republished change differs", c.pr));
        }
    }
    gaps.sort_by_key(|g| g.pr);
    let manifest = manifest(history, history_digest, &engine, opt, &mainline)?;
    Ok(Replay {
        manifest,
        changes,
        trials,
        gaps,
        timings,
    })
}

/// Each published change's head committer time, keyed by change id.
fn head_times(repo: &Repo, changes: &[ChangeRecord]) -> Result<BTreeMap<String, i64>, String> {
    changes
        .iter()
        .map(|c| Ok((c.change.clone(), repo.commit_time(&c.head)?)))
        .collect()
}

fn same(a: &Trial, b: &Trial) -> bool {
    a.result == b.result
        && a.closure == b.closure
        && a.application == b.application
        && a.members == b.members
}

fn change_record(pr: u64, variant: &str, base: &str, head: &str, p: &Published) -> ChangeRecord {
    ChangeRecord {
        pr,
        variant: variant.into(),
        change: p.change.id().to_string(),
        base: base.into(),
        head: head.into(),
        dependencies: p
            .change
            .manifest()
            .dependencies()
            .iter()
            .map(|d| d.change.to_string())
            .collect(),
        paths: p.paths.len() as u64,
        canonical_sha256: sha256(p.change.canonical_bytes()),
        base_on_mainline: true,
    }
}

/// Finds each PR's merge base and merge position on the mainline.
fn locate(
    repo: &Repo,
    history: &Dataset,
    mainline: &[Revision],
    position: &BTreeMap<&str, usize>,
) -> Result<(BTreeMap<u64, Located>, Vec<Gap>), String> {
    let mut located = BTreeMap::new();
    let mut gaps = Vec::new();
    for pr in &history.prs {
        let gap = |reason: &str| Gap {
            pr: pr.number,
            reason: reason.into(),
        };
        let Some(merge) = pr.merge_commit_sha.clone() else {
            gaps.push(gap("no merge commit recorded"));
            continue;
        };
        let Some(merge_parent) = repo.parent(&merge, 1)? else {
            gaps.push(gap("merge commit not in the local clone"));
            continue;
        };
        let Some(&merge_index) = position.get(merge_parent.as_str()) else {
            gaps.push(gap("merge parent is not on the first-parent mainline"));
            continue;
        };
        let Some(base) = repo.merge_base(&pr.head_sha, &merge_parent)? else {
            gaps.push(gap("no merge base in the local history"));
            continue;
        };
        let (base_index, base_on_mainline) = match position.get(base.as_str()) {
            Some(&i) => (i, true),
            None => match first_containing(repo, mainline, merge_index, &base)? {
                Some(i) => (i, false),
                None => {
                    gaps.push(gap(
                        "merge base is in no mainline revision before the merge",
                    ));
                    continue;
                }
            },
        };
        let exact_merge = repo.parent(&merge, 2)?.as_deref() == Some(pr.head_sha.as_str());
        located.insert(
            pr.number,
            Located {
                pr: pr.number,
                head: pr.head_sha.clone(),
                merge,
                base,
                base_on_mainline,
                base_index,
                merge_index,
                exact_merge,
                open: pr.created_at.zip(pr.merged_at),
            },
        );
    }
    Ok((located, gaps))
}

/// The first mainline position at or before `last` whose revision contains
/// `commit`. Ancestry only grows along the first-parent chain, so this bisects.
fn first_containing(
    repo: &Repo,
    mainline: &[Revision],
    last: usize,
    commit: &str,
) -> Result<Option<usize>, String> {
    if !repo.is_ancestor(commit, &mainline[last].commit)? {
        return Ok(None);
    }
    let (mut lo, mut hi) = (0, last);
    while lo < hi {
        let mid = lo + (hi - lo) / 2;
        if repo.is_ancestor(commit, &mainline[mid].commit)? {
            hi = mid;
        } else {
            lo = mid + 1;
        }
    }
    Ok(Some(lo))
}

/// Stacked PRs: `pr -> (dependency, stacked head)`. A PR was stacked on a cohort
/// PR when one of its timeline commits contains the dependency's head but not
/// the dependency's merge into the mainline; the last such commit is the
/// stacked head. Only PRs sharing timeline commits are examined, and the
/// nearest dependency (the one every other sits below) is kept.
type Stacks = BTreeMap<u64, (u64, String)>;

fn stacking(
    repo: &Repo,
    history: &Dataset,
    located: &BTreeMap<u64, Located>,
) -> Result<Stacks, String> {
    let commits: BTreeMap<u64, &[String]> = history
        .prs
        .iter()
        .map(|p| (p.number, &p.commits[..]))
        .collect();
    let mut owners: BTreeMap<&str, BTreeSet<u64>> = BTreeMap::new();
    for pr in &history.prs {
        for c in &pr.commits {
            owners.entry(c.as_str()).or_default().insert(pr.number);
        }
    }
    let mut candidates: BTreeSet<(u64, u64)> = BTreeSet::new();
    for prs in owners.values().filter(|s| s.len() > 1) {
        for &a in prs {
            for &b in prs {
                if a != b {
                    candidates.insert((a, b));
                }
            }
        }
    }
    let mut below: BTreeMap<u64, Vec<(u64, String)>> = BTreeMap::new();
    for (dep, pr) in candidates {
        let (Some(d), Some(own)) = (located.get(&dep), commits.get(&pr)) else {
            continue;
        };
        let mut head = None;
        for c in own.iter() {
            if repo.is_ancestor(&d.head, c)? && !repo.is_ancestor(&d.merge, c)? {
                head = Some(c.clone());
            }
        }
        if let (Some(head), true) = (head, located.contains_key(&pr)) {
            below.entry(pr).or_default().push((dep, head));
        }
    }
    let mut out = BTreeMap::new();
    for (pr, deps) in below {
        // The nearest dependency is the one every other dependency sits below.
        let mut nearest = None;
        for (d, head) in &deps {
            let mut top = true;
            for (o, _) in deps.iter().filter(|(o, _)| o != d) {
                top &= repo.is_ancestor(&located[o].head, &located[d].head)?;
            }
            if top {
                nearest = Some((*d, head.clone()));
            }
        }
        out.insert(
            pr,
            nearest.ok_or_else(|| format!("PR #{pr}: no nearest dependency"))?,
        );
    }
    Ok(out)
}

/// Stacked PRs ordered so each dependency comes first.
fn order_stacks(deps: &BTreeMap<u64, u64>) -> Vec<u64> {
    let mut order = Vec::new();
    let mut seen = BTreeSet::new();
    fn visit(pr: u64, deps: &BTreeMap<u64, u64>, seen: &mut BTreeSet<u64>, order: &mut Vec<u64>) {
        if !seen.insert(pr) {
            return;
        }
        if let Some(&d) = deps.get(&pr) {
            visit(d, deps, seen, order);
            order.push(pr);
        }
    }
    for &pr in deps.keys() {
        visit(pr, deps, &mut seen, &mut order);
    }
    order
}

/// Adjacent merges that were in flight together, replayed as one closure onto
/// the mainline just before the first of them merged.
fn pairs<'a>(
    engine: &mut Engine,
    located: &BTreeMap<u64, Located>,
    singles: &'a BTreeMap<u64, Published>,
    deps: &BTreeMap<u64, u64>,
    mainline: &[Revision],
) -> Result<Vec<Subject<'a>>, String> {
    let mut by_merge: Vec<&Located> = located.values().collect();
    by_merge.sort_by_key(|l| (l.merge_index, l.pr));
    let mut out = Vec::new();
    let mut manifests: BTreeMap<(usize, String), Option<String>> = BTreeMap::new();
    for w in by_merge.windows(2) {
        let (a, b) = (w[0], w[1]);
        let stacked = deps.get(&b.pr) == Some(&a.pr) || deps.get(&a.pr) == Some(&b.pr);
        if stacked || b.base_index > a.merge_index || !overlapped(a, b) {
            continue;
        }
        let (pa, pb) = (&singles[&a.pr], &singles[&b.pr]);
        let target = a.merge_index;
        let mut interface = false;
        if pa.paths.is_disjoint(&pb.paths) {
            let rev = &mainline[target].commit;
            interface = depends(engine, rev, target, &pa.paths, &pb.paths, &mut manifests)?
                || depends(engine, rev, target, &pb.paths, &pa.paths, &mut manifests)?;
        }
        out.push(Subject {
            name: format!("pair:{}+{}", a.pr, b.pr),
            case: plan::classify(&pa.paths, &pb.paths, interface),
            prs: vec![a.pr, b.pr],
            roots: vec![pa.change.id().clone(), pb.change.id().clone()],
            hidden: Vec::new(),
            revisions: vec![target],
            base_index: a.base_index.min(b.base_index),
            merge_index: target,
            single: None,
            pair: Some([(a.pr, &pa.paths), (b.pr, &pb.paths)]),
        });
    }
    Ok(out)
}

/// Both PRs were open at once, by their recorded creation and merge times.
/// An unrecorded time never counts as overlap.
fn overlapped(a: &Located, b: &Located) -> bool {
    match (a.open, b.open) {
        (Some((a_open, a_merged)), Some((b_open, b_merged))) => {
            a_open < b_merged && b_open < a_merged
        }
        _ => false,
    }
}

/// Whether a crate `user` touches depends on a crate `provider` touches.
fn depends(
    engine: &mut Engine,
    rev: &str,
    at: usize,
    provider: &BTreeSet<String>,
    user: &BTreeSet<String>,
    cache: &mut BTreeMap<(usize, String), Option<String>>,
) -> Result<bool, String> {
    let mut read = |dir: &str| -> Result<Option<String>, String> {
        let key = (at, dir.to_owned());
        if let Some(v) = cache.get(&key) {
            return Ok(v.clone());
        }
        let text = engine.repo().file(rev, &format!("{dir}/Cargo.toml"))?;
        cache.insert(key, text.clone());
        Ok(text)
    };
    let users = plan::crates(user.iter().map(String::as_str));
    for p in plan::crates(provider.iter().map(String::as_str)) {
        let Some(name) = read(p)?.as_deref().and_then(plan::package_name) else {
            continue;
        };
        for &u in users.iter().filter(|&&u| u != p) {
            if read(u)?.is_some_and(|m| plan::depends_on(&m, &name)) {
                return Ok(true);
            }
        }
    }
    Ok(false)
}

/// Each stacked change, without and with its dependencies, onto the mainline
/// before any member of its stack merged.
fn stacks<'a>(
    located: &BTreeMap<u64, Located>,
    stacked: &'a BTreeMap<u64, Published>,
    deps: &BTreeMap<u64, u64>,
    chained: &BTreeSet<u64>,
) -> Vec<Subject<'a>> {
    let mut out = Vec::new();
    for (pr, p) in stacked {
        // This PR, its dependency, and further down only through stacked variants.
        let mut chain = vec![*pr, deps[pr]];
        while let Some(&last) = chain.last() {
            match deps.get(&last) {
                Some(&d) if chained.contains(&last) => chain.push(d),
                _ => break,
            }
        }
        let target = chain
            .iter()
            .map(|n| located[n].merge_index)
            .min()
            .unwrap_or(0);
        let base = chain
            .iter()
            .map(|n| located[n].base_index)
            .min()
            .unwrap_or(0);
        let dep = deps[pr];
        // The direct dependency, as this change declared it.
        let hidden: Vec<ChangeId> = p
            .change
            .manifest()
            .dependencies()
            .iter()
            .map(|d| d.change.clone())
            .collect();
        for (case, hidden) in [
            (Case::MissingDependency, hidden),
            (Case::Stacked, Vec::new()),
        ] {
            out.push(Subject {
                name: format!("{}:{}>{}", case.name(), dep, pr),
                case,
                prs: chain.iter().rev().copied().collect(),
                roots: vec![p.change.id().clone()],
                hidden,
                revisions: vec![target],
                base_index: base,
                merge_index: target,
                single: None,
                pair: None,
            });
        }
    }
    out
}

fn trial_record(
    engine: &mut Engine,
    s: &Subject,
    index: usize,
    revision: &str,
    t: &Trial,
    owners: &BTreeMap<ChangeId, u64>,
) -> Result<TrialRecord, String> {
    let owner = |id: &ChangeId| owners.get(id).copied();
    let (outcome, detail, blamed, tree) = match &t.result {
        Verdict::Applied { tree } => ("applied", String::new(), None, Some(tree.clone())),
        Verdict::Conflicted { change, path, kind } => {
            ("conflicted", format!("{path} {kind}"), owner(change), None)
        }
        Verdict::MissingDependency { change, missing } => (
            "missing_dependency",
            missing.to_string(),
            owner(change),
            None,
        ),
        Verdict::Failed(why) => ("failed", why.clone(), None, None),
    };
    let conflict_source = match (&t.result, s.pair) {
        (Verdict::Conflicted { change, path, .. }, Some(members)) => {
            Some(conflict_source(&t.members, change, path, &members, &owner).to_owned())
        }
        _ => None,
    };
    let mut resolution_paths = None;
    let mut reproduces_merge = None;
    if let Some((l, p)) = s.single {
        let moved = engine.moved_paths(&l.base, revision)?;
        resolution_paths = Some(p.paths.intersection(&moved).count() as u64);
        if let (true, true, Some(tree)) = (index == l.merge_index, l.exact_merge, &tree) {
            reproduces_merge = Some(*tree == engine.tree_of(&l.merge)?);
        }
    }
    Ok(TrialRecord {
        subject: s.name.clone(),
        case: s.case,
        prs: s.prs.clone(),
        roots: s.roots.iter().map(ToString::to_string).collect(),
        members: t.members.iter().map(ToString::to_string).collect(),
        revision: revision.to_owned(),
        index: index as u64,
        base_index: s.base_index as u64,
        merge_index: s.merge_index as u64,
        outcome: outcome.into(),
        detail,
        blamed_pr: blamed,
        resolution_paths,
        closure: t.closure.clone(),
        application: t.application.clone(),
        candidate_tree: tree,
        conflict_source,
        reproduces_merge,
        head_after_revision: false,
    })
}

/// `member` when the other pair member was applied before the conflicting
/// change and touches the conflicting path; otherwise `mainline`. Members
/// apply in closure order and application stops at the first conflict.
fn conflict_source(
    applied: &[ChangeId],
    conflicting: &ChangeId,
    path: &str,
    pair: &[(u64, &BTreeSet<String>); 2],
    owner: &impl Fn(&ChangeId) -> Option<u64>,
) -> &'static str {
    let before = applied.iter().take_while(|m| *m != conflicting);
    let earlier: BTreeSet<u64> = before.filter_map(owner).collect();
    let blamed = owner(conflicting);
    let member = pair
        .iter()
        .any(|(pr, paths)| Some(*pr) != blamed && earlier.contains(pr) && paths.contains(path));
    if member { "member" } else { "mainline" }
}

fn manifest(
    history: &Dataset,
    history_digest: &str,
    engine: &Engine,
    opt: &Options,
    mainline: &[Revision],
) -> Result<Map<String, Value>, String> {
    let tip = mainline
        .last()
        .map(|r| r.commit.clone())
        .ok_or("empty mainline")?;
    let first = mainline
        .first()
        .map(|r| r.commit.clone())
        .ok_or("empty mainline")?;
    let mut m = Map::new();
    m.insert("history_dataset".into(), json!(history.manifest.dataset));
    m.insert("history_manifest_sha256".into(), json!(history_digest));
    m.insert("repository".into(), json!(opt.repository));
    m.insert(
        "mainline".into(),
        json!({"ref": opt.mainline, "first": first, "tip": tip, "revisions": mainline.len()}),
    );
    m.insert("strategy".into(), json!(crate::engine::STRATEGY));
    m.insert("git".into(), json!(engine.repo().git_version()?));
    m.insert("max_revisions".into(), json!(opt.max_revisions));
    m.insert("runs".into(), json!(opt.runs));
    m.insert("validation".into(), json!("not run"));
    Ok(m)
}
