//! What a test job's test step does, whatever wrote the workflow:
//! `init nextest` or `init lein`. Needs bash.

use std::path::PathBuf;

/// What the test step of a job does, run in bash as the forge runs it
/// (`bash --noprofile --norc -eo pipefail`), in a scratch workspace with
/// `files` in the project directory and a stub greenshift that records
/// its arguments.
pub struct TestStep {
    pub ok: bool,
    pub stdout: String,
    /// The stub's arguments, if it ran.
    pub argv: Option<Vec<String>>,
    /// The project directory the step ran in.
    _workspace: tempfile::TempDir,
    pub project: PathBuf,
}

/// The jobs of a workflow with a rich and a poor job that run tests.
pub const TEST_JOBS: [&str; 2] = ["rich", "poor"];

pub fn run_test_step(workflow: &serde_json::Value, job: &str, files: &[(&str, &[u8])]) -> TestStep {
    let run = workflow["jobs"][job]["steps"]
        .as_array()
        .unwrap()
        .iter()
        .find(|step| step["name"] == "Run tests and export data")
        .expect("a test step");
    assert_eq!(run["shell"], "bash");
    let script = run["run"].as_str().unwrap();
    let workspace = tempfile::tempdir().unwrap();
    let project = match run["working-directory"].as_str() {
        Some(dir) => workspace.path().join(dir),
        None => workspace.path().to_owned(),
    };
    std::fs::create_dir_all(&project).unwrap();
    for (name, content) in files {
        let path = project.join(name);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, content).unwrap();
    }
    let temp = workspace.path().join("runner-temp");
    std::fs::create_dir(&temp).unwrap();
    let argv_file = workspace.path().join("argv");
    let stub = temp.join("greenshift");
    std::fs::write(
        &stub,
        "#!/usr/bin/env bash\nprintf '%s\\0' \"$@\" > \"$GREENSHIFT_TEST_ARGV\"\n",
    )
    .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&stub, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    let output = std::process::Command::new("bash")
        .args(["--noprofile", "--norc", "-eo", "pipefail", "-c", script])
        .current_dir(&project)
        .env("RUNNER_TEMP", &temp)
        .env("GITHUB_WORKSPACE", workspace.path())
        .env("GITHUB_SHA", "f".repeat(40))
        .env("GITHUB_OUTPUT", workspace.path().join("output"))
        .env("HISTORY_REMOTE", "https://example.invalid/repo.git")
        .env("GREENSHIFT_TEST_ARGV", &argv_file)
        .output()
        .unwrap();
    let argv = std::fs::read(&argv_file).ok().map(|bytes| {
        bytes
            .split(|b| *b == 0)
            .map(|arg| String::from_utf8(arg.to_vec()).unwrap())
            .collect::<Vec<_>>()
    });
    // `printf '%s\0'` ends every argument with a NUL: drop the empty
    // piece after the last.
    let argv = argv.map(|mut argv| {
        assert_eq!(argv.pop().as_deref(), Some(""));
        argv
    });
    TestStep {
        ok: output.status.success(),
        stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
        argv,
        _workspace: workspace,
        project,
    }
}

/// Check that greenshift was run with `argv` as the test step of `job` runs
/// it, for `backend`: the rich job plans from the history and hands the split
/// on, and the poor job takes that split and is given no history to plan from.
pub fn assert_runs_its_group(argv: &[String], backend: &str, job: &str) {
    let first = match job {
        "rich" => "--history-remote",
        "poor" => "--poor-from",
        other => panic!("{other} is neither rich nor poor"),
    };
    assert_eq!(argv[..3], ["run", backend, first], "{argv:?}");
    let given = |flag: &str| argv.iter().any(|arg| arg == flag);
    assert_eq!(given("--rich-to"), job == "rich", "{argv:?}");
    assert_eq!(given("--history-cache-dir"), job == "rich", "{argv:?}");
}
