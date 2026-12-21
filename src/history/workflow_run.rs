//! The pull request run a `workflow_run` event names, read from the event
//! payload GitHub Actions writes at `GITHUB_EVENT_PATH` (issue #73).
//!
//! A `workflow_run` job runs the base repository's own workflow, from its
//! default branch, with the base repository's token, and runs none of the
//! pull request's code. So it may save the verdicts a pull request's test
//! run uploaded, but only when that run is one the base repository trusts as
//! much as a branch push: a `pull_request` run of the configured test
//! workflow whose head is in the base repository itself. A fork can edit
//! the workflow it runs and upload any verdict bytes it likes, so a fork's
//! head is refused, unless the caller vouches for that one fork with a
//! [`VouchedFork`]. greenshift checks nothing about a vouched fork's trust:
//! the vouch is exactly as strong as the checks the caller ran before it.

use crate::report_key::CommitId;
use crate::tainted::Tainted;

use super::PENDING_PR_REF_PREFIX;

/// Attempt `attempt` of the pull request workflow run `id`, which ran its
/// tests for the head commit `head_sha`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PullRequestRun {
    id: u64,
    attempt: u64,
    head_sha: CommitId,
}

impl PullRequestRun {
    /// The workflow run's id.
    pub fn id(&self) -> u64 {
        self.id
    }

    /// The workflow run's attempt.
    pub fn attempt(&self) -> u64 {
        self.attempt
    }

    /// The pull request head the run tested, in lower case.
    pub fn head_sha(&self) -> &str {
        self.head_sha.as_str()
    }

    /// The pending ref it is saved at:
    /// `refs/greenshift/pending-pr/<run id>-<attempt>`.
    pub fn reference(&self) -> String {
        format!("{PENDING_PR_REF_PREFIX}{}", key(self.id, self.attempt))
    }
}

/// The name of a pull request run's pending ref under
/// [`PENDING_PR_REF_PREFIX`].
fn key(id: u64, attempt: u64) -> String {
    format!("{id}-{attempt}")
}

/// The run id and attempt a pending pull request ref's `name` (below
/// [`PENDING_PR_REF_PREFIX`]) is keyed by; `None` for any name that is not
/// exactly how [`PullRequestRun::reference`] writes one.
pub(super) fn parse_key(name: &str) -> Option<(u64, u64)> {
    let (id, attempt) = name.split_once('-')?;
    let parsed = (id.parse().ok()?, attempt.parse().ok()?);
    (key(parsed.0, parsed.1) == name).then_some(parsed)
}

/// The one fork, `OWNER/REPO`, whose pull request runs a `workflow_run` job
/// vouches for. GitHub names are case-insensitive, so it matches a head
/// repository's `full_name` whatever the case of either.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VouchedFork(String);

impl VouchedFork {
    /// Whether the repository named `full_name` is this fork.
    fn is(&self, full_name: &str) -> bool {
        self.0.eq_ignore_ascii_case(full_name)
    }
}

impl std::str::FromStr for VouchedFork {
    type Err = String;

    /// `OWNER/REPO`: exactly one `/`, an owner of ASCII letters, digits and
    /// `-`, and a repository of ASCII letters, digits, `-`, `_` and `.`
    /// that is neither `.` nor `..`.
    fn from_str(text: &str) -> Result<Self, String> {
        let valid = |name: &str, extra: &[u8]| {
            !name.is_empty()
                && name
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || extra.contains(&byte))
        };
        match text.split_once('/') {
            Some((owner, repo))
                if valid(owner, b"-") && valid(repo, b"-_.") && repo != "." && repo != ".." =>
            {
                Ok(Self(text.to_owned()))
            }
            _ => Err("expected OWNER/REPO, a GitHub repository's full name".to_owned()),
        }
    }
}

impl std::fmt::Display for VouchedFork {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

/// Why a `workflow_run` event may not save its run as pending history.
#[derive(Debug, thiserror::Error)]
pub enum Refusal {
    #[error("the workflow_run event payload could not be read: {0}")]
    Unreadable(String),
    #[error("the workflow_run event payload lacks {0}")]
    Missing(String),
    #[error(
        "only workflow runs triggered by pull_request may save pending history; this one was triggered by {0}"
    )]
    NotPullRequest(Tainted),
    #[error("the workflow run of {path} is not the test workflow {expected}; it is not saved")]
    OtherWorkflow { path: Tainted, expected: Tainted },
    #[error(
        "the pull request head is in {head}, a fork of {base}; pull request runs from forks are refused"
    )]
    Fork { head: Tainted, base: Tainted },
    #[error(
        "the pull request head is in {head}, a fork of {base}, not the vouched fork {vouched}; it is refused"
    )]
    UnvouchedFork {
        head: Tainted,
        base: Tainted,
        vouched: Tainted,
    },
}

