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
//!   request's run is `#N`, no branch, and for a tag push's the tag: a run
//!   whose `event_payload` (the event's own JSON) has a `ref` of
//!   `refs/tags/NAME` is on tag NAME, with no branch. Its times are
//!   `created`, `started` and `updated` (or `stopped`), written in the
//!   Forgejo's own time zone (they are moved to UTC); the Unix epoch is
//!   unset.
//! - It was pushed when both `event` and `trigger_event` (if given) are
//!   `push`.
//! - A listing (the runs, a run's artifacts) pages by `limit` and `page`,
//!   and gives `total_count` (the runs do; the artifacts only as a
//!   header). Forgejo gives no more than its `MAX_RESPONSE_ITEMS` a page
//!   whatever the `limit` asked, so a short page is not the last: a
//!   listing is read until it holds `total_count` items, or a page is
//!   empty.
//! - A run's jobs are a bare list, each with the `attempt` it is at, and
//!   no link of its own: a job is seen on its run's page, at its place in
//!   the list (`/actions/runs/N/jobs/I`). The run attempt is the latest
//!   of its jobs', so the runs are listed at attempt 1 and a run's attempt
//!   is asked for only when backfill reads it; a run at a later attempt
//!   than its first is asked for again, for that attempt's start, as the
//!   listing may give an earlier one's. A run deleted after it is
//!   listed (its jobs and the run itself not found) is gone; one with a
//!   job whose `status` is not finished (run again since it was listed)
//!   is not completed.
//! - A run's artifacts are a bare list (as Forgejo v16 answers) or under
//!   `artifacts` (as Forgejo's API documentation gives them); both are
//!   read, page by page, as the runs are.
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
use super::github::{self, Repo, Response, Transport};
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
        answer(request, self.transport.get(request)?)
    }

    /// The items at `request`: a bare list, or the list under `key`.
    fn items(&self, request: &str, key: &str) -> Result<Vec<Value>, ForgeError> {
        items(request, self.json(request)?, key)
    }

    /// Every item the listing at `path` holds (a bare list, or the list
    /// under `key`), page by page, until `total_count` items are listed,
    /// where the listing gives one, or a page is empty. A page listing
    /// only items listed before is an error: read on, it would be read
    /// forever.
    fn listed(&self, path: &str, key: &str) -> Result<Vec<Value>, ForgeError> {
        let mut all = Vec::new();
        let mut seen = HashSet::new();
        for page in 1.. {
            let request = format!("{path}?limit={}&page={page}", self.limit);
            let answer = self.json(&request)?;
            let total = answer.get("total_count").and_then(Value::as_u64);
            let found = items(&request, answer, key)?;
            if found.is_empty() {
                break;
            }
            let mut new = false;
            for item in &found {
                new |= seen.insert(id(item, &request)?);
            }
            if !new {
                return Err(answer_error(
                    &request,
                    "the page lists only items listed before",
                ));
            }
            all.extend(found);
            if total.is_some_and(|total| seen.len() as u64 >= total) {
                break;
            }
        }
        Ok(all)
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
        // A Forgejo's web pages answer 404 to the API's paths too, as does
        // a Forgejo whose API lists no runs: both read as the repository
        // missing, so the hint names them.
        404 => {
            " (no such repository, or the token cannot see it; or --api-url is not the \
             Forgejo's API, https://HOST/api/v1, or this Forgejo's API lists no Actions \
             runs: backfill needs Forgejo 12 or later)"
        }
        _ => "",
    };
    ForgeError::Status {
        request: request.to_owned(),
        status,
        hint,
    }
}

/// The JSON `response` to `request` answers, if it is a 200.
fn answer(request: &str, response: Response) -> Result<Value, ForgeError> {
    if response.status != 200 {
        return Err(status_error(request, response.status));
    }
    serde_json::from_slice(&response.body).map_err(|error| ForgeError::Answer {
        request: request.to_owned(),
        message: error.to_string(),
    })
}

