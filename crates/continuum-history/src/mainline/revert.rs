//! Reverts named in commit messages. Pure; the message itself is never kept.

use crate::model::{DecodeError, object, string};
use serde_json::{Value, json};

/// What a revert says it undoes.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Target {
    /// `This reverts commit <sha>`; 7 to 40 lower-case hex digits.
    Commit(String),
    /// `Reverts #N` or `Reverts owner/repo#N`, as GitHub writes on squashed reverts.
    Pr(u64),
    /// Titled `Revert "…"`, but the message names no target.
    Unnamed,
}

/// A revert carried by one commit of a landing.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Revert {
    /// The commit whose message says so.
    pub by: String,
    pub target: Target,
}

/// Every revert target `message` names, for a commit in `repo` (`owner/repo`).
pub fn targets(message: &str, repo: &str) -> Vec<Target> {
    let words: Vec<&str> = message.split_whitespace().collect();
    let mut out: Vec<Target> = words
        .windows(4)
        .filter(|w| w[0] == "This" && w[1] == "reverts" && w[2] == "commit")
        .filter_map(|w| commit(w[3]))
        .chain(
            words
                .windows(2)
                .filter(|w| w[0] == "Reverts")
                .filter_map(|w| pr(w[1], repo)),
        )
        .collect();
    out.sort_unstable();
    out.dedup();
    if out.is_empty() && message.starts_with("Revert \"") {
        out.push(Target::Unnamed);
    }
    out
}

/// The PR a GitHub merge or squash commit's title names.
pub fn landed_pr(message: &str) -> Option<u64> {
    let title = message.lines().next()?;
    if let Some(rest) = title.strip_prefix("Merge pull request #") {
        return rest.split_whitespace().next()?.parse().ok();
    }
    let (_, tail) = title.trim_end().rsplit_once("(#")?;
    tail.strip_suffix(')')?.parse().ok()
}

fn commit(word: &str) -> Option<Target> {
    let sha = word.trim_end_matches(['.', ',', ';', ':']);
    let hex = sha.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'));
    (hex && (7..=40).contains(&sha.len())).then(|| Target::Commit(sha.to_owned()))
}

fn pr(word: &str, repo: &str) -> Option<Target> {
    let (owner, number) = word
        .trim_end_matches(['.', ',', ';', ':'])
        .split_once('#')?;
    if !owner.is_empty() && !owner.eq_ignore_ascii_case(repo) {
        return None;
    }
    number.parse().ok().map(Target::Pr)
}

impl Revert {
    pub(super) fn to_json(&self) -> Value {
        match &self.target {
            Target::Commit(sha) => json!({"by": self.by, "commit": sha}),
            Target::Pr(n) => json!({"by": self.by, "pr": n}),
            Target::Unnamed => json!({"by": self.by}),
        }
    }

    pub(super) fn from_json(v: &Value) -> Result<Revert, DecodeError> {
        let o = object(v)?;
        let target = match (o.get("commit"), o.get("pr")) {
            (Some(Value::String(sha)), None) => {
                commit(sha).ok_or_else(|| DecodeError("bad revert commit".into()))?
            }
            (None, Some(n)) => Target::Pr(
                n.as_u64()
                    .ok_or_else(|| DecodeError("bad revert PR".into()))?,
            ),
            (None, None) => Target::Unnamed,
            _ => return Err(DecodeError("bad revert target".into())),
        };
        Ok(Revert {
            by: string(o, "by")?,
            target,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SHA: &str = "d03b44cd2a614f69c89ce4dfa884e96636f06a39";

    #[test]
    fn reads_every_revert_form() {
        let c = |s: &str| Target::Commit(s.into());
        let cases = [
            (
                format!("Revert \"x\"\n\nThis reverts commit {SHA}."),
                vec![c(SHA)],
            ),
            // A reverted merge, wrapped by git, and an abbreviated SHA with prose after it.
            (
                format!(
                    "Revert \"m\"\n\nThis reverts commit\n{SHA}, reversing\nchanges made to abc."
                ),
                vec![c(SHA)],
            ),
            (
                "Back out\n\nThis reverts commit bbb8fad. Review found".into(),
                vec![c("bbb8fad")],
            ),
            (
                "Revert \"x (#7)\" (#9)\n\nReverts o/r#7".into(),
                vec![Target::Pr(7)],
            ),
            ("Undo\n\nReverts #7.".into(), vec![Target::Pr(7)]),
            ("Revert \"x\"".into(), vec![Target::Unnamed]),
            // Another repository, prose, and too short an abbreviation name no target.
            ("Reverts other/repo#7".into(), vec![]),
            ("Reverts the cache to a map".into(), vec![]),
            ("This reverts commit abc".into(), vec![]),
        ];
        for (message, want) in cases {
            assert_eq!(targets(&message, "o/r"), want, "{message}");
        }
    }

    #[test]
    fn reads_the_landed_pr_from_github_titles_only() {
        assert_eq!(landed_pr("Merge pull request #63 from o/b\n\nx"), Some(63));
        assert_eq!(landed_pr("Add x (#12)\n\nbody (#13)"), Some(12));
        assert_eq!(landed_pr("Fix card (#1926) in docs"), None);
        assert_eq!(landed_pr(""), None);
    }
}
