//! The action pins the GitHub workflows `init` writes, each the commit
//! its release tag names (an annotated tag dereferenced), as
//! `gh api repos/OWNER/ACTION/git/ref/tags/TAG` gave it, with that
//! release as the comment after it. Forgejo's workflows keep pins of
//! their own.

/// Each action repository, the commit it is pinned to, and the release.
pub const GITHUB: &[(&str, &str, &str)] = &[
    (
        "actions/checkout",
        "3d3c42e5aac5ba805825da76410c181273ba90b1",
        "v7.0.1",
    ),
    (
        "actions/cache",
        "55cc8345863c7cc4c66a329aec7e433d2d1c52a9",
        "v6.1.0",
    ),
    (
        "actions/setup-java",
        "d1374f8ac74474200d16ef8ecee22c7ae7a51880",
        "v6.3.0",
    ),
    (
        "DeLaGuardo/setup-clojure",
        "6d46099eae24853c33c0482f2bb54edf4f1a4c74",
        "13.7.0",
    ),
    (
        "actions/upload-artifact",
        "cf430e030ddbb5b0abf93d22962f4752f3646cd9",
        "v7.0.2",
    ),
    (
        "actions/download-artifact",
        "9000827ccba6bdab643e8b6fd33ac0654aef8333",
        "v8.0.2",
    ),
];

/// Assert every `uses:` line of the GitHub workflow `text` is
/// `ACTION@COMMIT # RELEASE` as [`GITHUB`] pins it (for `actions/cache`,
/// its `restore` and `save` too), and return how many there are.
pub fn assert_current(name: &str, text: &str) -> usize {
    let mut count = 0;
    for line in text.lines() {
        let Some((_, uses)) = line.split_once("uses: ") else {
            continue;
        };
        let (action, rest) = uses
            .split_once('@')
            .unwrap_or_else(|| panic!("{name}: {line}"));
        let (rev, comment) = rest
            .split_once(" # ")
            .unwrap_or_else(|| panic!("{name}: {line} has no release comment"));
        let repository: String = action.split('/').take(2).collect::<Vec<_>>().join("/");
        let &(_, pinned, release) = GITHUB
            .iter()
            .find(|(pinned, _, _)| *pinned == repository)
            .unwrap_or_else(|| panic!("{name}: {action} has no pin here"));
        assert_eq!((rev, comment), (pinned, release), "{name}: {line}");
        count += 1;
    }
    count
}