/// The items `answer` to `request` holds: a bare list, or the list under
/// `key`.
fn items(request: &str, answer: Value, key: &str) -> Result<Vec<Value>, ForgeError> {
    match answer {
        Value::Array(items) => Ok(items),
        Value::Object(mut answer) => match answer.remove(key) {
            Some(Value::Array(items)) => Ok(items),
            _ => Err(answer_error(request, &format!("no `{key}` list"))),
        },
        _ => Err(answer_error(request, "neither a list nor an object")),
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

/// A time the run gives, in UTC, unless empty or Forgejo's unset time (the
/// Unix epoch, or Go's zero time). Forgejo writes its times in its own
/// time zone (`DEFAULT_UI_LOCATION`, the server's by default), so one at
/// another offset is moved to UTC, as backfill compares and records
/// times. One that is not RFC 3339 is given as it is.
fn time(item: &Value, key: &str) -> Option<String> {
    let time = text(item, key).filter(|time| !time.is_empty())?;
    match utc(&time) {
        Some((seconds, _)) if seconds <= 0 => None,
        Some((_, utc)) => Some(utc),
        None => Some(time),
    }
}

/// An RFC 3339 time (`YYYY-MM-DDTHH:MM:SS[.F](Z|±HH:MM)`) as seconds
/// since the Unix epoch and as `YYYY-MM-DDTHH:MM:SS[.F]Z`, in UTC.
fn utc(time: &str) -> Option<(i64, String)> {
    let digits = |at: usize, len: usize| -> Option<i64> {
        let part = time.get(at..at + len)?;
        part.bytes()
            .all(|b| b.is_ascii_digit())
            .then(|| part.parse().ok())?
    };
    let shape = time.as_bytes();
    if shape.len() < 20
        || shape[4] != b'-'
        || shape[7] != b'-'
        || !matches!(shape[10], b'T' | b't')
        || shape[13] != b':'
        || shape[16] != b':'
    {
        return None;
    }
    let (year, month, day) = (digits(0, 4)?, digits(5, 2)?, digits(8, 2)?);
    let (hour, minute, second) = (digits(11, 2)?, digits(14, 2)?, digits(17, 2)?);
    if !(1..=12).contains(&month)
        || !(1..=31).contains(&day)
        || hour > 23
        || minute > 59
        || second > 60
    {
        return None;
    }
    let rest = &time[19..];
    let (fraction, zone) = match rest.strip_prefix('.') {
        Some(after) => {
            let len = after.bytes().take_while(u8::is_ascii_digit).count();
            if len == 0 {
                return None;
            }
            (&rest[..=len], &after[len..])
        }
        None => ("", rest),
    };
    let offset = match zone {
        "Z" | "z" => 0,
        _ => {
            let sign = match zone.as_bytes().first()? {
                b'+' => 1,
                b'-' => -1,
                _ => return None,
            };
            let at = time.len() - zone.len();
            if zone.len() != 6 || zone.as_bytes()[3] != b':' {
                return None;
            }
            let (hours, minutes) = (digits(at + 1, 2)?, digits(at + 4, 2)?);
            if hours > 23 || minutes > 59 {
                return None;
            }
            sign * (hours * 3600 + minutes * 60)
        }
    };
    let seconds =
        days_from_civil(year, month, day) * 86_400 + hour * 3600 + minute * 60 + second - offset;
    let (year, month, day) = civil_from_days(seconds.div_euclid(86_400));
    let of_day = seconds.rem_euclid(86_400);
    Some((
        seconds,
        format!(
            "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}{fraction}Z",
            of_day / 3600,
            of_day % 3600 / 60,
            of_day % 60
        ),
    ))
}

/// Days from 1970-01-01 to the proleptic Gregorian date (Howard Hinnant's
/// `days_from_civil`).
fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    let year = if month <= 2 { year - 1 } else { year };
    let era = year.div_euclid(400);
    let of_era = year - era * 400;
    let of_year = (153 * (month + if month > 2 { -3 } else { 9 }) + 2) / 5 + day - 1;
    let of_era_days = of_era * 365 + of_era / 4 - of_era / 100 + of_year;
    era * 146_097 + of_era_days - 719_468
}

/// The date `days` after 1970-01-01 (Howard Hinnant's `civil_from_days`).
fn civil_from_days(days: i64) -> (i64, i64, i64) {
    let days = days + 719_468;
    let era = days.div_euclid(146_097);
    let of_era = days - era * 146_097;
    let year_of_era = (of_era - of_era / 1460 + of_era / 36_524 - of_era / 146_096) / 365;
    let of_year = of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let month_index = (5 * of_year + 2) / 153;
    let day = of_year - (153 * month_index + 2) / 5 + 1;
    let month = if month_index < 10 {
        month_index + 3
    } else {
        month_index - 9
    };
    let year = year_of_era + era * 400 + i64::from(month <= 2);
    (year, month, day)
}

/// A run's status once it has finished: its outcome.
fn finished(status: &str) -> bool {
    matches!(status, "success" | "failure" | "cancelled" | "skipped")
}

/// The tag a run's push event pushed: its `event_payload`'s `ref`, when
/// that is `refs/tags/NAME`.
fn pushed_tag(item: &Value) -> Option<String> {
    let payload: Value = serde_json::from_str(&text(item, "event_payload")?).ok()?;
    text(&payload, "ref")?
        .strip_prefix("refs/tags/")
        .filter(|tag| !tag.is_empty())
        .map(str::to_owned)
}

fn run(item: &Value, request: &str) -> Result<Run, ForgeError> {
    let created_at = time(item, "created").unwrap_or_default();
    let tag = pushed_tag(item);
    Ok(Run {
        id: id(item, request)?,
        attempt: 1,
        commit: text(item, "commit_sha").and_then(|sha| sha.parse::<CommitId>().ok()),
        // A pull request's run is `#N`: no branch. A tag's is the tag.
        branch: text(item, "prettyref")
            .filter(|branch| !branch.is_empty() && !branch.starts_with('#'))
            .filter(|_| tag.is_none()),
        tag,
        pushed: text(item, "event").as_deref() == Some("push")
            && text(item, "trigger_event").is_none_or(|event| event == "push"),
        completed: text(item, "status").is_some_and(|status| finished(&status)),
        cancelled: text(item, "status").as_deref() == Some("cancelled"),
        // Unset until a job of this attempt starts: backfill then takes it
        // as started when it was created.
        started_at: time(item, "started").unwrap_or_default(),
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
        self.listed(&request, "workflow_runs")?
            .iter()
            .map(|item| run(item, &request))
            .collect()
    }

    fn lists_attempts(&self) -> bool {
        false
    }

    /// At its jobs' latest attempt, finished only while none of its jobs
    /// has a status that is not finished (a re-run since it was listed);
    /// `None` when the run is gone (deleted since it was listed). A run at
    /// a later attempt than its first may have been run again since it was
    /// listed, so its listed start may be an earlier attempt's: the run is
    /// asked for once more, for the start (and status) of the attempt read.
    /// Asked after its jobs, the run can only be at that attempt or a later
    /// one, never started earlier. A jobs listing that is not found for a
    /// run the forge still has is an error, not a run gone: a Forgejo with
    /// no such listing would otherwise read no run. When the run cannot be
    /// asked for either, that refusal is the error.
    fn latest_attempt(&self, listed: &Run) -> Result<Option<Run>, ForgeError> {
        let request = self.jobs_request(listed);
        let response = self.transport.get(&request)?;
        let run_request = format!("/repos/{}/actions/runs/{}", self.repo, listed.id);
        if matches!(response.status, 404 | 410) {
            return match self.transport.get(&run_request)?.status {
                404 | 410 => Ok(None),
                200 => Err(ForgeError::Status {
                    request,
                    status: response.status,
                    hint: " (the run is there, but this Forgejo lists no jobs for it: \
                           backfill needs a Forgejo whose API lists a run's jobs, \
                           Forgejo 16 or later)",
                }),
                status => Err(status_error(&run_request, status)),
            };
        }
        let jobs = items(&request, answer(&request, response)?, "jobs")?;
        let attempt = jobs
            .iter()
            .filter_map(|job| job.get("attempt").and_then(Value::as_u64))
            .max()
            .unwrap_or(1)
            .max(1);
        let completed = listed.completed
            && jobs
                .iter()
                .all(|job| text(job, "status").is_none_or(|status| finished(&status)));
        if attempt == 1 || !completed {
            return Ok(Some(Run {
                attempt,
                completed,
                ..listed.clone()
            }));
        }
        let response = self.transport.get(&run_request)?;
        if matches!(response.status, 404 | 410) {
            return Ok(None);
        }
        let now = run(&answer(&run_request, response)?, &run_request)?;
        Ok(Some(Run {
            attempt,
            completed: completed && now.completed,
            cancelled: now.cancelled,
            started_at: now.started_at,
            updated_at: now.updated_at,
            ..listed.clone()
        }))
    }

    fn jobs(&self, run: &Run) -> Result<Vec<Job>, ForgeError> {
        let request = self.jobs_request(run);
        self.items(&request, "jobs")?
            .iter()
            .enumerate()
            // A job skipped never ran, and keeps no log; its place on the
            // run's page is kept.
            .filter(|(_, job)| text(job, "status").as_deref() != Some("skipped"))
            .map(|(place, job)| {
                let id = id(job, &request)?;
                Ok(Job {
                    id,
                    name: Tainted::raw(text(job, "name").unwrap_or_default()),
                    url: match &run.url {
                        Some(url) => format!("{}/jobs/{place}", url.trim_end_matches('/')),
                        // With no page for the run, no address is guessed
                        // (a Forgejo may be served below a path): the job
                        // is named.
                        None => format!("{} on {}: run {} job {id}", self.repo, self.host, run.id),
                    },
                })
            })
            .collect()
    }

    fn artifacts(&self, run: &Run) -> Result<Vec<Artifact>, ForgeError> {
        let request = format!("/repos/{}/actions/runs/{}/artifacts", self.repo, run.id);
        self.listed(&request, "artifacts")?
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
