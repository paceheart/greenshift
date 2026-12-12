//! The branches the workflow `init nextest` or `init lein --ci` writes
//! runs on for pushes: the `push` branch filter of the repository's own
//! test workflows, when each has the same one, and otherwise the default
//! branch alone, so that the whole-suite run goes to no more branches than
//! the project's own CI. A
//! copied filter gets the default branch added when it lacks it, as only
//! the publisher's runs there publish canonical history. Only the
//! branches are copied, not a `paths` or `paths-ignore` filter beside
//! them.
//!
//! The repository's workflows are read, never run or changed, by a small
//! reader of the one shape a branch filter takes ([`push_branches`]):
//! anything it does not follow is taken as no filter, and then the default
//! branch is used, which is never more runs than the filter would give.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use super::Forge;
use crate::tainted::Tainted;

/// Where the pushed branches come from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Source {
    /// The `push` filter of the workflow at `path`, relative to the
    /// repository root, with the default branch ([`Push::default`])
    /// added to it when it was not there (`added`), so that the
    /// publisher, which runs on pushes to the default branch, runs.
    Copied { path: PathBuf, added: bool },
    /// The branches `--branches` gives, with the default branch
    /// ([`Push::default`]) added to them when it was not there (`added`).
    Given { added: bool },
    /// The default branch ([`Push::default`]) alone, as there is no one
    /// filter to copy.
    DefaultBranch,
}

/// The branch taken as the default when git names none.
pub const FALLBACK: &str = "main";

/// Where the default branch comes from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Found {
    /// `--default-branch`.
    Given,
    /// The remote's `HEAD`, `origin/HEAD` say.
    RemoteHead(Remote),
    /// The one of the remote's `main` and `master` there is, as there is
    /// no `HEAD` for it.
    OnlyOne(Remote),
    /// None: [`FALLBACK`], as git names no default branch init can take;
    /// `remote` is the one init would have taken it from first.
    Guessed { remote: String },
}

/// A remote the default branch is taken from, and why that one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Remote {
    pub name: String,
    pub why: Why,
}

/// Why a remote is the one the default branch is taken from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Why {
    /// Its URL is on the `--ci` forge ([`on_forge`]).
    Forge,
    /// It is the current branch's push remote.
    Push,
    /// It is `origin`, as no remote is on the forge or is the push
    /// remote.
    Origin,
}

impl Remote {
    /// Why the remote was taken, as `init` says it after its name: nothing
    /// for `origin`, which needs no reason.
    fn why(&self) -> &'static str {
        if self.name == "origin" {
            return "";
        }
        match self.why {
            Why::Forge => ", the remote on the --ci forge",
            Why::Push => ", the branch's push remote",
            Why::Origin => "",
        }
    }
}

/// The default branch, and where it comes from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DefaultBranch {
    pub branch: String,
    pub found: Found,
    /// What init said no to on the way, for it to say on the terminal:
    /// a remote's `HEAD` naming a branch with filter syntax, say
    /// ([`filter_syntax`]).
    pub refused: Vec<String>,
}

impl DefaultBranch {
    /// Where the branch comes from, as `init` says it on the terminal:
    /// `from origin/HEAD`, say, with the names it holds shown escaped
    /// ([`Tainted`]).
    pub fn source(&self) -> String {
        match &self.found {
            Found::Given => "from --default-branch".to_owned(),
            Found::RemoteHead(remote) => format!(
                "from {}/HEAD{}",
                Tainted::raw(remote.name.as_str()),
                remote.why()
            ),
            Found::OnlyOne(remote) => {
                let name = Tainted::raw(remote.name.as_str());
                format!(
                    "from {name}/{}{}, as there is no {name}/HEAD",
                    Tainted::raw(self.branch.as_str()),
                    remote.why()
                )
            }
            Found::Guessed { .. } => "guessed".to_owned(),
        }
    }
}

/// The branches a workflow runs on for pushes, and why.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Push {
    /// The branch names or patterns, as `on.push.branches` takes them.
    pub branches: Vec<String>,
    pub source: Source,
    /// The default branch among them.
    pub default: DefaultBranch,
}

impl Push {
    /// `on.push.branches` as a YAML flow sequence of single-quoted
    /// strings.
    pub fn yaml(&self) -> String {
        let quoted: Vec<String> = self
            .branches
            .iter()
            .map(|branch| format!("'{}'", branch.replace('\'', "''")))
            .collect();
        format!("[{}]", quoted.join(", "))
    }

