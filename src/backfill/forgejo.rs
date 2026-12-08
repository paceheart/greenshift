//! Forgejo Actions, read through Forgejo's REST API (`https://HOST/api/v1`).
//!
//! Requests go through the same [`Transport`] as GitHub's: [`Curl`]
//! (made with [`Curl::forgejo`], for Forgejo's headers) or [`Recorded`].
//! Forgejo answers the same paths as GitHub for runs, a run's jobs and
//! artifacts, a job's log and an artifact's archive, but its records are
//! its own:
//!
//! - A run's `status` is its outcome once it has finished (`success`,
//!   `failure`, `cancelled`, `skipped`) and its state until then
//!   (`waiting`, `running`, `blocked`); there is no `conclusion`. Any
//!   other status is taken as not finished.
//! - Its commit is `commit_sha`; its branch `prettyref`, which for a pull
//!   request's run is `#N`, no branch. Its times are `created`, `started`
//!   and `updated` (or `stopped`), and `1970-01-01T00:00:00Z` is unset.
//! - It was pushed when both `event` and `trigger_event` (if given) are
//!   `push`.
//! - A listing pages by `limit` and `page`, and gives `total_count`.
//!   Forgejo gives no more than its `MAX_RESPONSE_ITEMS` a page whatever
//!   the `limit` asked, so a short page is not the last: the listing is
//!   read until it holds `total_count` runs, or a page is empty.
//! - A run's jobs are a bare list, each with the `attempt` it is at, and
//!   no link of its own: a job is seen on its run's page, at its place in
//!   the list (`/actions/runs/N/jobs/I`). The run attempt is the latest
//!   of its jobs'.
//! - A run's artifacts are a bare list (as Forgejo v16 answers) or under
//!   `artifacts` (as Forgejo's API documentation gives them); both are
//!   read.
//!
//! A run attempt's identity is the one a native run recorded inside it
//! keeps ([`github::actions_run_identity`]): Forgejo's runner sets
//! `GITHUB_RUN_ID` to the run's `id`, `GITHUB_RUN_ATTEMPT` to its attempt
//! and `GITHUB_SERVER_URL` to the Forgejo it reaches, so such a run is
//! matched when that is the host of the API backfill asks.
//!
//! [`Curl`]: super::github::Curl
//! [`Curl::forgejo`]: super::github::Curl::forgejo
//! [`Recorded`]: super::github::Recorded

use std::collections::HashSet;

use serde_json::Value;

use super::forge::{Artifact, Fetched, Forge, ForgeError, Job, Run};
use super::github::{self, Repo, Transport};
use crate::store::CommitId;
use crate::tainted::Tainted;

/// How many runs a listing asks for at once: Forgejo's default most.
pub const LIMIT: usize = 50;

/// Forgejo Actions for one repository.
pub struct Forgejo<T> {
    transport: T,
    repo: Repo,
    host: String,
    limit: usize,
}

impl<T: Transport> Forgejo<T> {
    /// The repository's Actions on the Forgejo at `host`, asked through
    /// `transport`.
    pub fn new(transport: T, repo: Repo, host: &str) -> Self {
        Forgejo {
            transport,
            repo,
            host: host.to_owned(),
            limit: LIMIT,
        }
    }

    /// Ask for `limit` runs at a time instead of [`LIMIT`].
    pub fn with_limit(mut self, limit: usize) -> Self {
        self.limit = limit.max(1);
        self
    }

    fn json(&self, request: &str) -> Result<Value, ForgeError> {
        let response = self.transport.get(request)?;
        if response.status != 200 {
            return Err(status_error(request, response.status));
        }
        serde_json::from_slice(&response.body).map_err(|error| ForgeError::Answer {
            request: request.to_owned(),
            message: error.to_string(),
        })
    }

    /// The items at `request`: a bare list, or the list under `key`.
    fn items(&self, request: &str, key: &str) -> Result<Vec<Value>, ForgeError> {
        match self.json(request)? {
            Value::Array(items) => Ok(items),
            Value::Object(mut answer) => match answer.remove(key) {
                Some(Value::Array(items)) => Ok(items),
                _ => Err(answer_error(request, &format!("no `{key}` list"))),
            },
            _ => Err(answer_error(request, "neither a list nor an object")),
        }
    }

    /// Every run the repository lists, page by page, until `total_count`
    /// runs are listed or a page is empty. A page listing only runs listed
    /// before is an error: read on, it would be read forever.
    fn listed_runs(&self) -> Result<Vec<Value>, ForgeError> {
        let path = format!("/repos/{}/actions/runs", self.repo);
        let mut runs = Vec::new();
        let mut seen = HashSet::new();
        for page in 1.. {
            let request = format!("{path}?limit={}&page={page}", self.limit);
            let mut answer = self.json(&request)?;
            let total = answer.get("total_count").and_then(Value::as_u64);
            let Some(Value::Array(found)) = answer.get_mut("workflow_runs").map(Value::take) else {
                return Err(answer_error(&request, "no `workflow_runs` list"));
            };
            if found.is_empty() {
                break;
            }
            let mut new = false;
            for run in &found {
                new |= seen.insert(id(run, &request)?);
            }
            if !new {
                return Err(answer_error(
                    &request,
                    "the page lists only runs listed before",
                ));
            }
            runs.extend(found);
            if total.is_some_and(|total| seen.len() as u64 >= total) {
                break;
            }
        }
        Ok(runs)
    }

    /// The run's latest attempt: its jobs' latest.
    fn attempt(&self, run: &Run) -> Result<u64, ForgeError> {
        let request = self.jobs_request(run);
        Ok(self
            .items(&request, "jobs")?
            .iter()
            .filter_map(|job| job.get("attempt").and_then(Value::as_u64))
            .max()
            .unwrap_or(1)
            .max(1))
    }

