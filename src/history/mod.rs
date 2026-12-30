//! Durable history snapshots. Git is canonical; a CI cache is an optional copy.

use std::collections::BTreeMap;
use std::ffi::{OsStr, OsString};
use std::fs::{self, File};
use std::io::{Read, Write};
use std::num::NonZeroUsize;
use std::path::Path;
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc,
};
use std::time::{Duration, Instant};

#[cfg(unix)]
use secrecy::ExposeSecret;
use secrecy::SecretString;
use tempfile::TempDir;

mod manifest;
mod outcome;
mod published;
pub mod snapshot;
pub mod workflow_run;
pub use outcome::{GroupOverlap, MergeReport, PendingOutcome, PublishOutcome, RestoreOutcome};
pub use workflow_run::PullRequestRun;

/// The portable history protocol's canonical reference.
pub const HISTORY_REF: &str = "refs/greenshift/history";
/// Where a branch run is saved as pending history, under its run's history id.
pub const PENDING_REF_PREFIX: &str = "refs/greenshift/pending/";
/// Where a pull request's workflow run, saved by a trusted `workflow_run`
/// job, is pending, under its run id and attempt (issue #73).
pub const PENDING_PR_REF_PREFIX: &str = "refs/greenshift/pending-pr/";
/// The GitHub host a pending pull request run is keyed on when none is
/// given: `github.com`, as `GITHUB_SERVER_URL` defaults to.
pub const DEFAULT_FORGE_HOST: &str = "github.com";
/// How long a pending ref that cannot fold in is kept, from its commit,
/// before a default-branch publish deletes it (issue #81).
pub const DEFAULT_PENDING_TTL_DAYS: u32 = 14;
/// [`DEFAULT_PENDING_TTL_DAYS`] as a duration.
pub const DEFAULT_PENDING_TTL: Duration =
    Duration::from_secs(DEFAULT_PENDING_TTL_DAYS as u64 * 86_400);
/// How many times a canonical publish tries its compare-and-swap before it
/// fails, leaving its runs for a re-run of the job to publish (issue #30).
pub const PUBLISH_ATTEMPTS: usize = 4;
/// The waits in seconds before each attempt but the first, as
/// [`PublishBackoff::default`] takes them before jitter.
const PUBLISH_DELAY_SECS: [u64; PUBLISH_ATTEMPTS - 1] = [1, 2, 4];
/// The one file of a pending run's commit, and of history published by a
/// release before the manifest: a gzipped SQLite snapshot.
const BLOB: &str = "history.sqlite.gz";
/// The most encoded bytes one published chunk holds, before compression,
/// unless [`Remote::with_chunk_bytes`] says otherwise.
pub const DEFAULT_CHUNK_BYTES: NonZeroUsize = NonZeroUsize::new(4 << 20).unwrap();
const TIMEOUT: Duration = Duration::from_secs(60);

/// Inherited git variables that only choose which certificate authorities
/// git trusts. CI runners behind a private CA set them for every job; without
/// them every HTTPS history operation fails verification.
const KEPT_GIT_VARS: [&str; 2] = ["GIT_SSL_CAINFO", "GIT_SSL_CAPATH"];

/// The inherited environment variables removed from every git child.
///
/// Git's inherited configuration can run hooks, redirect object stores, or
/// install remote helpers. Only the isolated transport owns its state, except
/// for the CA trust in `KEPT_GIT_VARS`. Windows environment names are
/// case-insensitive, so there `Git_Dir` is `GIT_DIR` to git and is matched
/// without regard to case.
fn scrubbed_git_vars(
    keys: impl IntoIterator<Item = std::ffi::OsString>,
) -> Vec<std::ffi::OsString> {
    scrubbed_git_vars_with_case(keys, cfg!(windows))
}

fn scrubbed_git_vars_with_case(
    keys: impl IntoIterator<Item = std::ffi::OsString>,
    case_insensitive: bool,
) -> Vec<std::ffi::OsString> {
    keys.into_iter()
        .filter(|key| {
            let key = key.to_string_lossy();
            let key = if case_insensitive {
                key.to_ascii_uppercase()
            } else {
                key.into_owned()
            };
            key.starts_with("GIT_") && !KEPT_GIT_VARS.contains(&key.as_str())
        })
        .collect()
}

