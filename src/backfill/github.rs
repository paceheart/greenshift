//! GitHub Actions, read through its REST API.
//!
//! Requests go through a [`Transport`]: [`Curl`] asks the API with the
//! `curl` program, as history transport asks git, so greenshift carries
//! no HTTP or TLS stack of its own; [`Recorded`] answers from files saved
//! from the API, laid out as its paths, for tests and offline dry runs.

use std::io::Write;
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};

use secrecy::{ExposeSecret, SecretString};
use serde_json::Value;

use super::forge::{Artifact, Fetched, Forge, ForgeError, Job, Run};
use crate::store::CommitId;
use crate::tainted::Tainted;

/// The API GitHub.com serves.
pub const DEFAULT_API: &str = "https://api.github.com";

/// How many items a listing asks for at once: the most GitHub gives.
pub const PER_PAGE: usize = 100;

/// A repository, `OWNER/REPO`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Repo(String);

/// Why text is not a [`Repo`].
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("a repository is OWNER/REPO: letters, digits, '.', '-' and '_', not '.' or '..'")]
pub struct RepoError;

impl std::str::FromStr for Repo {
    type Err = RepoError;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        let part = |part: &str| {
            !part.is_empty()
                && part != "."
                && part != ".."
                && part
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_'))
        };
        match text.split_once('/') {
            Some((owner, name)) if part(owner) && part(name) => Ok(Repo(text.to_owned())),
            _ => Err(RepoError),
        }
    }
}

impl std::fmt::Display for Repo {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

/// An answer to a GET: its HTTP status and body.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Response {
    pub status: u16,
    pub body: Vec<u8>,
}

/// Something that answers GET requests to the API.
pub trait Transport {
    /// GET `request`, a path and query such as `/repos/o/r/actions/runs?page=1`,
    /// following redirects.
    fn get(&self, request: &str) -> Result<Response, ForgeError>;
}

/// GitHub Actions for one repository.
pub struct GitHub<T> {
    transport: T,
    repo: Repo,
    host: String,
    per_page: usize,
}

impl<T: Transport> GitHub<T> {
    /// The repository's Actions on the GitHub at `host` (`github.com`, or
    /// a GitHub Enterprise server's name), asked through `transport`.
    pub fn new(transport: T, repo: Repo, host: &str) -> Self {
        GitHub {
            transport,
            repo,
            host: host.to_owned(),
            per_page: PER_PAGE,
        }
    }

