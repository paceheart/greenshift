# greenshift

greenshift picks which tests to run from what your tests have done before.

It is early. This release records test history from JUnit XML into a
per-repo SQLite store (`greenshift ingest`), chooses tests from that
history (`greenshift select`) and writes that choice as a cargo-nextest
filterset (`greenshift nextest-filter`) or, for any test runner, as JSON
rich and poor groups of the current tests (`greenshift plan`).
`greenshift run nextest` does the whole cycle with cargo-nextest: list,
plan, run and record, and `greenshift init nextest` sets a repository up
to do it in CI. `greenshift run lein` and `greenshift init lein` do the
same for Leiningen projects. `greenshift import rtptorrent` records test
history from the RTPTorrent dataset.

## Ingest

```
greenshift ingest <JUNIT_XML>... [--db PATH] [--commit SHA] [--source NAME]
                  [--branch NAME | --tag NAME] [--partial]
```

A bundle of previously unseen unique reports is recorded as one aggregate run.
Repeated files collapse; an all-seen bundle is a no-op, while mixing seen and
unseen reports conflicts without recording anything. For example, with
cargo-nextest's JUnit output turned on in `.config/nextest.toml`:

```toml
[profile.default.junit]
path = "junit.xml"
```

```
cargo nextest run
greenshift ingest target/nextest/default/junit.xml \
    --commit "$(git rev-parse HEAD)" --source nextest
```

- `--db` defaults to `.greenshift/history.sqlite`; the directory is created.
  greenshift only writes to its own stores: a SQLite file that already holds
  another program's tables is refused with exit 1 and left untouched.
- `--commit` is optional. It is 7 to 64 hex digits (a full SHA-1 or
  SHA-256 object name, or an abbreviation of one at least 7 long), stored in
  lower case; anything else, such as `HEAD` or a tag, is a usage error
  (exit 2). Runs recorded before this check keep whatever they were given.
  `--source` names the producer or CI job (default `junit`).