/// Failure to transport or validate history. Callers decide whether to warn.
#[derive(Debug, thiserror::Error)]
pub enum HistoryError {
    #[error("history operation cancelled")]
    Cancelled,
    #[error("history configuration: {0}")]
    Usage(&'static str),
    /// The artifact given is not one the operation accepts.
    #[error("history artifact: {0}")]
    Artifact(&'static str),
    #[error("history: {0}")]
    Invalid(&'static str),
    /// Part of the published history could not be had, so none was used.
    #[error("history: the published history is incomplete: {0}")]
    Incomplete(String),
    #[error("history: it is published in format {format}, which this greenshift does not read; upgrade greenshift")]
    Format { format: u64 },
    #[error("history I/O: {0}")]
    Io(#[from] std::io::Error),
    #[error("history text: {0}")]
    Utf8(#[from] std::str::Utf8Error),
    #[error(transparent)]
    Snapshot(#[from] snapshot::SnapshotError),
    #[error(transparent)]
    Store(#[from] crate::store::StoreError),
    #[error("history: {reference} already holds something other than this run's snapshot; it was left as it was")]
    Conflict { reference: Box<str> },
    #[error("history: git operation failed ({status})")]
    Git {
        status: ExitStatus,
        lease_rejected: bool,
    },
    #[error(
        "history: another update moved {HISTORY_REF}, or a pending ref this publish would delete, first on each of {attempts} attempts, so {} not published; re-run this job to publish it",
        unpublished_runs(.unpublished)
    )]
    Contended {
        attempts: usize,
        /// The artifact's runs the last attempt would have added to
        /// history as it was last read.
        unpublished: Box<[String]>,
    },
}

/// `runs`, history ids, named for [`HistoryError::Contended`]: the first
/// few, and how many more.
fn unpublished_runs(runs: &[String]) -> String {
    const SHOWN: usize = 3;
    match runs {
        [] => "this publish's update was".to_owned(),
        [run] => format!("run {run} was"),
        _ if runs.len() <= SHOWN => format!("runs {} were", runs.join(", ")),
        _ => format!(
            "runs {} and {} more were",
            runs[..SHOWN].join(", "),
            runs.len() - SHOWN
        ),
    }
}

/// The waits before a canonical publish's second and later attempts at its
/// compare-and-swap: one fewer than its attempts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PublishBackoff {
    delays: [Duration; PUBLISH_ATTEMPTS - 1],
    jitter: bool,
}

impl Default for PublishBackoff {
    /// About 1, 2 and 4 seconds, each jittered to between half and one and
    /// a half times that, so publishers that lost together part: four
    /// attempts in all, as [`PUBLISH_ATTEMPTS`] says.
    fn default() -> Self {
        Self {
            delays: PUBLISH_DELAY_SECS.map(Duration::from_secs),
            jitter: true,
        }
    }
}

impl PublishBackoff {
    /// [`PUBLISH_ATTEMPTS`] attempts, `delay` apart exactly.
    pub fn fixed(delay: Duration) -> Self {
        Self {
            delays: [delay; PUBLISH_ATTEMPTS - 1],
            jitter: false,
        }
    }

    /// The wait after losing attempt `attempt` (counted from 1), or `None`
    /// after the last one. `fraction`, in `[0, 1)`, places a jittered wait
    /// between half and one and a half times its delay.
    fn delay(&self, attempt: usize, fraction: f64) -> Option<Duration> {
        let delay = *self.delays.get(attempt.checked_sub(1)?)?;
        Some(if self.jitter {
            delay / 2 + delay.mul_f64(fraction)
        } else {
            delay
        })
    }
}

/// A fraction in `[0, 1)` that differs from one process to another, for
/// jitter: no cryptographic strength is wanted.
fn jitter_fraction() -> f64 {
    use std::hash::BuildHasher;
    let bits = std::collections::hash_map::RandomState::new().hash_one(Instant::now());
    (bits >> 11) as f64 / (1u64 << 53) as f64
}

impl HistoryError {
    pub fn is_cancelled(&self) -> bool {
        matches!(
            self,
            Self::Cancelled | Self::Snapshot(snapshot::SnapshotError::Cancelled)
        )
    }
    /// Configuration mistakes and unacceptable artifacts are usage errors,
    /// unlike unavailable storage.
    pub fn is_usage(&self) -> bool {
        matches!(self, Self::Usage(_) | Self::Artifact(_))
    }
    /// A create-only ref already holds something else: neither unavailable
    /// storage nor a usage mistake, and never overwritten.
    pub fn is_conflict(&self) -> bool {
        matches!(self, Self::Conflict { .. })
    }
    /// Every attempt at a canonical publish lost its compare-and-swap: the
    /// publish failed, and its runs are nowhere else to be folded in later.
    pub fn is_contended(&self) -> bool {
        matches!(self, Self::Contended { .. })
    }
}

impl From<&'static str> for HistoryError {
    fn from(message: &'static str) -> Self {
        Self::Invalid(message)
    }
}

impl From<tempfile::PersistError> for HistoryError {
    fn from(error: tempfile::PersistError) -> Self {
        Self::Io(error.error)
    }
}

fn error(cause: impl Into<HistoryError>) -> HistoryError {
    cause.into()
}

/// Validate syntax without filesystem or network access. Local plain paths are
/// passed to Git only after canonicalization by [`Remote::new`].
pub fn validate_remote_argument(url: &str) -> Result<(), HistoryError> {
    let invalid = |message| HistoryError::Usage(message);
    if url.is_empty() || url.starts_with('-') || url.chars().any(char::is_control) {
        return Err(invalid("invalid history remote"));
    }
    let windows_drive = cfg!(windows)
        && url.as_bytes().get(1) == Some(&b':')
        && url
            .as_bytes()
            .get(2)
            .is_some_and(|b| matches!(b, b'/' | b'\\'));
    if url.contains("://")
        && !["https://", "http://", "file://"]
            .iter()
            .any(|prefix| url.starts_with(prefix))
    {
        return Err(invalid("unsupported history remote protocol"));
    }
    if !url.contains("://") && url.contains(':') && !windows_drive {
        return Err(invalid("unsupported history remote syntax"));
    }
    if let Some((_, authority)) = url.split_once("://") {
        if authority
            .split('/')
            .next()
            .unwrap_or_default()
            .contains('@')
        {
            return Err(invalid("history remote must not embed credentials"));
        }
    }
    Ok(())
}

/// One isolated git transport, with no repository checkout or inherited hooks.
pub struct Remote {
    scratch: TempDir,
    url: String,
    token: Option<SecretString>,
    /// `-c` arguments carrying the caller's own CA trust settings into the isolated git.
    ca_config: Vec<OsString>,
    timeout: Duration,
    cancellation: Arc<AtomicBool>,
    chunk_bytes: NonZeroUsize,
}

/// Git settings that only choose which certificate authorities git trusts. The isolated
/// transport ignores the caller's system and global gitconfig, so a CA trusted only there
/// is carried in explicitly. Repository-local config is never read: the repository is
/// untrusted input.
const KEPT_GIT_CONFIG: [&str; 2] = ["http.sslCAInfo", "http.sslCAPath"];

/// `-c key=value` arguments for each `KEPT_GIT_CONFIG` key the caller's gitconfig sets.
/// `read(scope, key)` answers from the `global` or `system` scope: `None` where it leaves
/// the key unset, `Some(None)` where git reads its value as unset. The higher scope that
/// sets the key wins, as in git, and the system file is not consulted when the caller's
/// git skips it (`skip_system`).
fn inherited_ca_config(
    skip_system: bool,
    read: impl Fn(&str, &str) -> Option<Option<OsString>>,
) -> Vec<OsString> {
    KEPT_GIT_CONFIG
        .iter()
        .filter_map(|key| {
            let value = read("global", key)
                .or_else(|| (!skip_system).then(|| read("system", key)).flatten())??;
            let mut setting = OsString::from(format!("{key}="));
            setting.push(value);
            Some([OsString::from("-c"), setting])
        })
        .flatten()
        .collect()
}

/// Whether the caller's git skips the system gitconfig: `GIT_CONFIG_NOSYSTEM` is a git
/// boolean. A value git rejects makes the caller's git fail, so it skips here as well.
fn skips_system_config(nosystem: Option<&OsStr>) -> bool {
    nosystem.is_some_and(|value| {
        let value = value.to_string_lossy().to_ascii_lowercase();
        !matches!(value.as_str(), "" | "false" | "no" | "off") && !is_git_zero(&value)
    })
}

/// Whether git reads the lowercased `value` as the integer zero: C `strtoimax` in base 0
/// (leading whitespace, a sign, a `0x` or `0b` prefix), then an optional `k`/`m`/`g` unit.
fn is_git_zero(value: &str) -> bool {
    let value = value.trim_start_matches([' ', '\t', '\n', '\x0b', '\x0c', '\r']);
    let value = value.strip_prefix(['+', '-']).unwrap_or(value);
    let value = value.strip_suffix(['k', 'm', 'g']).unwrap_or(value);
    let digits = ["0x", "0b"]
        .iter()
        .find_map(|prefix| value.strip_prefix(prefix))
        .unwrap_or(value);
    !digits.is_empty() && digits.bytes().all(|digit| digit == b'0')
}

/// Reads one key from the caller's own gitconfig in one scope, outside any repository.
fn caller_git_config(scope: &str, key: &str) -> Option<Option<OsString>> {
    let outside = tempfile::tempdir().ok()?;
    git_config_value(|| Command::new("git"), outside.path(), scope, key)
}

/// One key's value in one scope, as git uses it: `None` if the scope leaves the key unset,
/// `Some(None)` if git reads the value as unset (a missing `:(optional)` path). A set but
/// empty value is `Some(Some(""))`: it overrides a lower scope, as in git. Every scope is
/// read and only `scope`'s entries are kept, because `git config --global` alone reads just
/// `~/.gitconfig` once it exists, where git also reads the XDG file before it. A value git
/// cannot expand at all (`~nobody/ca.pem`) is kept as written, so the isolated git refuses
/// it as the caller's git does. The exception is a `~/` path when the caller has no HOME:
/// the isolated git expands it against its own scratch HOME instead of refusing it.
///
/// The last value wins, and a missing optional path there leaves the key unset, so the raw
/// value is read first and then expanded as a path; `--type=path` on the read itself would
/// skip a missing optional path and answer with an earlier value. Git also aborts on an
/// earlier or lower-scope value it cannot expand; that is not mirrored here.
fn git_config_value(
    git: impl Fn() -> Command,
    outside: &Path,
    scope: &str,
    key: &str,
) -> Option<Option<OsString>> {
    let entries = run_git_config(
        git(),
        outside,
        ["--includes", "--show-scope", "-z", "--get-all", key].map(OsStr::new),
    )
    .ok()?;
    let mut fields = entries.split(|&byte| byte == 0);
    let mut raw = None;
    while let (Some(found), Some(value)) = (fields.next(), fields.next()) {
        if found == scope.as_bytes() {
            raw = Some(value);
        }
    }
    let raw = os_string(raw?.to_vec())?;
    let mut default = OsString::from("--default=");
    default.push(&raw);
    // An absent file holds no keys, so git answers with the default, expanded.
    let none = outside.join("none");
    let expand = [
        OsStr::new("--file"),
        none.as_os_str(),
        OsStr::new("--type=path"),
        &default,
        OsStr::new("--get"),
        OsStr::new("greenshift.ca"),
    ];
    // Status 1 is the key not found: the default expanded to nothing.
    Some(match run_git_config(git(), outside, expand) {
        Ok(mut path) => {
            path.pop_if(|last| *last == b'\n');
            Some(os_string(path).unwrap_or(raw))
        }
        Err(Some(1)) => None,
        Err(_) => Some(raw),
    })
}

/// `git config` with `args`, following includes as git does, run in the empty directory
/// `outside`. Discovery stops there, so no repository (e.g. a checkout holding TMPDIR) can
/// satisfy an `includeIf` or otherwise reach the read. A failure carries git's exit status.
fn run_git_config<'a>(
    mut git: Command,
    outside: &Path,
    args: impl IntoIterator<Item = &'a OsStr>,
) -> Result<Vec<u8>, Option<i32>> {
    let output = git
        .current_dir(outside)
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        // `git config` alone reads a legacy GIT_CONFIG as its file, refusing a scope.
        .env_remove("GIT_CONFIG")
        // A parent holding the list separator cannot be a ceiling, so nothing is read.
        .env(
            "GIT_CEILING_DIRECTORIES",
            std::env::join_paths([outside.parent().ok_or(None)?]).map_err(|_| None)?,
        )
        .arg("config")
        .args(args)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .map_err(|_| None)?;
    if !output.status.success() {
        return Err(output.status.code());
    }
    Ok(output.stdout)
}

fn os_string(bytes: Vec<u8>) -> Option<OsString> {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStringExt;
        Some(OsString::from_vec(bytes))
    }
    #[cfg(not(unix))]
    String::from_utf8(bytes).ok().map(OsString::from)
}

// A git operation owns the entire helper process group, not just its immediate
// process. Early errors and timeout must not leave network transports running.
struct GitChild {
    child: Child,
    complete: bool,
}

impl Drop for GitChild {
    fn drop(&mut self) {
        if !self.complete {
            #[cfg(unix)]
            {
                // SAFETY: this child was spawned in its own process group; the
                // negative pid addresses that group, never our caller's group.
                unsafe {
                    libc::kill(-(self.child.id() as i32), libc::SIGKILL);
                }
            }
            #[cfg(not(unix))]
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}

impl Remote {
    /// HTTPS, unauthenticated HTTP, and local git remotes are supported. Tokens are optional,
    /// supplied only through GREENSHIFT_HISTORY_TOKEN, never command arguments.
    pub fn new(url: &str) -> Result<Self, HistoryError> {
        Self::new_cancellable(url, Arc::new(AtomicBool::new(false)))
    }

    /// The caller owns interruption policy. This library never installs signal
    /// handlers; cancellation drops the owned Git process group at the next poll.
    pub fn new_cancellable(url: &str, cancellation: Arc<AtomicBool>) -> Result<Self, HistoryError> {
        if cancellation.load(Ordering::SeqCst) {
            return Err(HistoryError::Cancelled);
        }
        validate_remote_argument(url)?;
        let token = std::env::var("GREENSHIFT_HISTORY_TOKEN")
            .ok()
            .filter(|s| !s.is_empty())
            .map(SecretString::from);
        if token.is_some() && url.starts_with("http://") {
            return Err(HistoryError::Usage(
                "history token authentication requires HTTPS",
            ));
        }
        let url = if !url.contains("://") {
            fs::canonicalize(url)
                .map_err(error)?
                .to_string_lossy()
                .into_owned()
        } else {
            url.to_owned()
        };
        let remote = Self {
            scratch: tempfile::tempdir().map_err(error)?,
            url,
            token,
            ca_config: inherited_ca_config(
                skips_system_config(std::env::var_os("GIT_CONFIG_NOSYSTEM").as_deref()),
                caller_git_config,
            ),
            timeout: TIMEOUT,
            cancellation,
            chunk_bytes: DEFAULT_CHUNK_BYTES,
        };
        remote.git(["init", "--bare", "."], None)?;
        Ok(remote)
    }

    /// Publish chunks of at most `chunk_bytes` encoded bytes each. A reader
    /// needs no such setting: the manifest lists what was written.
    pub fn with_chunk_bytes(mut self, chunk_bytes: NonZeroUsize) -> Self {
        self.chunk_bytes = chunk_bytes;
        self
    }

    fn git<I, S>(&self, args: I, input: Option<&[u8]>) -> Result<Vec<u8>, HistoryError>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        self.check_cancelled()?;
        self.git_program(OsStr::new("git"), args, input)
    }

    // An explicit process boundary permits fault injection without changing a
    // process-global PATH or exposing a configurable executable to CI data.
    fn git_program<I, S>(
        &self,
        program: &OsStr,
        args: I,
        input: Option<&[u8]>,
    ) -> Result<Vec<u8>, HistoryError>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        self.check_cancelled()?;
        let stdout = tempfile::tempfile().map_err(error)?;
        let stderr = tempfile::tempfile().map_err(error)?;
        // A file-backed stdin removes the pipe write that could block before
        // the child supervision timeout began. History payloads have no size cap.
        let mut stdin = tempfile::tempfile().map_err(error)?;
        if let Some(data) = input {
            stdin.write_all(data).map_err(error)?;
            use std::io::{Seek, SeekFrom};
            stdin.seek(SeekFrom::Start(0)).map_err(error)?;
        }
        let mut cmd = Command::new(program);
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            cmd.process_group(0);
        }
        for key in scrubbed_git_vars(std::env::vars_os().map(|(key, _)| key)) {
            cmd.env_remove(key);
        }
        cmd.current_dir(self.scratch.path())
            .env("HOME", self.scratch.path())
            .env("XDG_CONFIG_HOME", self.scratch.path())
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_TERMINAL_PROMPT", "0")
            .env_remove("SSH_ASKPASS")
            .env_remove("SSH_ASKPASS_REQUIRE")
            .env("GIT_AUTHOR_NAME", "greenshift")
            .env("GIT_AUTHOR_EMAIL", "greenshift@localhost")
            .env("GIT_COMMITTER_NAME", "greenshift")
            .env("GIT_COMMITTER_EMAIL", "greenshift@localhost")
            .args([
                "-c",
                "core.hooksPath=/dev/null",
                "-c",
                "protocol.ext.allow=never",
                "-c",
                "http.followRedirects=false",
            ])
            .args(&self.ca_config)
            .args(args)
            .stdin(Stdio::from(stdin))
            .stdout(stdout.try_clone().map_err(error)?)
            .stderr(stderr.try_clone().map_err(error)?);
        if let Some(token) = &self.token {
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let askpass = self.scratch.path().join("askpass");
                fs::write(&askpass, "#!/bin/sh\ncase \"$1\" in *Username*) echo x-access-token;; *) printf '%s' \"$GREENSHIFT_HISTORY_TOKEN\";; esac\n").map_err(error)?;
                fs::set_permissions(&askpass, fs::Permissions::from_mode(0o700)).map_err(error)?;
                cmd.env("GIT_ASKPASS", askpass)
                    .env("GREENSHIFT_HISTORY_TOKEN", token.expose_secret());
            }
            #[cfg(not(unix))]
            {
                let _ = token;
                return Err(error(
                    "history token authentication is not supported on this platform",
                ));
            }
        }
        self.check_cancelled()?;
        let mut process = GitChild {
            child: cmd.spawn().map_err(error)?,
            complete: false,
        };
        let started = Instant::now();
        let status = loop {
            self.check_cancelled()?;
            if let Some(status) = process.child.try_wait().map_err(error)? {
                break status;
            }
            if started.elapsed() > self.timeout {
                return Err(error("git operation timed out"));
            }
            if stderr.metadata().map_err(error)?.len() > 1024 * 1024 {
                return Err(error("git diagnostics exceed size limit"));
            }
            std::thread::sleep(Duration::from_millis(20));
        };
        if stderr.metadata().map_err(error)?.len() > 1024 * 1024 {
            return Err(error("git diagnostics exceed size limit"));
        }
        use std::io::{Seek, SeekFrom};
        let mut stdout = stdout;
        stdout.seek(SeekFrom::Start(0)).map_err(error)?;
        let mut output = Vec::new();
        stdout.read_to_end(&mut output).map_err(error)?;
        if !status.success() {
            // Inspect only a narrow porcelain status. Never retain or display
            // raw diagnostics, because a remote can reflect credentials.
            let lease_rejected = std::str::from_utf8(&output).ok().is_some_and(|output| {
                output.lines().any(|line| {
                    line.starts_with("!\t")
                        && (line.ends_with("\t[rejected] (stale info)")
                            || line.ends_with("\t[remote rejected] (failed to update ref)")
                            || line.ends_with("\t[remote rejected] (incorrect old value provided)")
                            || line.ends_with("\t[remote rejected] (reference already exists)")
                            || line.ends_with("\t[remote rejected] (atomic transaction failed)"))
                })
            });
            return Err(HistoryError::Git {
                status,
                lease_rejected,
            });
        }
        process.complete = true;
        Ok(output)
    }

    fn check_cancelled(&self) -> Result<(), HistoryError> {
        if self.cancellation.load(Ordering::SeqCst) {
            Err(HistoryError::Cancelled)
        } else {
            Ok(())
        }
    }

    /// Exact current ref identity, used as the stock cache action's key.
    pub fn head(&self) -> Result<Option<String>, HistoryError> {
        self.ref_oid(HISTORY_REF)
    }

    /// The object at exactly `wanted` on the remote, of whatever type, if
    /// the ref is there.
    fn ref_oid(&self, wanted: &str) -> Result<Option<String>, HistoryError> {
        let bytes = self.git(["ls-remote", "--refs", &self.url, wanted], None)?;
        let text = std::str::from_utf8(&bytes).map_err(error)?;
        let mut found = None;
        for line in text.lines() {
            let Some((oid, reference)) = line.split_once('\t') else {
                continue;
            };
            if reference != wanted {
                continue;
            }
            if oid.len() == 64 {
                return Err(error("SHA-256 history remotes are not supported"));
            }
            if !valid_oid(oid) || found.is_some() {
                return Err(error("invalid remote history identity"));
            }
            found = Some(oid.to_owned());
        }
        Ok(found)
    }

    fn fetch(&self, oid: &str) -> Result<(), HistoryError> {
        self.git(["fetch", "--no-tags", "--depth=1", &self.url, oid], None)?;
        Ok(())
    }

    /// Write the one gzipped snapshot a commit already fetched holds to `path`.
    fn read_fetched(&self, oid: &str, path: &Path) -> Result<(), HistoryError> {
        let tree = self.git(["ls-tree", oid], None)?;
        let tree = std::str::from_utf8(&tree).map_err(error)?;
        let parts: Vec<_> = tree.split_whitespace().collect();
        if parts.len() != 4
            || parts[0] != "100644"
            || parts[1] != "blob"
            || parts[3] != BLOB
            || !valid_oid(parts[2])
        {
            return Err(error(
                "history commit must contain exactly one regular snapshot",
            ));
        }
        let bytes = self.git(["cat-file", "blob", parts[2]], None)?;
        decompress(&bytes, path)?;
        snapshot::validate_published(path).map_err(error)
    }

    /// Restore canonical history, optionally using the exact immutable cache
    /// copy. A missing ref does not treat an arbitrary cached DB as canonical.
    /// A committed restore includes a report: excluded incoming groups and
    /// retained local grouping limitations are not full recovery.
    pub fn restore(&self, db: &Path, cache: Option<&Path>) -> Result<RestoreOutcome, HistoryError> {
        check_restore_destination(db)?;
        let Some(oid) = self.head()? else {
            return Ok(RestoreOutcome::Missing);
        };
        let parent = db
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        fs::create_dir_all(parent).map_err(error)?;
        let stage = tempfile::NamedTempFile::new_in(parent).map_err(error)?;
        let hit = cache.is_some_and(|dir| match self.cached(dir, &oid, stage.path()) {
            Ok(()) => true,
            Err(err) => {
                if dir.join(&oid).symlink_metadata().is_ok() {
                    eprintln!("greenshift: ⚠ cached history rejected: {err}");
                }
                false
            }
        });
        if !hit {
            self.read_published(&oid, stage.path())?;
        }
        self.check_cancelled()?;
        let report = self.persist_restore(stage, db)?;
        Ok(RestoreOutcome::Restored(report))
    }

    // Existing databases are updated through their SQLite inode. A missing
    // destination is created without clobbering a concurrent creator.
    fn persist_restore(
        &self,
        stage: tempfile::NamedTempFile,
        db: &Path,
    ) -> Result<MergeReport, HistoryError> {
        self.persist_restore_using(stage, db, create_restore, |path| fs::symlink_metadata(path))
    }

    fn persist_restore_using(
        &self,
        mut stage: tempfile::NamedTempFile,
        db: &Path,
        mut create: impl FnMut(tempfile::NamedTempFile, &Path) -> Result<File, tempfile::PersistError>,
        mut inspect: impl FnMut(&Path) -> std::io::Result<fs::Metadata>,
    ) -> Result<MergeReport, HistoryError> {
        loop {
            check_restore_destination(db)?;
            self.check_cancelled()?;
            match inspect(db) {
                Ok(_) => {
                    return snapshot::restore_existing(db, stage.path(), || {
                        self.cancellation.load(Ordering::SeqCst)
                    })
                    .map_err(error)
                }
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => (),
                Err(err) => return Err(error(err)),
            }
            self.check_cancelled()?;
            match create(stage, db) {
                Ok(_) => return Ok(MergeReport::default()),
                Err(err) if err.error.kind() == std::io::ErrorKind::AlreadyExists => {
                    stage = err.file
                }
                Err(err) => return Err(error(err)),
            }
        }
    }

    /// Publish validated data, comparing the expected old identity. A rejected
    /// update waits out [`PublishBackoff::default`]'s next delay, then
    /// refetches and merges again; once every attempt is rejected the
    /// publish fails with [`HistoryError::Contended`], naming the runs it
    /// could not publish, and saves them nowhere else. Neither concurrent
    /// saves nor caching serialize this operation. The outcome identifies
    /// whole incoming groups excluded by report overlap; committing the
    /// candidate does not promise those source groups are durable.
    pub fn publish(
        &self,
        artifact: &Path,
        cache: Option<&Path>,
    ) -> Result<PublishOutcome, HistoryError> {
        self.publish_folding(
            artifact,
            cache,
            None,
            DEFAULT_FORGE_HOST,
            DEFAULT_PENDING_TTL,
            &PublishBackoff::default(),
        )
    }

    /// [`Self::publish`], also folding in the runs saved as pending history
    /// when the repository's `default_branch` is given. Each pending ref is
    /// fetched and validated; it folds in only if it holds exactly the one
    /// run its name says, and that run does not claim `default_branch`: a
    /// pending run's branch is the pusher's unverified claim, and only the
    /// default branch's own publish adds its runs. The same atomic push that
    /// compare-and-swaps the history ref deletes exactly the pending refs
    /// folded in, each still where it was read, so a lost compare-and-swap
    /// deletes none. Any other pending ref is skipped with a warning; it is
    /// deleted in that same push, leased the same way, once its commit was
    /// committed `pending_ttl` or longer ago, and otherwise left in place.
    /// `backoff` sets the waits between the [`PUBLISH_ATTEMPTS`]
    /// compare-and-swap attempts.
    ///
    /// Pull request runs pending at [`PENDING_PR_REF_PREFIX`] fold in the
    /// same way, except that a ref's run must have been recorded in the
    /// workflow run attempt its name gives, on the GitHub at `forge_host`,
    /// rather than have the history id it names.
    pub fn publish_folding(
        &self,
        artifact: &Path,
        cache: Option<&Path>,
        default_branch: Option<&str>,
        forge_host: &str,
        pending_ttl: Duration,
        backoff: &PublishBackoff,
    ) -> Result<PublishOutcome, HistoryError> {
        snapshot::validate(artifact).map_err(error)?;
        let current = self.scratch.path().join("current.sqlite");
        let candidate = self.scratch.path().join("candidate.sqlite");
        let mut old = self.head()?;
        let mut attempt = 1;
        loop {
            let (published, report) = if let Some(oid) = &old {
                self.fetch_with_parents(oid)?;
                let published = self.read_fetched_published(oid, &current)?;
                let report = snapshot::merge(&current, artifact, &candidate).map_err(error)?;
                (published, report)
            } else {
                snapshot::snapshot(artifact, &candidate).map_err(error)?;
                (published::Published::default(), MergeReport::default())
            };
            let Pending { folded, expired } = match default_branch {
                Some(branch) => self.fold_pending(&candidate, branch, forge_host, pending_ttl)?,
                None => Pending::default(),
            };
            let deleted: Vec<_> = folded
                .iter()
                .chain(expired.iter().map(|(deletion, _)| deletion))
                .collect();
            let committed = self.commit_published(published, &candidate)?;
            let oid = &committed.commit;
            let mut push = vec!["push".to_owned(), "--porcelain".to_owned()];
            if !deleted.is_empty() {
                push.push("--atomic".to_owned());
            }
            push.push(format!(
                "--force-with-lease={HISTORY_REF}:{}",
                old.as_deref().unwrap_or("")
            ));
            for (reference, pending) in &deleted {
                push.push(format!("--force-with-lease={reference}:{pending}"));
            }
            push.push(self.url.clone());
            push.push(format!("{oid}:{HISTORY_REF}"));
            push.extend(deleted.iter().map(|(reference, _)| format!(":{reference}")));
            match self.git(&push, None) {
                Ok(_) => {
                    for (_, warning) in &expired {
                        eprintln!("{warning}");
                    }
                    if let Some(dir) = cache {
                        if let Err(err) = self.write_cache(dir, &committed) {
                            eprintln!(
                                "greenshift: ⚠ history published, but cache copy failed: {err}"
                            );
                        }
                    }
                    return Ok(PublishOutcome::new(committed.commit, report));
                }
                Err(
                    err @ HistoryError::Git {
                        lease_rejected: true,
                        ..
                    },
                ) => {
                    if !self.moved(old.as_deref(), &deleted)? {
                        return Err(err);
                    }
                    let Some(delay) = backoff.delay(attempt, jitter_fraction()) else {
                        // Naming the runs is best-effort: failing to read
                        // them must not turn this failed publish into a
                        // storage warning that exits 0.
                        let unpublished = runs_left_unpublished(
                            artifact,
                            &candidate,
                            old.is_some().then_some(current.as_path()),
                        )
                        .unwrap_or_else(|err| {
                            eprintln!("greenshift: ⚠ could not name the unpublished runs: {err}");
                            Box::default()
                        });
                        return Err(HistoryError::Contended {
                            attempts: attempt,
                            unpublished,
                        });
                    };
                    self.pause(delay)?;
                    attempt += 1;
                    old = self.head()?;
                }
                Err(err) => return Err(err),
            }
        }
    }

    /// Whether the history ref has moved off `old`, or a pending ref in
    /// `leased` off the object it was leased at: a rejected push lost a race
    /// only then, and otherwise met storage trouble.
    fn moved(&self, old: Option<&str>, leased: &[&(String, String)]) -> Result<bool, HistoryError> {
        if self.head()?.as_deref() != old {
            return Ok(true);
        }
        for (reference, pending) in leased {
            if self.ref_oid(reference)?.as_deref() != Some(pending.as_str()) {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Wait `delay`, unless cancelled first.
    fn pause(&self, delay: Duration) -> Result<(), HistoryError> {
        let until = Instant::now() + delay;
        loop {
            self.check_cancelled()?;
            let left = until.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Ok(());
            }
            std::thread::sleep(left.min(Duration::from_millis(20)));
        }
    }

    /// Merge into `candidate` each pending run, a branch push's or a pull
    /// request's, that may fold in under `default_branch`, skipping every
    /// other pending ref: one committed `ttl` or longer ago is to be
    /// deleted, and any other is warned of and left in place.
    fn fold_pending(
        &self,
        candidate: &Path,
        default_branch: &str,
        forge_host: &str,
        ttl: Duration,
    ) -> Result<Pending, HistoryError> {
        let listed = self.git(
            [
                "ls-remote",
                "--refs",
                &self.url,
                &format!("{PENDING_REF_PREFIX}*"),
                &format!("{PENDING_PR_REF_PREFIX}*"),
            ],
            None,
        )?;
        let merged = self.scratch.path().join("folded.sqlite");
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |since| since.as_secs());
        let mut pending = Pending::default();
        // Lossy, so a ref name that is not UTF-8 is skipped like any other
        // ref that is not a run's: no run id holds U+FFFD.
        for line in String::from_utf8_lossy(&listed).lines() {
            let Some((oid, reference)) = line.split_once('\t') else {
                continue;
            };
            // Whether the one run a ref holds is the run its name says.
            let names: Box<dyn Fn(&snapshot::RunHead) -> bool> =
                if let Some(name) = reference.strip_prefix(PENDING_REF_PREFIX) {
                    Box::new(move |run| run.history_id == name)
                } else if let Some(name) = reference.strip_prefix(PENDING_PR_REF_PREFIX) {
                    let ci_run = workflow_run::parse_key(name)
                        .map(|(id, attempt)| pull_request_ci_run(forge_host, id, attempt));
                    Box::new(move |run| ci_run.is_some() && run.ci_run == ci_run)
                } else {
                    continue;
                };
            // Whether this pass fetched the ref's object: only then is its
            // commit time read from what the ref holds now, never from a
            // copy an earlier pass left in the scratch repository.
            let fetched = std::cell::Cell::new(false);
            let fold = || -> Result<(), HistoryError> {
                if !valid_oid(oid) {
                    return Err(error("invalid pending history identity"));
                }
                // A directory of its own per ref: reading an untrusted
                // snapshot can leave SQLite sidecars beside it.
                let folding = tempfile::tempdir_in(self.scratch.path()).map_err(error)?;
                let pending = folding.path().join("pending.sqlite");
                self.fetch(oid)?;
                fetched.set(true);
                self.read_fetched(oid, &pending)?;
                match snapshot::run_heads(&pending).map_err(error)?.as_slice() {
                    [run] if !names(run) => {
                        Err(error("pending ref holds a run other than the one it names"))
                    }
                    [run] if run.branch.as_deref() == Some(default_branch) => Err(error(
                        "pending run claims the default branch, whose runs only its own publish adds",
                    )),
                    [_] => {
                        let report = snapshot::merge(candidate, &pending, &merged).map_err(error)?;
                        if !report.excluded_groups().is_empty() {
                            return Err(error("pending run partly overlaps a published report group"));
                        }
                        if report.metadata_replays() + report.nonexact_replays() != 0 {
                            eprintln!(
                                "greenshift: ⚠ pending history {reference} replays reports history already holds; history keeps its own run and grouping for them"
                            );
                        }
                        fs::rename(&merged, candidate).map_err(error)
                    }
                    _ => Err(error("pending snapshot does not hold exactly one run")),
                }
            };
            let deletion = (reference.to_owned(), oid.to_owned());
            match fold() {
                Ok(()) => pending.folded.push(deletion),
                Err(err) if err.is_cancelled() => return Err(err),
                Err(err) => {
                    let shown = crate::tainted::Tainted::raw(reference);
                    let expired = fetched.get()
                        && self
                            .committed_at(oid)?
                            .is_some_and(|at| now.saturating_sub(at) >= ttl.as_secs());
                    if expired {
                        let days = ttl.as_secs() / 86_400;
                        pending.expired.push((
                            deletion,
                            format!(
                                "greenshift: ⚠ pending history {shown} was skipped and deleted, unfolded for more than {days} days: {err}"
                            ),
                        ));
                    } else {
                        eprintln!(
                            "greenshift: ⚠ pending history {shown} was skipped and left in place: {err}"
                        );
                    }
                }
            }
        }
        Ok(pending)
    }

    /// When the commit `oid`, already fetched, was committed, in seconds
    /// since the Unix epoch; `None` if it is not a fetched commit or says
    /// no such time.
    fn committed_at(&self, oid: &str) -> Result<Option<u64>, HistoryError> {
        let commit = match self.git(["cat-file", "commit", oid], None) {
            Ok(commit) => commit,
            Err(err) if err.is_cancelled() => return Err(err),
            Err(_) => return Ok(None),
        };
        let header = String::from_utf8_lossy(&commit);
        Ok(header
            .lines()
            .take_while(|line| !line.is_empty())
            .find_map(|line| line.strip_prefix("committer "))
            .and_then(|committer| committer.rsplit(' ').nth(1))
            .and_then(|seconds| seconds.parse().ok()))
    }

    /// Write `compressed` as a parentless commit holding only [`BLOB`].
    fn commit_snapshot(&self, compressed: &[u8]) -> Result<SnapshotCommit, HistoryError> {
        let blob = self.write_blob(compressed)?;
        self.write_commit(&BTreeMap::from([(BLOB.to_owned(), blob)]), &[])
    }

    fn write_blob(&self, bytes: &[u8]) -> Result<String, HistoryError> {
        let blob = self.git(["hash-object", "-w", "--stdin"], Some(bytes))?;
        Ok(std::str::from_utf8(&blob).map_err(error)?.trim().to_owned())
    }

    /// Write a commit of `files`, blobs by name, with `parents`.
    fn write_commit(
        &self,
        files: &BTreeMap<String, String>,
        parents: &[&str],
    ) -> Result<SnapshotCommit, HistoryError> {
        let listing: String = files
            .iter()
            .map(|(name, blob)| format!("100644 blob {blob}\t{name}\n"))
            .collect();
        let tree = self.git(["mktree"], Some(listing.as_bytes()))?;
        let tree = std::str::from_utf8(&tree).map_err(error)?.trim().to_owned();
        let mut args = vec!["commit-tree", &tree];
        for parent in parents {
            args.extend(["-p", parent]);
        }
        let commit = self.git(args, Some(b"greenshift history\n"))?;
        let commit = std::str::from_utf8(&commit)
            .map_err(error)?
            .trim()
            .to_owned();
        Ok(SnapshotCommit { tree, commit })
    }

    /// Save a delta artifact, which must hold exactly one run, as pending
    /// history at `refs/greenshift/pending/<the run's history id>`. The ref
    /// is create-only: the push expects it absent, so it never replaces
    /// anything. When it is already there holding the same snapshot, that
    /// is success and nothing changes; holding anything else, it is a
    /// [`HistoryError::Conflict`] and is left alone. Canonical history is
    /// neither read nor changed.
    pub fn publish_pending(&self, artifact: &Path) -> Result<PendingOutcome, HistoryError> {
        self.save_pending(artifact, |run| {
            Ok(format!("{PENDING_REF_PREFIX}{}", run.history_id))
        })
    }

    /// Save a delta artifact holding the one run of the pull request
    /// workflow run `run`, as [`Self::publish_pending`] saves a branch
    /// push's, at `refs/greenshift/pending-pr/<run id>-<attempt>`. The run
    /// must have been recorded at the pull request head `run` names, inside
    /// that very workflow run attempt on the GitHub at `forge_host`.
    pub fn publish_pending_pr(
        &self,
        artifact: &Path,
        run: &PullRequestRun,
        forge_host: &str,
    ) -> Result<PendingOutcome, HistoryError> {
        let ci_run = pull_request_ci_run(forge_host, run.id(), run.attempt());
        self.save_pending(artifact, |head| {
            if head.commit.as_deref() != Some(run.head_sha()) {
                return Err(HistoryError::Artifact(
                    "its run is not at the head commit the workflow run names; \
                     record it with --commit at the pull request head",
                ));
            }
            if head.ci_run.as_deref() != Some(ci_run.as_str()) {
                return Err(HistoryError::Artifact(
                    "its run was not recorded in the workflow run attempt the event names",
                ));
            }
            Ok(run.reference())
        })
    }

    /// Save a delta artifact, which must hold exactly one run, create-only
    /// at the pending ref `reference` names for that run.
    fn save_pending(
        &self,
        artifact: &Path,
        reference: impl FnOnce(&snapshot::RunHead) -> Result<String, HistoryError>,
    ) -> Result<PendingOutcome, HistoryError> {
        // Name the ref from the very copy that is saved, never from a
        // separate read of an artifact that could change in between.
        let candidate = self.scratch.path().join("pending.sqlite");
        snapshot::snapshot(artifact, &candidate).map_err(error)?;
        let runs = snapshot::run_heads(&candidate).map_err(error)?;
        let [run] = runs.as_slice() else {
            return Err(HistoryError::Artifact(
                "a pending save needs exactly one run; \
                 write it with `run --history-artifact-mode delta`",
            ));
        };
        let reference = reference(run)?;
        let SnapshotCommit { tree, commit: oid } = self.commit_snapshot(&compress(&candidate)?)?;
        let lease = format!("--force-with-lease={reference}:");
        let refspec = format!("{oid}:{reference}");
        match self.git(["push", "--porcelain", &lease, &self.url, &refspec], None) {
            // A commit built in the same second as an earlier save of this
            // run is that very commit, which Git reports as up to date
            // (`=`) instead of rejecting the lease: already saved, not created.
            Ok(output) => {
                let up_to_date = output
                    .split(|&byte| byte == b'\n')
                    .any(|line| line.starts_with(b"=\t"));
                Ok(if up_to_date {
                    PendingOutcome::already_saved(reference, oid)
                } else {
                    PendingOutcome::saved(reference, oid)
                })
            }
            Err(
                err @ HistoryError::Git {
                    lease_rejected: true,
                    ..
                },
            ) => {
                let Some(existing) = self.ref_oid(&reference)? else {
                    return Err(err);
                };
                // Only a commit of this very tree is this run saved; any
                // other object, a bare tree or blob included, is not.
                self.fetch(&existing)?;
                let same_run = self.git(["cat-file", "-t", &existing], None)?.trim_ascii()
                    == b"commit"
                    && self
                        .git(["rev-parse", &format!("{existing}^{{tree}}")], None)?
                        .trim_ascii()
                        == tree.as_bytes();
                if same_run {
                    Ok(PendingOutcome::already_saved(reference, existing))
                } else {
                    Err(HistoryError::Conflict {
                        reference: reference.into_boxed_str(),
                    })
                }
            }
            Err(err) => Err(err),
        }
    }
}