    fn jobs_request(&self, run: &Run) -> String {
        format!("/repos/{}/actions/runs/{}/jobs", self.repo, run.id)
    }

    fn download(&self, request: &str) -> Result<Fetched, ForgeError> {
        let response = self.transport.get(request)?;
        match response.status {
            200 => Ok(Fetched::Got(response.body)),
            404 | 410 => Ok(Fetched::Gone),
            status => Err(status_error(request, status)),
        }
    }
}

fn status_error(request: &str, status: u16) -> ForgeError {
    let hint = match status {
        401 => " (set FORGEJO_TOKEN to a token that can read the repository)",
        403 | 429 => {
            " (rate limited, or not allowed; runs already recorded are kept, so backfill again later)"
        }
        404 => " (no such repository, or the token cannot see it)",
        _ => "",
    };
    ForgeError::Status {
        request: request.to_owned(),
        status,
        hint,
    }
}

fn answer_error(request: &str, what: &str) -> ForgeError {
    ForgeError::Answer {
        request: request.to_owned(),
        message: what.to_owned(),
    }
}

fn id(item: &Value, request: &str) -> Result<u64, ForgeError> {
    item.get("id")
        .and_then(Value::as_u64)
        .ok_or_else(|| answer_error(request, "an item has no numeric `id`"))
}

fn text(item: &Value, key: &str) -> Option<String> {
    item.get(key).and_then(Value::as_str).map(str::to_owned)
}

/// A time the run gives, unless empty or Forgejo's unset time (the Unix
/// epoch, or Go's zero time).
fn time(item: &Value, key: &str) -> Option<String> {
    text(item, key).filter(|time| {
        !time.is_empty()
            && !time.starts_with("1970-01-01T00:00:00")
            && !time.starts_with("0001-01-01T00:00:00")
    })
}

/// A run's status once it has finished: its outcome.
fn finished(status: &str) -> bool {
    matches!(status, "success" | "failure" | "cancelled" | "skipped")
}

fn run(item: &Value, request: &str) -> Result<Run, ForgeError> {
    let created_at = time(item, "created").unwrap_or_default();
    Ok(Run {
        id: id(item, request)?,
        attempt: 1,
        commit: text(item, "commit_sha").and_then(|sha| sha.parse::<CommitId>().ok()),
        // A pull request's run is `#N`: no branch.
        branch: text(item, "prettyref")
            .filter(|branch| !branch.is_empty() && !branch.starts_with('#')),
        pushed: text(item, "event").as_deref() == Some("push")
            && text(item, "trigger_event").is_none_or(|event| event == "push"),
        completed: text(item, "status").is_some_and(|status| finished(&status)),
        started_at: time(item, "started").unwrap_or_else(|| created_at.clone()),
        updated_at: time(item, "updated")
            .or_else(|| time(item, "stopped"))
            .unwrap_or_default(),
        created_at,
        url: text(item, "html_url").filter(|url| !url.is_empty()),
    })
}

impl<T: Transport> Forge for Forgejo<T> {
    fn runs(&self) -> Result<Vec<Run>, ForgeError> {
        let request = format!("/repos/{}/actions/runs", self.repo);
        self.listed_runs()?
            .iter()
            .map(|item| {
                let mut run = run(item, &request)?;
                // Only a run backfill reads needs its attempt asked for.
                if run.completed && run.pushed {
                    run.attempt = self.attempt(&run)?;
                }
                Ok(run)
            })
            .collect()
    }

    fn jobs(&self, run: &Run) -> Result<Vec<Job>, ForgeError> {
        let request = self.jobs_request(run);
        self.items(&request, "jobs")?
            .iter()
            .enumerate()
            .map(|(place, job)| {
                let id = id(job, &request)?;
                Ok(Job {
                    id,
                    name: Tainted::raw(text(job, "name").unwrap_or_default()),
                    url: match &run.url {
                        Some(url) => format!("{}/jobs/{place}", url.trim_end_matches('/')),
                        // With no page for the run, the API's for its log.
                        None => format!(
                            "https://{}/api/v1/repos/{}/actions/jobs/{id}/logs",
                            self.host, self.repo
                        ),
                    },
                })
            })
            .collect()
    }

    fn artifacts(&self, run: &Run) -> Result<Vec<Artifact>, ForgeError> {
        let request = format!("/repos/{}/actions/runs/{}/artifacts", self.repo, run.id);
        self.items(&request, "artifacts")?
            .iter()
            .map(|artifact| {
                Ok(Artifact {
                    id: id(artifact, &request)?,
                    name: Tainted::raw(text(artifact, "name").unwrap_or_default()),
                    expired: artifact
                        .get("expired")
                        .and_then(Value::as_bool)
                        .unwrap_or(false),
                    size_in_bytes: artifact.get("size_in_bytes").and_then(Value::as_u64),
                })
            })
            .collect()
    }

    fn job_log(&self, job: &Job) -> Result<Fetched, ForgeError> {
        self.download(&format!(
            "/repos/{}/actions/jobs/{}/logs",
            self.repo, job.id
        ))
    }

    fn artifact_archive(&self, artifact: &Artifact) -> Result<Fetched, ForgeError> {
        self.download(&format!(
            "/repos/{}/actions/artifacts/{}/zip",
            self.repo, artifact.id
        ))
    }

    /// As a native run recorded inside the run attempt names it: run ids
    /// are unique across a Forgejo, as across a GitHub.
    fn run_identity(&self, run: &Run) -> String {
        github::run_identity(&self.host, run.id, run.attempt)
    }

    fn describe(&self) -> String {
        format!("{} on {} (Forgejo)", self.repo, self.host)
    }
}

#[cfg(test)]
mod tests;
