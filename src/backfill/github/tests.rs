use std::cell::RefCell;
use std::collections::HashMap;

use super::*;

fn recording() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("fixtures/backfill/github")
}

fn widgets() -> GitHub<Recorded> {
    GitHub::new(
        Recorded::new(&recording()),
        "acme/widgets".parse().unwrap(),
        "github.com",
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

#[test]
fn repo_is_owner_slash_name() {
    assert!("acme/widgets".parse::<Repo>().is_ok());
    assert!("acme/wid.gets-2_x".parse::<Repo>().is_ok());
    for bad in [
        "acme",
        "acme/",
        "/widgets",
        "a/b/c",
        "acme/..",
        "acme/wid gets",
        "acme/w?x",
    ] {
        assert_eq!(bad.parse::<Repo>(), Err(RepoError), "{bad}");
    }
}

#[test]
fn runs_are_read_from_the_recording() {
    let runs = widgets().runs().unwrap();
    assert_eq!(runs.len(), 11);
    let second = runs.iter().find(|run| run.id == 102).unwrap();
    assert_eq!(second.attempt, 2);
    assert!(second.completed);
    assert_eq!(second.branch.as_deref(), Some("main"));
    assert_eq!(
        second.commit.as_ref().map(CommitId::as_str).map(str::len),
        Some(40)
    );
    assert!(!runs.iter().find(|run| run.id == 106).unwrap().completed);
    // A run is cancelled by its conclusion, not by a job's: 109's second
    // job was cancelled, the run failed.
    let cancelled = |id| runs.iter().find(|run| run.id == id).unwrap().cancelled;
    assert!(cancelled(110) && cancelled(111));
    assert!(!cancelled(109) && !cancelled(106));
}

#[test]
fn a_run_starts_at_its_attempts_start_or_else_when_it_was_created() {
    let runs = widgets().runs().unwrap();
    let start = |id| &runs.iter().find(|run| run.id == id).unwrap().started_at;
    // Attempt 2 at run 102 started after the run was created.
    assert_eq!(start(102), "2026-10-03T09:20:01Z");
    // Run 101's listing gives no start: when it was created.
    assert_eq!(start(101), "2026-10-02T09:13:51Z");
}

#[test]
fn jobs_are_those_of_the_runs_attempt() {
    let forge = widgets();
    let runs = forge.runs().unwrap();
    let second = runs.iter().find(|run| run.id == 102).unwrap();
    let jobs = forge.jobs(second).unwrap();
    assert_eq!(jobs.len(), 1);
    assert_eq!(jobs[0].id, 2021);
    assert_eq!(jobs[0].name.as_raw(), "nextest");
    assert_eq!(
        jobs[0].url,
        "https://github.com/acme/widgets/actions/runs/102/job/2021"
    );
}

#[test]
fn artifacts_say_whether_they_expired_and_download_as_archives() {
    let forge = widgets();
    let runs = forge.runs().unwrap();
    let third = runs.iter().find(|run| run.id == 103).unwrap();
    let artifacts = forge.artifacts(third).unwrap();
    assert_eq!(
        artifacts
            .iter()
            .map(|artifact| (artifact.id, artifact.expired))
            .collect::<Vec<_>>(),
        [(3031, false), (3032, true)]
    );
    assert_eq!(artifacts[0].size_in_bytes, Some(732));
    assert!(matches!(
        forge.artifact_archive(&artifacts[0]).unwrap(),
        Fetched::Got(bytes) if bytes.starts_with(b"PK")
    ));
}

#[test]
fn a_log_the_forge_no_longer_keeps_is_gone() {
    let job = Job {
        id: 2071,
        name: Tainted::raw("test"),
        url: String::new(),
    };
    assert_eq!(widgets().job_log(&job).unwrap(), Fetched::Gone);
}

#[test]
fn listings_are_read_page_by_page_until_a_short_page() {
    let mut fake = Fake::default();
    let page = |ids: &[u64]| {
        let runs: Vec<String> = ids
            .iter()
            .map(|id| format!(r#"{{"id":{id},"status":"completed"}}"#))
            .collect();
        ok(&format!(r#"{{"workflow_runs":[{}]}}"#, runs.join(",")))
    };
    let path = "/repos/acme/widgets/actions/runs";
    fake.answers
        .insert(format!("{path}?per_page=2&page=1"), page(&[9, 8]));
    fake.answers
        .insert(format!("{path}?per_page=2&page=2"), page(&[7, 6]));
    fake.answers
        .insert(format!("{path}?per_page=2&page=3"), page(&[5]));
    let forge = GitHub::new(fake, "acme/widgets".parse().unwrap(), "github.com").with_per_page(2);
    let ids: Vec<u64> = forge.runs().unwrap().iter().map(|run| run.id).collect();
    assert_eq!(ids, [9, 8, 7, 6, 5]);
    assert_eq!(forge.transport.asked.borrow().len(), 3);
}

#[test]
fn test_only_runs_of_a_push_event_are_marked_pushed() {
    let mut fake = Fake::default();
    fake.answers.insert(
        "/repos/acme/widgets/actions/runs?per_page=100&page=1".to_owned(),
        ok(r#"{"workflow_runs":[
            {"id":1,"event":"push"},
            {"id":2,"event":"pull_request"},
            {"id":3,"event":"pull_request_target"},
            {"id":4,"event":"pull_request_review"},
            {"id":5,"event":"pull_request_review_comment"},
            {"id":6,"event":"schedule"},
            {"id":7,"event":"workflow_dispatch"},
            {"id":8,"event":"merge_group"},
            {"id":9,"event":"workflow_run"},
            {"id":10,"event":"issue_comment"},
            {"id":11}
        ]}"#),
    );
    let forge = GitHub::new(fake, "acme/widgets".parse().unwrap(), "github.com");
    let pushed: Vec<u64> = forge
        .runs()
        .unwrap()
        .iter()
        .filter(|run| run.pushed)
        .map(|run| run.id)
        .collect();
    assert_eq!(pushed, [1]);
}

#[test]
fn a_refused_listing_is_an_error_naming_the_status() {
    let mut fake = Fake::default();
    fake.answers.insert(
        "/repos/acme/widgets/actions/runs?per_page=100&page=1".to_owned(),
        Response {
            status: 403,
            body: b"{}".to_vec(),
        },
    );
    let forge = GitHub::new(fake, "acme/widgets".parse().unwrap(), "github.com");
    let error = forge.runs().unwrap_err().to_string();
    assert!(error.contains("HTTP 403"), "{error}");
    assert!(error.contains("backfill again later"), "{error}");
}

#[test]
fn a_run_attempt_has_one_identity_on_one_github() {
    let forge = widgets();
    let runs = forge.runs().unwrap();
    let identities: std::collections::HashSet<String> =
        runs.iter().map(|run| forge.run_identity(run)).collect();
    assert_eq!(identities.len(), runs.len());
    let mut again = runs[0].clone();
    again.attempt += 1;
    assert!(!identities.contains(&forge.run_identity(&again)));
}

#[test]
fn the_host_of_an_api_url() {
    assert_eq!(host_of(DEFAULT_API), "github.com");
    assert_eq!(host_of("https://code.example/api/v3"), "code.example");
    assert_eq!(host_of("https://API.GitHub.com/"), "github.com");
}

#[test]
fn curl_takes_only_https_api_urls_without_credentials() {
    assert!(Curl::new(DEFAULT_API, None).is_ok());
    assert!(Curl::new("https://code.example/api/v3/", None).is_ok());
    for bad in [
        "http://api.github.com",
        "https://user:pw@api.github.com",
        "https://api.github.com?x=1",
        "https://",
        "api.github.com",
    ] {
        assert_eq!(Curl::new(bad, None).err(), Some(CurlError::Url), "{bad}");
    }
    let token = Some(SecretString::from("bad\"token".to_owned()));
    assert_eq!(Curl::new(DEFAULT_API, token).err(), Some(CurlError::Token));
}

#[test]
fn the_token_goes_to_curl_on_stdin_never_on_its_command_line() {
    let secret = "test-token-0123456789";
    let curl = Curl::new(DEFAULT_API, Some(SecretString::from(secret.to_owned()))).unwrap();
    let args = curl.args("/repos/acme/widgets/actions/runs", Path::new("out"));
    assert!(args
        .iter()
        .all(|arg| !arg.to_string_lossy().contains(secret)));
    assert_eq!(
        args.last().unwrap(),
        "https://api.github.com/repos/acme/widgets/actions/runs"
    );
    // Only as curl's first argument does --disable keep it from reading a
    // .curlrc.
    assert_eq!(args.first().unwrap(), "--disable");
    assert!(curl
        .config()
        .contains(&format!("header = \"Authorization: Bearer {secret}\"")));
    assert!(!Curl::new(DEFAULT_API, None)
        .unwrap()
        .config()
        .contains("Authorization"));
}

#[test]
fn test_backfill_reads_only_pushed_runs() {
    let mut fake = Fake::default();
    fake.answers.insert(
        "/repos/acme/widgets/actions/runs?per_page=100&page=1".to_owned(),
        ok(r#"{"workflow_runs":[
            {"id":1,"event":"push","status":"completed","created_at":"2026-10-01T00:00:00Z"},
            {"id":2,"event":"schedule","status":"completed","created_at":"2026-10-02T00:00:00Z"},
            {"id":3,"event":"workflow_dispatch","status":"completed","created_at":"2026-10-03T00:00:00Z"},
            {"id":4,"event":"pull_request","status":"completed","created_at":"2026-10-04T00:00:00Z"}
        ]}"#),
    );
    for id in 1..=4 {
        fake.answers.insert(
            format!("/repos/acme/widgets/actions/runs/{id}/attempts/1/jobs?per_page=100&page=1"),
            ok(r#"{"jobs":[]}"#),
        );
        fake.answers.insert(
            format!("/repos/acme/widgets/actions/runs/{id}/artifacts?per_page=100&page=1"),
            ok(r#"{"artifacts":[]}"#),
        );
    }
    let forge = GitHub::new(fake, "acme/widgets".parse().unwrap(), "github.com");
    let summary = crate::backfill::backfill(&forge, None, false, |_| {}).unwrap();
    assert_eq!(summary.found, 4);
    // Only the push run is read; it left nothing behind.
    assert_eq!(
        summary.skipped.get(&crate::backfill::Skip::NotPushed),
        Some(&3)
    );
    assert_eq!(
        summary.skipped.get(&crate::backfill::Skip::NoTestOutput),
        Some(&1),
        "{:?}",
        summary.skipped
    );
    let asked = forge.transport.asked.borrow();
    for id in 2..=4 {
        assert!(
            !asked
                .iter()
                .any(|request| request.contains(&format!("/runs/{id}/"))),
            "run {id} was read: {asked:?}"
        );
    }
}

#[test]
fn test_a_skipped_job_which_keeps_no_log_leaves_its_run_whole() {
    // GitHub lists a job its `if:` skipped, and answers its log 404, as
    // for an expired one; it never ran, so its run is not partial for it.
    let mut fake = Fake::default();
    fake.answers.insert(
        "/repos/acme/widgets/actions/runs?per_page=100&page=1".to_owned(),
        ok(
            r#"{"workflow_runs":[{"id":5,"event":"push","status":"completed",
            "conclusion":"success","head_sha":"0123456789abcdef0123456789abcdef01234567"}]}"#,
        ),
    );
    fake.answers.insert(
        "/repos/acme/widgets/actions/runs/5/artifacts?per_page=100&page=1".to_owned(),
        ok(r#"{"artifacts":[]}"#),
    );
    fake.answers.insert(
        "/repos/acme/widgets/actions/runs/5/attempts/1/jobs?per_page=100&page=1".to_owned(),
        ok(r#"{"jobs":[
            {"id":40,"name":"nextest","conclusion":"success"},
            {"id":41,"name":"deploy","conclusion":"skipped"}
        ]}"#),
    );
    fake.answers.insert(
        "/repos/acme/widgets/actions/jobs/40/logs".to_owned(),
        ok("    Starting 1 test across 1 binary\n\
            \x20       PASS [   0.004s] crate-a mod::passes\n\
            \x20    Summary [   0.010s] 1 test run: 1 passed, 0 skipped\n"),
    );
    let forge = GitHub::new(fake, "acme/widgets".parse().unwrap(), "github.com");
    let mut store = crate::store::Store::open_in_memory().unwrap();
    let summary = crate::backfill::backfill(&forge, Some(&mut store), true, |_| {}).unwrap();
    assert_eq!(summary.recorded, 1, "{summary:?}");
    let history = store.history(&[]).unwrap();
    assert!(!history.runs()[0].partial());
    let ids: Vec<u64> = forge
        .jobs(&forge.runs().unwrap()[0])
        .unwrap()
        .iter()
        .map(|job| job.id)
        .collect();
    assert_eq!(ids, [40]);
}
