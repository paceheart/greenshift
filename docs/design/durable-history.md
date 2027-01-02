<!-- design-meta: status=implemented-repair-review-pending; last-updated=2026-12-30; phase=implementation -->
# Durable history

`refs/greenshift/history` is the canonical published history, every run of it,
not a promise that every source observation was admitted. It is published as
compressed chunks that a manifest lists ([Published form](#published-form)).
Each publication adds a commit on top of the one before. Every earlier
publication stays reachable from the ref, and readable.

## Published form

A local store is a SQLite database. Published history holds the same runs in
another form, which only `history publish` writes and only a restore or a
publish reads.

**Packed stream.** History is a sequence of records. A record either names
tests, which take the next free numbers, or holds one whole run. A run holds its
history id, commit, source, times, partial flag, branch or tag, CI run digest,
JUnit paths, report memberships and results. The results are one outcome byte
for each test number, 0 where the run has none, then one variable-length
duration for each result: 0 for `NULL`, `n + 1` for `n` milliseconds. A publish
appends records for the runs and tests that history lacks. It never rewrites a
record. `src/history/snapshot/packed.rs` gives the byte layout.

**Chunks.** The stream is cut into chunks. Each is gzipped on its own and named
by the SHA-256 of its file. A chunk holds at most 4 MiB of the stream before
compression (`DEFAULT_CHUNK_BYTES`). Its size in bytes is the only thing that
seals a chunk, not its date or how many runs it holds.

- *Recent* chunks each hold whole records. A publish adds one. When the last
  eight have been merged equally often, they are merged into one, so there are
  few of them however many publishes there were.
- *Archived* chunks are sealed: none ever changes. When the recent chunks and
  the new records would not fit in one chunk, the recent ones are sealed as one.
  New records that do not fit in one chunk are cut to size and sealed at once,
  so one run can span chunks. Where the archived chunks end, a record ends.

**Manifest.** `manifest.json` lists the chunks in order:

```json
{
  "format": 1,
  "archive": "COMMIT, or null when there are no archived chunks",
  "archived": [{"sha256": "…", "bytes": 4194304}],
  "recent": [{"sha256": "…", "bytes": 25000, "merges": 0}]
}
```

`bytes` counts the stream, not the file. A reader refuses any other `format`
and says to upgrade greenshift. It ignores fields it does not know. A change to
what the manifest or the stream means takes a new `format`.

**In git.** The tip of the ref holds `manifest.json` and the recent chunks. The
archived chunks are in a commit of their own, the archive. The tip's parents
are the manifest commit it follows, then the archive. Either is left out when
there is none.

- The archive is a parent so that garbage collection keeps it. A reader refuses
  a manifest whose archive is not a parent of its commit.
- The archive is not in the tip so that fetching the tip with `--depth=1` does
  not download it. A restore then fetches the archive by its commit id. A
  publish fetches the tip and its parents together, with `--depth=2`; without
  the parents, git cannot tell that the remote has the archive and sends it
  again.
- The previous manifest commit is a parent so that a publish is a fast-forward,
  and so that a reader that began before a publish can finish after it.

A reader checks each chunk against the manifest and needs all of them. When one
is missing or differs, it reports `the published history is incomplete`, and
leaves the local store as it was. A publish that cannot read all of history
publishes nothing. A publish also reads its own packed form back, and pushes
only if that holds exactly the merged history.

A publish with nothing to add, and no pending ref to delete, pushes nothing and
prints the commit that is there.

A publish only adds, so it also compares the tip's manifest with the one before
it, which came with the tip's parents. It publishes nothing if a chunk sealed
then is no longer listed in its place, or if the chunks hold fewer bytes in all.
The comparison needs only the two manifests. It does not see a chunk replaced
by another as large, and a restore, which fetches the tip alone, does not make
it. The README says [how to repair the
ref](../../README.md#repairing-published-history).

A reader stops decompressing a chunk one byte past the size the manifest gives,
so a small file cannot expand without bound.

**One gzipped database.** Releases up to 0.13.0 publish a commit with one file,
`history.sqlite.gz`. A restore reads that form. A publish converts it: the new
tip holds every run in the packed form. The database's commit is not a parent of
the new tip, because it would keep the database reachable. Those releases
refuse a tip that holds a manifest: they warn `history commit must contain
exactly one regular snapshot`, restore nothing, publish nothing and exit 0.
Upgrade every reader and publisher of a ref together, once no job that uses an
older release is running or queued: such a job stays green and its run is not
recorded. Pending refs hold one run
each, and keep the `history.sqlite.gz` form.

**Cost.** Each run is stored once in the archive, and before that in recent
chunks, which are written again as they merge. Every version of a recent chunk
stays reachable through the earlier manifests, as does each archive commit's
tree. The chunks an archive shares with the one before are stored once.

## Interfaces

```
greenshift history cache-key --remote URL
greenshift history restore --remote URL [--db PATH] [--cache-dir DIRECTORY]
greenshift history publish --remote URL [--db PATH] [--cache-dir DIRECTORY]
                           [--default-branch NAME] [--pending-ttl-days DAYS]
greenshift history publish --pending --remote URL [--db PATH]
                           [--test-workflow PATH] [--vouched-fork OWNER/REPO]
greenshift run nextest --history-remote URL --history-artifact PATH
                      [--history-artifact-mode full|delta]
                      [--history-cache-dir DIRECTORY] [other run options]
greenshift run nextest --rich-to DIRECTORY | --poor-from DIRECTORY
                      --commit SHA --history-artifact PATH [other run options]
```

`--history-artifact-mode` says what the artifact holds. `full`, the default,
is the whole local store: the restored history plus the run just recorded.
`delta` is only the run this invocation recorded, found by its history id, with
its results, the tests they name, its report memberships, its JUnit file paths
and the rest of its metadata (`branch`, `tag` and the Actions run attempt it was
recorded in included), in the same
validated snapshot format publish reads, so what this document says of
snapshots and their audience holds for it too. Merging a delta
into a history that lacks its run adds that run; merging it again adds nothing,
as the run keeps its history id. Delta mode refuses an occupied artifact path:
if anything is already there (a file, a directory, a symlink, even a dangling
one), `run` stops with a usage error, exit status 2, before it restores,
lists or runs anything, and leaves what is there as it was. Greenshift never
deletes or replaces it, so a fresh CI workspace runs and a reused one fails
loudly instead of losing a file. The delta is written only to a path that is
still free when it is written, so never over the history store, even one the
run itself created at that path, and never at the path of one of the store's
SQLite sidecars (`-journal`, `-wal`, `-shm`), which would later be read as part
of its live state; either is a warning, and the run's exit status stands.

`run --rich-to DIR` and `run --poor-from DIR` run one plan as two jobs. Each can
write a delta artifact: the first job's holds the rich results as a partial run,
the second's holds both groups as one run. Both runs have one history id, which
the first job hands on in `DIR`, so a store, a canonical publish and a fold each
hold one of them at most. A publisher takes the second job's artifact if there is
one, else the first's. Should both be published, the first to arrive stays: the
other has the same identity and other contents, which a canonical publish refuses
with a warning and exit status 0, a fold skips with a warning, and
`publish --pending` refuses with exit status 1 while the first is still pending.
A full run published after its partial one is therefore not recorded. A local
store that holds the full run cannot restore from, or publish to, a history that
holds the partial one.

`publish --pending` saves a delta artifact as pending history instead of
publishing it: the artifact must hold exactly one run (a readable artifact
holding none or several is a usage error, exit status 2, since it can never
be saved; one that is missing or unreadable warns, like other storage trouble,
and exits 0), and it goes, as its own parentless snapshot
commit, to `refs/greenshift/pending/<history id>`, named by that run's
history id. Canonical history is neither read nor changed, and `--cache-dir`,
`--default-branch` and `--pending-ttl-days` are ignored with a warning. The ref is create-only: the push expects it
absent, so it never replaces anything. A save prints its commit and names the
ref on stderr. Until the run folds in, saving it again with the same greenshift release
finds the same snapshot there, prints its commit and changes nothing ("the
same" is the snapshot bytes that release writes, so another release's save
of that run may differ); a ref that holds anything else is an error, exit
status 1, naming the ref, and is left as it was. A ref that cannot be
inspected (it vanished after the push was refused, or the remote will not
serve its object) is storage trouble: a warning, exit status 0, and still
left as it was. In GitHub
Actions (or a forge that sets its variables), only a push to a branch may
save, whichever branch it is; `pull_request` (fork or not) and
`pull_request_target` runs are refused, as are tag pushes and other events,
with exit status 2. Plain publish stays default-branch-only.

The one other event that may save is `workflow_run` (issue #73), for a pull
request's run. A `workflow_run` job runs the base repository's workflow from its
default branch with the base repository's token and runs none of the pull
request's code; it downloads the triggering run's delta artifact by run id and
runs `publish --pending --test-workflow PATH`. greenshift reads the event payload
at `GITHUB_EVENT_PATH` and refuses, with exit status 2 and before touching the
remote, unless `workflow_run.event` is `pull_request`, `workflow_run.path` is
exactly `PATH`, and `workflow_run.head_repository.id` is the event's
`repository.id`, the base repository, or the head is the vouched fork described
below: a fork can edit the workflow it runs and upload any verdict bytes it
likes, so other fork heads are refused, and checking the path keeps every other
workflow, such as a draft-only fast job running part of the suite, from
recording. `--test-workflow` is
required there, and ignored with a warning elsewhere. The artifact's one run must
have been recorded inside the triggering run attempt (its `ci_run` digest is
that of `workflow_run.id` and `workflow_run.run_attempt` on the GitHub at
`GITHUB_SERVER_URL`) at the payload's `head_sha`, not the ephemeral merge commit
the suite ran on; otherwise it is a usage error. It is saved as a branch push's
is, create-only, at `refs/greenshift/pending-pr/<run id>-<attempt>`. Plain
`pull_request` and `pull_request_target` events stay refused.

A fork's run is saved only when the job passes `--vouched-fork OWNER/REPO` and
`workflow_run.head_repository.full_name` is that fork, compared
case-insensitively; another fork is refused naming both, and a malformed value
is a usage error before anything is read. Every other check above still
applies, and the flag has no effect on a run from the base repository.
greenshift checks nothing about the fork's trust: the caller runs its trust
checks with base-branch code and passes the flag only when they pass, so the
flag is exactly as strong as those checks.

A plain publish that names its default branch (`--default-branch`, required
in CI) folds pending runs in. After merging its artifact it lists the
pending refs, then fetches and validates each one's snapshot. A ref whose snapshot holds exactly the one run its name
says is merged into the candidate (for a `pending-pr` ref, a run recorded in
the workflow run attempt its name gives, on the GitHub at the publish's
`GITHUB_SERVER_URL`); a run history already has adds nothing
again, nor does one replaying reports history already holds (with a
warning when its source, partial flag, branch, tag or grouping differ from history's). The push that compare-and-swaps the history ref also deletes exactly
the pending refs folded in, each leased at the object that was read, as
one `git push --atomic` (the history remote must accept atomic pushes, as
GitHub and Forgejo do): if any lease fails nothing is updated or deleted,
and the next attempt (see below) lists and folds again. Any other pending ref (one
that cannot be fetched or read, holds no run, another run or several, or would
exclude its run for a partial report overlap, or conflicts with a run or
report group history holds) is skipped with a warning
naming it and never fails the publish; so is a run
claiming the default branch, as the trust boundary below explains. A
skipped ref is left in place until its commit is `--pending-ttl-days` days
old (14 unless given), counted from the commit's committer time, which a
save stamps from the saving machine's clock; the first publish to skip it
after that deletes it in the same atomic push, leased at the object that was
read like a folded ref, and warns naming it once that push succeeds. A ref
whose object is not a commit, or could not be fetched, has no time to count
from and is always left in place. Only a default-branch publish expires
refs, and only refs it skips. A publish naming no default branch folds nothing
in and deletes nothing.

`run` is opt-in: existing local runs are unchanged. Restore merges fetched history
with an existing local store, preserving its destination runs and admitting
nonconflicting incoming observations under the membership rules below. It happens before test
listing; unavailable canonical history runs all tests as rich. Recording remains
best-effort and the artifact is written after recording even when tests fail.
Storage errors emit `⚠` and preserve the test result. Explicit history commands
also warn and return zero on storage failure, except that a canonical publish
losing every compare-and-swap attempt exits 1 (see below). Invalid
arguments/configuration or publication-policy refusals exit 2; cancellation
exits 130. Successful publish
prints the new commit identity even if its optional cache copy cannot be saved;
a failed publish prints no identity.

An existing local database is updated in place under an SQLite write transaction,
so a completed local write cannot be discarded by replacing its pathname with a
stale copy. Creating a missing local database does not overwrite a concurrent
creator; that database is merged transactionally instead. This relies on ordinary
SQLite writer coordination, not protection against unrelated direct filesystem
replacement or deletion of the selected database.

On Unix, authentication is supplied through `GREENSHIFT_HISTORY_TOKEN` for HTTPS
only; authenticated HTTP and redirects are refused. Unauthenticated HTTP and
local paths/file URLs are also supported; SSH/custom helpers are not. Token
authentication on other platforms reports unsupported without breaking local
ingestion/selection. URL-embedded credentials are refused. Git runs in its own
temporary bare repository, with inherited Git configuration removed (except
CA trust: the variables `GIT_SSL_CAINFO`/`GIT_SSL_CAPATH`, and `http.sslCAInfo`/
`http.sslCAPath` from the caller's global or system gitconfig, never a
repository's own config), hooks disabled, no
checkout, and supervised operation duration/diagnostics. History payload
stdin/stdout is not size-capped. Tokens do not enter command arguments or
diagnostics.

The wire protocol currently supports SHA-1 Git repositories; a SHA-256 remote
history identity is refused explicitly rather than treated as a usable snapshot.
The binary installs a process-wide Ctrl-C handler. During active history transport,
cancellation terminates its isolated Git process group and returns 130. Outside
transport, Ctrl-C keeps normal termination behavior. Library transports install no signal
handler. Test-runner listing/build/run children do not inherit
`GREENSHIFT_HISTORY_TOKEN`.

## Published data and audience

Published history preserves destination history and admitted incoming observations,
including `run_files.path` exactly as ingested. Keyed replays and conflicting
incoming groups follow the schema-5 rules below; not every source observation is
necessarily transferred. Absolute JUnit paths can contain workstation usernames or other
host-specific information; anyone with repository access can read that metadata
from the durable ref. Audit the destination audience before publishing. Ingest
relative JUnit paths when absolute paths should not be shared. Publishing does
not redact paths or silently change durable run identities.
Pending saves (`publish --pending`) extend that audience to runs of every
pushed branch, unmerged ones included: everything a snapshot holds for those
runs, among it their branch names, commits, source labels, test names and
outcomes (which tests fail on an unmerged branch), paths, timestamps and
durations. Folding a pending run in deletes its ref and keeps the run in
canonical history, from which nothing removes it: later publications follow
from the one that added it. So a pending ref can be
withdrawn only until the next default-branch publish; a ref that never
folds in stays, even once its branch is deleted, until a default-branch
publish finds it past its `--pending-ttl-days` (above). To remove one sooner by hand, list them with
`git ls-remote "$REMOTE" 'refs/greenshift/pending/*'` and delete one with
`git push "$REMOTE" --delete "refs/greenshift/pending/$HISTORY_ID"`, with
`REMOTE` the history remote and `HISTORY_ID` the run's history id; that is
also how to clear a ref a save refused as occupied. Deleting a ref does not
delete its objects: a hosted forge may serve them by commit id until it
garbage-collects them, which can take a request to the forge.

## Stock cache contract

`cache-key` prints `greenshift-history-COMMIT` or `greenshift-history-empty`.
Only stock `actions/cache/restore` and `actions/cache/save` speak the cache
protocol. The directory `COMMIT` contains the raw commit (`commit`), the listing
of its tree (`tree`), `manifest.json` and every chunk, archived ones included.
The cached raw commit is hashed against the current canonical identity, the
listing against the commit's tree, the manifest against the listing, and each
chunk against the manifest. A copy of a `history.sqlite.gz` commit holds that
file and `commit`, and is checked the same way. Naming a
directory after a commit is not sufficient to authenticate its contents. Invalid
or absent cache data falls back to fetching the canonical ref. No prefix restore
key can make an older cache authoritative.

The reference [GitHub reusable workflow](../../examples/durable-history.github.yml)
is not installed by this change. A caller must choose a published release that
contains these commands and pin its independently verified SHA-256.
`greenshift init nextest` (#21) generates a standalone workflow from this one,
with the release and SHA-256 given on its command line and a stricter install
step (the download is moved into place only once `sha256sum --check --strict`
passes), and a Forgejo variant that states the capability gate below instead
of claiming isolation; `greenshift init lein` generates the same jobs.
Where the reference has one test job, they have two, `rich` and `poor`, unless
`--single-job` is given: `rich` plans and hands the split on, `poor` runs the
rest of it, and the publisher takes the run `poor` uploaded, or `rich`'s partial
one when `poor` uploaded none. It tells the two apart by the run's artifacts,
not by how `poor` ended: one that failed a test has a run to publish. An
artifact that is there but cannot be read fails the publisher, which publishes
nothing: after a partial run, the full one with its history id is refused.
The pinned download actions, given a name pattern, succeed on an empty list, and
fail on HTTP 503 after five tries and on 404 at once; a step timeout of ten
minutes fails one that gets no answer.

A test job uploads only what its own tests wrote. On a runner kept between jobs
an earlier job's output can still be there, so the test step removes it first
and then sets its output `cleared`; the uploads run only when that is set, so
not when the tests never started or the removal failed. Removal keeps one fixed
path for the run, the upload and the next job. A path fresh for each run would
have to name the run, the attempt and the job, and would leave a file behind for
each.
Both run on pushes and by hand, not on pull requests: pushes to the default
branch, or to the branches the repository's own test workflows filter their
pushes to, or that `--branches` names.
In each, a test job exports only the run it recorded
(`--history-artifact-mode delta`) and the publish job runs for every branch
push, never a tag push or pull request: on the default branch it runs
`history publish --default-branch`, folding pending runs in, and saves the
cache copy; on any other branch it runs `history publish --pending`. The
default branch's publishes share one repository-wide concurrency group,
`greenshift-history-publish`, never cancelling the one running. Pending
saves stay out of it, each run in a group of its own
(`greenshift-history-pending-<run id>`): a pending save writes only its own
create-only ref and needs no queue, and in the shared group a branch push
could replace a default-branch publish waiting to start. Pull request runs
are saved by a separate `workflow_run` job (above), which the generated
workflows do not include yet; multi-invocation keys and cache-only mode are
separate work.

Reusable workflows cannot elevate their caller's permissions. A caller must
grant `contents:write` to the calling job; the called **test** job explicitly
downgrades its token to read-only. For example, after copying the reference:

```yaml
name: Tests
on: [push, pull_request]
jobs:
  test-history:
    permissions:
      contents: write
    uses: ./.github/workflows/history.yml
    with:
      release: v0.1.0 # Replace with the chosen release containing history commands.
      sha256: REPLACE_WITH_INDEPENDENTLY_VERIFIED_RELEASE_SHA256
```

These placeholders must be filled before installation; they do not claim an
existing release already contains the feature. Fork PRs run tests only. Missing
history artifacts warn and skip publication/cache save rather than fail an
otherwise successful workflow.

## Publisher trust boundary

The GitHub test job has `contents:read`, checkout does not persist credentials,
and the publisher receives `contents:write` on a **fresh hosted runner**. It never
checks out or executes test output; only a checksummed release binary parses a
single data artifact. Canonical publication is only for pushes to the
configured default branch, never pull requests (including
`pull_request_target`). The CLI repeats
that policy for CI invocations and requires `--default-branch` there.
`publish --pending` is the one exception: in CI it saves from a push to any
branch, so a job that runs it holds write access to the history remote on
every branch push, not only the default branch's, as the generated and
reference workflows' publish jobs do; pull requests stay refused, except
that a `workflow_run` job may save a same-repository pull request's run of
the test workflow, or the `--vouched-fork`'s run. Whoever can open a
same-repository pull request can already push its branch, so its run
trusts no one a branch push does not. A vouched fork's run trusts its
fork's author, as far as the caller's checks do. That event
check guards against
misconfiguration, not against the pusher: whoever can push a branch controls
the workflow it runs, so a pending run's branch, commit and results are that
pusher's claims, recorded without trusted provenance. Folding keeps them
claims: a pending run whose branch is the publish's default branch is
skipped with a warning and left in place, since only the default branch's
own publish adds its runs, and runs of other branches fold in with their
branch, commit and results as recorded, unverified.

The parser accepts only known supported schema versions/application id, disallows extra
views/triggers/tables/indexes, verifies integrity and foreign keys, checks types,
IDs/outcomes/durations/ref exclusivity. Published history is decoded into a new
canonical database, which passes the same checks. Artifact connections are read-only and defensive with
untrusted schemas disabled. Export constructs a new canonical database using
bound values; no input SQL is executed as SQL. Known older schemas are validated
against their own exact trusted migration-prefix schema before data is projected
into a fresh current database. Newer unknown versions are refused without
altering the source or canonical ref. The local restore destination is validated
on its write-reserved connection before any rewrite. Export replacement and
existing-store transaction commits are atomic.

Commit strings from existing history remain historical data, including
arbitrary strings written before commit validation existed. New ingest input
still uses `CommitId` validation. Historical commit strings are copied using
bound SQL values, never used as Git command arguments or shell input.

## Resource policy

History is deliberately uncapped by greenshift: there is no application-defined SQLite/file/logical-page,
row-count, text/path-length, compressed/decompressed payload or application
allocation limit, and no size knob to tune for large or frequently tested
repositories. A chunk's size bounds one file, not history. Old history is not pruned. These are not forge/platform limits.

This leaves a resource-exhaustion exposure. A compromised test dependency can
rewrite the data artifact even when its job token is read-only; structurally
valid or compressed data can consume the trusted publisher's memory, disk or
CPU. Commit/blob authentication identifies data, not its resource cost. The
separate publisher prevents executing test output but is not a resource sandbox.
This is a documented threat scenario, not a report of an observed incident.

The in-memory snapshot uses an immutable local test dictionary. Results hold
typed dictionary-local IDs rather than copying suite/name text per result, and
merging remaps IDs by the complete semantic test key before identity comparison.
Reading published history joins and decodes all of its chunks in memory. A
publish keeps the published history, its artifact and their merge in memory at
once, and writes none of them as a database.
Retained text, binary file paths and completed collections expose read-only APIs;
construction/remapping uses explicit mutable builders. The dictionary does not
globally intern every equal string, change the SQLite wire schema or guarantee
that arbitrarily large history fits finite host resources.

Protocol metadata and operational controls remain: cached raw commit metadata is
limited to 16 KiB, each Git operation has a 60-second supervision timeout, Git
stderr has a 1 MiB supervision limit, and SQLite lock waits time out after five
seconds. None is a lifetime-history row/blob quota. Structural/schema/ref/digest
checks, owned Git-process cleanup, and atomic staged replacement still apply.
Validation/build failures before the push leave the canonical ref unchanged;
ordinary errors clean up owned temporary files. Optional cache I/O failure after
a successful push does not undo publication. Resource exhaustion that aborts/kills the process is not a
guarantee of graceful error reporting or destructor cleanup.

SQLite migration 4 gives each run a durable 128-bit identity. New runs use SQLite
random bytes. Legacy identities hash typed run metadata, original local id,
ordered files and results, so separately migrated copies of one legacy DB agree.
Local id preserves repeated identical legacy invocations. Already-diverged legacy
stores cannot recover whether identical historical records were independently
recorded or shared; that information was never recorded. Same identity with
conflicting contents is rejected rather than silently replacing history. Merged
runs are numbered in `(ingested_at, history_id)` order: this is deterministic
recorded-time ordering, not proof of actual execution chronology. Timestamp ties
do not merge independent run identities.

Each publish fetches and validates current history, checks shared durable
identities and then merges by report membership as described below,
and uses an exact `--force-with-lease` compare-and-swap, atomic with the
deletion of any pending refs folded in. It makes four attempts: after each
rejection but the last it waits about 1, 2, then 4 seconds (each jittered to
between half and one and a half times that, so publishers that collided part),
then refetches and remerges before trying again, never pushing the stale
candidate. A rejection while the history ref and every pending ref the push
deletes still hold what was read (a stale lock on one, say) is not a lost
race: it is storage trouble, a warning with exit status 0, and not retried.
When all four
attempts lose, the publish fails with exit status 1 and prints no identity; its
error names the runs it would have added (the first three, and how many more;
not one the merge left out, which a re-run would leave out again) and says to
re-run the job. It writes no pending ref: a pending entry claiming
the default branch is never folded in (see the trust boundary above), so the
failed job itself is the record. Re-running that job publishes the same
artifact; durable run identities make the merge idempotent, so a run publishes
exactly once however often the job is re-run. The red job is the delivery
path, not a manual replay of a retained artifact, but it is only as durable as
the artifact: a re-run after the artifact's retention (one day in the reference
workflow) has nothing to publish. Workflow concurrency reduces collisions but is
not the correctness lock, and pending workflow cancellation is not a promise
that every pushed commit receives a run. Already-published canonical history
remains protected by CAS.

## Schema 5 report memberships

Migration 5 adds immutable report memberships: a versioned fingerprint of exact
report bytes and the optional normalized textual commit namespace. Paths, input
order, timestamps and source/partial/ref metadata are not import identity. Legacy
runs remain unkeyed because their original report bytes are unavailable. Genuine
executions are also unkeyed and stay distinct, even when their reports match.

Local `ingest` is strict and atomic: none seen records one aggregate, all seen
acknowledges a replay, and some seen plus unseen reports fails without inserting
anything. Repeated bytes within a fresh bundle collapse before aggregation.
First grouping/provenance wins; metadata-only retries never upgrade a partial
run. Exact-group result disagreement is an error. Subset/spanning all-seen
replays establish membership only, not aggregate-result equivalence.

Transport is destination-authoritative and best-effort. Publication's destination
is canonical remote history; restore's destination is the existing local store.
Every shared retained run identity is compared in full **before** deduplication or
group exclusion. Unequal shared identities, malformed data and exact-group result
conflicts remain hard errors, leaving the destination/ref unchanged.

If an incoming keyed group partly overlaps destination memberships, the entire
incoming group is excluded. Its files/results/memberships are not split or
relabelled as an unkeyed execution. All destination runs and admissible unrelated
incoming runs remain. Names used only by excluded results are omitted from the
output dictionary; destination-only unused names and unrelated incoming names
remain. Source files are unchanged when the merge output is distinct; existing
local restore intentionally updates its destination transactionally.

For example, remote D{A} and local I{A,B}+U publish D+U, excluding I. Restore may
retain local I and add U without reconciling its grouping. Later publications
continue admitting unrelated runs but exclude I again. In the reverse direction,
restoring remote I{A,B} into local D{A}+U excludes I locally; publishing back keeps
canonical I and admits U, treating D as a membership-only subset replay. Neither
direction double-counts A or reconstructs B from aggregate A+B results.

Snapshot merge returns an immutable `MergeReport`. Reports identify
excluded groups by validated opaque history ID and number of unseen memberships,
plus retained destination groups that partially overlap the source.
`Remote::publish` returns `PublishOutcome`: `oid()` is the committed OID and
`report()` is the **final successful CAS attempt's** report. `Remote::restore`
returns `RestoreOutcome::Missing` or `Restored(MergeReport)`, distinguishing
missing history from a committed restore with limitations.
CLI history commands and the runner's restore path render these limitations.

Publication still emits its OID and keeps CI nonblocking, but warns explicitly
that an excluded group was **not published**: its unseen memberships remain only
in the source artifact, not the canonical snapshot, with no automatic recovery.
Restore warns that excluded groups were **not restored locally** and remain in
the incoming source. It also identifies retained local groups that can be
excluded when publishing back: successful restore did not reconcile them. No
warning dumps suites, test names, paths or raw report contents. This is not a
durable pending-delivery guarantee: a re-run of a failed publish leaves an
excluded group out again, and its eventual recovery is separate work.

Every writer-opened store and exported snapshot uses schema 8 (5 added report
memberships, 6 the Actions run attempt a run was recorded in, 7 when each run
started, which orders history, 8 the runs `backfill` read and skipped, which no
snapshot carries), even for unkeyed
executions. Published history has a format number of its own, in its manifest,
and is always restored as the current schema. Read-only opens and export do not migrate their input. Upgrade all
writers/importers/runners and trusted publishers sharing a store/ref together.
Generated workflows use one release/checksum pin for every job; regenerating with
`--force` updates them together. A stale or downgraded pin older than schema 8 can leave CI
green while warning `unsupported snapshot schema version` and
`History was not published`; its publisher emits no OID and that run's artifact
has no automatic recovery. Move forward to compatible binaries, never strip
memberships or downgrade the database to silence the warning. Tag/checksum format
validation cannot establish a chosen binary's schema support.

## Forgejo capability gate

Stock Forgejo runner v13.2.2 exports its automatic repository token to every
step as both `GITHUB_TOKEN` and `FORGEJO_TOKEN`. Stock Forgejo v16.0.3/v17.0.2
grants that token write access outside fork pull requests and ignores workflow
`permissions`. `persist-credentials:false` or only referencing the token in a
publisher step does **not** make its test job read-only. A separate publisher
credential does not revoke the automatic one. This is a platform baseline, not
an additional privilege granted by greenshift, but it does not satisfy this
design's read-only-test-job guarantee.

Consequently no ordinary push-test Forgejo workflow is offered as isolated.
Forge-neutral git transport can be used by authenticated trusted code only with
this limitation understood. Owner reconciliation of the token boundary is
required before claiming Forgejo acceptance. No server/runner configuration or
credentials are changed here. Artifact/cache action compatibility on Forgejo must
be independently tested, not inferred from GitHub's API or action version.

Primary sources:
[runner token export](https://code.forgejo.org/forgejo/runner/src/tag/v13.2.2/act/runner/run_context.go),
[server token permission](https://codeberg.org/forgejo/forgejo/src/tag/v17.0.2/routers/api/v1/permissions/repo_access.go),
[Forgejo compatibility](https://forgejo.org/docs/latest/user/actions/github-actions/).

## Verification boundaries

Local tests cover the published form (`tests/history_chunks.rs`): the same picks
from one history split ten ways, runs that span chunks, missing chunks, lost
races, conversion of `history.sqlite.gz`, and what a fetch and a push transfer.
They also cover complete ref round-trips after total cache deletion, stale
snapshot union/replay, malformed cache fallback, tampered artifact/ref unchanged,
legacy identity, independent identical new runs, data bounds and 50k+ rows.
Live GitHub/Forgejo scratch CI, rulesets, fork restoration, actual cache-service
interruption and cleanup listings are separate acceptance receipts; local tests
do not claim those ran.