- `--branch` names the branch the tests ran on, and the output says it
  (`... on branch NAME`). It is not part of `--source`: the source says
  what produced the results, the branch what they ran on. Without the
  flag it comes from the CI environment: `GITHUB_HEAD_REF` when it is
  nonempty (a pull request's branch, on GitHub Actions), else
  `GITHUB_REF_NAME` (the branch pushed). Forgejo and Gitea Actions set
  the same variables. An empty variable counts as unset; with neither
  flag nor variable, the run has no branch. Runs recorded before
  greenshift stored branches have none.
- `--tag` names the tag the tests ran on instead (`... on tag NAME`).
  Without either flag, a tag push is one: when `GITHUB_REF_TYPE` is
  `tag`, `GITHUB_REF_NAME` is the run's tag and the run has no branch.
  A run has a branch or a tag, never both, so giving both flags is a
  usage error (exit 2), and either flag replaces what the CI
  environment says. Only the tag pushed is recorded, not other tags on
  the commit.
- Inside GitHub Actions (`GITHUB_RUN_ID` set), the run also keeps which
  Actions run attempt recorded it: `GITHUB_RUN_ID`, `GITHUB_RUN_ATTEMPT`
  and the host of `GITHUB_SERVER_URL`, kept as a digest, so `backfill`
  does not record that run attempt a second time. `run nextest` and `run
  lein` keep it too. Outside Actions the run keeps none, and runs recorded
  before greenshift kept it have none.
- `--partial` records the run as holding only part of the suite: one pass
  of several when another wrote no JUnit, say. `select` never counts a
  partial run as full, whatever its size, so it never decides which tests
  there are. Its passes and failures count for their tests as a full run's
  do; a test it does not hold gets neither.
- Imports are idempotent per report: the key is SHA-256 of its exact bytes
  together with the normalized textual `--commit`. Paths and file order do
  not enter the key; repeated identical files in one invocation count once.
  Byte-different XML is distinct even when its parsed tests are equal.
  Without `--commit`, all imports share one unknown-commit namespace.
  Abbreviated and full commit strings remain distinct; no Git lookup occurs.
- When every report is new, all files form one run. When every report was
  already imported, greenshift reports `already recorded` without adding
  another observation or changing the original grouping, time or metadata.
  Changed source/partial/branch/tag metadata produces a warning and retains
  the first values: a retry cannot upgrade a partial run to full. When only
  some reports are already present, the whole import fails with an overlap
  error rather than double-counting old reports or dropping unseen ones.
- Grouping is first-recorded, not regrouped on replay. Importing A then B
  separately, then A+B, keeps two runs; fresh A+B makes one. Importing A
  then A+B conflicts; A+B then A is an already-present subset. Subset or
  spanning-group replays check membership only: per-report contributions
  cannot be recovered from aggregate results, so aggregate equivalence is
  not independently verified. Exact-group replays with disagreeing stored
  results fail. Report fingerprints supplied by a transported database are
  producer claims, not proof a test executed or unavailable XML was genuine.
- `ingest` imports reports; it does not infer new executions. The CI helper
  `scripts/record-history.sh` follows these same import rules, so separate CI
  executions with identical report bytes and commit can be retries. First-class
  `run nextest` records every actual execution separately, even with identical
  reports. Older history has no raw report fingerprints and stays unkeyed;
  its first new keyed import may coexist with an equivalent legacy observation.
- Stores opened for writing and exported snapshots use schema 8 (5 added
  report memberships, 6 the Actions run attempt a run was recorded in, 7 when
  each run started, which orders history, 8 the runs `backfill` read and
  skipped, which no snapshot carries), even
  for unkeyed executions. Read-only opens and snapshot export do not migrate
  their input. Upgrade every importer, runner and trusted
  publisher sharing the store or history ref together; older binaries reject
  newer stores. Do not
  downgrade or strip the membership table to make an old publisher accept it.
  A stale or rolled-back CI pin can leave the job green while printing
  ⚠ warnings containing `unsupported snapshot schema version` and
  `History was not published`: history publication stops and that run's artifact
  is not recovered automatically. Move the pin forward to a schema-8-capable release; do not
  downgrade the database. Releases up to 0.13.0 cannot read history published
  as chunks: they warn `history commit must contain exactly one regular
  snapshot`, and neither restore nor publish.
  Membership survives snapshot export, merge and restore. Publication keeps
  the remote destination's grouping/provenance; restore into an existing store
  keeps the local destination's. Unlike strict local imports, transport excludes
  an entire partially overlapping incoming group, warns with its opaque history
  ID, and still transfers unrelated runs. It neither splits aggregates nor counts
  overlapping reports twice. After publication, that group's unseen reports
  remain only in the source artifact, not the canonical snapshot; there is no
  automatic recovery. After restore, excluded remote groups remain in the source
  rather than the local store. A retained local grouping can still be excluded
  by the next publication: successful restore does not reconcile that conflict.
  [Durable history](docs/design/durable-history.md#schema-5-report-memberships)
  describes the typed outcomes and limitations.
- greenshift's messages show what was given on the command line (paths,
  and in usage errors a rejected value or an unexpected argument or
  subcommand) with control characters and backslashes escaped as in
  Rust's `{:?}`, so a file name cannot send terminal escape sequences or
  break a line.
- A test is identified by suite and name. The suite is the testcase's
  `classname`, or the enclosing `<testsuite>` name when there is none; it is
  empty when neither is given.
- Outcomes are `passed`, `failed`, `error` and `skipped`; durations are
  stored in whole milliseconds. Failure text and test output are not stored.
- greenshift exits 1 and writes nothing if any file is unreadable or not
  UTF-8, is XML that quick-xml rejects, has no root element or ends before
  it is closed, has a root other than `<testsuites>` or `<testsuite>`, has
  content outside the root element, or has a `<testcase>` without a name or
  with a `time` that is not seconds. Inside a
  `<testcase>`, only which `<failure>`, `<error>` and `<skipped>` children it
  has is read; anything else there, nested testcases included, is ignored.
- An entity or character reference that cannot be resolved, in element text
  or in an attribute greenshift reads, is also an error. Only XML's five
  predefined entities (`&amp;` and so on) are known; entities declared in a
  DTD are not supported. Other attributes are not read. greenshift does not
  otherwise validate XML well-formedness: the input is expected to come from
  a known producer.

Known producers: cargo-nextest, vaelii's test runner and `greenshift run
lein`'s reporter. Anything that writes
the common `<testsuites>/<testsuite>/<testcase>` shape should work.

## Import RTPTorrent

```
greenshift import rtptorrent <PROJECT_DIR> [--db PATH] [--commits FILE]
                             [--source NAME]
```

`import rtptorrent` records one project of
[RTPTorrent](https://zenodo.org/records/3712290) (Mattis et al., MSR
2020), a dataset of Travis CI test results of Java projects, as history,
so that `select` reads it as it reads any other. `PROJECT_DIR` is one of
the dataset's `<user>@<project>` directories, by a path to it that ends
in its name: the project is named after that name as written (a symlink
by its own name, not its target's). A trailing `/` or `/.` is ignored;
a path with no name at the end, such as `.`, `<dir>/..` or `/`, is
refused.

```
greenshift import rtptorrent MSR2/brettwooldridge@HikariCP \
    --db hikaricp.sqlite
```

- **Runs.** Each Travis CI job in the project's job table,
  `<user>@<project>.csv`, is one run, from `--source` (default
  `rtptorrent`), recorded in ascending job id: Travis numbers its jobs
  in the order they were made, whatever order the table lists them in.
  `--history` is another name for `--db`.
- **Tests.** A row of the table is a test class, not a method: the
  dataset's readme gives `testName` as the "Java class name of the test
  case". Each is recorded as the test with that suite and the name `*`.
  The run's file entry says so: it is the table's name, the job and the
  granularity, as in
  `brettwooldridge@HikariCP.csv#travisJobId=40783956&granularity=class`.
- **Verdict.** A class failed when it has failures, else errored when it
  has errors, else was skipped when every method was (or none ran),
  else passed. A class with several rows in one job is one result: the
  most severe outcome, the durations summed, as for a test repeated in
  JUnit.
- **Commit.** From the dataset's commits table, when it lists exactly
  one commit for the job. `--commits` names the table; by default it is
  `tr_all_built_commits.csv` in the directory above `PROJECT_DIR` as
  written (`ds` for `ds/<user>@<project>`, `.` for a bare name), even
  when `PROJECT_DIR` is a symlink. A job that built several commits, or
  none listed, has no commit: which one it tested is not known. The
  dataset gives no branch or start time, so runs have neither.
- **Again.** Each job is keyed as `ingest` keys a report, by its commit
  and its rows' bytes. Importing a project again skips a job already
  recorded with the same commit and the same rows, but records again a
  job whose commit changed (another commits table that gives it another
  commit, or none): the key is not the job id alone. A job skipped keeps
  the source it was first recorded from: importing it under another
  `--source` warns, as `ingest` does, and changes nothing. The table is
  read in full before anything is recorded, so a malformed one records
  nothing; each job is then recorded on its own, so an interrupted
  import is finished by running it again.

The output says how many runs were recorded, how many of them failed and
had no commit, and how many jobs were already recorded:

```
greenshift: imported 1662 runs (132 failing, 201 with no commit) with 23693 results from MSR2/brettwooldridge@HikariCP/brettwooldridge@HikariCP.csv into hikaricp.sqlite; 0 jobs already recorded
```

RTPTorrent is licensed CC BY 4.0. The few HikariCP jobs in
`fixtures/rtptorrent`, which the tests import, are cut from it; see
`fixtures/rtptorrent/ATTRIBUTION`.

## Select

```
greenshift select [--db PATH] [--source NAME]... [--min-runs N]
                  [--coverage N] [--confidence N]
                  [--estimator wilson|empirical|smoothed]
                  [--blindfold RUN]
```

`select` reads the store and writes nothing. It sorts the tests of your
suite into *rich* tests, which together have caught every failure
on record, and *poor* tests, which can run after them:

- **Full runs.** Runs are taken oldest first. A run ingested with
  `--partial` is never full. Of the rest, the first is full; after that
  a run is full when it has at least 90% as many results as the largest of
  the three full runs before it, so a short run (say, of only the selected
  tests) is not full either. A result counts for its test whether or not
  its run is full; a test that an unfinished run did not reach gets neither a
  pass nor a failure from it. With `--source`, given once or more, only runs from
  those sources are read; by default all are.
- **Green bar and suite size.** That 90% is the *green bar*: short runs
  never lower it, however many there are. How large the suite is is a
  separate estimate, the same until the suite shrinks by more than a tenth
  at once. Then, once 10 runs in a row are under it, none of them partial or
  empty, they are taken for the suite: the newest of them with at least 90%
  as many results as their largest gives the tests, and later runs are
  compared with them. None of these runs is full or green, nor is a later
  one under the green bar, because a suite that lost a test and one that
  hangs in it every night send the same reports. Nor does a run that failed
  become green because the test that failed has left the suite. The next run
  over the green bar puts both back together. The 10 is a guess that has not
  been measured. So give `ingest` `--partial` for a run of only some of the
  tests: ten in a row that are not marked are taken for the suite. `run` does
  not mark one for you when arguments after `--` choose fewer tests; one run
  of all of them puts the suite back.
- **When the suite shrank for good.** The green count stays where it was,
  and `select`, `nextest-filter`, `plan` and `run` say so on stderr, with the
  number of results a green run takes. To count green runs of the smaller
  suite, record them under a new `--source` and select from that source: its
  first run is full, and its green runs are counted from zero. The failures
  recorded under the old source are not read then. If the runs are short
  because a test stopped reporting, fix that instead: a new source would
  take the short runs for whole ones.
- **Universe.** The tests of the newest full run, or of the newest run that
  stands for a smaller suite, as above. `select` is given no list
  of the tests there are. `plan`, `nextest-filter` and `run` are, and take
  that list as the universe instead: see **Inventory** and **Groups** below.
- **Rows.** Every run, full or not, in which a universe test failed
  (`failed` and `error` count alike; `skipped` counts as neither a pass nor
  a failure). Full runs in which no test failed are *green*. A run in which
  only tests outside the universe failed is neither a row nor green. A run
  that is not full is never green, as the tests it left out may have failed.
- **Rich.** Tests are picked one at a time, highest failure chance per
  second first: f / (f + p) / median, where f is the failures the test is
  expected to newly catch (its rows, each counted by the chance that the
  picks so far miss it) and p its passes in any run read. Ties go to the
  shorter median, then suite, then name, in byte order. Picking stops when
  every row has a pick that failed in it, so the picked tests together fail
  in every row; a test that fails in no row left is never picked. How much of
  that order is rich is up to `--coverage` and `--confidence`, below.
- **Missed rows.** A row in which a pick failed is caught, and a full run in
  which none did is missed. An unfinished run may have stopped before a pick
  that would have failed in it, so there it is a matter of chance. Say test e
  failed in it and pick x did not run (or was skipped). Of the n runs in
  which e failed and x ran, x failed in k: x would have failed here with a
  chance of k / (n + 2), and with none when k is 0. Where several tests
  failed, x has the mean of its chances. A test u that passed in the same
  run speaks against x: its own chance of failing where x does is taken off,
  as x × (1 - u), for the likeliest such u. The row is caught with the chance
  of the best pick. So a slow test that fails only together with a fast one
  adds little, and is rich only when nearly all there is to know is asked
  for.
- **Poor.** Every other universe test with at least `--min-runs` results
  (default 120) that passed, failed or errored, in any run read; skips do
  not count. The rest are *new* and not listed.
- **Median.** A test's duration is the median of its last 5 non-skipped
  results that have one, in any run read; a test with none gets the median of the other
  tests' medians (1 ms if no test has one). 0 ms counts as 1 ms.

Output is one line per test, rich in pick order, then poor by median, suite
and name, with five tab-separated columns:

```
class	coverage	confidence	suite	name
```

- `class`: `rich` or `poor`.
- `coverage`: the percentage of rows that this test and every line before it
  are expected to catch, to one decimal. It reads `100.0` only when every row
  has a test among them that failed in it, and on every poor line.
- `confidence`: an estimate, as a percentage to one decimal, of how likely
  the whole suite is to be green once this test and every line before it
  pass, from the number of green full runs G and the rows they miss R: of the
  G + R runs in which none of those tests failed, G were green. Where R is a
  matter of chance, it is the average of the estimate over each R, by how
  likely that R is. Unfinished runs in which the same one test failed, with the
  same best pick, share one unknown chance, so they tend to be missed
  together; other runs are taken to be independent. By default
  (`--estimator wilson`) the estimate is the lower end of the Wilson score
  interval for that share, with z = 1.96: a cautious figure that stays low
  while there are few runs to go on, and is 0 when none of them was green.
  `--estimator empirical` is the plain share G / (G + R), taken as 100%
  when both are 0, and `--estimator smoothed` is (G + 1) / (G + R + 2).
- `suite` and `name`: as stored, with control characters, tabs and
  backslashes escaped as in Rust's `{:?}`, so each test is one line.

By default rich is every picked test. `--coverage N` and `--confidence N`
(percentages from 0 to 100) end rich early, at the first picked test whose
coverage or confidence is at least N; the rest of the picked tests are then
treated like any other non-rich test: poor with enough results, otherwise
new. With neither flag, rich behaves as with `--coverage 100`, which leaves
nothing to chance; a `--confidence` a little under the highest your history
allows leaves out the tests that only repeat what a faster one says. With both,
rich ends at the first test where both hold, so it is never shorter than
either flag alone would make it. If a threshold is never reached, rich is
all the picked tests and stderr names the threshold and the highest value
reached. For a confidence by the default estimator it also says how many green
full runs that would take: with no failing run missed, G of them give
G / (G + 1.96²).

`--blindfold RUN` reads the history as if that run and every run after it
had never been recorded, to see what would have been selected before it.
RUN is the run's id in the store (`runs.id`). Runs are in order of when they
started, and those that started together in order of id. The run can be from
any source: with `--source` too, the chosen sources' runs before it are
read. With the oldest run there is no history. A run that is not in the
store, or a store that is missing, is an error. `nextest-filter` and `plan`
take it too; `run` refuses it, as it records the run it plans.

Exit status:

- 0: the selection was printed. That can be nothing at all: with no row
  there is no rich test, and until a test has `--min-runs` results it is
  new, so a young history lists nothing.
- 1: an error, such as a `--db` file that is not a greenshift store or a
  `--blindfold` run that is not in it.
- 2: no full run from the chosen sources, or no store at all. stderr says
  `no history: run the full suite` and nothing is printed to stdout.
  Runs from the source but none of them full, and a store with no runs,
  are no history too. A store with runs but none from the `--source`
  given exits 2 as well, but stderr names it as a warning instead, so a
  mistyped source does not look like a fresh store:
  `greenshift: warning: history store PATH has 3 runs but none from
  source "jnuit"; it has runs from "junit"`.

## Nextest filter

```
greenshift nextest-filter --inventory FILE [--rich | --poor]
                          [--db PATH] [--source NAME]...
                          [--min-runs N] [--coverage N] [--confidence N]
                          [--estimator wilson|empirical|smoothed]
                          [--blindfold RUN]
```

`nextest-filter` takes `select`'s options, works out `select`'s lines
for the inventory's tests (see **Inventory** below), and prints one
[filterset](https://nexte.st/docs/filtersets/) for `cargo nextest run -E`. `--inventory` is the current
`cargo nextest list --message-format json` output, full or
`--list-type binaries-only`, as a file or `-` for stdin:

```
cargo nextest list --list-type binaries-only --message-format json \
    > inventory.json
cargo nextest run -E "$(greenshift nextest-filter --source nextest \
    --inventory inventory.json)"
```

- **Terms.** In nextest's JUnit, a testcase's `classname` is the test
  binary's id and its `name` the test's name, so each stored test becomes
  `(binary_id(=<suite>) & test(=<name>))`. A test stored with an empty
  suite becomes `test(=<name>)`, which matches that name in every binary.
- **Inventory.** Tests whose binary id is not in the inventory are left
  out: nextest refuses a whole filterset in which a `binary_id(=...)`
  matches no binary, as one does once a binary is renamed or removed.
  They are left out before the cover is picked, so a failure only a gone
  test would have been picked for gets a pick of its own from the tests
  left that also failed in it: one of them, not every one. A full
  listing also names each listed binary's tests, and they are the
  binary's tests in the universe, but for those marked `mismatch`, which do
  not run, as an ignored test does not: a stored test missing from them is left
  out the same way, one that the newest full run lacks is in it with every
  result it has, and one never reported is new. Results stored with no suite
  are left out for a name that a listed test has results of its own under. For a binaries-only
  listing, or a binary a full listing skipped, the universe has the
  binary's tests as `select` would take them. Which runs count as full is still
  decided on the whole runs, and a run in which only tests left out
  failed is never counted as green.
  A binaries-only listing ignores `-E`, and a full one keeps binaries it
  filters out (as `skipped`), so neither drops a binary; `-p`,
  `--exclude` and the target-selection flags (`--lib`, `--test` and so
  on) do, so leave them out when making the inventory.
  The option is required, and an inventory that cannot be read or is not
  such a listing is an error (exit 1).
- **`--poor`** prints the terms of the poor tests joined by ` | `, or
  `none()` when there are none.
- **`--rich`**, the default, prints every test but the poor ones:
  `not (<poor terms>)`, or `all()` when there are none. So tests that are
  new, or not in the store at all, run with the rich tests.
- **Escaping.** Within a term, `)`, `,`, `\` and `/` are escaped with a
  backslash, newline, carriage return and tab as `\n`, `\r` and `\t`, and
  other control characters as `\u{HEX}`, so the filterset is one line.
  Everything else, spaces and `(`, `|`, `&` and `::` included, is written
  as is: nextest reads a matcher up to the first unescaped `)` or `,`.

- **Size.** Linux limits one command-line argument to 128 KiB
  (MAX_ARG_STRLEN, 131,072 bytes with its terminating NUL). A term is
  about 92 bytes (greenshift's own 193 tests average 91.5), so
  `-E "$(...)"` fails with `argument list too long` from about
  131,072 / 92 ≈ 1,400 poor tests on. Past that, the filterset has to
  reach nextest another way than as one argument, such as from a file or
  as a profile's `default-filter` in `.config/nextest.toml`.

With no history (where `select` exits 2) there is no poor test, so
`--rich` prints `all()` and `--poor` prints `none()`, and a fresh repo
runs every test; stderr still says `no history: run the full suite`, and
the exit status is 0. Otherwise the exit status, and stderr for a
threshold never reached, are as for `select`: a store that cannot be
used is an error (exit 1, nothing printed). A store with runs but none
from the `--source` given is treated as no history too (`all()` or
`none()`, exit 0), so the tests still run, but stderr names it as a
warning instead of `no history`, as `select` does.

## Plan

```
greenshift plan --inventory FILE [--db PATH] [--source NAME]...
                [--min-runs N] [--coverage N] [--confidence N]
                [--estimator wilson|empirical|smoothed]
                [--blindfold RUN]
```

`plan` is `nextest-filter` for any test runner. It takes `select`'s
options, works out `select`'s lines with the inventory's tests as the
universe, and splits the tests that exist now into a rich group, to run first, and
a poor group, to run after.
`--inventory` lists those tests, one JSON object per line, as a file or
`-` for stdin:

```
{"suite":"vaelii.core-test","name":"parses-a-rule"}
{"suite":"vaelii.core-test","name":"rejects a bent, (odd) name"}
```

It prints one line of JSON:

```
{"status":"ok","history":"ok","rich":[{"suite":"…","name":"…"},…],"poor":[{"suite":"…","name":"…"},…]}
```

- **Status.** `status` comes first, as it says how far to trust the
  groups. It is `ok` when the plan came from usable history, or there
  was none yet (a store with no runs, or one just created). It is
  `warning` when the plan fell back to every inventory test rich because
  the store could not be used (`history` is `error`); stderr names the
  cause as `greenshift: warning: <cause>`. A store with runs but none
  from the `--source` given is `warning` too, so a mistyped source does
  not look like a fresh store; stderr then says, for instance,
  `greenshift: warning: history store PATH has 3 runs but none from
  source "jnuit"; it has runs from "junit"`. A plan that cannot be made
  at all prints nothing and exits 1 (see Exit status), so a printed plan
  is never `error`.
- **History.** `history` comes next, and says why. It is `ok` when the
  store was read, with or without runs, or was missing and has just
  been created empty (with its directory, as `ingest` would). It is
  `error` when the store could not be used: it was missing and could not
  be created; it exists but cannot be read, is corrupt, or is not a
  greenshift store; or it has runs but none from the `--source` given.
  Runs from that source but none of them full are no history yet, and
  `ok`. An existing store is only read, never migrated or written. With
  `--blindfold` a missing store is not created, and a store that is
  missing, cannot be read or does not hold the run is an error (exit 1).
- **Tests.** A test is its `suite` and `name`, both required strings
  (the suite may be empty), compared exactly with the store's suite and
  name as ingested. Other members are ignored, blank lines are skipped,
  and a test listed twice is planned once. A member repeated within one
  object takes its last value.
- **Groups.** Every inventory test is in exactly one group. Poor is the
  inventory tests on `select`'s poor lines, in `select`'s order. Rich is
  every other inventory test: first `select`'s rich tests in pick order,
  then the rest in inventory order. So tests the store has never seen, and
  those with fewer than `--min-runs` results (`select`'s *new* tests), are
  rich. An inventory test that the newest full run lacks counts with every
  result it has, from any run. Stored tests that are not in the inventory are
  retired: their results are kept, and they are left out
  before the cover is picked: when a failing run's only rich witness is
  gone, the cover picks one of the inventory tests that also failed in
  it instead, not every one of them.
  Which runs count as full is still decided on the whole runs, so a run
  cut short never counts as full because the gone tests are left out.
  A run in which only gone tests failed is never counted as green.
- **Names.** Suite and name are written as JSON strings of the raw text:
  JSON's own escapes only (`\"`, `\\`, `\t`, `\u001b` and so on), none of
  `select`'s display escaping, so they read back exactly as stored. Every
  control character is escaped, DEL and C1 (`\u007f`, `\u009b`) too, and
  so is every character that does not print: format characters such as
  bidi controls (`\u202e`) and zero-width spaces (`\u200b`), the line
  and paragraph separators (`\u2028`, `\u2029`), spaces other than
  U+0020 (`\u00a0`), and private-use and unassigned code points, beyond
  U+FFFF as a surrogate pair. Commas, parentheses, slashes and other
  non-ASCII text are written as they are.

With no history (where `select` exits 2) there is no poor test, so every
inventory test is rich; stderr still says `no history: run the full
suite`. With `history` `error` every inventory test is rich too, and
stderr names the error instead, as `greenshift: warning: <cause>`, so a
store greenshift cannot use slows the tests down but never stops them.
`greenshift: error:` is kept for errors that stop the command. An empty
inventory prints `{"status":"ok","history":"ok","rich":[],"poor":[]}`.

Exit status:

- 0: the plan was printed, with or without history, and whether
  `status` is `ok` or `warning`. stderr names any store error, and any
  `--coverage` or `--confidence` threshold never reached, as for
  `select`.
- 1: the inventory could not be used, and nothing is printed to stdout:
  it cannot be read, or a line of it is not a JSON object with string
  `suite` and `name` (stderr names the line). No line is skipped, as a
  skipped test would be in neither group. Or `--blindfold` was given and
  the store could not be used or does not hold the run.
- 2: a usage error, such as no `--inventory`.

In CI, run the plan's groups whatever its `status`, and turn `warning`
into an annotation, so a fallback shows as ⚠️ rather than ✅. On GitHub
and Forgejo Actions, `::warning::` does that:

```sh
greenshift plan --inventory inventory.jsonl > plan.json
if [ "$(jq -r .status plan.json)" = warning ]; then
  echo '::warning::⚠ greenshift plan fell back to running every test as rich; see the step log'
fi
# run jq -c '.rich[]' plan.json, then jq -c '.poor[]' plan.json
```

The step fails if `plan` exits nonzero, as it does when the inventory
cannot be used, so no `error` status needs handling.

## Run nextest

```
greenshift run nextest [--db PATH] [--source NAME] [--commit SHA]
                       [--branch NAME | --tag NAME] [--min-runs N]
                       [--coverage N] [--confidence N]
                       [--estimator wilson|empirical|smoothed]
                       [--junit-dir DIR] [--rich-to DIR | --poor-from DIR]
                       [--max-filterset-bytes BYTES] [-- NEXTEST_ARGS...]
```

`run nextest` lists the tests with cargo-nextest, plans them as `plan`
does, runs the rich group and then the poor group, and records both
groups' results in the store as one run:

```
greenshift run nextest --commit "$(git rev-parse HEAD)" -- --no-fail-fast
```

- **List.** `cargo nextest list --message-format json` gives the tests:
  each listed binary's testcases that its filters select. A test's suite
  is its binary id and its name the test's name, as in nextest's JUnit.
- **Plan.** The tests are split into rich and poor as `plan` splits an
  inventory, with `select`'s options. Only runs from `--source` are read
  (default `nextest`), and the run is recorded as from it. A missing
  store is created empty, so every test is rich and stderr says
  `no history: run the full suite`. A store that cannot be read, or that
  has runs but none from `--source`, is named on stderr as
  `greenshift: warning: <cause>`, followed by
  `greenshift: running every test as rich`, and every test is rich.
- **Run.** Each group runs as `cargo nextest run -E <filterset>`, the
  filterset naming the group's tests one by one, rich first. The poor
  group runs whether or not the rich group failed. An empty group does
  not run; with no test in either, the rich group runs with `none()`, so
  nextest's `--no-tests` decides the outcome, and nothing is recorded.
- **Batches.** A group whose filterset is longer than
  `--max-filterset-bytes` (default 100,000) runs as several
  `cargo nextest run`s, each naming the next tests in the group's order
  that fit. Every one of them runs, whether or not one before it
  failed. A single test whose term is longer still runs alone. The
  default keeps each `-E` under Linux's 131,072-byte limit on one
  argument (see **Size** under Nextest filter).
- **JUnit.** Each `cargo nextest run` writes JUnit to a file of its own
  in a scratch directory that greenshift removes at the end. greenshift
  sets the file in a tool config file (`--tool-config-file`), which
  nextest ranks below `.config/nextest.toml`. The runs use the profile
  `greenshift`, which inherits the repository's `default` profile; a
  `--profile` among NEXTEST_ARGS, or else a nonempty `NEXTEST_PROFILE`,
  is used instead, and then works only if `.config/nextest.toml` does
  not set that profile's `junit.path`.
- **`--junit-dir DIR`** keeps a copy of each JUnit file the run wrote in
  `DIR`, created if missing, under the name the run gave it: `rich-1.xml`
  for the rich group's first `cargo nextest run`, then `rich-2.xml`,
  `poor-1.xml` and so on. A file there of the same name is replaced and
  any other is left alone, so give each run an empty directory to upload
  its reports as a CI artifact. stderr says how many it kept; a file
  that cannot be copied is named there, and changes neither the exit
  status nor what is recorded.
- **Record.** Every JUnit file written is ingested as one run, as
  `ingest` records it, with `--commit` if given, and the branch or tag
  as `ingest` finds it: `--branch` or `--tag`, else the CI environment.
  When a run wrote no JUnit, the files that exist are recorded as a
  partial run, and stderr names each missing file. When none exist,
  nothing is recorded. A failure to record is named on stderr and does
  not change the exit status.
- **`--rich-to DIR`** and **`--poor-from DIR`** run one group each, for
  two CI jobs: see [Run the groups in two jobs](#run-the-groups-in-two-jobs).
- **NEXTEST_ARGS**, after `--`, go to `cargo nextest run`, after
  greenshift's own arguments. They go to `cargo nextest list` as well,
  except runner and reporter options that only `run` takes (such as
  `--no-fail-fast`, `-j` and `--retries`). Options that choose tests,
  `-E` and `--partition`, go to `list` only: the listing applies them,
  and a second `-E` on `run` would add the tests it matches to the
  group's. Test name filters and everything after a further `--` go to
  both.

Exit status:

- The exit status of the first `cargo nextest run` that failed, in the
  order they ran, or 0 when every one succeeded. One that could not start
  counts as 1, and one a signal ended as 128 plus the signal.
- The exit status of `cargo nextest list` when it fails, with nothing run
  or recorded.
- 1 for an error before any test runs, such as listing output that
  greenshift cannot read; 2 for a usage error.

## Run lein

```
greenshift run lein [--db PATH] [--source NAME] [--commit SHA]
                    [--branch NAME | --tag NAME] [--min-runs N]
                    [--coverage N] [--confidence N]
                    [--estimator wilson|empirical|smoothed]
                    [--junit-dir DIR] [--rich-to DIR | --poor-from DIR]
                    [--max-only-bytes BYTES] [-- LEIN_TEST_ARGS...]
```

`run lein` does for a Leiningen project what `run nextest` does for a
Rust one: it lists the tests, plans them as `plan` does, runs the rich
group and then the poor group, and records both groups' results as one
run, one result per deftest. Run it in the project's root:

```
greenshift run lein --commit "$(git rev-parse HEAD)"
```

- **List.** One `lein test` JVM lists the tests, through lein's own
  selection: `lein update-in :injections conj '(load-file "...")' --
  test LEIN_TEST_ARGS`, where the injected file makes
  `clojure.test/run-tests` write each var lein selected and run none. So
  the listing is exactly what `lein test` would run: its discovery, its
  `:test-selectors` (`:default` with no arguments), namespace metadata
  and tests that macros define (`defspec`, your own). A test's suite is
  its namespace and its name the var's. stderr says how many it listed
  and how long that took. The listing compiles the whole test tree once,
  and the group runs compile it about once more between them.
- **Plan.** As `run nextest` plans, with `--source` defaulting to `lein`.
  With `--source` the run is recorded as from that source.
- **Run.** Each group runs in one more JVM, the rich group first, as
  `lein update-in :injections conj '(load-file "...")' -- test :greenshift`.
  The `:greenshift` selector, which `init lein` adds to project.clj,
  reads the group's names from a file greenshift writes (one `ns/var`
  per line, the path in `-Dgreenshift.names`) and loads only the
  namespaces it names. A project without the selector (or with a
  `:test-selectors` that is computed, `~(...)`) runs each group as
  `lein test :only ns/var ...` instead, in batches of at most
  `--max-only-bytes` of names (default 100,000), and stderr says so. The
  poor group runs whether or not the rich group failed.
- **JUnit.** The injected file also installs greenshift's JUnit reporter
  (ported from vaelii-lacuna's run-vars reporter) and runs the group's
  namespaces in the order the group first names them. One testcase per
  var, with a `<failure>` per failed assertion and an `<error>` per
  exception. A fixture assertion that fails, and a fixture that throws,
  go on a testcase named `fixtures` in the namespace; a namespace whose
  fixtures pass has no such testcase, so the run records only the tests
  listed, plus one `fixtures` testcase for each namespace with a fixture
  that failed (greenshift 0.6.3 and earlier recorded passing fixtures as
  well, and such results in a history are kept as they are); tests the
  group named that never ran (after a fixture error, say) are skipped.
  The file is
  written before lein exits, or by a shutdown hook when a test exits the
  JVM; a JVM that fails before any test runs (a namespace that does not
  compile) writes none, and the run is recorded as partial, or not at
  all when no group wrote a file. Every hook
  chains to what was there, so a project's own `clojure.test` hooks and
  lein's output stay as they are; a `report` method that a test
  namespace defines as it loads is chained to as well, when the run
  starts.
- **`--junit-dir DIR`** keeps a copy of each group's JUnit file, as for
  `run nextest`: `rich-1.xml`, `poor-1.xml`, and with `:only` batches,
  `rich-2.xml` and so on.
- **`--rich-to DIR`** and **`--poor-from DIR`** run one group each, as
  for `run nextest`: see
  [Run the groups in two jobs](#run-the-groups-in-two-jobs).
- **Record.** As `run nextest` records.
- **LEIN_TEST_ARGS**, after `--`, go to the listing's `lein test` only:
  selectors such as `:slow` and namespaces. The runs get only
  `:greenshift` (or `:only` and the names): lein runs a test any one
  selector matches, so a selector given to a run as well would add its
  tests to the group's.
  A namespace given here must be under `:test-paths`: `lein test` loads
  one from anywhere on the classpath, but greenshift does not yet, and
  refuses the run (exit 2, nothing recorded), naming it.
- **Reflection.** lein writes the test form to a file without metadata
  unless project.clj sets `:preserve-eval-meta true` (lein 2.10 and
  later), so with `*warn-on-reflection*` on and without that key, the
  selector's type hints are lost and lein prints reflection warnings for
  it. greenshift's injected files never warn.

Exit status: as for `run nextest`, lein's exit status in place of
nextest's (lein exits 1 when any test fails), or 2 when the run is
refused for a namespace outside `:test-paths`.

## Set up a repo

```
greenshift init nextest --release TAG --sha256 HEX [--ci github|forgejo]
                        [--runs-on LABEL] [--nextest-version VERSION]
                        [--setup CMD] [--test-args-file FILE]
                        [--timeout-minutes MINUTES] [--single-job]
                        [--default-branch NAME] [--branches NAME]... [--force]
```

For example, to pin v0.2.0 (its `.sha256` file gives this checksum), which can
run only one job:

```
greenshift init nextest --single-job --release v0.2.0 \
  --sha256 36a30034902f29885c9763d868aae1ea773ca79ddc710465c025a9f4c524074b
```

That example pins a schema-4 release. Before writing or publishing schema-8
history, upgrade all its writers and trusted publishers
to a schema-8-capable release. Regenerate installed workflows with that
release's independently checked checksum and `--force`. Init validates the
tag and checksum format, not the downloaded binary's schema support. Every
job uses the same pin; do not substitute a publisher built by a test job
or strip report memberships to make an older publisher accept the database.

`init nextest` sets a cargo-nextest repository up to run `greenshift run
nextest` in CI with [durable history](docs/design/durable-history.md), in
one step. Commit what it writes as is:

- **The workflow**, `.github/workflows/greenshift.yml` or
  `.forgejo/workflows/greenshift.yml`: a `rich` job that restores the
  history and runs the tests most likely to fail, a `poor` job that runs
  the others after it (see [Block a merge on the rich tests
  alone](#block-a-merge-on-the-rich-tests-alone)), each uploading the run
  it recorded as a data artifact, and a separate publisher that runs for
  every push the workflow runs on: on the default branch it publishes the
  run, folding in the runs other branches saved, and on any other branch
  it saves the run as pending history. It runs on pushes and by hand, not on pull
  requests, to the branches `init lein` would choose (see **Set up a lein
  project**): those the repository's test workflows filter their pushes
  to, with the default branch added, or else the default branch alone;
  `--default-branch NAME` names the default branch and `--branches NAME`,
  given once for each, the branches, and `init` says on stdout which
  default branch it took and where from. The rich and poor jobs each stop
  after `--timeout-minutes` (default 120), and which runs a push cancels
  is as for `init lein`. Both install cargo-nextest 0.9.143 with
  `cargo install --locked`, or the version `--nextest-version` names.
  `--ci` picks the forge; without it, the one of `.github` and
  `.forgejo` the repository has. `--runs-on` names the runner label
  (default `ubuntu-latest` on GitHub, `docker` on Forgejo), which must be
  an x86_64 Linux runner: releases ship only for
  `x86_64-unknown-linux-musl`. Every action is pinned to a commit, with
  its release in a comment. The GitHub workflow pins actions/checkout
  v7.0.1, actions/cache v6.1.0, upload-artifact v7.0.2 and
  download-artifact v8.0.2, which run on Node 24: a
  self-hosted runner needs Actions Runner 2.327.1 or later. The Forgejo
  workflow keeps checkout and cache at the v4 releases on Forgejo's
  mirror, and Forgejo's own forks of the artifact actions.
- **The pin.** The workflow installs the release `--release` names (newer
  than v0.14.0, which predates `run --rich-to`, or with `--single-job`, than
  v0.1.0, which predates `run nextest`) and refuses it, failing the
  job, unless it matches `--sha256`. Neither has a default: take the
  checksum from the release's `.sha256` file (see **Install a release**)
  and check it independently. Without `--sha256`, `init` refuses (exit
  2) and prints the command that fetches that file's checksum for the
  `--release` given:

  ```
  curl -fsSL https://github.com/paceheart/greenshift/releases/download/TAG/greenshift-TAG-x86_64-unknown-linux-musl.sha256 | cut -d ' ' -f 1
  ```
- **`--setup CMD`**: a shell command the workflow runs in bash, in the
  repository's root, as a step of its own after cargo-nextest is
  installed and before the tests, as for `init lein`: to assemble the
  project, say, or to give the tests job environment, which a step does
  by appending `NAME=VALUE` lines to `$GITHUB_ENV`:

  ```
  greenshift init nextest --release TAG --sha256 HEX \
    --setup 'echo CARGO_BUILD_JOBS=2 >> "$GITHUB_ENV"; echo CARGO_INCREMENTAL=0 >> "$GITHUB_ENV"'
  ```

  Give it once; for several commands, join them or call a script. It
  goes into the workflow as given, `${{ }}` expressions included, which
  the forge evaluates.
- **`--test-args-file FILE`**: a file of `cargo nextest run` arguments,
  one per line, relative to the repository's root, with no `..` parts.
  The test step reads it after `--setup` has run, skips blank lines, and
  runs `greenshift run nextest -- --no-fail-fast ARGS`, each line one
  argument as it is: never split, expanded or run. `run nextest` gives
  them to `cargo nextest list` too, where it takes them (see **Run
  nextest**). A file of

  ```
  --workspace
  --locked
  --features
  fake-clock
  ```

  runs `cargo nextest run --no-fail-fast --workspace --locked --features
  fake-clock`. It need not exist when `init` runs, but at run time a
  missing or empty file, or one with a NUL or carriage return, fails the
  step with an `::error`, as for `init lein`. The workflow runs the tests
  once: a second `cargo nextest run` with other arguments, say without
  the feature, stays in the repository's own CI.

  Running `init` again to pin a new release needs the same
  `--default-branch`, `--branches`, `--setup`, `--test-args-file`,
  `--timeout-minutes` and `--single-job`, as the workflow's header says;
  with them, an unchanged release writes the same workflow.
- **`.gitignore`.** It adds `.greenshift/`, greenshift's own directory
  (the history store `run` keeps by default, and the workflow's history
  cache and artifact), as a line at the end of the repository's
  `.gitignore`, making the file if there is none, and says so. Every
  other byte of the file stays as it was; a line that ignores it
  already (`.greenshift/`, `/.greenshift/`, `.greenshift` or
  `/.greenshift`) leaves the file alone. A `.gitignore` that is a
  symlink is left alone too, and `init` says on stdout to add the line
  by hand, and sets up the rest.

That is all it writes. `run nextest` has nextest send JUnit to files of
its own (see **JUnit** under Run nextest), so it needs no stanza in
`.config/nextest.toml`, and `init` neither reads nor changes that file.
Running `greenshift ingest` on nextest's own JUnit output still needs the
stanza shown under Ingest.

On Forgejo the workflow is **not isolated**: stock Forgejo gives every
step, the tests included, a token that can write the repository, and
ignores `permissions` (see the
[Forgejo capability gate](docs/design/durable-history.md#forgejo-capability-gate)).
The file says so at the top, and `init` says so when it runs. Forgejo
runs the workflows of only the first of `.forgejo/workflows`,
`.gitea/workflows` and `.github/workflows` there is, so `init` also says
when writing `.forgejo/workflows` would stop the others running.

The workflow publishes the history to `refs/greenshift/history`, whole
and never pruned, where anyone who can read the repository can read it:
anyone at all, if the repository is public (see **Publication audience**
below). The generated file says so too.

It prints what it wrote and which check to require. A second run with the
same options changes nothing and says so. A generated file that exists and differs is left
alone, and then nothing at all is written, unless `--force` is given.
To pin a new release, run it again with the new `--release`, `--sha256`
and `--force`.

Exit status: 0 when the repository is set up (with a symlinked
`.gitignore` left alone, as above), 1 for a file left alone, one
reached through a symlink (never followed or replaced), or one that
cannot be read or written, with nothing written, and 2 for a usage
error, such as a missing or malformed `--release` or `--sha256`.

### Block a merge on the rich tests alone

The workflow of `init nextest`, and of `init lein --ci`, runs the tests in two
jobs, so that a merge waits for the rich tests and not for the poor ones:

1. Make the check of the `rich` job a required one: `rich` on GitHub,
   `greenshift / rich (push)` on Forgejo. Do not require `poor` or `publish`.
2. Stop requiring any workflow of your own that runs the whole suite. While it
   is a required check, a merge waits for it, and greenshift shortens nothing.
3. Have the workflow run where the check is needed. It runs on pushes to the
   branches `init` chose, by default the default branch alone. For pull
   requests from other branches, add `pull_request` under its `on`: a required
   check that never reports blocks the merge. On Forgejo that check is
   `greenshift / rich (pull_request)`. A pull request's run is not published.

`init` prints the same advice.

- **`rich`** plans, runs the rich tests, and uploads the split with their
  results (see [Run the groups in two jobs](#run-the-groups-in-two-jobs)).
- **`poor`** starts when `rich` has passed or failed. It runs the poor tests of
  that split and never plans. With no history every test is rich, so it runs
  none and passes. It fails when there is no split, as when `rich` failed
  before it ran a test. It checks out the tested commit by its hash and no push
  or merge cancels it, so it finishes after its branch is merged and deleted.
- **`publish`** records both groups as one run, whether or not a test failed.
  When `poor` uploaded no run (cancelled, out of time, never started), it
  records the rich results alone, as a partial run. Running `poor` again does
  not replace a partial run already published; run all the jobs again to record
  a full one. When a run was uploaded but cannot be downloaded, `publish`
  publishes nothing and fails: re-run it within a day, while the artifacts are
  kept. On GitHub a publish that is waiting to start can be replaced by a newer
  one, and its run is then lost; re-running that publish job within the same day
  saves it.
- **On Forgejo**, cancelling a run cancels its `publish` job too, so the rich
  results of a run cancelled by hand are lost. A push would cancel the whole run
  in the same way, so the workflow tells Forgejo not to: every push's `rich` job
  runs to its end, where on GitHub a newer push to a branch other than the
  default one cancels it. When `rich` failed before it uploaded anything,
  `publish` fails as well, as Forgejo answers a list of no artifacts with an
  error.
- **`--single-job`** writes one job, `test`, that runs every test, and the
  publisher. `init` then gives no advice on what to require.

## Set up a lein project

```
greenshift init lein [--force] [--project-dir DIR]
                     [--ci [github|forgejo] --release TAG --sha256 HEX
                      [--runs-on LABEL] [--java-version VERSION]
                      [--setup CMD] [--test-args-file FILE]
                      [--timeout-minutes MINUTES] [--single-job]
                      [--default-branch NAME] [--branches NAME]...]
```

`init lein` sets a Leiningen project up for `greenshift run lein`. Run it
in the project's root, or in the repository's root with `--project-dir`,
and commit what it changes:

- **project.clj.** It adds the `:greenshift` entry to the literal
  `:test-selectors` map of the `defproject`, as the map's last entry at
  its keys' column, with a comment saying what it is; every other byte
  of the file, comments and layout included, stays as it was. With no
  `:test-selectors`, it adds `:test-selectors {:greenshift ...}` after
  the last option. With no `:default` selector, plain `lein test` still
  runs every test: it never reads the entry. An identical entry is left
  as it is; a different one is a conflict (exit 1, nothing written)
  unless `--force`, which replaces its value. A computed `:test-selectors`
  (`~(...)`) is refused (exit 1); `run lein` then uses `:only`.
- **The workflow**, only with `--ci`: `.github/workflows/greenshift.yml`
  for `--ci github` (the default when `--ci` is given alone) or
  `.forgejo/workflows/greenshift.yml` for `--ci forgejo`, a workflow of
  its own that runs `greenshift run lein` with
  [durable history](docs/design/durable-history.md), in the shape
  `init nextest` writes for that forge (a `rich` and a `poor` job, or with
  `--single-job` one: see [Block a merge on the rich tests
  alone](#block-a-merge-on-the-rich-tests-alone)), with Temurin
  (`--java-version`, default 25, by actions/setup-java v6.3.0), lein 2.12.0 and a cache of
  `~/.m2`, its other actions pinned as for `init nextest`. It is separate from
  the project's own test workflow, which it leaves alone, and runs on
  pushes and by hand, not on pull requests: pushes to the branches the
  repository's test workflow limits its own pushes to, and otherwise to
  the default branch alone, so that it runs on no more branches than
  the project's own CI. Only the branch list is copied, not a `paths` or
  `paths-ignore` filter beside it: every push to those branches runs it,
  whatever the push changes. A test workflow is one in the forge's
  workflow directory (on Forgejo, any of `.forgejo/workflows`,
  `.gitea/workflows` and `.github/workflows`) whose file name, less
  `.yml` or `.yaml`, has `test` in it (not counting `latest`, `attest`,
  `contest`, `protest` or `detest`) or is `ci`, whatever its `name:`;
  `init` copies their `on.push.branches` list when every such workflow
  has one and all have the same. A test workflow with no such list
  (`on: [push, pull_request]`, say) may run on pushes to every branch,
  and then `init` copies none and takes the default branch alone. A
  copied list gets the default branch added when it lacks it, as only
  the publisher's runs there publish canonical history. The default
  branch is the one `--default-branch` names, else the one a remote's
  `HEAD` names (`origin/HEAD`, say), else the one of the remote's `main`
  and `master` the clone has, if it has just one, or else `main`. The
  remotes are tried in turn: the one on the `--ci` forge (for `github`,
  a remote whose URL's host is `github.com` or `ssh.github.com`; for
  `forgejo`, one with any other host but `gitlab.com`,
  `altssh.gitlab.com`, `bitbucket.org` and `altssh.bitbucket.org`, as
  `init` does not know the Forgejo host and asks no host what it
  serves), taking the current branch's push remote or `origin` when more
  than one is; then the current branch's push remote; then `origin`. So
  a clone whose `origin` is a GitHub mirror and whose `forgejo` remote
  is the forge takes the default branch from `forgejo/HEAD` for `--ci
  forgejo`.
  `init` says on stdout which it took and where from, on a line that
  begins `greenshift: default branch: main (from origin/HEAD)` (or
  `(from forgejo/HEAD, the remote on the --ci forge)`) and, when
  git named the branch, goes on to suggest `--default-branch NAME` with
  `--force`; it says `(guessed)` when it fell back to `main`. A remote
  whose `HEAD` is not the forge's default branch, a mirror's say, calls
  for `--default-branch`. `--branches NAME`, given once for each
  branch, sets the branches instead of any copied list, each listed once,
  with the default branch added when they lack it. A branch name may
  not begin with `!` or hold `*`, `?`, `[`, `]`, `+` or `\`, which
  GitHub and Forgejo read in a push branch filter as pattern syntax, so
  that it would not match that branch alone: `init` refuses such a name
  in `--default-branch` or `--branches` (exit 2), and takes none from a
  remote's `HEAD`, saying why on stdout. A copied list is patterns
  already, and is copied as it is; when it holds a pattern, the header
  (and stdout's `(guessed)` line) says pushes run on the branches matching
  the filter, not on branches by those names. The workflow's header says
  which branches it chose and why, and asks for the same
  `--default-branch` and `--branches` when init runs again; to change the
  branches, run init again with `--branches` and `--force` rather than
  editing `branches`, which the next run would replace.
  The rich and poor jobs each stop after `--timeout-minutes` (default 120),
  not the forge's own limit. On GitHub the rich job runs one at a time on
  each branch: a push cancels the one still going on its branch, but on the
  default branch (there, as the forge keeps one job waiting, a newer push
  replaces one that has not started yet). Nothing cancels a poor job.
  Forgejo follows `concurrency` only for a whole workflow, not for a job, so
  there the workflow has pushes cancel nothing. With `--single-job`, the
  test job is as the rich one on GitHub, and on Forgejo a push may cancel
  the run still going on its branch, the default branch's too (current
  Forgejo does so by default), and a cancelled run does not publish. The
  workflow's header says which holds. `--release`
  and `--sha256`
  pin the greenshift release as for `init nextest`, and are required with
  `--ci`; the release must be later than v0.14.0, or with `--single-job`,
  one with `run lein`, later than v0.2.0.
  Without `--sha256`, `init` prints the command that fetches it, as
  `init nextest` does.
  `--runs-on` names the runner label (default `ubuntu-latest` on GitHub,
  `docker` on Forgejo). On Forgejo the workflow is **not isolated**, as
  for `init nextest` (see **Set up a repo**): the file says so at the
  top, and `init` says so when it runs, and also when writing
  `.forgejo/workflows` would stop other workflows running. Its JDK step
  is an action fetched from github.com, and Leiningen's script is
  downloaded from raw.githubusercontent.com and checked against its
  pinned SHA-256 (the setup-clojure action answers HTTP 404 on Forgejo
  runners), so the runner needs to reach both.
- **`--project-dir DIR`**, for a project that is not at the repository's
  root: a relative path inside the repository (no `..` parts, not
  absolute; `.` is the root). `init` edits `DIR/project.clj`, and the
  workflow runs `greenshift run lein` with `DIR` as its working directory
  and keys the `~/.m2` cache on `DIR/project.clj`. greenshift's own
  history cache and artifact stay in `.greenshift` at the repository's
  root.
- **`--setup CMD`**, with `--ci`: a shell command the workflow runs in
  bash, in the repository's root, as a step of its own after the JDK and
  Leiningen are set up and before the tests, for a repository whose
  project CI assembles. Give it once; for several commands, join them
  or call a script. It goes into the workflow as given, `${{ }}`
  expressions included, which the forge evaluates. With `--project-dir`,
  `DIR/project.clj` may then be missing when `init` runs: it says so,
  and leaves the selector for the command to add (without it, `run
  lein` uses `:only`). For example, a repository that overlays upstream
  vaelii, as vaelii-lacuna does, checking it out into `vaelii`:

  ```
  greenshift init lein --ci forgejo --release TAG --sha256 HEX \
    --project-dir vaelii \
    --setup 'tools/fetch-upstream.sh vaelii && VAELII_UPSTREAM="$PWD/vaelii" ./overlay.sh'
  ```

  [tests/golden/init-lein-forgejo-overlay.yml](tests/golden/init-lein-forgejo-overlay.yml)
  is the workflow for such a setup, written out in full.

- **`--test-args-file FILE`**, with `--ci`: a file of `lein test`
  arguments (selectors and namespaces), one per line, for a workflow
  that runs a chosen subset rather than `lein test`'s default selection.
  `FILE` is relative to the project directory (`--project-dir`, or the
  root), with no `..` parts. The workflow's test step reads it after
  `--setup` has run, skips blank lines, and runs `greenshift run lein --
  ARGS`, each line one argument as it is: never split, expanded or run.
  It need not exist when `init` runs, so the setup may write it, but at
  run time a missing or empty file, or one with a NUL or carriage return,
  fails the step with an `::error`; it never falls back to the whole
  suite. For vaelii-lacuna's subset, say:

  ```
  greenshift init lein --ci forgejo --release TAG --sha256 HEX \
    --project-dir vaelii --setup '...' --test-args-file ci/test-selection
  ```

  [tests/golden/init-lein-forgejo-overlay-test-args.yml](tests/golden/init-lein-forgejo-overlay-test-args.yml)
  is the workflow for such a setup.

  Running `init` again to pin a new release needs the same
  `--default-branch`, `--branches`, `--setup`, `--project-dir`,
  `--test-args-file`, `--timeout-minutes` and `--single-job`, as the
  workflow's header says; with them, an unchanged release writes the same
  workflow.

- **`.gitignore`**, with or without `--ci`: it adds `.greenshift/` as
  `init nextest` does (see **Set up a repo**), in the repository's root,
  where `init` runs. The line ignores the directory at any depth, so
  also where `run lein` keeps its history in a `--project-dir` project.

Nothing else: no reporter in the repository, no profile and nothing in
`~/.lein`. It prints what it changed; a second run changes nothing and
says so. A file reached through a symlink is never read or written, and
a conflict in any file means none is written.

Exit status: 0 when the project is set up, 1 for a conflict, a computed
`:test-selectors`, no project.clj, or a file that cannot be read or
written, with nothing written, and 2 for a usage error.

## Run the groups in two jobs

Two CI jobs can run one plan, so that a merge waits only for the rich
tests. The first runs the rich group and writes a directory; the second,
with that directory, runs the poor group and records both as one run:

```
greenshift run nextest --commit "$SHA" --rich-to handoff -- --no-fail-fast
greenshift run nextest --commit "$SHA" --poor-from handoff -- --no-fail-fast
```

[The workflow `init` writes](#block-a-merge-on-the-rich-tests-alone) does this.
`run lein` takes the same two options. Both need `--commit`. Give both jobs
the same `--source` and the same arguments after `--`, so that both list the
same tests.

- **`--rich-to DIR`** lists and plans as usual, runs only the rich group and
  records its results as a partial run. It then writes the plan
  (`plan.json`) and the rich group's JUnit (`rich-1.xml` and so on) to
  `DIR`, which is created if missing. A `DIR` that holds anything is a usage
  error, and nothing runs. With no rich test, none runs, nothing is recorded
  yet and the exit status is 0. The exit status is otherwise the rich
  group's. If `DIR` cannot be written after the tests have run, stderr says
  so, the exit status stands, and the second job fails for want of a plan.
- **`--poor-from DIR`** runs the poor group of the plan in `DIR` and records
  both groups as one run. It does not plan, and reads no history to choose
  tests: `--min-runs`, `--coverage`, `--confidence`, `--estimator`,
  `--history-remote` and `--history-cache-dir` are usage errors with it. With
  no poor test, none runs and both groups are still recorded. The exit status
  is the poor group's.
- **Full or partial.** The run is full when every planned test, by suite and
  name, has a result in the two groups' JUnit files. It is partial when one
  has none, and stderr says how many have none and names the first: a runner
  that stops at its first failure leaves tests out, so pass `--no-fail-fast`
  to nextest in both jobs. It is also partial when a run of the test runner
  left no JUnit file, or a signal ended one, in either job.
  - nextest: a test reported as skipped (`junit.report-skipped`) has no
    result. nextest leaves control characters out of the names in its JUnit,
    so a test with one in its name never has a result.
  - lein: a test that never ran, because a fixture threw, the JVM exited or
    its namespace's `test-ns-hook` left it out, is in the JUnit file as
    skipped, and that counts as its result. lein exits 1 when a signal ends
    the project's JVM, so greenshift does not see that signal.
- **Checks.** `--poor-from` lists the tests again. Before any test runs, it
  refuses, with exit status 2 and nothing recorded, a plan that is missing or
  damaged, whose JUnit files are not the ones it was written with or cannot
  be read, that is of another commit, source or test runner, or that does not
  name exactly the tests listed now. With nextest it also refuses a plan
  whose rich JUnit files hold a result of a test that the plan does not list
  as rich; lein can report such a test, when a rich test calls it. A plan
  that lists as rich a test the first job did not run is not refused: the
  poor tests run, and the run is recorded as partial.
- **One run.** The run of both groups has the same history id as the partial
  run. In one store it replaces the partial run. Published history keeps
  whichever of the two is published first: publishing the other changes
  nothing and warns `one run identity has conflicting contents`, and
  `history publish --pending` exits 1 if the first is still pending. So
  publish the second job's artifact when there is one, and the first job's
  only when there is none.

## Run from Leiningen

The [lein-greenshift](lein-plugin/README.md) plugin runs greenshift as a
lein task, `lein greenshift <args>`, with no separate install: it
downloads the pinned release and checks it against a SHA-256 pinned in
the plugin. It is on Clojars as `org.clojars.paceheart/lein-greenshift`.

```clojure
:plugins [[org.clojars.paceheart/lein-greenshift "0.7.0"]]
```

## Backfill

```
greenshift backfill --repo OWNER/REPO [--ci github|forgejo] [--db PATH] [--dry-run] [--api-url URL]
```

Records the test results that past GitHub Actions or Forgejo Actions runs
left behind, from before greenshift was there, as history runs. Nothing is
re-run: for each completed pushed run, oldest first, it reads the JUnit XML
files in the run's artifacts, as `ingest` reads them; when they hold no
test, the artifacts' `.log` and `.txt` files, for a test runner's own log;
and when those name no test, each job's log, for `lein test` (clojure.test)
or `cargo nextest run` output. It reads every run the forge still lists, as
far back as its logs and artifacts are kept (90 days by default on GitHub);
there is no option to read less.

```
GITHUB_TOKEN="$(gh auth token)" greenshift backfill --repo acme/widgets --dry-run
FORGEJO_TOKEN=... greenshift backfill --ci forgejo \
  --api-url https://forgejo.example.org/api/v1 --repo acme/widgets --dry-run
```

`--ci` is `github` by default. `--ci forgejo` reads a Forgejo's Actions
through its API, which `--api-url` must name (`https://HOST/api/v1`). It
needs a Forgejo whose API lists a run's jobs
(`GET /repos/{owner}/{repo}/actions/runs/{id}/jobs`: Forgejo 16 or
later); with an older one, backfill stops at the first completed
pushed run it reads, naming the jobs listing it lacks. On
Forgejo a run's `status` is its outcome once it has finished: a run is
completed when it is `success`, `failure`, `cancelled` or `skipped`, and
not while it is `waiting`, `running` or `blocked` (or any status Forgejo
adds). It was pushed when its `event` (and `trigger_event`) is `push`. Its
branch is its `prettyref` (a pull request's `#N` is none), and it started
at `started`, or, when that is unset, when it was created. Its attempt is
the latest of its jobs', asked for only when the run is read (a run at a
later attempt than its first is asked for again, for that attempt's
start), and its jobs are named by their place on its page. A run deleted
after it was listed is skipped as `deleted since it was listed`, and one
run again since it was listed, with a job not yet finished, as not
completed.

- Each run read is recorded as one run with source `backfill`, its commit
  and branch, and as files the jobs or artifact files it came from. On
  Forgejo, a tag push's run is recorded on its tag, with no branch; one
  backfilled before greenshift did so keeps a branch of the tag's name and
  no tag, and a later backfill skips it as already recorded. GitHub
  names no ref for a run, only a `head_branch`, which for a tag push's run
  is the tag's name, so there it is recorded on a branch of that name.
- Only a run a push started (the `push` event) is read: history
  takes only pushed runs, as `history publish` does. A run for any other
  event (a pull request, a schedule, `workflow_dispatch`, `merge_group`,
  `workflow_run`, a comment) is skipped unread, as `not a push`.
- clojure.test names only failing tests, so a run read from `lein test`
  logs holds its failures and errors, and is partial; a green one names no
  test and is skipped. nextest names every test it ran.
- A suite run as several `lein test`s writing to files of their own (shards)
  may log only their summed summary, `across N shard(s) in Ts` and the
  shards' `FAIL in` blocks, which name a file but no namespace. Its
  failures are the `lein test :only ns/var` lines after that summary, the
  rerun lines lein prints for each failing test; with failures and no such
  line, the log is unreadable (`sharded summary names no namespace`).
  Where the run's artifacts keep the shards' own logs, their failures are
  read from them instead, and the job's log is not read, so no failure is
  read twice. Artifacts are often kept for less time than the run is
  listed, so this reads recent runs.
- Of a run's artifacts, only files whose names end in `.xml`
  (`JUNIT_FILES` in `src/backfill.rs`) are unpacked first, under caps of
  64 MiB each and 256 MiB between them in one artifact. Only when no
  artifact's JUnit names a test are files whose names end in `.log` or
  `.txt` (`LOG_FILES`) unpacked, under the same caps, as test logs, each
  recognised by what it holds, as a job's log is; each artifact holding
  one is downloaded a second time for them. One that comes back gone
  then leaves its logs' tests out, so a run with verdicts from its other
  logs is partial. Any other file (a build's binaries, say) is passed
  over unread and costs nothing, and a run whose artifacts' JUnit names
  a test is read as if they held no log.
- A run whose artifacts' JUnit names a test has its jobs' logs read too,
  only to say whether it is whole; their tests are not recorded, and one
  that cannot be read is not named on stderr. It is
  partial when a job's log names a test the JUnit does not (a job with
  only a log), or is gone, cut off or unreadable, or when one of its
  artifacts the forge listed, not as expired, came back gone: its tests
  may be ones the JUnit leaves out. An artifact listed as expired does not
  by itself make the run partial, as an artifact kept for a day (a
  build's output, say) would make every older run so; a shard's JUnit
  that expired is caught by its job's log naming tests the JUnit does not,
  which a green clojure.test log, naming none, cannot.
- A log that cannot be read (cut off before the runner's summary in a run
  not cancelled, or with counts that disagree with it) is named on stderr
  by the backfill that reads it (one that finds its run noted, below,
  only counts it) and none of its tests is recorded, so none counts as
  passing; the run's other jobs still are, as a partial run. So are they
  when a job's log is gone (expired) and others' are not. A job skipped
  (GitHub's `conclusion`, Forgejo's `status`: `skipped`) never ran and
  keeps no log, so it is not read.
- A run the forge lists as cancelled (GitHub's `conclusion`, Forgejo's
  `status`: `cancelled`), as when a newer push supersedes it, stops its
  logs partway: a log cut off before the runner's summary is not named on
  stderr, and none of its tests is recorded. The run's jobs that finished
  their tests are still recorded, as a partial run; with none, the run is
  skipped as `cancelled before its tests finished`.
- An artifact the forge lists as over 256 MiB is not downloaded, as archives
  are read whole into memory: it is named on stderr by the backfill that
  reads its run, with its listed size and the cap, and counted unreadable.
  It makes the run partial only when nothing else in the run gives
  verdicts, and then the run is skipped as unreadable. When the run's other
  artifacts or logs give verdicts, they say what ran, so the run is partial
  only if they make it so (a big build binary uploaded every run still
  leaves full runs).
- Each run is recorded as started when its run attempt started (GitHub's
  `run_started_at`, Forgejo's `started`), so history orders it among the
  runs of its time, not as the newest.
- Runs are keyed by their run id and attempt: backfilling again,
  even after a history publish and restore, adds only runs not yet
  recorded. On Forgejo, whose run listing gives no attempt, a run recorded
  at some attempt is skipped without asking for its jobs when it is listed
  as started (`started`, or, when that is unset, `created`) when that
  attempt was recorded as started. Forgejo starts a re-run anew, so its
  new attempt is read; both times are Forgejo's, so no other clock is
  compared with Forgejo's. A run listed with no `started` of its own does
  not count as listed started when it was created, since a re-run not yet
  started would be listed the same way: it is read instead of trusted as
  the attempt already recorded.
- A run greenshift already recorded natively (`ingest` or `run` inside
  it) is not recorded again. A native run recorded inside Actions keeps
  its run id and attempt (see [Ingest](#ingest); Forgejo's runner sets the
  same variables, `GITHUB_RUN_ID` to the run's id), and backfill skips the
  run attempt with that id and attempt, and any later attempt at that run:
  GitHub lists the jobs a re-run did not run again (a test job, when only
  the publish job was re-run) in the new attempt, so it holds the native
  run's results again. A native run with no run id
  (recorded before greenshift kept one, or outside Actions) cannot be
  matched to its forge run, so while the store holds one, backfill
  records only the runs that finished (GitHub's `updated_at`, Forgejo's
  `updated`) before the
  store's oldest run from any source but `backfill` was recorded (its
  `ingested_at`), both to the second, UTC; a run that ended later may be
  the one that recorded it. The store is taken to be this repository's:
  its runs do not say which repository they came from. On Forgejo, a
  native run is matched only when the host of `--api-url` is the host of
  the `GITHUB_SERVER_URL` its runner was given: a runner that reaches the
  Forgejo at another address (inside a cluster, say) records runs backfill
  cannot match. If the forge refuses (a rate limit, say), backfill stops with
  exit 1; what it recorded stays, so run it again later.
- A run read and skipped for good (cancelled before its tests finished, no
  test named, none ran, no test output, its logs expired, or its test output
  unreadable, as when a sharded run's shard artifacts expired, or when
  nothing else in it gives verdicts past an artifact over 256 MiB, which
  may have held its tests) is noted in the store, and backfilling again
  skips it for the same reason without fetching its jobs, logs or artifacts
  (on Forgejo it still costs the one request for the run's latest attempt),
  so a repository with more runs than one hour's rate limit can read is
  read over several backfills. A run noted by a greenshift whose readers
  read differently (such as before artifacts' logs were read) is read
  again. A run that would be noted for any of these reasons while an
  artifact the forge listed, not as expired, came back gone is not noted:
  it is skipped as `no verdicts, and an artifact the forge listed came back
  gone: read again next backfill`, as the forge may give that artifact
  then. A snapshot carries none of these notes, and a restore empties them.
- `--dry-run` reads every run not recorded or noted as skipped, and
  writes nothing. Either way backfill
  says how many runs it found, how many it could read, and why the rest
  were skipped, among them `already recorded natively` and `not finished
  before the oldest native run, which has no CI run id`.
- A token that can read the repository's Actions goes in `GITHUB_TOKEN`,
  or on Forgejo in `FORGEJO_TOKEN`; it is handed to `curl`, which backfill
  asks the API with, on its standard input. `--api-url` is a GitHub
  Enterprise server's `https://HOST/api/v3`, or a Forgejo's
  `https://HOST/api/v1`.

## Durable CI history

Opt-in history in a git ref, stock cache integration and a separate trusted publisher
are described in [durable history](docs/design/durable-history.md), including the
GitHub workflow reference and the unresolved stock Forgejo token-isolation gate.
Published history is split into compressed chunks, so no file in it nears a
forge's size limit. Every run is kept. The first publish by this release
converts a `history.sqlite.gz` that an older one published, and the older ones
cannot read the result: upgrade every job that uses the ref together. Before
that first publish, also let the jobs that still use an older release finish,
queued ones as well as running ones, or cancel them. A 0.13.0 job that meets
the new form warns, exits 0 and does not record its run, so the job can be
green while a failure it found is missing from history.
`greenshift history --help` lists the storage commands. Existing local runs keep
their current behavior unless `--history-remote` is supplied. Restore combines
canonical and local history rather than discarding unpublished local runs.
`run --history-artifact PATH` writes the whole store for the publisher;
with `--history-artifact-mode delta` it writes only the run just recorded, and
refuses an occupied artifact path rather than replace what is there.
`history publish --pending` saves such a one-run delta from a branch push
to its own create-only ref, `refs/greenshift/pending/<run id>`, rather than
canonical history; pull requests are refused. A publish naming its
`--default-branch` folds valid pending runs into canonical history and deletes
their refs in the same atomic push; a pending run claiming the default branch,
or one that cannot be read or folded, is skipped with a warning and left in
place until it is older than `--pending-ttl-days` (14 by default, counted from
its commit), when that publish deletes it, with a warning; one it could not
fetch, or that holds no commit, has no age and stays.

### Repairing published history

A publish needs all of the published history. When a chunk is missing or
damaged, or a manifest lists less than the one before it, every publish warns
`the published history is incomplete`, changes nothing and exits 0. No new run
is recorded until the ref is repaired. The first parent of the ref's tip is the
publication before it. To repair the ref, move it there, with `url` set to the
history remote:

```sh
git init --bare repair.git && cd repair.git &&
git fetch --filter=blob:none --depth=2 "$url" refs/greenshift/history &&
tip=$(git rev-parse FETCH_HEAD) &&
test -n "$(git ls-tree "$tip^1" manifest.json)" &&
git push --force-with-lease="refs/greenshift/history:$tip" \
  "$url" "$tip^1:refs/greenshift/history"
```

`--filter=blob:none` leaves the chunks out, so the fetch works although one is
missing, if the forge supports partial fetches. The push is refused if the ref
moved meanwhile. If publishes still warn, that publication is damaged too:
repeat the commands from `git fetch` on. If they stop at `test`, the tip has no
publication before it, and history can only begin anew: delete the ref.

The runs that the removed publications added are no longer in history. Run
their publish jobs again, while their artifacts last, to add them back.

### Pull request runs

A pull request's test run cannot save its own verdicts: fork code must never
hold the history token, so `history publish` refuses `pull_request` and
`pull_request_target`. That refusal reads `GITHUB_EVENT_NAME`, which the job's
own code can change, so it stops a workflow that publishes by mistake, not code
that means to. The boundary that holds against such code is the token: a
`pull_request` run from a fork gets, by default, a read-only `GITHUB_TOKEN` and no
secrets. A run from a branch of the same repository gets whatever the workflow's
`permissions` grant, so a workflow that runs pull request code should grant only
`contents: read`. Instead a `workflow_run` job on the base repository, which
runs the default branch's workflow and none of the pull request's code, saves
the run's delta artifact with `history publish --pending --test-workflow PATH`.
greenshift reads the event payload at `GITHUB_EVENT_PATH` and saves only a run
that was triggered by `pull_request`, whose `workflow_run.path` is exactly
`PATH`, and whose head repository is the base repository itself or the
`--vouched-fork` described below; other forks and every other workflow, such as
a draft-only fast job, are refused with exit status 2 and nothing is written.
The run is saved create-only at `refs/greenshift/pending-pr/<run id>-<attempt>`,
keyed by the triggering run's id and attempt from the payload, and must have
been recorded inside that run attempt at the payload's `head_sha` (record with
`--commit` at the pull request head: the merge commit the suite ran on is
ephemeral). The default branch's publish folds these refs in as it folds
branch pushes', under the same rules and time to live.

```yaml
# .github/workflows/history-pr.yml
on:
  workflow_run:
    workflows: [Tests]   # the workflow at .github/workflows/test.yml
    types: [completed]
jobs:
  save-pr-history:
    if: >-
      github.event.workflow_run.event == 'pull_request' &&
      github.event.workflow_run.head_repository.full_name == github.repository
    runs-on: ubuntu-latest
    permissions:
      contents: write   # the history remote
      actions: read     # the triggering run's artifacts
    env:
      HISTORY_REMOTE: ${{ github.server_url }}/${{ github.repository }}.git
    steps:
      # No checkout: install the pinned, checksummed greenshift release
      # to "$RUNNER_TEMP/greenshift" as the generated publish job does.
      - uses: actions/download-artifact@9000827ccba6bdab643e8b6fd33ac0654aef8333 # v8.0.2
        with:
          name: greenshift-history
          path: data
          run-id: ${{ github.event.workflow_run.id }}
          github-token: ${{ github.token }}
      - env:
          GREENSHIFT_HISTORY_TOKEN: ${{ github.token }}
        run: |
          "$RUNNER_TEMP/greenshift" history publish --pending \
            --test-workflow .github/workflows/test.yml \
            --remote "$HISTORY_REMOTE" --db data/publish.sqlite
```

The `if:` only saves runner time; greenshift repeats both checks itself, and
checks the workflow path, which the `workflows:` filter matches by name only.

A fork's run is saved only with `--vouched-fork OWNER/REPO`, and only when the
event's `workflow_run.head_repository.full_name` is that fork (compared
case-insensitively); any other fork is still refused. greenshift checks nothing
about the fork's trust. The caller must run its own trust checks, from
base-branch code in the `workflow_run` job, and pass the flag only when they
pass for this run. The flag is exactly as strong as those checks: a result the
fork's own workflow produced, such as its run of an authorship check, proves
nothing. The sample job's `if:` above still excludes every fork's run before
greenshift ever sees it; admitting a vouched fork there too (or in an
equivalent check of your own) is what lets its `workflow_run` job start at
all.

**Publication audience:** snapshots include the exact JUnit file paths stored in
`run_files`, which may contain workstation usernames in absolute paths. Everyone
with access to the destination repository can read that metadata. Use relative
JUnit paths at `greenshift ingest` when absolute paths should not be published;
`run nextest` records the absolute paths of its own JUnit files, in a
fresh directory under `$TMPDIR` (or `/tmp`), so they carry a user name only
if `$TMPDIR` does. With `--pending`, this reaches the history remote from every
branch push, not just the default branch, and a pending ref that never folds
in stays there, even when its branch is deleted, until a default-branch publish
finds it older than `--pending-ttl-days`; [the design notes](docs/design/durable-history.md)
say how to remove one sooner by hand, which works only until it folds in.

Ordinary history storage errors warn without failing tests; malformed history arguments
or publish-policy refusals exit 2, and a pending ref that already holds something
other than the run being saved exits 1. A publish that loses the compare-and-swap
on `refs/greenshift/history` to another publish tries four times in all, waiting
about 1, 2 and 4 seconds (jittered) and re-merging before each retry; if every
attempt loses it exits 1, naming the runs it could not publish, and saves them
nowhere else, so the publish job fails: re-run it to publish them (a run is
published once however often it is re-run). Ctrl-C
during history transport terminates its Git helpers and returns 130.

**Resource policy:** greenshift imposes no fixed row, byte, field-length or
expansion cap, so large/frequently tested repositories need no size configuration. An
untrusted history artifact can therefore exhaust the publisher's memory, disk
or CPU, even when the test job has a read-only token. Structural validation and
immutable shared test keys do not prevent resource exhaustion. See the
[resource policy](docs/design/durable-history.md#resource-policy) for the boundary.

## Building

```
cargo build --release
```

The test suite needs [cargo-nextest](https://nexte.st/) installed: some
tests run it on a scratch project. Run it with `cargo nextest run`, and
the doctests with `cargo test --doc`. The tests of `run lein`
(`tests/run_lein.rs`) need a JDK and `lein` on PATH, and skip without
them unless `GREENSHIFT_REQUIRE_LEIN` is set, as CI sets it.

SQLite is bundled, so release builds for `x86_64-unknown-linux-musl` are
fully static.

## Install a release

Each release tag (such as `v0.1.0`) has a static Linux binary and its
SHA-256 checksum:

```
https://github.com/paceheart/greenshift/releases/download/<tag>/greenshift-<tag>-x86_64-unknown-linux-musl
https://github.com/paceheart/greenshift/releases/download/<tag>/greenshift-<tag>-x86_64-unknown-linux-musl.sha256
```

Download both into one directory, then check the binary against the
checksum before you run it:

```
tag=v0.1.0
base="https://github.com/paceheart/greenshift/releases/download/$tag"
curl -fLO "$base/greenshift-$tag-x86_64-unknown-linux-musl"
curl -fLO "$base/greenshift-$tag-x86_64-unknown-linux-musl.sha256"
sha256sum -c "greenshift-$tag-x86_64-unknown-linux-musl.sha256" &&
    chmod +x "greenshift-$tag-x86_64-unknown-linux-musl"
```

`sha256sum -c` prints `OK` and exits 0 only when the file matches. To pin
a version, record the tag and the checksum and compare against those.

## License

MIT; see [LICENSE](LICENSE).