    /// Whether the default branch among the branches is [`FALLBACK`],
    /// taken for it as git names none.
    pub fn guessed(&self) -> bool {
        matches!(self.default.found, Found::Guessed { .. })
    }

    /// The branches as a sentence names them: `a`, `a and b`, `a, b and c`.
    pub fn listed(&self) -> String {
        match self.branches.as_slice() {
            [] => String::new(),
            [one] => one.clone(),
            [init @ .., last] => format!("{} and {last}", init.join(", ")),
        }
    }

    /// What pushes run on, as a sentence says it after `pushes to`: the
    /// branches ([`Push::listed`]), or, when any is a pattern
    /// ([`filter_syntax`]), as a copied filter's may be, `branches
    /// matching the filter` and the entries.
    pub fn pushed_to(&self) -> String {
        if self.branches.iter().any(|branch| filter_syntax(branch)) {
            format!("branches matching the filter {}", self.listed())
        } else {
            self.listed()
        }
    }
}

/// The directories of workflows read for `forge`: for GitHub,
/// `.github/workflows`; for Forgejo, each it may run, as a repository on
/// it may keep its test workflow in any of them (and `init` itself adds
/// `.forgejo/workflows`, so that a second run reads what the first did).
fn workflows_dirs(forge: Forge) -> &'static [&'static str] {
    match forge {
        Forge::Github => &[".github/workflows"],
        Forge::Forgejo => &[
            ".forgejo/workflows",
            ".gitea/workflows",
            ".github/workflows",
        ],
    }
}

/// Words with `test` in them that do not name tests, as in
/// `publish-latest.yml` or `attestation.yml`.
const NOT_TEST_WORDS: [&str; 5] = ["latest", "attest", "contest", "protest", "detest"];

/// Whether the workflow file `name` is one of the repository's test
/// workflows, by its name: a `.yml` or `.yaml` file whose stem has `test`
/// in it, not counting [`NOT_TEST_WORDS`], or is `ci`, and not
/// greenshift's own. A name with `@` is not read, as the header that
/// names it could take it for a placeholder, nor one with a character
/// YAML may not hold even in a comment.
fn is_test_workflow(name: &str) -> bool {
    if name.contains('@') || name.contains(unprintable) {
        return false;
    }
    let Some(stem) = name
        .strip_suffix(".yml")
        .or_else(|| name.strip_suffix(".yaml"))
    else {
        return false;
    };
    let stem = stem.to_ascii_lowercase();
    let tested = NOT_TEST_WORDS
        .iter()
        .fold(stem.clone(), |stem, word| stem.replace(word, " "))
        .contains("test");
    stem != "greenshift" && (tested || stem == "ci")
}

/// The branches the workflow `init` writes for `forge` under `root` runs
/// on for pushes: the filter of the repository's test workflows
/// ([`is_test_workflow`], in [`workflows_dirs`]) when every one has a
/// filter, read through no symlink, and all have the same, with the
/// default branch added when it is not in it; otherwise, and so when a
/// test workflow has no filter and may run on every branch, the default
/// branch alone. The default branch is `given` (`--default-branch`),
/// when it is, and otherwise as git names it ([`default_branch`]).
/// `branches` (`--branches`), when there are any, are taken over any
/// filter, once each, with the default branch added when it is not among
/// them.
pub fn detect(
    root: &Path,
    forge: Forge,
    given: Option<&BranchName>,
    branches: &[BranchName],
) -> Push {
    let mut paths: Vec<PathBuf> = Vec::new();
    for dir in workflows_dirs(forge) {
        let mut names: Vec<String> = std::fs::read_dir(root.join(dir))
            .into_iter()
            .flatten()
            .filter_map(Result::ok)
            .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_file()))
            .filter_map(|entry| entry.file_name().into_string().ok())
            .filter(|name| is_test_workflow(name))
            .collect();
        names.sort();
        paths.extend(names.into_iter().map(|name| Path::new(dir).join(name)));
    }
    // A test workflow with no filter this reader follows may run on
    // pushes to every branch: then no filter is the project's CI's.
    let filters: Vec<(PathBuf, Option<Vec<String>>)> = paths
        .into_iter()
        .map(|path| {
            let branches = super::read_existing(root, &path)
                .ok()
                .flatten()
                .and_then(|bytes| String::from_utf8(bytes).ok())
                .and_then(|text| push_branches(&text));
            (path, branches)
        })
        .collect();
    let default = match given {
        Some(branch) => DefaultBranch {
            branch: branch.as_str().to_owned(),
            found: Found::Given,
            refused: Vec::new(),
        },
        None => default_branch(root, forge),
    };
    if !branches.is_empty() {
        let mut listed: Vec<String> = Vec::new();
        for branch in branches {
            if !listed.iter().any(|b| b == branch.as_str()) {
                listed.push(branch.as_str().to_owned());
            }
        }
        let added = !listed.contains(&default.branch);
        if added {
            listed.push(default.branch.clone());
        }
        return Push {
            branches: listed,
            source: Source::Given { added },
            default,
        };
    }
    if let Some((first, Some(branches))) = filters.first() {
        if filters
            .iter()
            .all(|(_, other)| other.as_ref() == Some(branches))
        {
            let mut branches = branches.clone();
            let added = !branches.contains(&default.branch);
            if added {
                branches.push(default.branch.clone());
            }
            return Push {
                branches,
                source: Source::Copied {
                    path: first.clone(),
                    added,
                },
                default,
            };
        }
    }
    Push {
        branches: vec![default.branch.clone()],
        source: Source::DefaultBranch,
        default,
    }
}