/// The digest of attempt `attempt` of GitHub Actions run `id` on the GitHub
/// at `forge_host`, as a run recorded inside it carries it.
fn pull_request_ci_run(forge_host: &str, id: u64, attempt: u64) -> String {
    crate::backfill::ci_run(&crate::backfill::github::run_identity(
        forge_host, id, attempt,
    ))
}

/// The history ids of the runs in `artifact` that the merged snapshot at
/// `candidate` would have added to the one at `current` (to nothing, when
/// there is no `current`). A run the merge left out, excluded for a report
/// group overlap or taken as a replay of reports history holds, is not
/// among them: a re-run would not publish it either.
fn runs_left_unpublished(
    artifact: &Path,
    candidate: &Path,
    current: Option<&Path>,
) -> Result<Box<[String]>, HistoryError> {
    let mut runs = snapshot::history_ids(artifact).map_err(error)?;
    let added: std::collections::HashSet<_> = snapshot::history_ids(candidate)
        .map_err(error)?
        .into_iter()
        .collect();
    runs.retain(|run| added.contains(run));
    if let Some(current) = current {
        let held: std::collections::HashSet<_> = snapshot::history_ids(current)
            .map_err(error)?
            .into_iter()
            .collect();
        runs.retain(|run| !held.contains(run));
    }
    Ok(runs.into())
}

