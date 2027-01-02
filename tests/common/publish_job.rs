//! What a workflow's publish job does on each push, whatever wrote the
//! workflow: the reference, `init nextest` or `init lein`. Needs bash.

use std::process::Command;

use serde_json::Value;

/// The commit the stand-in greenshift prints, as a publish prints its own.
const OID: &str = "0123456789abcdef0123456789abcdef01234567";

/// What the publish step did when run for one push.
pub struct Save {
    pub ok: bool,
    /// The arguments greenshift was run with, if it ran.
    pub args: Option<Vec<String>>,
    /// What the step wrote to `$GITHUB_OUTPUT`.
    pub output: String,
}

/// Run the publish job's `save` step, as a push of `git_ref` would run it
/// in a repository whose default branch is `main`, with `greenshift`
/// replaced by one that records its arguments and exits `status`, printing
/// a commit when it succeeds.
pub fn save(workflow: &Value, git_ref: &str, status: u8) -> Save {
    let job = &workflow["jobs"]["publish"];
    let step = job["steps"]
        .as_array()
        .unwrap()
        .iter()
        .find(|step| step["id"] == "save")
        .unwrap();
    let dir = tempfile::tempdir().unwrap();
    let temp = dir.path().join("runner-temp");
    std::fs::create_dir(&temp).unwrap();
    let args = dir.path().join("args");
    let greenshift = temp.join("greenshift");
    std::fs::write(
        &greenshift,
        format!(
            "#!/usr/bin/env bash\nprintf '%s\\n' \"$@\" > {args:?}\n\
             if [[ {status} -eq 0 ]]; then echo {OID}; fi\nexit {status}\n"
        ),
    )
    .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&greenshift, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    let output = dir.path().join("output");
    std::fs::write(&output, "").unwrap();
    // As GitHub runs a `run` step with `shell: bash`.
    let ok = Command::new("bash")
        .args(["--noprofile", "--norc", "-eo", "pipefail", "-c"])
        .arg(step["run"].as_str().unwrap())
        .env("RUNNER_TEMP", &temp)
        .env("GITHUB_OUTPUT", &output)
        .env("GITHUB_REF", git_ref)
        .env("HISTORY_REMOTE", "https://forge.invalid/owner/repo.git")
        .env("DEFAULT_BRANCH", "main")
        .status()
        .unwrap()
        .success();
    Save {
        ok,
        args: std::fs::read_to_string(&args)
            .ok()
            .map(|args| args.lines().map(str::to_owned).collect()),
        output: std::fs::read_to_string(&output).unwrap(),
    }
}

/// The publish job runs for every branch push, never a tag push or a pull
/// request; the default branch's publishes queue in the one repository-wide
/// group, never cancelled, and every other branch's pending save has a
/// group of its own, so none can cancel a default-branch publish waiting in
/// that group. The default branch publishes, folding pending runs in, and
/// keeps a cache copy; every other branch saves its run as pending.
pub fn assert_publishes_every_branch_push(workflow: &Value) {
    let job = &workflow["jobs"]["publish"];
    // After one job, unless the run was cancelled; after a rich and a poor
    // one, whenever the rich one ran to its end.
    let when = if job["needs"] == "test" {
        "!cancelled()"
    } else {
        "always() && (needs.rich.result == 'success' || needs.rich.result == 'failure')"
    };
    assert_eq!(
        job["if"],
        format!("${{{{ {when} && github.event_name == 'push' && startsWith(github.ref, 'refs/heads/') }}}}")
    );
    assert_eq!(
        job["concurrency"],
        serde_json::json!({
            "group": "${{ github.ref == format('refs/heads/{0}', github.event.repository.default_branch) && 'greenshift-history-publish' || format('greenshift-history-pending-{0}', github.run_id) }}",
            "cancel-in-progress": false
        })
    );
    assert_eq!(
        job["env"]["DEFAULT_BRANCH"],
        "${{ github.event.repository.default_branch }}"
    );
    let main = save(workflow, "refs/heads/main", 0);
    assert!(main.ok);
    assert_eq!(
        main.args.unwrap(),
        [
            "history",
            "publish",
            "--remote",
            "https://forge.invalid/owner/repo.git",
            "--db",
            "data/publish.sqlite",
            "--cache-dir",
            ".greenshift/cache",
            "--default-branch",
            "main",
        ]
    );
    assert_eq!(main.output, format!("key=greenshift-history-{OID}\n"));
    for branch in ["refs/heads/feature", "refs/heads/main-2"] {
        let pending = save(workflow, branch, 0);
        assert!(pending.ok, "{branch}");
        assert_eq!(
            pending.args.unwrap(),
            [
                "history",
                "publish",
                "--pending",
                "--remote",
                "https://forge.invalid/owner/repo.git",
                "--db",
                "data/publish.sqlite",
            ],
            "{branch}"
        );
        // A pending save has no canonical history to cache.
        assert_eq!(pending.output, "", "{branch}");
    }
    // A pending ref already holding something else fails the job, as the
    // CLI's exit status 1 says.
    assert!(!save(workflow, "refs/heads/feature", 1).ok);
}

/// Each job that runs tests exports only the run it recorded: what a pending
/// save needs, and all a default-branch publish adds.
pub fn assert_exports_a_delta(workflow: &Value) {
    let runs: Vec<&str> = workflow["jobs"]
        .as_object()
        .unwrap()
        .values()
        .flat_map(|job| job["steps"].as_array().unwrap())
        .filter(|step| step["name"] == "Run tests and export data")
        .map(|step| step["run"].as_str().unwrap())
        .collect();
    assert!(!runs.is_empty());
    for run in runs {
        assert!(run.contains("--history-artifact-mode delta"), "{run}");
    }
}