/// The default branch of the repository at `root`, as git names it for
/// the first remote of [`remotes`] it can: the remote's `HEAD`, or else
/// the one of its `main` and `master` there is, when there is exactly
/// one; else [`FALLBACK`], guessed. Git runs with no inherited `GIT_*`
/// variable and finds no repository above `root`; a branch whose name
/// could not go into the workflow as it is counts as none.
fn default_branch(root: &Path, forge: Forge) -> DefaultBranch {
    let git = Git::at(root);
    let remotes = git
        .as_ref()
        .map(|git| remotes(git, forge))
        .unwrap_or_default();
    let mut refused = Vec::new();
    let first = remotes
        .first()
        .map_or_else(|| "origin".to_owned(), |remote| remote.name.clone());
    if let Some(git) = git {
        for remote in remotes {
            if let Some(found) = remote_default(&git, remote, &mut refused) {
                return DefaultBranch { refused, ..found };
            }
        }
    }
    DefaultBranch {
        branch: FALLBACK.to_owned(),
        found: Found::Guessed { remote: first },
        refused,
    }
}

/// The default branch the remote names: its `HEAD`, or else the one of
/// its `main` and `master` there is. A `HEAD` naming a branch that
/// cannot go into the workflow ([`branch_ok`]) or that GitHub or Forgejo
/// would read as filter syntax ([`filter_syntax`]) is none, and is said
/// in `refused`.
fn remote_default(git: &Git, remote: Remote, refused: &mut Vec<String>) -> Option<DefaultBranch> {
    let name = remote.name.clone();
    let prefix = format!("{name}/");
    let head = git.run(&[
        "symbolic-ref",
        "--quiet",
        "--short",
        &format!("refs/remotes/{}/HEAD", remote.name),
    ]);
    let (branch, found) = match head {
        Some(text) => (
            text.trim_end_matches('\n')
                .strip_prefix(prefix.as_str())?
                .to_owned(),
            Found::RemoteHead(remote),
        ),
        None => {
            // A repository pushed from a local one has no HEAD for its
            // remote; its default branch is most often the one of these
            // it has.
            let refs = format!("refs/remotes/{}/", remote.name);
            let wanted = [format!("{refs}main"), format!("{refs}master")];
            let text = git.run(&[
                "for-each-ref",
                "--format=%(refname)",
                &wanted[0],
                &wanted[1],
            ])?;
            let found: Vec<&str> = text
                .lines()
                .filter(|r| wanted.iter().any(|w| w == r))
                .collect();
            match found.as_slice() {
                [one] => (
                    one.strip_prefix(refs.as_str())?.to_owned(),
                    Found::OnlyOne(remote),
                ),
                _ => return None,
            }
        }
    };
    if !branch_ok(&branch) {
        refused.push(format!(
            "{}/HEAD names {}, which cannot go into the workflow as it is ({BRANCH_UNUSABLE}), \
             so init does not take it for the default branch",
            Tainted::raw(name.as_str()),
            Tainted::raw(branch.as_str())
        ));
        return None;
    }
    if filter_syntax(&branch) {
        refused.push(format!(
            "{}/HEAD names {}, which {FILTER_SYNTAX}, not as that branch alone, so init does not \
             take it for the default branch",
            Tainted::raw(name.as_str()),
            Tainted::raw(branch.as_str())
        ));
        return None;
    }
    Some(DefaultBranch {
        branch,
        found,
        refused: Vec::new(),
    })
}