/// The pending refs a default-branch publish deletes, each with the object
/// it was read at.
#[derive(Default)]
struct Pending {
    /// Refs whose runs were folded into the candidate.
    folded: Vec<(String, String)>,
    /// Refs that could not fold and have outlived their time to live, each
    /// with the warning to give once it is deleted.
    expired: Vec<((String, String), String)>,
}

/// Files written as a commit: the commit and the tree it holds.
struct SnapshotCommit {
    tree: String,
    commit: String,
}

fn create_restore(
    stage: tempfile::NamedTempFile,
    db: &Path,
) -> Result<File, tempfile::PersistError> {
    stage.persist_noclobber(db)
}

fn valid_oid(oid: &str) -> bool {
    oid.len() == 40 && oid.bytes().all(|b| b.is_ascii_hexdigit())
}

fn cached_file(path: &Path) -> Result<File, HistoryError> {
    // Reject symlinks and special files before opening, then verify the opened
    // handle too. O_NONBLOCK closes the FIFO race between those two checks.
    if !fs::symlink_metadata(path).map_err(error)?.is_file() {
        return Err(error("cached history must be a regular file"));
    }
    let mut options = fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let file = options.open(path).map_err(error)?;
    if !file.metadata().map_err(error)?.is_file() {
        return Err(error("cached history must be a regular file"));
    }
    Ok(file)
}

