use std::cell::RefCell;
use std::collections::HashMap;
use std::path::{Path, PathBuf};

use secrecy::SecretString;

use super::*;
use crate::backfill::github::{actions_run_identity, Curl, CurlError, Recorded, Response};

fn recording() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("fixtures/backfill/forgejo")
}

fn widgets() -> Forgejo<Recorded> {
    Forgejo::new(
        Recorded::new(&recording()),
        "acme/widgets".parse().unwrap(),
        "forgejo.example.org",
    )
}

/// Answers from a map, remembering what was asked.
#[derive(Default)]
struct Fake {
    answers: HashMap<String, Response>,
    asked: RefCell<Vec<String>>,
}

impl Transport for Fake {
    fn get(&self, request: &str) -> Result<Response, ForgeError> {
        self.asked.borrow_mut().push(request.to_owned());
        Ok(self.answers.get(request).cloned().unwrap_or(Response {
            status: 404,
            body: Vec::new(),
        }))
    }
}

fn ok(json: &str) -> Response {
    Response {
        status: 200,
        body: json.as_bytes().to_vec(),
    }
}

fn fake_widgets(fake: Fake) -> Forgejo<Fake> {
    Forgejo::new(fake, "acme/widgets".parse().unwrap(), "forgejo.example.org")
}

fn find(runs: &[Run], id: u64) -> &Run {
    runs.iter().find(|run| run.id == id).unwrap()
}

#[test]
fn runs_are_read_from_the_recording() {
    let runs = widgets().runs().unwrap();
    assert_eq!(
        runs.iter().map(|run| run.id).collect::<Vec<_>>(),
        [7206, 7205, 7204, 7203, 7202, 7201]
    );
    let red = find(&runs, 7202);
    assert_eq!(
        red.commit.as_ref().map(CommitId::as_str),
        Some("2d3c4b5a692d3c4b5a692d3c4b5a692d3c4b5a69")
    );
    assert_eq!(red.branch.as_deref(), Some("main"));
    assert!(red.pushed && red.completed && !red.cancelled);
    let superseded = find(&runs, 7204);
    assert!(superseded.pushed && superseded.completed && superseded.cancelled);
    assert_eq!(red.created_at, "2026-12-02T10:00:15Z");
    assert_eq!(red.started_at, "2026-12-02T10:12:28Z");
    assert_eq!(red.updated_at, "2026-12-02T10:34:08Z");
    assert_eq!(
        red.url.as_deref(),
        Some("https://forgejo.example.org/acme/widgets/actions/runs/22")
    );
}

#[test]
fn a_finished_runs_status_is_its_outcome_and_any_other_is_not_completed() {
    let mut fake = Fake::default();
    let statuses = [
        "success",
        "failure",
        "cancelled",
        "skipped",
        "waiting",
        "running",
        "blocked",
        "unknown",
        "completed",
    ];
    let runs: Vec<String> = statuses
        .iter()
        .zip(1..)
        .map(|(status, id)| format!(r#"{{"id":{id},"event":"pull_request","status":"{status}"}}"#))
        .collect();
    fake.answers.insert(
        "/repos/acme/widgets/actions/runs?limit=50&page=1".to_owned(),
        ok(&format!(
            r#"{{"workflow_runs":[{}],"total_count":{}}}"#,
            runs.join(","),
            statuses.len()
        )),
    );
    let runs = fake_widgets(fake).runs().unwrap();
    let completed: Vec<u64> = runs
        .iter()
        .filter(|run| run.completed)
        .map(|run| run.id)
        .collect();
    assert_eq!(completed, [1, 2, 3, 4]);
    // Only `cancelled` is a cancelled run.
    let cancelled: Vec<u64> = runs
        .iter()
        .filter(|run| run.cancelled)
        .map(|run| run.id)
        .collect();
    assert_eq!(cancelled, [3]);
}

#[test]
fn only_runs_a_push_triggered_are_marked_pushed() {
    let mut fake = Fake::default();
    fake.answers.insert(
        "/repos/acme/widgets/actions/runs?limit=50&page=1".to_owned(),
        ok(r#"{"workflow_runs":[
            {"id":1,"event":"push","trigger_event":"push"},
            {"id":2,"event":"pull_request","trigger_event":"pull_request"},
            {"id":3,"event":"pull_request","trigger_event":"pull_request_target"},
            {"id":4,"event":"schedule","trigger_event":"schedule"},
            {"id":5,"event":"workflow_dispatch","trigger_event":"workflow_dispatch"},
            {"id":6,"event":"push","trigger_event":"workflow_dispatch"},
            {"id":7,"event":"push"},
            {"id":8}
        ],"total_count":8}"#),
    );
    let pushed: Vec<u64> = fake_widgets(fake)
        .runs()
        .unwrap()
        .iter()
        .filter(|run| run.pushed)
        .map(|run| run.id)
        .collect();
    assert_eq!(pushed, [1, 7]);
}

#[test]
fn a_pull_requests_pretty_ref_is_no_branch() {
    let runs = widgets().runs().unwrap();
    assert_eq!(find(&runs, 7205).branch, None);
    assert_eq!(find(&runs, 7203).branch.as_deref(), Some("main"));
}

#[test]
fn a_tag_pushs_run_is_on_its_tag_not_a_branch() {
    // 7201's `prettyref` is `v1.0.0`; its push payload's ref says it is a
    // tag.
    let runs = widgets().runs().unwrap();
    let tagged = find(&runs, 7201);
    assert_eq!(tagged.branch, None);
    assert_eq!(tagged.tag.as_deref(), Some("v1.0.0"));
    assert_eq!(find(&runs, 7203).tag, None);
}

#[test]
fn a_run_not_started_has_no_start_and_unset_times_are_none() {
    let runs = widgets().runs().unwrap();
    // 7201's start is Forgejo's unset time, 1970-01-01T00:00:00Z: no start
    // (backfill records such a run as started when it was created).
    assert_eq!(find(&runs, 7201).started_at, "");
    let mut fake = Fake::default();
    fake.answers.insert(
        "/repos/acme/widgets/actions/runs?limit=50&page=1".to_owned(),
        ok(r#"{"workflow_runs":[
            {"id":1,"status":"waiting","created":"2026-12-06T10:00:00Z",
             "started":"1970-01-01T00:00:00Z","stopped":"1970-01-01T00:00:00Z",
             "updated":"1970-01-01T00:00:00Z"},
            {"id":2,"status":"success","created":"2026-12-06T10:00:00Z",
             "started":"2026-12-06T10:00:01Z","stopped":"2026-12-06T10:05:00Z"}
        ],"total_count":2}"#),
    );
    let runs = fake_widgets(fake).runs().unwrap();
    assert_eq!(runs[0].started_at, "");
    assert_eq!(runs[0].updated_at, "");
    // With no time it last changed, when it stopped.
    assert_eq!(runs[1].updated_at, "2026-12-06T10:05:00Z");
}