/// What [`branch_ok`] refuses, as init says it.
const BRANCH_UNUSABLE: &str =
    "not 1 to 255 bytes, or with whitespace, `@`, a control character, U+FEFF, U+FFFE or U+FFFF";

/// What [`filter_syntax`] finds, as init says it.
const FILTER_SYNTAX: &str = "GitHub and Forgejo read in a push branch filter as pattern syntax";

/// Whether GitHub or Forgejo would read `name` in `on.push.branches` as
/// filter pattern syntax rather than as the one branch it names: a
/// leading `!`, which negates, or one of `*`, `?`, `[`, `]` and `+`, or
/// `\`, which escapes one (git allows none of `* ? [ \` in a branch).
fn filter_syntax(name: &str) -> bool {
    name.starts_with('!') || name.contains(['*', '?', '[', ']', '+', '\\'])
}

/// The remotes the default branch is taken from, in the order they are
/// tried: the one on the `--ci` forge ([`on_forge`]) that is the current
/// branch's push remote, or `origin`, or the only one; then the push
/// remote; then `origin`.
fn remotes(git: &Git, forge: Forge) -> Vec<Remote> {
    let names: Vec<String> = git
        .run(&["remote"])
        .unwrap_or_default()
        .lines()
        .map(str::to_owned)
        .collect();
    let push = push_remote(git).filter(|push| names.contains(push));
    let on: Vec<&String> = names
        .iter()
        .filter(|name| {
            git.run(&["remote", "get-url", name])
                .is_some_and(|url| on_forge(url.trim_end_matches('\n'), forge))
        })
        .collect();
    let mut wanted: Vec<Remote> = Vec::new();
    let mut want = |name: &str, why: Why| {
        if !wanted.iter().any(|remote| remote.name == name) {
            wanted.push(Remote {
                name: name.to_owned(),
                why,
            });
        }
    };
    for name in [push.as_deref(), Some("origin")].into_iter().flatten() {
        if on.iter().any(|on| on.as_str() == name) {
            want(name, Why::Forge);
        }
    }
    if let [only] = on.as_slice() {
        want(only, Why::Forge);
    }
    if let Some(push) = &push {
        want(push, Why::Push);
    }
    want("origin", Why::Origin);
    wanted
}

/// The current branch's push remote, as git takes it: its `pushRemote`,
/// else `remote.pushDefault`, else its `remote`.
fn push_remote(git: &Git) -> Option<String> {
    let branch = git.run(&["symbolic-ref", "--quiet", "--short", "HEAD"]);
    let branch = branch.as_deref().map(|b| b.trim_end_matches('\n'));
    let config = |key: &str| {
        git.run(&["config", "--get", key])
            .map(|value| value.trim_end_matches('\n').to_owned())
    };
    branch
        .and_then(|b| config(&format!("branch.{b}.pushRemote")))
        .or_else(|| config("remote.pushDefault"))
        .or_else(|| branch.and_then(|b| config(&format!("branch.{b}.remote"))))
}

/// Hosts of forges that are not Forgejo, whose remotes (mirrors, say) are
/// never on a Forgejo forge: each with its SSH host on port 443.
const NOT_FORGEJO: [&str; 4] = [
    "gitlab.com",
    "altssh.gitlab.com",
    "bitbucket.org",
    "altssh.bitbucket.org",
];

/// Whether the remote at `url` is on `forge`: for GitHub, a URL whose
/// host is `github.com` or `ssh.github.com`; for Forgejo, one with any
/// other host but the [`NOT_FORGEJO`] ones, as init does not know the
/// Forgejo host and asks no host what it serves. A local path is on
/// neither.
fn on_forge(url: &str, forge: Forge) -> bool {
    let Some(host) = url_host(url) else {
        return false;
    };
    let github = matches!(host.as_str(), "github.com" | "ssh.github.com");
    match forge {
        Forge::Github => github,
        Forge::Forgejo => !github && !NOT_FORGEJO.contains(&host.as_str()),
    }
}