    /// Ask for `per_page` items at a time instead of [`PER_PAGE`].
    pub fn with_per_page(mut self, per_page: usize) -> Self {
        self.per_page = per_page.max(1);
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

    /// Every item of a paged listing at `path`, under `key`.
    fn listing(&self, path: &str, key: &str) -> Result<Vec<Value>, ForgeError> {
        let mut items = Vec::new();
        for page in 1.. {
            let request = format!("{path}?per_page={}&page={page}", self.per_page);
            let mut answer = self.json(&request)?;
            let Some(Value::Array(found)) = answer.get_mut(key).map(Value::take) else {
                return Err(ForgeError::Answer {
                    request,
                    message: format!("no `{key}` list"),
                });
            };
            let last = found.len() < self.per_page;
            items.extend(found);
            if last {
                break;
            }
        }
        Ok(items)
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
        401 => " (set GITHUB_TOKEN to a token that can read the repository's Actions)",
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

impl<T: Transport> Forge for GitHub<T> {
    fn runs(&self) -> Result<Vec<Run>, ForgeError> {
        let path = format!("/repos/{}/actions/runs", self.repo);
        self.listing(&path, "workflow_runs")?
            .iter()
            .map(|run| {
                Ok(Run {
                    id: id(run, &path)?,
                    attempt: run.get("run_attempt").and_then(Value::as_u64).unwrap_or(1),
                    commit: text(run, "head_sha").and_then(|sha| sha.parse::<CommitId>().ok()),
                    branch: text(run, "head_branch").filter(|branch| !branch.is_empty()),
                    tag: None,
                    pushed: text(run, "event").as_deref() == Some("push"),
                    completed: text(run, "status").as_deref() == Some("completed"),
                    cancelled: text(run, "conclusion").as_deref() == Some("cancelled"),
                    created_at: text(run, "created_at").unwrap_or_default(),
                    // A re-run attempt starts after its run was created:
                    // its own start is when its tests ran.
                    started_at: text(run, "run_started_at")
                        .filter(|start| !start.is_empty())
                        .or_else(|| text(run, "created_at"))
                        .unwrap_or_default(),
                    updated_at: text(run, "updated_at").unwrap_or_default(),
                    url: text(run, "html_url"),
                })
            })
            .collect()
    }

    fn jobs(&self, run: &Run) -> Result<Vec<Job>, ForgeError> {
        let path = format!(
            "/repos/{}/actions/runs/{}/attempts/{}/jobs",
            self.repo, run.id, run.attempt
        );
        self.listing(&path, "jobs")?
            .iter()
            // A job its `if:` skipped never ran, and keeps no log.
            .filter(|job| text(job, "conclusion").as_deref() != Some("skipped"))
            .map(|job| {
                let id = id(job, &path)?;
                Ok(Job {
                    id,
                    name: Tainted::raw(text(job, "name").unwrap_or_default()),
                    url: text(job, "html_url").unwrap_or_else(|| {
                        format!(
                            "https://{}/{}/actions/runs/{}/job/{id}",
                            self.host, self.repo, run.id
                        )
                    }),
                })
            })
            .collect()
    }

    fn artifacts(&self, run: &Run) -> Result<Vec<Artifact>, ForgeError> {
        let path = format!("/repos/{}/actions/runs/{}/artifacts", self.repo, run.id);
        self.listing(&path, "artifacts")?
            .iter()
            .map(|artifact| {
                Ok(Artifact {
                    id: id(artifact, &path)?,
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

    fn run_identity(&self, run: &Run) -> String {
        run_identity(&self.host, run.id, run.attempt)
    }

    fn describe(&self) -> String {
        format!("{} on {}", self.repo, self.host)
    }
}

/// The identity of attempt `attempt` at run `id` on the GitHub at `host`,
/// as [`Forge::run_identity`] gives it. Run ids are unique across a GitHub,
/// so the repository is left out: a renamed or transferred repository keeps
/// its runs' keys.
pub fn run_identity(host: &str, id: u64, attempt: u64) -> String {
    format!("github\0{host}\0run\0{id}\0attempt\0{attempt}")
}

/// The identity of the GitHub Actions run attempt the environment `env`
/// is inside, as [`run_identity`] gives it, from `GITHUB_RUN_ID`,
/// `GITHUB_RUN_ATTEMPT` (1 when unset, as backfill takes a run listed with
/// none) and `GITHUB_SERVER_URL` (`https://github.com` when unset); `None`
/// when `GITHUB_RUN_ID` is unset or not a run id: outside Actions.
pub fn actions_run_identity(env: impl Fn(&str) -> Option<std::ffi::OsString>) -> Option<String> {
    let var = |name: &str| {
        env(name)
            .and_then(|value| value.into_string().ok())
            .filter(|value| !value.is_empty())
    };
    let id = var("GITHUB_RUN_ID")?.parse().ok()?;
    let attempt = match var("GITHUB_RUN_ATTEMPT") {
        Some(attempt) => attempt.parse().ok()?,
        None => 1,
    };
    Some(run_identity(&actions_host(env), id, attempt))
}

/// The host of the GitHub the environment `env` is inside, as
/// [`run_identity`] takes it, from `GITHUB_SERVER_URL`
/// (`https://github.com` when unset or empty).
pub fn actions_host(env: impl Fn(&str) -> Option<std::ffi::OsString>) -> String {
    let server = env("GITHUB_SERVER_URL")
        .and_then(|value| value.into_string().ok())
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| "https://github.com".to_owned());
    host_of(&server)
}

/// The GitHub an API URL belongs to: `api.github.com` is `github.com`,
/// and a GitHub Enterprise server's API is on its own host. Host names
/// are case-insensitive, so it is lowercased: it is part of each run's
/// identity, which must not change with how the URL was spelled.
pub fn host_of(api: &str) -> String {
    let rest = api.split_once("://").map_or(api, |(_, rest)| rest);
    let host = rest.split('/').next().unwrap_or(rest).to_ascii_lowercase();
    host.strip_prefix("api.").unwrap_or(&host).to_owned()
}

/// The API, asked with `curl`. A token goes to curl on its standard input,
/// never on its command line, and curl sends it to the API's host only, not
/// to the storage a log or archive download is redirected to. GitHub's API
/// by default; Forgejo's, which takes the same requests but its own
/// headers, with [`Curl::forgejo`].
pub struct Curl {
    api: String,
    token: Option<SecretString>,
    forgejo: bool,
}

/// Why an API URL or token cannot be used.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum CurlError {
    #[error("the API URL must be https://HOST[/PATH], with no credentials, query or fragment")]
    Url,
    #[error("the token holds a character no token has")]
    Token,
}

impl Curl {
    /// Ask the API at `api` (`https://api.github.com`, say), with `token`
    /// if given.
    pub fn new(api: &str, token: Option<SecretString>) -> Result<Curl, CurlError> {
        let rest = api.strip_prefix("https://").ok_or(CurlError::Url)?;
        let host = rest.split('/').next().unwrap_or_default();
        if host.is_empty()
            || rest.contains(['@', '?', '#'])
            || rest.chars().any(|c| c.is_whitespace() || c.is_control())
        {
            return Err(CurlError::Url);
        }
        if let Some(token) = &token {
            let token = token.expose_secret();
            if token.is_empty()
                || !token
                    .chars()
                    .all(|c| c.is_ascii_graphic() && c != '"' && c != '\\')
            {
                return Err(CurlError::Token);
            }
        }
        Ok(Curl {
            api: api.trim_end_matches('/').to_owned(),
            token,
            forgejo: false,
        })
    }

    /// Ask Forgejo's API at `api` (`https://HOST/api/v1`), with `token` if
    /// given, sent as Forgejo takes it: `Authorization: token TOKEN`.
    pub fn forgejo(api: &str, token: Option<SecretString>) -> Result<Curl, CurlError> {
        Ok(Curl {
            forgejo: true,
            ..Curl::new(api, token)?
        })
    }

    /// curl's arguments for GETting `request` into `out`; nothing secret.
    /// `--disable` comes first, so curl reads no `.curlrc`: one there could
    /// turn a 404 into a failure (`fail`) or print the token's header
    /// (`verbose`) into an error message.
    pub(crate) fn args(&self, request: &str, out: &Path) -> Vec<std::ffi::OsString> {
        let mut args: Vec<std::ffi::OsString> = [
            "--disable",
            "--silent",
            "--show-error",
            "--location",
            "--proto",
            "=https",
            "--proto-redir",
            "=https",
            "--retry",
            "3",
            "--max-time",
            "900",
            "--config",
            "-",
            "--write-out",
            "%{http_code}",
            "--output",
        ]
        .iter()
        .map(Into::into)
        .collect();
        args.push(out.into());
        args.push(format!("{}{request}", self.api).into());
        args
    }

    /// The headers curl reads from its standard input, the token's among them.
    pub(crate) fn config(&self) -> String {
        let mut config = if self.forgejo {
            "header = \"Accept: application/json\"\n".to_owned()
        } else {
            "header = \"Accept: application/vnd.github+json\"\n\
             header = \"X-GitHub-Api-Version: 2022-11-28\"\n"
                .to_owned()
        };
        config.push_str(&format!(
            "user-agent = \"greenshift/{}\"\n",
            env!("CARGO_PKG_VERSION")
        ));
        if let Some(token) = &self.token {
            let scheme = if self.forgejo { "token" } else { "Bearer" };
            config.push_str(&format!(
                "header = \"Authorization: {scheme} {}\"\n",
                token.expose_secret()
            ));
        }
        config
    }
}

impl Transport for Curl {
    fn get(&self, request: &str) -> Result<Response, ForgeError> {
        let failed = |message: String| ForgeError::Transport {
            request: request.to_owned(),
            message: Tainted::raw(message),
        };
        let out = tempfile::NamedTempFile::new().map_err(|error| failed(error.to_string()))?;
        let mut child = Command::new("curl")
            .args(self.args(request, out.path()))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|error| failed(format!("could not run curl: {error}")))?;
        let config = self.config();
        let written = child
            .stdin
            .take()
            .map(|mut stdin| stdin.write_all(config.as_bytes()));
        let output = child
            .wait_with_output()
            .map_err(|error| failed(format!("curl: {error}")))?;
        if let Some(Err(error)) = written {
            return Err(failed(format!("could not give curl its headers: {error}")));
        }
        if !output.status.success() {
            return Err(failed(format!(
                "curl failed ({}): {}",
                output.status,
                String::from_utf8_lossy(&output.stderr).trim()
            )));
        }
        let status = String::from_utf8_lossy(&output.stdout)
            .trim()
            .parse()
            .map_err(|_| failed("curl gave no HTTP status".to_owned()))?;
        let body = std::fs::read(out.path()).map_err(|error| failed(error.to_string()))?;
        Ok(Response { status, body })
    }
}

/// Answers saved from the API, one file per request: the request's path
/// under the directory, with `@` and the query after the last part when
/// there is one (`repos/o/r/actions/runs@per_page=100&page=1`), or with
/// `@` alone when the path is also a directory of answers to requests
/// below it (`repos/o/r/actions/runs/7@`, beside `runs/7/jobs`). A request
/// with no file is answered 404, as GitHub answers for a log it no longer
/// keeps.
pub struct Recorded {
    dir: PathBuf,
}

impl Recorded {
    pub fn new(dir: &Path) -> Recorded {
        Recorded {
            dir: dir.to_owned(),
        }
    }
}

impl Transport for Recorded {
    fn get(&self, request: &str) -> Result<Response, ForgeError> {
        let (path, query) = request.split_once('?').unwrap_or((request, ""));
        let relative = Path::new(path.trim_start_matches('/'));
        if !relative
            .components()
            .all(|part| matches!(part, Component::Normal(_)))
        {
            return Err(answer_error(request, "not a path under the recording"));
        }
        let mut file = self.dir.join(relative);
        if !query.is_empty() || file.is_dir() {
            let mut name = file.file_name().unwrap_or_default().to_owned();
            name.push(format!("@{query}"));
            file.set_file_name(name);
        }
        match std::fs::read(&file) {
            Ok(body) => Ok(Response { status: 200, body }),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Response {
                status: 404,
                body: Vec::new(),
            }),
            Err(error) => Err(ForgeError::Transport {
                request: request.to_owned(),
                message: Tainted::raw(format!("{}: {error}", Tainted::from(file.as_path()))),
            }),
        }
    }
}

#[cfg(test)]
mod tests;