/// The pull request run the `workflow_run` event `payload` names, if it may
/// be saved: one triggered by `pull_request`, of the workflow at
/// `test_workflow` (as `workflow_run.path` names it), whose head repository
/// is the base repository the event is delivered to or the `vouched` fork.
pub fn pull_request_run(
    payload: &[u8],
    test_workflow: &str,
    vouched: Option<&VouchedFork>,
) -> Result<PullRequestRun, Refusal> {
    let event: serde_json::Value =
        serde_json::from_slice(payload).map_err(|err| Refusal::Unreadable(err.to_string()))?;
    if !event
        .get("workflow_run")
        .is_some_and(serde_json::Value::is_object)
    {
        return Err(Refusal::Missing("workflow_run".to_owned()));
    }
    // Each field by its JSON pointer from the payload's root, named in a
    // refusal as the dotted path GitHub documents, `workflow_run.id`.
    let missing = |field: &str| Refusal::Missing(field[1..].replace('/', "."));
    let text = |field: &str| {
        event
            .pointer(field)
            .and_then(serde_json::Value::as_str)
            .map(str::to_owned)
            .ok_or_else(|| missing(field))
    };
    let number = |field: &str| {
        event
            .pointer(field)
            .and_then(serde_json::Value::as_u64)
            .ok_or_else(|| missing(field))
    };
    let triggered_by = text("/workflow_run/event")?;
    if triggered_by != "pull_request" {
        return Err(Refusal::NotPullRequest(Tainted::raw(triggered_by)));
    }
    let path = text("/workflow_run/path")?;
    if path != test_workflow {
        return Err(Refusal::OtherWorkflow {
            path: Tainted::raw(path),
            expected: Tainted::raw(test_workflow),
        });
    }
    let base = number("/repository/id")?;
    let head = number("/workflow_run/head_repository/id")?;
    if head != base {
        let head_name = text("/workflow_run/head_repository/full_name");
        let name = |field: Result<String, Refusal>| {
            Tainted::raw(field.unwrap_or_else(|_| "another repository".to_owned()))
        };
        match vouched {
            Some(fork) if head_name.as_deref().is_ok_and(|head| fork.is(head)) => {}
            Some(fork) => {
                return Err(Refusal::UnvouchedFork {
                    head: name(head_name),
                    base: name(text("/repository/full_name")),
                    vouched: Tainted::raw(fork.to_string()),
                });
            }
            None => {
                return Err(Refusal::Fork {
                    head: name(head_name),
                    base: name(text("/repository/full_name")),
                });
            }
        }
    }
    let head_sha = text("/workflow_run/head_sha")?
        .parse::<CommitId>()
        .ok()
        .filter(|sha| matches!(sha.as_str().len(), 40 | 64))
        .ok_or_else(|| Refusal::Missing("a full commit id at workflow_run.head_sha".to_owned()))?;
    Ok(PullRequestRun {
        id: number("/workflow_run/id")?,
        attempt: number("/workflow_run/run_attempt")?,
        head_sha,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const SHA: &str = "0123456789ABCDEF0123456789abcdef01234567";

    fn payload(event: &str, path: &str, head: u64) -> Vec<u8> {
        serde_json::json!({
            "workflow_run": {
                "id": 4001, "run_attempt": 3, "event": event, "path": path,
                "head_sha": SHA,
                "head_repository": {"id": head, "full_name": "example-fork/example-repo"},
            },
            "repository": {"id": 7001, "full_name": "example-org/example-repo"},
        })
        .to_string()
        .into_bytes()
    }

    #[test]
    fn a_same_repository_pull_request_run_of_the_test_workflow_is_named() {
        let run = pull_request_run(&payload("pull_request", "t.yml", 7001), "t.yml", None).unwrap();
        assert_eq!((run.id(), run.attempt()), (4001, 3));
        assert_eq!(run.head_sha(), SHA.to_ascii_lowercase());
        assert_eq!(run.reference(), "refs/greenshift/pending-pr/4001-3");
    }

    #[test]
    fn other_triggers_workflows_and_forks_are_refused() {
        assert!(matches!(
            pull_request_run(
                &payload("pull_request_target", "t.yml", 7001),
                "t.yml",
                None
            ),
            Err(Refusal::NotPullRequest(_))
        ));
        assert!(matches!(
            pull_request_run(&payload("pull_request", "fast.yml", 7001), "t.yml", None),
            Err(Refusal::OtherWorkflow { .. })
        ));
        let fork = pull_request_run(&payload("pull_request", "t.yml", 7002), "t.yml", None);
        assert_eq!(
            fork.unwrap_err().to_string(),
            "the pull request head is in example-fork/example-repo, a fork of example-org/example-repo; pull request runs from forks are refused"
        );
    }

    #[test]
    fn only_the_vouched_fork_is_saved_whatever_its_case() {
        let fork = payload("pull_request", "t.yml", 7002);
        for name in ["example-fork/example-repo", "Example-Fork/EXAMPLE-REPO"] {
            let vouched = name.parse::<VouchedFork>().unwrap();
            let run = pull_request_run(&fork, "t.yml", Some(&vouched)).unwrap();
            assert_eq!(run.reference(), "refs/greenshift/pending-pr/4001-3");
        }
        let other = "ada-example/example-repo".parse::<VouchedFork>().unwrap();
        assert_eq!(
            pull_request_run(&fork, "t.yml", Some(&other))
                .unwrap_err()
                .to_string(),
            "the pull request head is in example-fork/example-repo, a fork of example-org/example-repo, not the vouched fork ada-example/example-repo; it is refused"
        );
        let vouched = "example-fork/example-repo".parse::<VouchedFork>().unwrap();
        assert!(matches!(
            pull_request_run(&payload("push", "t.yml", 7002), "t.yml", Some(&vouched)),
            Err(Refusal::NotPullRequest(_))
        ));
        assert!(matches!(
            pull_request_run(
                &payload("pull_request", "fast.yml", 7002),
                "t.yml",
                Some(&vouched)
            ),
            Err(Refusal::OtherWorkflow { .. })
        ));
        assert_eq!(
            pull_request_run(
                &payload("pull_request", "t.yml", 7001),
                "t.yml",
                Some(&vouched)
            )
            .unwrap(),
            pull_request_run(&payload("pull_request", "t.yml", 7001), "t.yml", None).unwrap()
        );
    }

    /// A fork whose head repository has no name never matches a vouch.
    #[test]
    fn an_unnamed_fork_is_not_the_vouched_one() {
        let mut event: serde_json::Value =
            serde_json::from_slice(&payload("pull_request", "t.yml", 7002)).unwrap();
        event["workflow_run"]["head_repository"]
            .as_object_mut()
            .unwrap()
            .remove("full_name");
        let vouched = "example-fork/example-repo".parse::<VouchedFork>().unwrap();
        assert!(matches!(
            pull_request_run(event.to_string().as_bytes(), "t.yml", Some(&vouched)),
            Err(Refusal::UnvouchedFork { .. })
        ));
    }

    #[test]
    fn a_vouched_fork_is_owner_slash_repo() {
        for good in ["ada-example/example-repo", "a1/b_c.d-e", "A/.github"] {
            assert!(good.parse::<VouchedFork>().is_ok(), "{good}");
        }
        for bad in [
            "",
            "noslash",
            "a/b/c",
            "/repo",
            "owner/",
            "/",
            "own_er/repo",
            "owner/re po",
            "owner/.",
            "owner/..",
            "ownér/repo",
            "owner/repo\n",
        ] {
            assert!(bad.parse::<VouchedFork>().is_err(), "{bad:?}");
        }
    }

    #[test]
    fn a_short_or_missing_head_is_refused() {
        let short = String::from_utf8(payload("pull_request", "t.yml", 7001))
            .unwrap()
            .replace(SHA, "0123456");
        assert!(matches!(
            pull_request_run(short.as_bytes(), "t.yml", None),
            Err(Refusal::Missing(_))
        ));
        assert!(matches!(
            pull_request_run(b"{}", "t.yml", None),
            Err(Refusal::Missing(field)) if field == "workflow_run"
        ));
    }

    /// A refusal names a missing field by its full dotted path, so a run's
    /// `id` is never mistaken for the repository's.
    #[test]
    fn a_missing_field_is_named_by_its_full_path() {
        let mut event: serde_json::Value =
            serde_json::from_slice(&payload("pull_request", "t.yml", 7001)).unwrap();
        event["workflow_run"].as_object_mut().unwrap().remove("id");
        let refusal = pull_request_run(event.to_string().as_bytes(), "t.yml", None).unwrap_err();
        assert_eq!(
            refusal.to_string(),
            "the workflow_run event payload lacks workflow_run.id"
        );
        event["repository"].as_object_mut().unwrap().remove("id");
        let refusal = pull_request_run(event.to_string().as_bytes(), "t.yml", None).unwrap_err();
        assert_eq!(
            refusal.to_string(),
            "the workflow_run event payload lacks repository.id"
        );
    }

    #[test]
    fn only_canonical_keys_parse() {
        assert_eq!(parse_key("4001-3"), Some((4001, 3)));
        for name in ["4001", "4001-03", "+4001-3", "4001-3-1", "a-1", "-1"] {
            assert_eq!(parse_key(name), None, "{name}");
        }
    }
}