/// The host of a remote URL, lowercased: `HOST` in
/// `SCHEME://[USER@]HOST[:PORT]/PATH` or `[USER@]HOST:PATH`; `None` for a
/// `file://` URL or a local path.
fn url_host(url: &str) -> Option<String> {
    let authority = match url.split_once("://") {
        Some((scheme, rest)) => {
            if scheme.eq_ignore_ascii_case("file") {
                return None;
            }
            let authority = rest.split('/').next()?;
            let host = authority
                .rsplit_once('@')
                .map_or(authority, |(_, host)| host);
            match host.strip_prefix('[') {
                Some(bracketed) => bracketed.split(']').next()?,
                None => host.split(':').next()?,
            }
        }
        None => {
            let (before, _) = url.split_once(':')?;
            if before.contains('/') {
                return None;
            }
            before.rsplit_once('@').map_or(before, |(_, host)| host)
        }
    };
    (!authority.is_empty()).then(|| authority.to_ascii_lowercase())
}

/// Git, run in a repository's root with no inherited `GIT_*` variable
/// and finding no repository above it.
struct Git {
    root: PathBuf,
    ceiling: std::ffi::OsString,
}

impl Git {
    fn at(root: &Path) -> Option<Git> {
        let root = std::path::absolute(root).ok()?;
        let ceiling = std::env::join_paths([root.parent()?]).ok()?;
        Some(Git { root, ceiling })
    }

    /// What git writes on stdout for `args`, when it succeeds.
    fn run(&self, args: &[&str]) -> Option<String> {
        let mut git = Command::new("git");
        for (key, _) in std::env::vars_os() {
            if key
                .to_string_lossy()
                .to_ascii_uppercase()
                .starts_with("GIT_")
            {
                git.env_remove(key);
            }
        }
        let out = git
            .env("GIT_CEILING_DIRECTORIES", &self.ceiling)
            .arg("-C")
            .arg(&self.root)
            .args(args)
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .output()
            .ok()?;
        if !out.status.success() {
            return None;
        }
        String::from_utf8(out.stdout).ok()
    }
}

/// A branch name given on the command line (`--default-branch` or
/// `--branches`) that can go into the workflow as it is ([`branch_ok`])
/// and matches that branch alone there ([`filter_syntax`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BranchName(String);

impl BranchName {
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// Why a branch name was refused.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum BranchNameError {
    /// What [`branch_ok`] refuses.
    #[error(
        "expected a branch name of 1 to 255 bytes with no whitespace, `@`, control character, \
         U+FEFF, U+FFFE or U+FFFF"
    )]
    Unusable,
    /// What [`filter_syntax`] finds.
    #[error(
        "a leading `!`, and `*`, `?`, `[`, `]`, `+` and `\\` anywhere, are what {FILTER_SYNTAX}, \
         so in `branches` the name would not match that branch alone"
    )]
    FilterSyntax,
}

impl std::str::FromStr for BranchName {
    type Err = BranchNameError;

    fn from_str(text: &str) -> Result<BranchName, BranchNameError> {
        if !branch_ok(text) {
            Err(BranchNameError::Unusable)
        } else if filter_syntax(text) {
            Err(BranchNameError::FilterSyntax)
        } else {
            Ok(BranchName(text.to_owned()))
        }
    }
}

/// Whether `c` is a character YAML may not hold, even in a comment or a
/// quoted string: a control character (but for tab and the line breaks,
/// which init never copies either), U+FFFE or U+FFFF, or a byte order
/// mark, which may begin a stream only.
fn unprintable(c: char) -> bool {
    c.is_control() || matches!(c, '\u{feff}' | '\u{fffe}' | '\u{ffff}')
}

/// Whether `branch` can go into the workflow, quoted, and its header
/// comment: a nonempty name or pattern of at most 255 bytes, with no
/// whitespace, character YAML may not hold ([`unprintable`]) or `@`,
/// which would let it be taken for one of the template's `@NAME@`
/// placeholders.
fn branch_ok(branch: &str) -> bool {
    !branch.is_empty()
        && branch.len() <= 255
        && branch
            .chars()
            .all(|c| !unprintable(c) && !c.is_whitespace() && c != '@')
}

/// One line of a workflow: its indentation and its content, comment
/// removed and trailing whitespace trimmed; `None` for a line with a tab
/// in its indentation, which YAML does not allow and this reader does not
/// follow.
fn line(text: &str) -> Option<(usize, &str)> {
    let content = text.trim_start_matches(' ');
    if content.starts_with('\t') {
        return None;
    }
    let indent = text.len() - content.len();
    // A `#` at the start or after whitespace begins a comment. One inside
    // a quoted scalar is taken for one too, leaving the quote unpaired,
    // which `scalar` refuses: such a pattern is not followed.
    let mut end = content.len();
    let mut previous = ' ';
    for (at, c) in content.char_indices() {
        if c == '#' && previous.is_whitespace() {
            end = at;
            break;
        }
        previous = c;
    }
    Some((indent, content[..end].trim_end()))
}

