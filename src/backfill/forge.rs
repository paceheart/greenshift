//! What backfill needs from a forge's CI: its runs, each run's jobs and
//! artifacts, and a job's log or an artifact's archive. GitHub Actions is
//! [`super::github`] and Forgejo Actions [`super::forgejo`]; another
//! forge's Actions implements [`Forge`] too.

use crate::store::CommitId;
use crate::tainted::Tainted;

/// One CI run (a workflow run, on GitHub), as the forge lists it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Run {
    /// The forge's id for the run.
    pub id: u64,
    /// Which attempt at the run this is: a re-run is a new attempt with the
    /// same id, running again the jobs re-run and listing the others, from
    /// an attempt before, as its own.
    pub attempt: u64,
    /// The commit it ran on, when the forge gives one git would take.
    pub commit: Option<CommitId>,
    /// The branch it ran on, if any. GitHub names no ref for a run, so
    /// there a tag push's run is on a branch named for the tag.
    pub branch: Option<String>,
    /// The tag it ran on, when the forge says a tag's push ran it (Forgejo
    /// does, GitHub does not); never with a branch.
    pub tag: Option<String>,
    /// Whether a push ran it (on GitHub, a `push` event). History takes
    /// only pushed runs, as `history publish` does: no pull request's,
    /// schedule's, manual dispatch's or any other event's results.
    pub pushed: bool,
    /// Whether it has finished. Runs still going are not read.
    pub completed: bool,
    /// Whether it finished cancelled (a newer push superseding it, say): a
    /// log it cut off stops partway through its tests.
    pub cancelled: bool,
    /// When it was created, as the forge writes it (RFC 3339), for order.
    pub created_at: String,
    /// When this attempt at it started, as the forge writes it (RFC 3339):
    /// on GitHub `run_started_at`, or `created_at` when a listing gives no
    /// start; on Forgejo `started`, empty while the attempt has not started
    /// (backfill then takes `created_at`). Empty when the forge gives none.
    pub started_at: String,
    /// When it last changed, as the forge writes it (RFC 3339): for a
    /// completed run, when it finished. Empty when the forge gives none.
    pub updated_at: String,
    /// Where the run can be seen, if the listing says.
    pub url: Option<String>,
}

/// One job of a run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Job {
    pub id: u64,
    pub name: Tainted,
    /// Where the job can be seen, recorded as where its results came from.
    pub url: String,
}

/// One artifact a run uploaded.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Artifact {
    pub id: u64,
    pub name: Tainted,
    /// The forge has deleted its contents.
    pub expired: bool,
    /// Its archive's size in bytes, as the listing gives it, if it does.
    pub size_in_bytes: Option<u64>,
}

/// What a download found: the bytes, or nothing, because the forge no
/// longer keeps them (an expired log, a deleted artifact).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Fetched {
    Got(Vec<u8>),
    Gone,
}

/// Why a forge could not be read.
#[derive(Debug, thiserror::Error)]
pub enum ForgeError {
    /// The request could not be made or completed.
    #[error("{request}: {message}")]
    Transport { request: String, message: Tainted },
    /// The forge answered with an HTTP status other than success.
    #[error("{request}: the forge answered HTTP {status}{hint}")]
    Status {
        request: String,
        status: u16,
        hint: &'static str,
    },
    /// The answer was not what the forge's API documents.
    #[error("{request}: unexpected answer: {message}")]
    Answer { request: String, message: String },
}

/// A forge's CI, read only.
pub trait Forge {
    /// Every run the forge still lists, in any order. A forge whose
    /// listing does not give a run's attempt ([`Forge::lists_attempts`])
    /// lists each run at attempt 1, and [`Forge::latest_attempt`] asks for
    /// it.
    fn runs(&self) -> Result<Vec<Run>, ForgeError>;
    /// Whether [`Forge::runs`] gives each run's attempt.
    fn lists_attempts(&self) -> bool {
        true
    }
    /// The run at its latest attempt as the forge has it now, `completed`
    /// only if that attempt has finished (a re-run since the run was
    /// listed may not have); `None` when the run is gone (deleted since it
    /// was listed). A forge that lists attempts gives the run as listed.
    fn latest_attempt(&self, run: &Run) -> Result<Option<Run>, ForgeError> {
        Ok(Some(run.clone()))
    }
    /// The jobs of the run's attempt, but those skipped, which never ran
    /// and keep no log.
    fn jobs(&self, run: &Run) -> Result<Vec<Job>, ForgeError>;
    /// The artifacts the run uploaded.
    fn artifacts(&self, run: &Run) -> Result<Vec<Artifact>, ForgeError>;
    /// The job's log.
    fn job_log(&self, job: &Job) -> Result<Fetched, ForgeError>;
    /// The artifact's zip archive.
    fn artifact_archive(&self, artifact: &Artifact) -> Result<Fetched, ForgeError>;
    /// The run attempt's identity across every store and snapshot: the
    /// same execution, read again, has the same one. Backfill keys the
    /// run it records by it, so it is recorded once.
    fn run_identity(&self, run: &Run) -> String;
    /// What the forge and repository are, for messages.
    fn describe(&self) -> String;
}