fn bounded_read(path: &Path, cap: u64) -> Result<Vec<u8>, HistoryError> {
    // Only commit metadata is bounded; the actual history blob is not.
    let file = cached_file(path)?;
    let mut bytes = Vec::new();
    file.take(cap + 1).read_to_end(&mut bytes).map_err(error)?;
    if bytes.len() as u64 > cap {
        return Err(error("cached commit exceeds metadata size limit"));
    }
    Ok(bytes)
}

fn check_restore_destination(path: &Path) -> Result<(), HistoryError> {
    snapshot::check_sidecars(path).map_err(error)?;
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.is_file() => {
            crate::store::Store::open_read_only(path).map_err(error)?;
            Ok(())
        }
        Ok(_) => Err(error(
            "history destination must be a regular greenshift database",
        )),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(error(err)),
    }
}

fn compress(path: &Path) -> Result<Vec<u8>, HistoryError> {
    let mut reader = File::open(path).map_err(error)?;
    let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
    std::io::copy(&mut reader, &mut encoder).map_err(error)?;
    encoder.finish().map_err(error)
}

fn decompress(bytes: &[u8], path: &Path) -> Result<(), HistoryError> {
    let mut decoder = flate2::read::GzDecoder::new(bytes);
    let mut output = File::create(path).map_err(error)?;
    std::io::copy(&mut decoder, &mut output).map_err(error)?;
    output.sync_all().map_err(error)
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;

    fn fixture(path: &Path, source: &str) {
        crate::store::Store::open(path)
            .unwrap()
            .record_run(
                &crate::store::NewRun {
                    commit: None,
                    source,
                    files: &[],
                    partial: false,
                    branch: None,
                    tag: None,
                    ci_run: None,
                    started_at: None,
                },
                std::iter::empty(),
            )
            .unwrap();
    }

    fn remote_repository(path: &Path) -> Remote {
        assert!(Command::new("git")
            .args(["init", "--bare"])
            .arg(path)
            .output()
            .unwrap()
            .status
            .success());
        Remote::new(path.to_str().unwrap()).unwrap()
    }

    #[test]
    fn test_persist_restore_cancelled_after_validation_preserves_destination() {
        let directory = tempfile::tempdir().unwrap();
        let destination = directory.path().join("existing.sqlite");
        fixture(&destination, "unpublished-local");
        let before = fs::read(&destination).unwrap();
        let stage = tempfile::NamedTempFile::new_in(directory.path()).unwrap();
        fixture(stage.path(), "canonical-remote");
        snapshot::validate(stage.path()).unwrap();
        let cancellation = Arc::new(AtomicBool::new(false));
        let remote = Remote {
            scratch: tempfile::tempdir().unwrap(),
            url: String::new(),
            token: None,
            ca_config: Vec::new(),
            timeout: TIMEOUT,
            cancellation: Arc::clone(&cancellation),
            chunk_bytes: DEFAULT_CHUNK_BYTES,
        };
        // No Git runs here: the interrupt arrives after local validation and
        // must still fence the actual atomic replacement.
        cancellation.store(true, Ordering::SeqCst);
        assert!(remote
            .persist_restore(stage, &destination)
            .unwrap_err()
            .is_cancelled());
        assert_eq!(fs::read(destination).unwrap(), before);
    }

    #[test]
    fn test_persist_restore_precancelled_missing_destination_skips_branch_inspection() {
        let directory = tempfile::tempdir().unwrap();
        let destination = directory.path().join("absent.sqlite");
        let stage = tempfile::NamedTempFile::new_in(directory.path()).unwrap();
        fixture(stage.path(), "canonical-remote");
        let remote = Remote {
            scratch: tempfile::tempdir().unwrap(),
            url: String::new(),
            token: None,
            ca_config: Vec::new(),
            timeout: TIMEOUT,
            cancellation: Arc::new(AtomicBool::new(true)),
            chunk_bytes: DEFAULT_CHUNK_BYTES,
        };
        // This covers the early check before choosing create or update, not
        // the final create fence after that branch's destination observation.
        let mut branch_inspected = false;
        let result = remote.persist_restore_using(stage, &destination, create_restore, |path| {
            branch_inspected = true;
            fs::symlink_metadata(path)
        });
        assert!(result.unwrap_err().is_cancelled());
        assert!(!branch_inspected);
        assert!(!destination.exists());
    }

    #[test]
    fn test_persist_restore_cancelled_after_missing_path_check_never_creates() {
        let directory = tempfile::tempdir().unwrap();
        let destination = directory.path().join("absent.sqlite");
        let stage = tempfile::NamedTempFile::new_in(directory.path()).unwrap();
        fixture(stage.path(), "canonical-remote");
        let cancellation = Arc::new(AtomicBool::new(false));
        let remote = Remote {
            scratch: tempfile::tempdir().unwrap(),
            url: String::new(),
            token: None,
            ca_config: Vec::new(),
            timeout: TIMEOUT,
            cancellation: Arc::clone(&cancellation),
            chunk_bytes: DEFAULT_CHUNK_BYTES,
        };
        let mut inspected = false;
        let mut created = false;
        let result = remote.persist_restore_using(
            stage,
            &destination,
            |stage, path| {
                created = true;
                create_restore(stage, path)
            },
            |path| {
                let observed = fs::symlink_metadata(path);
                assert_eq!(
                    observed.as_ref().unwrap_err().kind(),
                    std::io::ErrorKind::NotFound
                );
                inspected = true;
                // An interrupt after the actual path observation must still
                // prevent the subsequent creation side effect.
                cancellation.store(true, Ordering::SeqCst);
                observed
            },
        );
        assert!(inspected);
        assert!(result.unwrap_err().is_cancelled());
        assert!(!created);
        assert!(!destination.exists());
    }

    #[test]
    fn test_create_restore_collision_retains_stage_then_unions_new_local_database() {
        let directory = tempfile::tempdir().unwrap();
        let destination = directory.path().join("created.sqlite");
        let stage = tempfile::NamedTempFile::new_in(directory.path()).unwrap();
        fixture(stage.path(), "remote");
        assert!(!destination.exists());
        let remote = Remote {
            scratch: tempfile::tempdir().unwrap(),
            url: String::new(),
            token: None,
            ca_config: Vec::new(),
            timeout: TIMEOUT,
            cancellation: Arc::new(AtomicBool::new(false)),
            chunk_bytes: DEFAULT_CHUNK_BYTES,
        };
        let mut attempts = 0;
        remote
            .persist_restore_using(
                stage,
                &destination,
                |stage, db| {
                    attempts += 1;
                    // An ordinary creator wins after the real missing-path check. The
                    // creation primitive and its caller must retain our stage, then
                    // retry via the existing database transaction instead of replacing.
                    assert!(!db.exists());
                    fixture(db, "new-local");
                    let before = fs::read(db).unwrap();
                    let collision = create_restore(stage, db).unwrap_err();
                    assert_eq!(collision.error.kind(), std::io::ErrorKind::AlreadyExists);
                    assert_eq!(fs::read(db).unwrap(), before);
                    snapshot::validate(collision.file.path()).unwrap();
                    Err(collision)
                },
                |path| fs::symlink_metadata(path),
            )
            .unwrap();
        assert_eq!(attempts, 1);
        let conn = rusqlite::Connection::open(&destination).unwrap();
        let sources = conn
            .prepare("SELECT source FROM runs ORDER BY source")
            .unwrap()
            .query_map([], |row| row.get::<_, String>(0))
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        assert_eq!(sources, vec!["new-local", "remote"]);
    }

    #[test]
    fn test_snapshot_transaction_cancellation_keeps_history_cancellation_semantics() {
        assert!(HistoryError::from(snapshot::SnapshotError::Cancelled).is_cancelled());
    }

    #[test]
    fn test_publish_backoff_waits_about_one_two_and_four_seconds_jittered() {
        let backoff = PublishBackoff::default();
        let seconds = |fraction| {
            (1..=PUBLISH_ATTEMPTS)
                .map(|attempt| backoff.delay(attempt, fraction))
                .collect::<Vec<_>>()
        };
        let ms = Duration::from_millis;
        assert_eq!(
            seconds(0.0),
            [Some(ms(500)), Some(ms(1000)), Some(ms(2000)), None]
        );
        assert_eq!(
            seconds(0.5),
            [Some(ms(1000)), Some(ms(2000)), Some(ms(4000)), None]
        );
        assert!(seconds(0.999_999)[2].unwrap() < ms(6000));
        assert_eq!(backoff.delay(0, 0.5), None);
        // A fixed wait is not jittered: 0.9 would stretch 100 ms to 140 ms.
        let fixed = PublishBackoff::fixed(ms(100));
        assert_eq!(fixed.delay(1, 0.9), Some(ms(100)));
        assert_eq!(fixed.delay(PUBLISH_ATTEMPTS - 1, 0.0), Some(ms(100)));
        assert_eq!(fixed.delay(PUBLISH_ATTEMPTS, 0.9), None);
        for _ in 0..100 {
            assert!((0.0..1.0).contains(&jitter_fraction()));
        }
    }

    #[test]
    fn test_pause_cancelled_during_the_wait_returns_cancelled_promptly() {
        let cancellation = Arc::new(AtomicBool::new(false));
        let remote = Remote {
            scratch: tempfile::tempdir().unwrap(),
            url: String::new(),
            token: None,
            ca_config: Vec::new(),
            timeout: TIMEOUT,
            cancellation: Arc::clone(&cancellation),
            chunk_bytes: DEFAULT_CHUNK_BYTES,
        };
        let wait = Duration::from_secs(30);
        let started = Instant::now();
        std::thread::scope(|scope| {
            scope.spawn(|| {
                std::thread::sleep(Duration::from_millis(50));
                cancellation.store(true, Ordering::SeqCst);
            });
            assert!(remote.pause(wait).unwrap_err().is_cancelled());
        });
        assert!(started.elapsed() < wait / 3);
        assert!(remote.pause(Duration::ZERO).unwrap_err().is_cancelled());
    }

    #[test]
    fn test_contended_error_names_the_runs_left_unpublished() {
        let run = |n: u8| format!("{n:032x}");
        let shown = |runs: Vec<String>| {
            HistoryError::Contended {
                attempts: 4,
                unpublished: runs.into(),
            }
            .to_string()
        };
        assert_eq!(
            shown(vec![run(1)]),
            format!(
                "history: another update moved refs/greenshift/history, or a pending ref this publish would delete, first on each of 4 attempts, so run {} was not published; re-run this job to publish it",
                run(1)
            )
        );
        assert!(shown(vec![run(1), run(2)]).contains(&format!(
            "so runs {}, {} were not published",
            run(1),
            run(2)
        )));
        assert!(shown((1..=3).map(run).collect()).contains(&format!(
            "so runs {}, {}, {} were not published",
            run(1),
            run(2),
            run(3)
        )));
        assert!(shown((1..=5).map(run).collect()).contains(&format!(
            "so runs {}, {}, {} and 2 more were not published",
            run(1),
            run(2),
            run(3)
        )));
        assert!(shown(Vec::new()).contains("so this publish's update was not published"));
    }

    #[test]
    fn test_decompress_preserves_payload_and_rejects_corrupt_gzip() {
        let dir = tempfile::tempdir().unwrap();
        let input = dir.path().join("input");
        let output = dir.path().join("output");
        fs::write(&input, vec![b'x'; 1000]).unwrap();
        let gzip = compress(&input).unwrap();
        decompress(&gzip, &output).unwrap();
        assert_eq!(fs::read(&output).unwrap(), vec![b'x'; 1000]);
        assert!(matches!(
            decompress(b"not a gzip", &output),
            Err(HistoryError::Io(_))
        ));
    }

    #[test]
    fn test_cached_forged_commit_over_matching_substitute_tree_rejected_by_identity() {
        let dir = tempfile::tempdir().unwrap();
        let canonical = dir.path().join("canonical");
        let substitute = dir.path().join("substitute");
        fixture(&canonical, "canonical");
        fixture(&substitute, "substitute");
        let remote = remote_repository(&dir.path().join("remote.git"));
        let other = remote_repository(&dir.path().join("other.git"));
        let cache = dir.path().join("cache");
        let oid = remote
            .publish(&canonical, Some(&cache))
            .unwrap()
            .oid()
            .to_owned();
        let other_cache = dir.path().join("other-cache");
        let other_oid = other
            .publish(&substitute, Some(&other_cache))
            .unwrap()
            .oid()
            .to_owned();
        for file in fs::read_dir(other_cache.join(&other_oid)).unwrap() {
            let file = file.unwrap();
            fs::copy(file.path(), cache.join(&oid).join(file.file_name())).unwrap();
        }
        assert!(matches!(
            remote.cached(&cache, &oid, &dir.path().join("stage")),
            Err(HistoryError::Invalid("cached commit identity mismatch"))
        ));
        let output = dir.path().join("read");
        remote.restore(&output, Some(&cache)).unwrap();
        let source: String = rusqlite::Connection::open(output)
            .unwrap()
            .query_row("SELECT source FROM runs", [], |row| row.get(0))
            .unwrap();
        assert_eq!(source, "canonical");
    }

    #[test]
    fn test_read_wrong_name_mode_and_extra_tree_entries_rejected_as_shape() {
        let dir = tempfile::tempdir().unwrap();
        let database = dir.path().join("db");
        fixture(&database, "canonical");
        let remote = remote_repository(&dir.path().join("remote.git"));
        let gzip = compress(&database).unwrap();
        let blob = remote
            .git(["hash-object", "-w", "--stdin"], Some(&gzip))
            .unwrap();
        let blob = std::str::from_utf8(&blob).unwrap().trim();
        for description in [
            format!("100755 blob {blob}\t{BLOB}\n"),
            format!("100644 blob {blob}\twrong-name\n"),
            format!("100644 blob {blob}\t{BLOB}\n100644 blob {blob}\tsecond\n"),
        ] {
            let tree = remote
                .git(["mktree"], Some(description.as_bytes()))
                .unwrap();
            let tree = std::str::from_utf8(&tree).unwrap().trim();
            let commit = remote
                .git(["commit-tree", tree], Some(b"malformed history\n"))
                .unwrap();
            let commit = std::str::from_utf8(&commit).unwrap().trim();
            remote
                .git(
                    [
                        "push",
                        "--force",
                        &remote.url,
                        &format!("{commit}:{HISTORY_REF}"),
                    ],
                    None,
                )
                .unwrap();
            assert!(matches!(
                remote.restore(&dir.path().join("read"), None),
                Err(HistoryError::Invalid(
                    "history commit must contain exactly one regular snapshot"
                ))
            ));
        }
    }

    #[test]
    fn test_inherited_ca_config_carries_global_then_system_ca_settings() {
        let read = |scope: &str, key: &str| match (scope, key) {
            ("global", "http.sslCAPath") => Some(Some(OsString::from("/home/ci/ca.d"))),
            ("system", "http.sslCAPath") => Some(Some(OsString::from("/etc/ssl/ignored"))),
            ("system", "http.sslCAInfo") => Some(Some(OsString::from("/etc/ssl/internal-ca.pem"))),
            _ => None,
        };
        assert_eq!(
            inherited_ca_config(false, read),
            [
                "-c",
                "http.sslCAInfo=/etc/ssl/internal-ca.pem",
                "-c",
                "http.sslCAPath=/home/ci/ca.d",
            ],
            "system fills in where global is unset, and global wins where both are set"
        );
        assert_eq!(
            inherited_ca_config(true, read),
            ["-c", "http.sslCAPath=/home/ci/ca.d"],
            "a caller whose git skips the system file gets no system setting"
        );
        let empty_global = |scope: &str, _: &str| match scope {
            "global" => Some(Some(OsString::new())),
            _ => Some(Some(OsString::from("/etc/ssl/internal-ca.pem"))),
        };
        assert_eq!(
            inherited_ca_config(false, empty_global),
            ["-c", "http.sslCAInfo=", "-c", "http.sslCAPath="],
            "an empty global value overrides system, as in git"
        );
        let unset_global = |scope: &str, _: &str| match scope {
            "global" => Some(None),
            _ => Some(Some(OsString::from("/etc/ssl/internal-ca.pem"))),
        };
        assert!(
            inherited_ca_config(false, unset_global).is_empty(),
            "a global value git reads as unset overrides system, as in git"
        );
        assert!(inherited_ca_config(false, |_, _| None).is_empty());
    }

    #[test]
    fn test_skips_system_config_parses_nosystem_as_git_does() {
        // Observed with git 2.55: these leave the system file read...
        for value in [
            "", "0", "false", "No", "off", "00", "+0", "-0x0", "0X0", "0b0", "0k", "0G", " 0",
            "\t0",
        ] {
            assert!(!skips_system_config(Some(OsStr::new(value))), "{value:?}");
        }
        // ...and these skip it (git rejects "bogus" outright).
        for value in [
            "1", "2", "true", "YES", "on", "bogus", "0x1", "1k", "0x", "08", "0kk", "0 ", "k",
        ] {
            assert!(skips_system_config(Some(OsStr::new(value))), "{value:?}");
        }
        assert!(!skips_system_config(None));
    }

    #[test]
    fn test_git_config_value_follows_includes_outside_any_repository() {
        use std::os::unix::ffi::OsStrExt;
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("checkout");
        assert!(Command::new("git")
            .args(["init", "--quiet"])
            .arg(&repo)
            .status()
            .unwrap()
            .success());
        // The read runs in an empty directory inside a checkout, as when TMPDIR is there.
        let outside = repo.join("tmp").join("outside");
        fs::create_dir_all(&outside).unwrap();
        let included = dir.path().join("ca.gitconfig");
        let mut ca = b"[http]\n\tsslCAInfo = ~/ca.pem\n[greenshift]\n\tempty =\n".to_vec();
        ca.extend_from_slice(b"\tbytes = /ca\xff.pem\n\tmissing = :(optional)/no/such.pem\n");
        ca.extend_from_slice(format!("\tpresent = :(optional){}\n", included.display()).as_bytes());
        ca.extend_from_slice(b"\tunexpandable = ~greenshift-no-such-user/ca.pem\n");
        fs::write(&included, ca).unwrap();
        let steered = dir.path().join("steered.gitconfig");
        fs::write(&steered, "[http]\n\tsslCAPath = /steered\n").unwrap();
        let global = dir.path().join("gitconfig");
        fs::write(
            &global,
            format!(
                "[include]\n\tpath = {}\n[includeIf \"gitdir:{}/\"]\n\tpath = {}\n",
                included.display(),
                repo.display(),
                steered.display()
            ),
        )
        .unwrap();
        // The caller's environment may name the checkout too, as inside a hook.
        let git = || {
            let mut git = Command::new("git");
            git.env("HOME", dir.path())
                .env("GIT_CONFIG_GLOBAL", &global)
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env("GIT_CONFIG", &steered)
                .env("GIT_DIR", repo.join(".git"))
                .env("GIT_WORK_TREE", &repo);
            git
        };
        let read = |key: &str| git_config_value(git, &outside, "global", key);
        assert_eq!(
            read("http.sslCAInfo"),
            Some(Some(dir.path().join("ca.pem").into_os_string())),
            "an included value is read, with its path expanded against the caller's HOME"
        );
        assert_eq!(
            read("http.sslCAPath"),
            None,
            "the surrounding checkout does not satisfy an includeIf"
        );
        assert_eq!(read("greenshift.empty"), Some(Some(OsString::new())));
        assert_eq!(
            read("greenshift.bytes")
                .flatten()
                .as_deref()
                .map(OsStrExt::as_bytes),
            Some(&b"/ca\xff.pem"[..])
        );
        assert_eq!(read("greenshift.missing"), Some(None));
        assert_eq!(
            read("greenshift.present"),
            Some(Some(included.into_os_string()))
        );
        assert_eq!(
            read("greenshift.unexpandable"),
            Some(Some(OsString::from("~greenshift-no-such-user/ca.pem"))),
            "a value git cannot expand is carried as written, for the isolated git to refuse"
        );
        assert_eq!(read("greenshift.no-such-key"), None);
    }

    #[test]
    fn test_git_config_value_reads_nothing_when_the_ceiling_cannot_be_expressed() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("checkout");
        assert!(Command::new("git")
            .args(["init", "--quiet"])
            .arg(&repo)
            .status()
            .unwrap()
            .success());
        // GIT_CEILING_DIRECTORIES is colon-separated, so a parent holding one stops nothing.
        let outside = repo.join("tmp:dir").join("outside");
        fs::create_dir_all(&outside).unwrap();
        let steered = dir.path().join("steered.gitconfig");
        fs::write(&steered, "[http]\n\tsslCAPath = /steered\n").unwrap();
        let global = dir.path().join("gitconfig");
        fs::write(
            &global,
            format!(
                "[includeIf \"gitdir:{}/\"]\n\tpath = {}\n",
                repo.display(),
                steered.display()
            ),
        )
        .unwrap();
        let git = || {
            let mut git = Command::new("git");
            git.env("HOME", dir.path())
                .env("GIT_CONFIG_GLOBAL", &global);
            git
        };
        assert_eq!(
            git_config_value(git, &outside, "global", "http.sslCAPath"),
            None
        );
    }

    #[test]
    fn test_inherited_ca_config_treats_a_missing_optional_path_as_unset() {
        let dir = tempfile::tempdir().unwrap();
        let outside = dir.path().join("outside");
        fs::create_dir(&outside).unwrap();
        let system = dir.path().join("system.gitconfig");
        fs::write(
            &system,
            "[http]\n\tsslCAInfo = /etc/ssl/internal-ca.pem\n\tsslCAPath = /etc/ssl/certs\n",
        )
        .unwrap();
        // Git takes the last value, then reads a missing optional path as unset: neither an
        // earlier global value nor the system one applies.
        let global = dir.path().join("gitconfig");
        fs::write(
            &global,
            "[http]\n\tsslCAInfo = :(optional)/no/such/ca.pem\n\tsslCAPath = /home/ci/ca.d\n\
             \tsslCAPath = :(optional)/no/such/ca.d\n",
        )
        .unwrap();
        let git = || {
            let mut git = Command::new("git");
            git.env("HOME", dir.path())
                .env("GIT_CONFIG_GLOBAL", &global)
                .env("GIT_CONFIG_SYSTEM", &system);
            git
        };
        let read = |scope: &str, key: &str| git_config_value(git, &outside, scope, key);
        assert_eq!(
            read("system", "http.sslCAInfo"),
            Some(Some(OsString::from("/etc/ssl/internal-ca.pem"))),
            "the system file is read"
        );
        assert_eq!(inherited_ca_config(false, read), Vec::<OsString>::new());
    }

    #[test]
    fn test_git_config_value_reads_both_global_files_as_git_does() {
        let dir = tempfile::tempdir().unwrap();
        let outside = dir.path().join("outside");
        fs::create_dir(&outside).unwrap();
        let xdg = dir.path().join("xdg");
        fs::create_dir_all(xdg.join("git")).unwrap();
        fs::write(
            xdg.join("git").join("config"),
            "[http]\n\tsslCAInfo = /xdg/ca.pem\n\tsslCAPath = /xdg/ca.d\n",
        )
        .unwrap();
        // `git config --global` alone reads only this file once it exists; git reads both,
        // this one last.
        fs::write(
            dir.path().join(".gitconfig"),
            "[http]\n\tsslCAPath = /home/ca.d\n",
        )
        .unwrap();
        let git = || {
            let mut git = Command::new("git");
            git.env("HOME", dir.path())
                .env("XDG_CONFIG_HOME", &xdg)
                .env_remove("GIT_CONFIG_GLOBAL")
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env(
                    "GIT_CONFIG_PARAMETERS",
                    "'http.sslCAInfo'='/command/ca.pem'",
                );
            git
        };
        let read = |scope: &str, key: &str| git_config_value(git, &outside, scope, key);
        assert_eq!(
            inherited_ca_config(true, read),
            [
                "-c",
                "http.sslCAInfo=/xdg/ca.pem",
                "-c",
                "http.sslCAPath=/home/ca.d",
            ],
            "the XDG file is read, the home file wins, and command-scope config is not carried"
        );
    }

    #[test]
    fn test_git_child_receives_inherited_ca_config_before_the_command() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let mut remote = remote_repository(&dir.path().join("remote.git"));
        remote.ca_config = inherited_ca_config(false, |scope, key| {
            (scope == "global" && key == "http.sslCAInfo").then(|| Some(OsString::from("/ca.pem")))
        });
        let script = dir.path().join("print-args");
        fs::write(&script, "#!/bin/sh\nprintf '%s\\n' \"$@\"\n").unwrap();
        fs::set_permissions(&script, fs::Permissions::from_mode(0o700)).unwrap();
        let output = remote
            .git_program(script.as_os_str(), ["ls-remote"], None)
            .unwrap();
        let args: Vec<_> = std::str::from_utf8(&output).unwrap().lines().collect();
        assert_eq!(
            args[args.len() - 3..],
            ["-c", "http.sslCAInfo=/ca.pem", "ls-remote"]
        );
    }

    #[test]
    fn test_git_scrub_keeps_ca_trust_and_removes_the_rest() {
        let keys = [
            "GIT_SSL_CAINFO",
            "GIT_SSL_CAPATH",
            "GIT_SSL_NO_VERIFY",
            "GIT_DIR",
            "GIT_CONFIG_GLOBAL",
            "GIT_SSH_COMMAND",
            "GIT_ASKPASS",
            "SSL_CERT_FILE",
            "PATH",
        ]
        .map(std::ffi::OsString::from);
        let removed = scrubbed_git_vars(keys);
        assert_eq!(
            removed,
            [
                "GIT_SSL_NO_VERIFY",
                "GIT_DIR",
                "GIT_CONFIG_GLOBAL",
                "GIT_SSH_COMMAND",
                "GIT_ASKPASS",
            ]
            .map(std::ffi::OsString::from)
        );
    }

    #[test]
    fn test_git_scrub_ignores_case_where_the_environment_does() {
        let keys = [
            "Git_Dir",
            "git_askpass",
            "Git_Ssl_CaInfo",
            "GIT_SSL_CAPATH",
            "Path",
        ]
        .map(std::ffi::OsString::from);
        assert_eq!(
            scrubbed_git_vars_with_case(keys.clone(), true),
            ["Git_Dir", "git_askpass"].map(std::ffi::OsString::from),
            "on Windows a mixed-case GIT_ variable is removed and mixed-case CA trust is kept"
        );
        assert!(
            scrubbed_git_vars_with_case(keys, false).is_empty(),
            "where names are case-sensitive, git reads only the upper-case names"
        );
        assert_eq!(
            scrubbed_git_vars(["Git_Dir"].map(std::ffi::OsString::from)).is_empty(),
            !cfg!(windows),
            "the scrub picks its case mode from the platform"
        );
    }

    #[test]
    fn test_git_stalled_stdin_reader_is_still_bounded_by_operation_timeout() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let mut remote = remote_repository(&dir.path().join("remote.git"));
        remote.timeout = Duration::from_millis(150);
        let script = dir.path().join("stalled-reader");
        fs::write(&script, "#!/bin/sh\nexec sleep 30\n").unwrap();
        fs::set_permissions(&script, fs::Permissions::from_mode(0o700)).unwrap();
        let started = Instant::now();
        let error = remote
            .git_program(
                script.as_os_str(),
                ["hash-object", "--stdin"],
                Some(&vec![0; 1024 * 1024]),
            )
            .unwrap_err();
        assert!(matches!(
            error,
            HistoryError::Invalid("git operation timed out")
        ));
        assert!(started.elapsed() < Duration::from_secs(2));
    }

    #[test]
    fn test_cancellation_before_constructor_or_during_child_is_bounded() {
        use std::os::unix::fs::PermissionsExt;
        let cancellation = Arc::new(AtomicBool::new(true));
        assert!(matches!(
            Remote::new_cancellable("/does/not/exist", cancellation.clone()),
            Err(HistoryError::Cancelled)
        ));
        cancellation.store(false, Ordering::SeqCst);
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("remote.git");
        assert!(Command::new("git")
            .args(["init", "--bare"])
            .arg(&repo)
            .output()
            .unwrap()
            .status
            .success());
        let remote = Remote::new_cancellable(repo.to_str().unwrap(), cancellation.clone()).unwrap();
        let script = dir.path().join("waiting");
        fs::write(&script, "#!/bin/sh\nexec sleep 30\n").unwrap();
        fs::set_permissions(&script, fs::Permissions::from_mode(0o700)).unwrap();
        std::thread::scope(|scope| {
            scope.spawn(|| {
                std::thread::sleep(Duration::from_millis(100));
                cancellation.store(true, Ordering::SeqCst);
            });
            let started = Instant::now();
            let result = remote.git_program(
                script.as_os_str(),
                ["hash-object", "--stdin"],
                Some(&vec![0; 1024 * 1024]),
            );
            assert!(result.unwrap_err().is_cancelled());
            assert!(started.elapsed() < Duration::from_secs(2));
        });
        assert!(remote.head().unwrap_err().is_cancelled());
    }

    #[test]
    fn test_restore_refuses_a_ref_whose_snapshot_carries_backfill_skips() {
        let dir = tempfile::tempdir().unwrap();
        let database = dir.path().join("store");
        fixture(&database, "ci");
        let snapshot = dir.path().join("snapshot");
        snapshot::snapshot(&database, &snapshot).unwrap();
        // A snapshot greenshift never writes: a store's skip notes in it.
        crate::store::Store::open(&snapshot)
            .unwrap()
            .record_backfill_skip(&"ab".repeat(32), 2, "none-named")
            .unwrap();
        snapshot::validate(&snapshot).unwrap();
        let remote = remote_repository(&dir.path().join("remote.git"));
        let blob = remote
            .git(
                ["hash-object", "-w", "--stdin"],
                Some(&compress(&snapshot).unwrap()),
            )
            .unwrap();
        let blob = std::str::from_utf8(&blob).unwrap().trim();
        let tree = remote
            .git(
                ["mktree"],
                Some(format!("100644 blob {blob}\t{BLOB}\n").as_bytes()),
            )
            .unwrap();
        let commit = remote
            .git(
                ["commit-tree", std::str::from_utf8(&tree).unwrap().trim()],
                Some(b"snapshot with skips\n"),
            )
            .unwrap();
        let oid = std::str::from_utf8(&commit).unwrap().trim();
        remote
            .git(["push", &remote.url, &format!("{oid}:{HISTORY_REF}")], None)
            .unwrap();
        let output = dir.path().join("restored");
        assert!(remote.restore(&output, None).is_err());
        assert!(!output.exists());
    }

    #[test]
    fn test_restore_legacy_v3_ref_then_publish_upgrades_without_losing_rows() {
        let dir = tempfile::tempdir().unwrap();
        let database = dir.path().join("legacy");
        fixture(&database, "legacy");
        rusqlite::Connection::open(&database).unwrap().execute_batch("DROP TABLE backfill_skips; ALTER TABLE runs DROP COLUMN started_at; DROP INDEX runs_by_ci_run; ALTER TABLE runs DROP COLUMN ci_run; DROP TABLE report_memberships; DROP INDEX runs_by_history_id; ALTER TABLE runs DROP COLUMN history_id; PRAGMA user_version=3;").unwrap();
        let remote = remote_repository(&dir.path().join("remote.git"));
        let blob = remote
            .git(
                ["hash-object", "-w", "--stdin"],
                Some(&compress(&database).unwrap()),
            )
            .unwrap();
        let blob = std::str::from_utf8(&blob).unwrap().trim();
        let tree = remote
            .git(
                ["mktree"],
                Some(format!("100644 blob {blob}\t{BLOB}\n").as_bytes()),
            )
            .unwrap();
        let commit = remote
            .git(
                ["commit-tree", std::str::from_utf8(&tree).unwrap().trim()],
                Some(b"legacy snapshot\n"),
            )
            .unwrap();
        let oid = std::str::from_utf8(&commit).unwrap().trim();
        remote
            .git(["push", &remote.url, &format!("{oid}:{HISTORY_REF}")], None)
            .unwrap();
        let output = dir.path().join("read");
        remote.restore(&output, None).unwrap();
        let conn = rusqlite::Connection::open(&output).unwrap();
        assert_eq!(
            conn.query_row("SELECT count(*) FROM runs", [], |row| row.get::<_, i64>(0))
                .unwrap(),
            1
        );
        drop(conn);
        remote.publish(&output, None).unwrap();
        let fresh = dir.path().join("fresh");
        remote.restore(&fresh, None).unwrap();
        let conn = rusqlite::Connection::open(fresh).unwrap();
        assert_eq!(
            conn.pragma_query_value::<i64, _>(None, "user_version", |row| row.get(0))
                .unwrap(),
            crate::store::SCHEMA_VERSION
        );
        assert_eq!(
            conn.query_row("SELECT count(*) FROM runs", [], |row| row.get::<_, i64>(0))
                .unwrap(),
            1
        );
    }

    #[test]
    fn test_publish_keyed_import_transport_restore_retains_replay_identity() {
        use crate::report_key::{ReportKey, ReportKeySet};
        use crate::store::{ImportAcknowledgement, NewRun, Store};
        let dir = tempfile::tempdir().unwrap();
        let database = dir.path().join("source");
        let xml = r#"<testsuite name="gears"><testcase name="turns"/></testsuite>"#;
        let report = crate::junit::parse_str(xml).unwrap();
        let keys = ReportKeySet::new([ReportKey::from_bytes(None, xml.as_bytes())]).unwrap();
        let run = NewRun {
            commit: None,
            source: "transport-fixture",
            files: &[],
            partial: false,
            branch: None,
            tag: None,
            ci_run: None,
            started_at: None,
        };
        let mut store = Store::open(&database).unwrap();
        store.record_import(&run, &keys, report.cases()).unwrap();
        drop(store);
        let remote = remote_repository(&dir.path().join("remote.git"));
        remote.publish(&database, None).unwrap();
        let restored = dir.path().join("restored");
        remote.restore(&restored, None).unwrap();
        let mut store = Store::open(&restored).unwrap();
        assert!(matches!(
            store.record_import(&run, &keys, report.cases()).unwrap(),
            ImportAcknowledgement::AlreadyPresent { .. }
        ));
        drop(store);
        remote.publish(&restored, None).unwrap();
        let fresh = dir.path().join("fresh");
        remote.restore(&fresh, None).unwrap();
        let conn = rusqlite::Connection::open(&fresh).unwrap();
        assert_eq!(
            conn.query_row("SELECT count(*) FROM runs", [], |r| r.get::<_, i64>(0))
                .unwrap(),
            1
        );
        assert_eq!(
            conn.query_row("SELECT count(*) FROM report_memberships", [], |r| r
                .get::<_, i64>(0))
                .unwrap(),
            1
        );
    }

    #[test]
    fn test_git_timeout_terminates_transport_helper_group() {
        use std::net::TcpListener;
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let url = format!("http://{}/history.git", listener.local_addr().unwrap());
        let mut remote = Remote::new(&url).unwrap();
        remote.timeout = Duration::from_millis(150);
        std::thread::scope(|scope| {
            scope.spawn(|| {
                let deadline = Instant::now() + Duration::from_secs(1);
                let stream = loop {
                    match listener.accept() {
                        Ok((stream, _)) => break stream,
                        Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                            assert!(
                                Instant::now() < deadline,
                                "git never connected to timeout fixture"
                            );
                            std::thread::sleep(Duration::from_millis(10));
                        }
                        Err(err) => panic!("timeout fixture accept failed: {err}"),
                    }
                };
                // A stalled peer outlives the operation timeout.
                std::thread::sleep(Duration::from_millis(400));
                drop(stream);
            });
            // The test's own peer must not be routed through inherited proxies.
            let result = remote.git(
                [
                    "-c",
                    "http.proxy=",
                    "ls-remote",
                    "--refs",
                    &url,
                    HISTORY_REF,
                ],
                None,
            );
            assert!(result.unwrap_err().to_string().contains("timed out"));
            // Directly inspect the OS reader, not merely git's parent status.
            // A killed orphan may remain briefly as an empty-cmdline zombie.
            let deadline = Instant::now() + Duration::from_millis(150);
            loop {
                let alive = fs::read_dir("/proc")
                    .unwrap()
                    .filter_map(Result::ok)
                    .any(|entry| {
                        entry
                            .file_name()
                            .to_string_lossy()
                            .bytes()
                            .all(|b| b.is_ascii_digit())
                            && fs::read(entry.path().join("cmdline"))
                                .ok()
                                .is_some_and(|bytes| {
                                    bytes.windows(url.len()).any(|part| part == url.as_bytes())
                                })
                    });
                if !alive {
                    break;
                }
                assert!(
                    Instant::now() < deadline,
                    "git transport helper survived timeout"
                );
                std::thread::sleep(Duration::from_millis(10));
            }
        });
    }
}