/// The lines of `text` as [`line`] gives them, blank ones and comments
/// dropped, or `None` when any cannot be followed. A document marker or
/// a second document is not followed either.
fn lines(text: &str) -> Option<Vec<(usize, &str)>> {
    let mut out = Vec::new();
    for raw in text.lines() {
        let (indent, content) = line(raw)?;
        if content.is_empty() {
            continue;
        }
        if indent == 0 && (content == "---" || content == "...") {
            if out.is_empty() && content == "---" {
                continue;
            }
            return None;
        }
        out.push((indent, content));
    }
    Some(out)
}

/// `content` as `key: value` with `key` (plain, or quoted with either
/// quote) one of `keys`: the value, trimmed, possibly empty.
fn value_of<'a>(content: &'a str, keys: &[&str]) -> Option<&'a str> {
    keys.iter().find_map(|key| {
        [key.to_string(), format!("'{key}'"), format!("\"{key}\"")]
            .iter()
            .find_map(|spelled| {
                content
                    .strip_prefix(spelled.as_str())?
                    .strip_prefix(':')
                    .filter(|rest| rest.is_empty() || rest.starts_with(' '))
                    .map(str::trim)
            })
    })
}

/// The lines of the block under the line at `at`: those after it
/// indented more than it, up to the first that is not. A sequence's
/// items may sit at the key's own indentation, so with `items`, lines
/// at that indentation that begin `- ` belong too.
fn block<'a>(lines: &'a [(usize, &'a str)], at: usize, items: bool) -> &'a [(usize, &'a str)] {
    let indent = lines[at].0;
    let rest = &lines[at + 1..];
    let end = rest
        .iter()
        .position(|&(i, content)| {
            !(i > indent || (items && i == indent && (content == "-" || content.starts_with("- "))))
        })
        .unwrap_or(rest.len());
    &rest[..end]
}

/// The keys of a block mapping: the index of each line at the block's
/// first indentation.
fn keys(block: &[(usize, &str)]) -> Vec<usize> {
    let indent = block.first().map_or(0, |&(i, _)| i);
    (0..block.len())
        .filter(|&at| block[at].0 == indent)
        .collect()
}

/// A YAML scalar as a branch filter takes it: plain, or quoted with
/// either quote and no escape; `None` for anything else, or a branch
/// [`branch_ok`] refuses.
fn scalar(text: &str) -> Option<String> {
    let text = text.trim();
    let value = if let Some(inner) = text.strip_prefix('\'') {
        inner.strip_suffix('\'')?.replace("''", "'")
    } else if let Some(inner) = text.strip_prefix('"') {
        let inner = inner.strip_suffix('"')?;
        if inner.contains('\\') {
            return None;
        }
        inner.to_owned()
    } else {
        // A plain scalar that YAML reads as an alias, tag, block scalar
        // or something else again, or one holding flow syntax, is not
        // followed.
        let indicator = text.starts_with([
            '&', '*', '!', '|', '>', '%', '@', '`', '{', '[', '\'', '"', '?', ':',
        ]);
        if indicator
            || text == "-"
            || text.starts_with("- ")
            || text.contains(": ")
            || text.contains([',', '[', ']', '{', '}'])
        {
            return None;
        }
        text.to_owned()
    };
    branch_ok(&value).then_some(value)
}

/// A flow sequence of scalars, `[a, 'b', "c"]`, on one line.
fn flow_sequence(text: &str) -> Option<Vec<String>> {
    let inner = text.strip_prefix('[')?.strip_suffix(']')?;
    if inner.contains(['[', ']', '{', '}']) {
        return None;
    }
    // A comma splits a quoted item too, leaving its quotes unpaired,
    // which `scalar` refuses: a pattern with a comma is not followed.
    let items: Vec<&str> = inner
        .split(',')
        .map(str::trim)
        .filter(|item| !item.is_empty())
        .collect();
    items.into_iter().map(scalar).collect()
}

/// The branches the workflow `text` runs on for pushes, when its `on`
/// limits `push` with a `branches` list: `on: {push: {branches: [...]}}`
/// in block style, the list in either style. `None` when it has no such
/// filter (no `push`, a `push` of every branch, only `branches-ignore` or
/// `tags`), or when the reader cannot follow the file.
pub fn push_branches(text: &str) -> Option<Vec<String>> {
    let lines = lines(text)?;
    let on = lines
        .iter()
        .position(|&(indent, content)| indent == 0 && value_of(content, &["on"]).is_some())?;
    if !value_of(lines[on].1, &["on"])?.is_empty() {
        // `on: push`, `on: [push, ...]` or a flow mapping: no filter this
        // reader follows.
        return None;
    }
    let on_block = block(&lines, on, false);
    let push = keys(on_block)
        .into_iter()
        .find(|&at| value_of(on_block[at].1, &["push"]).is_some())?;
    if !value_of(on_block[push].1, &["push"])?.is_empty() {
        return None;
    }
    let push_block = block(on_block, push, false);
    let branches = keys(push_block)
        .into_iter()
        .find(|&at| value_of(push_block[at].1, &["branches"]).is_some())?;
    let value = value_of(push_block[branches].1, &["branches"])?;
    let list = if value.is_empty() {
        let items = block(push_block, branches, true);
        let indent = items.first()?.0;
        items
            .iter()
            .map(|&(i, content)| {
                if i != indent {
                    return None;
                }
                scalar(content.strip_prefix("- ")?)
            })
            .collect::<Option<Vec<String>>>()?
    } else if value.starts_with('[') {
        flow_sequence(value)?
    } else {
        vec![scalar(value)?]
    };
    (!list.is_empty()).then_some(list)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn strings(items: &[&str]) -> Option<Vec<String>> {
        Some(items.iter().map(|&item| item.to_owned()).collect())
    }

    #[test]
    fn a_push_branch_filter_is_read_in_either_list_style() {
        for (text, want) in [
            (
                "on:\n  push:\n    branches: [main, develop]\n  pull_request:\n",
                strings(&["main", "develop"]),
            ),
            (
                "name: test\n# comment\non:\n  push:\n    branches:\n      - main\n      - 'release/**'\n",
                strings(&["main", "release/**"]),
            ),
            (
                "'on':\n  push:\n    paths: ['src/**']\n    branches:\n    - \"main\"  # the trunk\n  workflow_dispatch:\njobs: {}\n",
                strings(&["main"]),
            ),
            (
                "on:\n  workflow_dispatch:\n  push:\n    branches: main\n",
                strings(&["main"]),
            ),
            (
                "---\non:\n    push:\n        branches: [ 'it''s' , \"v1\" ]\n",
                strings(&["it's", "v1"]),
            ),
            // vaelii's test.yml, in short.
            (
                "name: test\non:\n  push:\n    branches: [main, develop]\n  pull_request:\n  schedule:\n    - cron: \"0 8 * * 1\"\n  workflow_dispatch:\n\npermissions:\n  contents: read\n",
                strings(&["main", "develop"]),
            ),
        ] {
            assert_eq!(push_branches(text), want, "{text}");
        }
    }

    #[test]
    fn no_filter_or_one_the_reader_does_not_follow_is_none() {
        for text in [
            "",
            "on: push\n",
            "on: [push, pull_request]\n",
            "on: {push: {branches: [main]}}\n",
            "on:\n  push:\n  pull_request:\n",
            "on:\n  pull_request:\n    branches: [main]\n",
            "on:\n  push:\n    branches-ignore: [wip]\n",
            "on:\n  push:\n    tags: ['v*']\n",
            "on:\n  push:\n    branches: []\n",
            "on:\n  push:\n    branches: *anchor\n",
            "on:\n  push:\n    branches: [\"a\\tb\"]\n",
            "on:\n  push:\n    branches: [[main]]\n",
            "on:\n\tpush:\n",
            "on:\n  push:\n    branches:\n      - main\n        - nested\n",
            "jobs:\n  on:\n    push:\n      branches: [main]\n",
            "on:\n  push:\n    branches: [main]\n---\non: push\n",
        ] {
            assert_eq!(push_branches(text), None, "{text:?}");
        }
    }

    #[test]
    fn only_test_workflows_are_read() {
        for name in [
            "test.yml",
            "tests.yaml",
            "ci.yml",
            "unit-tests.yml",
            "Test.yml",
            "unittest.yml",
            "e2eTests.yml",
            "pytest.yaml",
            "testing.yml",
            "latest-tests.yml",
        ] {
            assert!(is_test_workflow(name), "{name}");
        }
        for name in [
            "greenshift.yml",
            "release.yml",
            "deploy.yaml",
            "test.txt",
            "ci.yml.bak",
            "publish-latest.yml",
            "attest.yml",
            "attestation.yml",
            "contest.yml",
            "protest.yml",
            "detest.yml",
        ] {
            assert!(!is_test_workflow(name), "{name}");
        }
    }

    #[test]
    fn text_with_an_at_sign_is_not_copied_as_it_could_fill_a_placeholder() {
        // `workflow` fills `@NAME@` placeholders after the branches go in.
        for text in [
            "on:\n  push:\n    branches: ['a@RELEASE@b']\n",
            "on:\n  push:\n    branches:\n      - main\n      - \"@INSTALL@\"\n",
            "on:\n  push:\n    branches: x@RUNS_ON@\n",
        ] {
            assert_eq!(push_branches(text), None, "{text:?}");
        }
        assert!(!branch_ok("@SETUP@"));
        assert!(!is_test_workflow("test@RELEASE@.yml"));
    }

    #[test]
    fn a_workflow_name_yaml_cannot_hold_is_not_read_as_the_header_names_it() {
        for name in [
            "test\u{1}.yml",
            "test\u{7f}.yml",
            "ci\u{85}x-test.yml",
            "test\u{feff}.yml",
        ] {
            assert!(!is_test_workflow(name), "{name:?}");
        }
        assert!(is_test_workflow("unit tests.yml"));
    }

    #[test]
    fn a_remote_is_on_the_forge_its_url_host_names() {
        for (url, host) in [
            (
                "https://github.com/example-org/project.git",
                Some("github.com"),
            ),
            (
                "ssh://git@GitHub.com:22/example-org/project",
                Some("github.com"),
            ),
            ("git@github.com:example-org/project.git", Some("github.com")),
            (
                "https://user@forge.example.org/team/project",
                Some("forge.example.org"),
            ),
            ("ssh://git@[::1]:2222/team/project", Some("::1")),
            (
                "forge.example.org:team/project.git",
                Some("forge.example.org"),
            ),
            ("../elsewhere.git", None),
            ("/srv/git/project.git", None),
            ("file:///srv/git/project.git", None),
        ] {
            assert_eq!(url_host(url).as_deref(), host, "{url}");
        }
        assert!(on_forge("git@github.com:o/p", Forge::Github));
        assert!(!on_forge("git@github.com:o/p", Forge::Forgejo));
        assert!(on_forge("ssh://git@ssh.github.com:443/o/p", Forge::Github));
        assert!(on_forge("https://forge.example.org/o/p", Forge::Forgejo));
        assert!(!on_forge("https://forge.example.org/o/p", Forge::Github));
        assert!(!on_forge("../elsewhere.git", Forge::Forgejo));
        for mirror in [
            "https://gitlab.com/o/p.git",
            "git@GitLab.com:o/p.git",
            "https://bitbucket.org/o/p.git",
            "ssh://git@bitbucket.org/o/p.git",
            "ssh://git@altssh.gitlab.com:443/o/p.git",
            "ssh://git@altssh.bitbucket.org:443/o/p.git",
        ] {
            assert!(!on_forge(mirror, Forge::Forgejo), "{mirror}");
            assert!(!on_forge(mirror, Forge::Github), "{mirror}");
        }
    }

    #[test]
    fn branches_go_into_yaml_and_prose_as_they_are() {
        let push = Push {
            branches: vec!["main".into(), "it's".into(), "v*".into()],
            source: Source::DefaultBranch,
            default: DefaultBranch {
                branch: "main".into(),
                found: Found::Guessed {
                    remote: "origin".into(),
                },
                refused: Vec::new(),
            },
        };
        assert_eq!(push.yaml(), "['main', 'it''s', 'v*']");
        assert_eq!(push.listed(), "main, it's and v*");
        assert_eq!(
            push.pushed_to(),
            "branches matching the filter main, it's and v*"
        );
        let plain = Push {
            branches: vec!["main".into(), "it's".into()],
            ..push.clone()
        };
        assert_eq!(plain.pushed_to(), "main and it's");
        for bad in [
            "",
            "a b",
            "a\tb",
            "a\nb",
            "main\u{fffe}",
            "main\u{ffff}",
            "\u{feff}main",
            &"x".repeat(256),
        ] {
            assert!(!branch_ok(bad), "{bad:?}");
        }
    }
}