#[test]
fn a_runs_attempt_is_its_latest_jobs_asked_only_when_it_is_read() {
    let forge = widgets();
    assert!(!forge.lists_attempts());
    let runs = forge.runs().unwrap();
    // Listed at attempt 1 each.
    assert!(runs.iter().all(|run| run.attempt == 1));
    // 7203's job ran again: attempt 2.
    let attempt = |id| {
        forge
            .latest_attempt(find(&runs, id))
            .unwrap()
            .map(|run| run.attempt)
    };
    assert_eq!(attempt(7203), Some(2));
    assert_eq!(attempt(7202), Some(1));
}

#[test]
fn listing_the_runs_asks_for_no_jobs() {
    let forge = one_pushed_run(status(500), status(500));
    assert_eq!(forge.runs().unwrap().len(), 1);
    assert_eq!(
        *forge.transport.asked.borrow(),
        ["/repos/acme/widgets/actions/runs?limit=50&page=1"]
    );
}

#[test]
fn listings_are_read_page_by_page_until_the_total_is_listed() {
    let mut fake = Fake::default();
    let page = |ids: &[u64]| {
        let runs: Vec<String> = ids
            .iter()
            .map(|id| format!(r#"{{"id":{id},"status":"waiting"}}"#))
            .collect();
        ok(&format!(
            r#"{{"workflow_runs":[{}],"total_count":5}}"#,
            runs.join(",")
        ))
    };
    let path = "/repos/acme/widgets/actions/runs";
    fake.answers
        .insert(format!("{path}?limit=2&page=1"), page(&[9, 8]));
    fake.answers
        .insert(format!("{path}?limit=2&page=2"), page(&[7, 6]));
    fake.answers
        .insert(format!("{path}?limit=2&page=3"), page(&[5]));
    let forge = fake_widgets(fake).with_limit(2);
    let ids: Vec<u64> = forge.runs().unwrap().iter().map(|run| run.id).collect();
    assert_eq!(ids, [9, 8, 7, 6, 5]);
    assert_eq!(forge.transport.asked.borrow().len(), 3);
}

#[test]
fn a_listing_shorter_than_asked_is_not_taken_for_the_last_page() {
    // Forgejo gives at most its MAX_RESPONSE_ITEMS a page, whatever the
    // limit asked: a short page is no end while the total is not listed.
    let mut fake = Fake::default();
    let path = "/repos/acme/widgets/actions/runs";
    fake.answers.insert(
        format!("{path}?limit=50&page=1"),
        ok(r#"{"workflow_runs":[{"id":3},{"id":2}],"total_count":3}"#),
    );
    fake.answers.insert(
        format!("{path}?limit=50&page=2"),
        ok(r#"{"workflow_runs":[{"id":1}],"total_count":3}"#),
    );
    let ids: Vec<u64> = fake_widgets(fake)
        .runs()
        .unwrap()
        .iter()
        .map(|run| run.id)
        .collect();
    assert_eq!(ids, [3, 2, 1]);
}

#[test]
fn a_listing_ends_at_an_empty_page() {
    // Runs deleted while it is read leave the total unreached.
    let mut fake = Fake::default();
    let path = "/repos/acme/widgets/actions/runs";
    fake.answers.insert(
        format!("{path}?limit=50&page=1"),
        ok(r#"{"workflow_runs":[{"id":3},{"id":2}],"total_count":4}"#),
    );
    fake.answers.insert(
        format!("{path}?limit=50&page=2"),
        ok(r#"{"workflow_runs":[],"total_count":2}"#),
    );
    let forge = fake_widgets(fake);
    assert_eq!(forge.runs().unwrap().len(), 2);
    assert_eq!(forge.transport.asked.borrow().len(), 2);
}

#[test]
fn a_page_repeating_only_runs_listed_before_is_an_error_not_a_loop() {
    // A server that ignored `page` would answer page 1 forever.
    let mut fake = Fake::default();
    let path = "/repos/acme/widgets/actions/runs";
    for page in 1..=3 {
        fake.answers.insert(
            format!("{path}?limit=50&page={page}"),
            ok(r#"{"workflow_runs":[{"id":3},{"id":2}],"total_count":9}"#),
        );
    }
    let error = fake_widgets(fake).runs().unwrap_err().to_string();
    assert!(error.contains("page=2"), "{error}");
    assert!(error.contains("listed before"), "{error}");
}

#[test]
fn jobs_are_a_bare_list_each_seen_on_its_runs_page() {
    let forge = widgets();
    let runs = forge.runs().unwrap();
    let jobs = forge.jobs(find(&runs, 7202)).unwrap();
    assert_eq!(
        jobs.iter()
            .map(|job| (job.id, job.name.as_raw(), job.url.as_str()))
            .collect::<Vec<_>>(),
        [
            (
                18302,
                "test",
                "https://forgejo.example.org/acme/widgets/actions/runs/22/jobs/0"
            ),
            (
                18303,
                "publish",
                "https://forgejo.example.org/acme/widgets/actions/runs/22/jobs/1"
            ),
        ]
    );
}

#[test]
fn artifacts_are_read_as_a_bare_list_or_under_artifacts() {
    let forge = widgets();
    let runs = forge.runs().unwrap();
    let bare = forge.artifacts(find(&runs, 7202)).unwrap();
    assert_eq!(
        bare.iter()
            .map(|artifact| (artifact.id, artifact.name.as_raw(), artifact.expired))
            .collect::<Vec<_>>(),
        [(91, "greenshift-history", false)]
    );
    assert!(bare[0].size_in_bytes.is_some());
    let wrapped = forge.artifacts(find(&runs, 7201)).unwrap();
    assert_eq!(wrapped.len(), 1);
    assert_eq!(wrapped[0].id, 92);
    assert!(matches!(
        forge.artifact_archive(&wrapped[0]).unwrap(),
        Fetched::Got(bytes) if bytes.starts_with(b"PK")
    ));
    assert!(forge.artifacts(find(&runs, 7203)).unwrap().is_empty());
}

#[test]
fn artifacts_are_read_page_by_page_until_a_page_is_empty() {
    // Forgejo pages a run's artifacts too, at its DEFAULT_PAGING_NUM
    // (30) when no limit is asked, and tells the total only in a header:
    // read once, a run that uploaded more would lose its oldest.
    let mut fake = Fake::default();
    let path = "/repos/acme/widgets/actions/runs/5/artifacts";
    let page = |ids: &[u64]| {
        let artifacts: Vec<String> = ids
            .iter()
            .map(|id| format!(r#"{{"id":{id},"name":"junit-{id}","expired":false}}"#))
            .collect();
        ok(&format!("[{}]", artifacts.join(",")))
    };
    // Asked with no page, Forgejo answers its first.
    fake.answers.insert(path.to_owned(), page(&[3, 2]));
    fake.answers
        .insert(format!("{path}?limit=2&page=1"), page(&[3, 2]));
    fake.answers
        .insert(format!("{path}?limit=2&page=2"), page(&[1]));
    fake.answers
        .insert(format!("{path}?limit=2&page=3"), page(&[]));
    let forge = fake_widgets(fake).with_limit(2);
    let run = Run {
        id: 5,
        attempt: 1,
        commit: None,
        branch: None,
        tag: None,
        pushed: true,
        completed: true,
        cancelled: false,
        created_at: String::new(),
        started_at: String::new(),
        updated_at: String::new(),
        url: None,
    };
    let ids: Vec<u64> = forge
        .artifacts(&run)
        .unwrap()
        .iter()
        .map(|artifact| artifact.id)
        .collect();
    assert_eq!(ids, [3, 2, 1]);
    assert_eq!(forge.transport.asked.borrow().len(), 3);
}

#[test]
fn a_job_log_is_read_and_one_the_forge_no_longer_keeps_is_gone() {
    let forge = widgets();
    let job = |id| Job {
        id,
        name: Tainted::raw("test"),
        url: String::new(),
    };
    assert!(matches!(
        forge.job_log(&job(18302)).unwrap(),
        Fetched::Got(bytes) if bytes.starts_with(b"2026-12-02T")
    ));
    assert_eq!(forge.job_log(&job(18399)).unwrap(), Fetched::Gone);
}

#[test]
fn a_refused_listing_is_an_error_naming_the_status_and_forgejos_token() {
    let mut fake = Fake::default();
    fake.answers.insert(
        "/repos/acme/widgets/actions/runs?limit=50&page=1".to_owned(),
        Response {
            status: 401,
            body: b"{}".to_vec(),
        },
    );
    let error = fake_widgets(fake).runs().unwrap_err().to_string();
    assert!(error.contains("HTTP 401"), "{error}");
    assert!(error.contains("FORGEJO_TOKEN"), "{error}");
}

#[test]
fn a_runs_listing_not_found_names_the_api_url_and_the_forgejo_that_lists_runs() {
    // `--api-url https://HOST` (no `/api/v1`) asks the web router, which
    // answers 404 as a missing repository would; so does a Forgejo whose
    // API lists no runs (before 12). The hint says both.
    let mut fake = Fake::default();
    fake.answers.insert(
        "/repos/acme/widgets/actions/runs?limit=50&page=1".to_owned(),
        status(404),
    );
    let error = fake_widgets(fake).runs().unwrap_err().to_string();
    assert!(error.contains("HTTP 404"), "{error}");
    assert!(error.contains("no such repository"), "{error}");
    assert!(error.contains("--api-url"), "{error}");
    assert!(error.contains("https://HOST/api/v1"), "{error}");
    assert!(error.contains("Forgejo 12 or later"), "{error}");
}

#[test]
fn a_run_attempt_is_the_one_a_native_run_inside_it_names() {
    // Forgejo's runner sets the GitHub variables: GITHUB_RUN_ID is the
    // run's id (not its number in the repository), GITHUB_SERVER_URL the
    // Forgejo it was given.
    let forge = widgets();
    let runs = forge.runs().unwrap();
    let red = find(&runs, 7202);
    let env = |name: &str| -> Option<std::ffi::OsString> {
        match name {
            "GITHUB_RUN_ID" => Some("7202".into()),
            "GITHUB_RUN_ATTEMPT" => Some("1".into()),
            "GITHUB_SERVER_URL" => Some("https://forgejo.example.org/".into()),
            _ => None,
        }
    };
    assert_eq!(actions_run_identity(env), Some(forge.run_identity(red)));
    let identities: std::collections::HashSet<String> =
        runs.iter().map(|run| forge.run_identity(run)).collect();
    assert_eq!(identities.len(), runs.len());
}

#[test]
fn curl_asks_forgejo_with_its_token_scheme() {
    let secret = "test-token-0123456789";
    let curl = Curl::forgejo(
        "https://forgejo.example.org/api/v1",
        Some(SecretString::from(secret.to_owned())),
    )
    .unwrap();
    let config = curl.config();
    assert!(
        config.contains(&format!("header = \"Authorization: token {secret}\"")),
        "{config}"
    );
    assert!(!config.contains("Bearer"), "{config}");
    assert!(!config.contains("X-GitHub"), "{config}");
    let args = curl.args("/repos/acme/widgets/actions/runs", Path::new("out"));
    assert!(args
        .iter()
        .all(|arg| !arg.to_string_lossy().contains(secret)));
    assert_eq!(
        args.last().unwrap(),
        "https://forgejo.example.org/api/v1/repos/acme/widgets/actions/runs"
    );
    assert_eq!(
        Curl::forgejo("http://forgejo.example.org/api/v1", None).err(),
        Some(CurlError::Url)
    );
}

#[test]
fn times_at_another_offset_are_moved_to_utc() {
    // Forgejo writes times in its own zone (`DEFAULT_UI_LOCATION`, the
    // server's by default): the same instants as UTC, and its unset time
    // (the epoch) at that offset is unset too.
    let mut fake = Fake::default();
    fake.answers.insert(
        "/repos/acme/widgets/actions/runs?limit=50&page=1".to_owned(),
        ok(r#"{"workflow_runs":[
            {"id":1,"status":"waiting","created":"2026-12-06T11:00:00+01:00",
             "started":"1970-01-01T01:00:00+01:00","updated":"1969-12-31T19:00:00-05:00"},
            {"id":2,"status":"waiting","created":"2026-12-31T19:30:00.250-05:00",
             "started":"2027-01-01T00:30:01.250Z","updated":"2027-01-01T05:45:00+05:45"},
            {"id":3,"status":"waiting","created":"2028-03-01T00:15:00+00:30",
             "started":"yesterday"}
        ],"total_count":3}"#),
    );
    let runs = fake_widgets(fake).runs().unwrap();
    assert_eq!(runs[0].created_at, "2026-12-06T10:00:00Z");
    assert_eq!(runs[0].started_at, "");
    assert_eq!(runs[0].updated_at, "");
    assert_eq!(runs[1].created_at, "2027-01-01T00:30:00.250Z");
    assert_eq!(runs[1].started_at, "2027-01-01T00:30:01.250Z");
    assert_eq!(runs[1].updated_at, "2027-01-01T00:00:00Z");
    // Across a leap day; a time that is not RFC 3339 is kept as given.
    assert_eq!(runs[2].created_at, "2028-02-29T23:45:00Z");
    assert_eq!(runs[2].started_at, "yesterday");
}

/// A listing of one completed pushed run, 5, and the answers `jobs` and
/// `run` give for its jobs and for the run itself.
fn one_pushed_run(jobs: Response, run: Response) -> Forgejo<Fake> {
    let mut fake = Fake::default();
    fake.answers.insert(
        "/repos/acme/widgets/actions/runs?limit=50&page=1".to_owned(),
        ok(r#"{"workflow_runs":[{"id":5,"event":"push","status":"success"}],"total_count":1}"#),
    );
    fake.answers
        .insert("/repos/acme/widgets/actions/runs/5/jobs".to_owned(), jobs);
    fake.answers
        .insert("/repos/acme/widgets/actions/runs/5".to_owned(), run);
    fake_widgets(fake)
}

/// The attempt `forge`'s one listed run is asked at.
fn its_attempt(forge: &Forgejo<Fake>) -> Result<Option<u64>, ForgeError> {
    Ok(forge
        .latest_attempt(&forge.runs().unwrap()[0])?
        .map(|run| run.attempt))
}

fn status(status: u16) -> Response {
    Response {
        status,
        body: Vec::new(),
    }
}

#[test]
fn a_run_deleted_after_it_was_listed_is_gone() {
    for gone in [404, 410] {
        let forge = one_pushed_run(status(gone), status(gone));
        assert_eq!(its_attempt(&forge).unwrap(), None);
        let summary = crate::backfill::backfill(&forge, None, false, |_| {}).unwrap();
        assert_eq!(
            summary.skipped.get(&crate::backfill::Skip::Deleted),
            Some(&1)
        );
    }
}

#[test]
fn a_jobs_listing_not_found_for_a_run_still_there_is_an_error() {
    // A Forgejo with no jobs listing must not read as one with no runs.
    let forge = one_pushed_run(status(404), ok(r#"{"id":5}"#));
    let error = its_attempt(&forge).unwrap_err().to_string();
    assert!(error.contains("/runs/5/jobs"), "{error}");
    assert!(error.contains("HTTP 404"), "{error}");
    // Not the hint for a repository that is not there: it was listed.
    assert!(!error.contains("no such repository"), "{error}");
    assert!(error.contains("lists no jobs"), "{error}");
    assert!(error.contains("Forgejo 16 or later"), "{error}");
}

#[test]
fn a_run_that_cannot_be_asked_for_while_its_jobs_are_not_found_is_that_refusal() {
    // The jobs' 404 would be read as the repository missing; the run's
    // own refusal says what happened.
    let forge = one_pushed_run(status(404), status(403));
    let error = its_attempt(&forge).unwrap_err().to_string();
    assert!(error.contains("/runs/5:"), "{error}");
    assert!(error.contains("HTTP 403"), "{error}");
    assert!(!error.contains("HTTP 404"), "{error}");
}

#[test]
fn a_refused_jobs_listing_is_an_error() {
    let forge = one_pushed_run(status(500), status(404));
    let error = its_attempt(&forge).unwrap_err().to_string();
    assert!(error.contains("HTTP 500"), "{error}");
}

#[test]
fn a_job_of_a_run_with_no_page_is_named_not_given_a_guessed_address() {
    let mut fake = Fake::default();
    fake.answers.insert(
        "/repos/acme/widgets/actions/runs/5/jobs".to_owned(),
        ok(r#"[{"id":40,"name":"test","attempt":1}]"#),
    );
    let forge = fake_widgets(fake);
    let run = Run {
        id: 5,
        attempt: 1,
        commit: None,
        branch: None,
        tag: None,
        pushed: true,
        completed: true,
        cancelled: false,
        created_at: String::new(),
        started_at: String::new(),
        updated_at: String::new(),
        url: None,
    };
    let jobs = forge.jobs(&run).unwrap();
    assert_eq!(
        jobs[0].url,
        "acme/widgets on forgejo.example.org: run 5 job 40"
    );
}

#[test]
fn test_a_skipped_job_which_keeps_no_log_is_not_listed() {
    let mut fake = Fake::default();
    fake.answers.insert(
        "/repos/acme/widgets/actions/runs/5/jobs".to_owned(),
        ok(r#"[{"id":40,"name":"gate","attempt":1,"status":"skipped"},
              {"id":41,"name":"test","attempt":1,"status":"success"}]"#),
    );
    let forge = fake_widgets(fake);
    let run = Run {
        id: 5,
        attempt: 1,
        commit: None,
        branch: None,
        tag: None,
        pushed: true,
        completed: true,
        cancelled: false,
        created_at: String::new(),
        started_at: String::new(),
        updated_at: String::new(),
        url: Some("https://forgejo.example.org/acme/widgets/actions/runs/5".to_owned()),
    };
    // The job after it is still at its place on the run's page.
    let jobs: Vec<(u64, String)> = forge
        .jobs(&run)
        .unwrap()
        .into_iter()
        .map(|job| (job.id, job.url))
        .collect();
    assert_eq!(
        jobs,
        [(
            41,
            "https://forgejo.example.org/acme/widgets/actions/runs/5/jobs/1".to_owned()
        )]
    );
}

/// A listing of completed pushed runs 5 and 6, created and finished on
/// the first and second of January 2020, and the answers run 5 gives to
/// be read: one job, at attempt 1, whose lein log names a failing test,
/// and no artifacts. Run 6 has no artifacts either, and its jobs are
/// answered `jobs_6`.
fn two_pushed_runs(jobs_6: Response) -> Forgejo<Fake> {
    let mut fake = Fake::default();
    fake.answers.insert(
        "/repos/acme/widgets/actions/runs?limit=50&page=1".to_owned(),
        ok(r#"{"workflow_runs":[
            {"id":6,"event":"push","status":"failure","created":"2020-01-02T00:00:00Z","updated":"2020-01-02T00:10:00Z"},
            {"id":5,"event":"push","status":"failure","created":"2020-01-01T00:00:00Z","started":"2020-01-01T00:05:00Z","updated":"2020-01-01T00:10:00Z"}
        ],"total_count":2}"#),
    );
    fake.answers.insert(
        "/repos/acme/widgets/actions/runs/5/jobs".to_owned(),
        ok(r#"[{"id":40,"name":"test","attempt":1}]"#),
    );
    fake.answers.insert(
        "/repos/acme/widgets/actions/runs/5/artifacts?limit=50&page=1".to_owned(),
        ok("[]"),
    );
    fake.answers.insert(
        "/repos/acme/widgets/actions/jobs/40/logs".to_owned(),
        Response {
            status: 200,
            body: std::fs::read(recording().join("repos/acme/widgets/actions/jobs/18302/logs"))
                .unwrap(),
        },
    );
    fake.answers.insert(
        "/repos/acme/widgets/actions/runs/6/artifacts?limit=50&page=1".to_owned(),
        ok("[]"),
    );
    fake.answers
        .insert("/repos/acme/widgets/actions/runs/6/jobs".to_owned(), jobs_6);
    fake_widgets(fake)
}

#[test]
fn a_run_whose_jobs_cannot_be_read_stops_backfill_after_the_runs_before_it_are_recorded() {
    let forge = two_pushed_runs(status(500));
    let mut store = crate::store::Store::open_in_memory().unwrap();
    let error = crate::backfill::backfill(&forge, Some(&mut store), true, |_| {})
        .unwrap_err()
        .to_string();
    assert!(error.contains("/runs/6/jobs"), "{error}");
    assert!(error.contains("HTTP 500"), "{error}");
    // Run 5, read before run 6, stays recorded.
    assert_eq!(store.history(&[]).unwrap().runs().len(), 1);
}

#[test]
fn a_run_already_recorded_and_unchanged_since_is_skipped_without_asking_its_jobs() {
    // Run 6 has no job: no test output, nothing recorded.
    let forge = two_pushed_runs(ok("[]"));
    let mut store = crate::store::Store::open_in_memory().unwrap();
    let summary = crate::backfill::backfill(&forge, Some(&mut store), true, |_| {}).unwrap();
    assert_eq!(summary.recorded, 1);
    forge.transport.asked.borrow_mut().clear();
    let summary = crate::backfill::backfill(&forge, Some(&mut store), true, |_| {}).unwrap();
    assert_eq!(
        summary.skipped.get(&crate::backfill::Skip::AlreadyRecorded),
        Some(&1)
    );
    let asked = forge.transport.asked.borrow();
    assert!(
        !asked.iter().any(|request| request.contains("/runs/5/")),
        "{asked:?}"
    );
}

#[test]
fn a_run_that_started_the_second_it_was_created_is_skipped_without_asking_its_jobs() {
    // Forgejo keeps its times in whole seconds: a runner that picks a
    // run's first job up at once starts it the second the run was created.
    // That is a start Forgejo gave, not a run listed with none.
    let mut forge = two_pushed_runs(ok("[]"));
    forge.transport.answers.insert(
        "/repos/acme/widgets/actions/runs?limit=50&page=1".to_owned(),
        ok(r#"{"workflow_runs":[
            {"id":5,"event":"push","status":"failure","created":"2020-01-01T00:00:00Z","started":"2020-01-01T00:00:00Z","updated":"2020-01-01T00:10:00Z"}
        ],"total_count":1}"#),
    );
    let mut store = crate::store::Store::open_in_memory().unwrap();
    let summary = crate::backfill::backfill(&forge, Some(&mut store), true, |_| {}).unwrap();
    assert_eq!(summary.recorded, 1, "{summary:?}");
    forge.transport.asked.borrow_mut().clear();
    let summary = crate::backfill::backfill(&forge, Some(&mut store), true, |_| {}).unwrap();
    assert_eq!(
        summary.skipped.get(&crate::backfill::Skip::AlreadyRecorded),
        Some(&1)
    );
    let asked = forge.transport.asked.borrow();
    assert!(
        !asked.iter().any(|request| request.contains("/runs/5/")),
        "{asked:?}"
    );
}

#[test]
fn a_run_whose_update_time_alone_moved_on_is_skipped_without_asking_its_jobs() {
    // As on a Forgejo whose clock is ahead of this machine's, or a run
    // changed some other way than run again: it started when it did.
    let mut forge = two_pushed_runs(ok("[]"));
    let mut store = crate::store::Store::open_in_memory().unwrap();
    crate::backfill::backfill(&forge, Some(&mut store), true, |_| {}).unwrap();
    forge.transport.answers.insert(
        "/repos/acme/widgets/actions/runs?limit=50&page=1".to_owned(),
        ok(r#"{"workflow_runs":[
            {"id":5,"event":"push","status":"failure","created":"2020-01-01T00:00:00Z","started":"2020-01-01T00:05:00Z","updated":"2999-01-01T00:10:00Z"}
        ],"total_count":1}"#),
    );
    forge.transport.asked.borrow_mut().clear();
    let summary = crate::backfill::backfill(&forge, Some(&mut store), true, |_| {}).unwrap();
    assert_eq!(
        summary.skipped.get(&crate::backfill::Skip::AlreadyRecorded),
        Some(&1)
    );
    let asked = forge.transport.asked.borrow();
    assert!(
        !asked.iter().any(|request| request.contains("/runs/5/")),
        "{asked:?}"
    );
}

#[test]
fn a_rerun_that_finished_before_its_earlier_attempt_was_recorded_is_read() {
    // As when it finished while backfill read its earlier attempt, or on a
    // Forgejo whose clock is behind this machine's: its `updated` is before
    // the earlier attempt was recorded here. Forgejo starts a re-run anew.
    let mut forge = two_pushed_runs(ok("[]"));
    let mut store = crate::store::Store::open_in_memory().unwrap();
    crate::backfill::backfill(&forge, Some(&mut store), true, |_| {}).unwrap();
    forge.transport.answers.insert(
        "/repos/acme/widgets/actions/runs?limit=50&page=1".to_owned(),
        ok(r#"{"workflow_runs":[
            {"id":5,"event":"push","status":"failure","created":"2020-01-01T00:00:00Z","started":"2020-01-01T00:15:00Z","updated":"2020-01-01T00:20:00Z"}
        ],"total_count":1}"#),
    );
    forge.transport.answers.insert(
        "/repos/acme/widgets/actions/runs/5/jobs".to_owned(),
        ok(r#"[{"id":40,"name":"test","attempt":2}]"#),
    );
    forge.transport.answers.insert(
        "/repos/acme/widgets/actions/runs/5".to_owned(),
        ok(r#"{"id":5,"event":"push","status":"failure","created":"2020-01-01T00:00:00Z","started":"2020-01-01T00:15:00Z","updated":"2020-01-01T00:20:00Z"}"#),
    );
    let summary = crate::backfill::backfill(&forge, Some(&mut store), true, |_| {}).unwrap();
    assert_eq!(summary.recorded, 1, "{summary:?}");
    assert_eq!(store.history(&[]).unwrap().runs().len(), 2);
}

#[test]
fn a_run_recorded_natively_in_any_attempt_is_skipped_without_asking_its_jobs() {
    let forge = two_pushed_runs(ok("[]"));
    let mut store = crate::store::Store::open_in_memory().unwrap();
    let listed = forge.runs().unwrap();
    let identity = forge.run_identity(&Run {
        attempt: 3,
        ..find(&listed, 5).clone()
    });
    let digest = crate::backfill::ci_run(&identity);
    store
        .record_run(
            &crate::store::NewRun {
                commit: None,
                source: "nextest",
                files: &[],
                partial: false,
                branch: None,
                tag: None,
                ci_run: Some(&digest),
                started_at: None,
            },
            &[],
        )
        .unwrap();
    forge.transport.asked.borrow_mut().clear();
    let summary = crate::backfill::backfill(&forge, Some(&mut store), true, |_| {}).unwrap();
    assert_eq!(
        summary
            .skipped
            .get(&crate::backfill::Skip::RecordedNatively),
        Some(&1)
    );
    let asked = forge.transport.asked.borrow();
    assert!(
        !asked.iter().any(|request| request.contains("/runs/5/")),
        "{asked:?}"
    );
}

#[test]
fn a_run_run_again_since_it_was_listed_is_not_read_until_the_new_attempt_finishes() {
    // Listed finished at attempt 1, but re-run while backfill went through
    // the runs before it: by the time it is read, its jobs are at attempt
    // 2 and still running. Recording that attempt now would keep its
    // unfinished results as attempt 2 for good.
    let mut forge = two_pushed_runs(ok("[]"));
    forge.transport.answers.insert(
        "/repos/acme/widgets/actions/runs/5/jobs".to_owned(),
        ok(r#"[{"id":40,"name":"test","attempt":2,"status":"running"}]"#),
    );
    let mut store = crate::store::Store::open_in_memory().unwrap();
    let summary = crate::backfill::backfill(&forge, Some(&mut store), true, |_| {}).unwrap();
    assert_eq!(summary.recorded, 0, "{summary:?}");
    assert_eq!(
        summary.skipped.get(&crate::backfill::Skip::NotCompleted),
        Some(&1)
    );
    // Once the re-run has finished, it is read.
    forge.transport.answers.insert(
        "/repos/acme/widgets/actions/runs?limit=50&page=1".to_owned(),
        ok(r#"{"workflow_runs":[
            {"id":5,"event":"push","status":"failure","created":"2020-01-01T00:00:00Z","started":"2020-01-01T00:15:00Z","updated":"2020-01-01T00:20:00Z"}
        ],"total_count":1}"#),
    );
    forge.transport.answers.insert(
        "/repos/acme/widgets/actions/runs/5/jobs".to_owned(),
        ok(r#"[{"id":40,"name":"test","attempt":2,"status":"failure"}]"#),
    );
    forge.transport.answers.insert(
        "/repos/acme/widgets/actions/runs/5".to_owned(),
        ok(r#"{"id":5,"event":"push","status":"failure","created":"2020-01-01T00:00:00Z","started":"2020-01-01T00:15:00Z","updated":"2020-01-01T00:20:00Z"}"#),
    );
    let summary = crate::backfill::backfill(&forge, Some(&mut store), true, |_| {}).unwrap();
    assert_eq!(summary.recorded, 1, "{summary:?}");
}

#[test]
fn a_run_run_again_and_finished_since_it_was_listed_is_recorded_at_its_new_start() {
    // Listed at its first attempt's start, but run again, and finished,
    // while backfill went through the runs before it: what is read is
    // attempt 2, which started later. Recorded at the start listed, a
    // later backfill would ask its jobs every time to find it recorded.
    let mut forge = two_pushed_runs(ok("[]"));
    forge.transport.answers.insert(
        "/repos/acme/widgets/actions/runs/5/jobs".to_owned(),
        ok(r#"[{"id":40,"name":"test","attempt":2,"status":"failure"}]"#),
    );
    let rerun = r#"{"id":5,"event":"push","status":"failure","created":"2020-01-01T00:00:00Z","started":"2020-01-01T00:15:00Z","updated":"2020-01-01T00:20:00Z"}"#;
    forge
        .transport
        .answers
        .insert("/repos/acme/widgets/actions/runs/5".to_owned(), ok(rerun));
    let mut store = crate::store::Store::open_in_memory().unwrap();
    let summary = crate::backfill::backfill(&forge, Some(&mut store), true, |_| {}).unwrap();
    assert_eq!(summary.recorded, 1, "{summary:?}");
    forge.transport.answers.insert(
        "/repos/acme/widgets/actions/runs?limit=50&page=1".to_owned(),
        ok(&format!(r#"{{"workflow_runs":[{rerun}],"total_count":1}}"#)),
    );
    forge.transport.asked.borrow_mut().clear();
    let summary = crate::backfill::backfill(&forge, Some(&mut store), true, |_| {}).unwrap();
    assert_eq!(
        summary.skipped.get(&crate::backfill::Skip::AlreadyRecorded),
        Some(&1)
    );
    let asked = forge.transport.asked.borrow();
    assert!(
        !asked.iter().any(|request| request.contains("/runs/5")),
        "{asked:?}"
    );
}
