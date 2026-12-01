# lein-greenshift

A Leiningen plugin that runs [greenshift](../README.md):
`lein greenshift <args>` runs `greenshift <args>` in the project's root,
downloading the pinned greenshift release the first time.

**Not yet published to Clojars.** Until it is, install it from this
directory with `lein install`.

## Install

In `project.clj` (or a profile in `~/.lein/profiles.clj`):

```clojure
:plugins [[org.clojars.paceheart/lein-greenshift "0.7.0"]]
```

The plugin's version is the greenshift release it runs by default.

## Use

```
lein greenshift --version
lein greenshift run lein
lein greenshift --help
```

Every argument goes to greenshift as given, `--help` included, and
greenshift runs in the project's root with lein's standard input, output
and error. Its exit code is lein's.

The first run downloads the release binary for this platform into
`~/.lein/greenshift/<version>/<target>/greenshift` (under `$LEIN_HOME` if
set); later runs reuse it. greenshift's releases ship one static Linux
binary, `x86_64-unknown-linux-musl`, which runs on any x86_64 Linux.
Elsewhere (macOS, Windows, ARM) the plugin says so and exits 1: build
greenshift yourself and use `:path`, below.

The download uses the JVM's own proxy settings, not lein's `http_proxy`
and `no_proxy` variables. The plugin runs in lein's own JVM, so behind a
proxy pass them through `LEIN_JVM_OPTS` (not `JVM_OPTS`, which only
reaches the project's JVM), for example
`LEIN_JVM_OPTS="-Dhttps.proxyHost=proxy.example -Dhttps.proxyPort=3128"
lein greenshift --version`.

## Checksums

The plugin holds each release binary to a SHA-256 pinned in its own
source (`src/lein_greenshift/pins.clj`), the same model as
`greenshift init`'s CI workflows, which pin `--release` and `--sha256`.
It never trusts a checksum downloaded beside the binary. A download, or a
cached copy, that does not match is never run: the download is discarded
and `lein greenshift` exits 1 naming both checksums. A cached copy is
checked on every run, and one that no longer matches is downloaded
again.

So a release asset replaced after this plugin was published fails
closed. What the pin vouches for is the binary the release published when
the plugin was released; see [Releasing](#releasing) for how it gets
pinned.

A download failure, a version with no pinned checksum or an unsupported
platform likewise exits 1 with a message.

## Configuration

An optional `:greenshift` map in `project.clj`:

```clojure
;; Run a greenshift release this plugin pins (default: the plugin's own).
:greenshift {:version "0.7.0"}

;; Run a release this plugin does not pin, held to a checksum you give:
;; take it from the release's .sha256 file and check it independently.
:greenshift {:version "X.Y.Z" :sha256 "<64 hex digits>"}

;; Run a greenshift you built (cargo build --release), relative to the
;; project root or absolute. Not checksummed; :version is ignored.
:greenshift {:path "/home/me/src/greenshift/target/release/greenshift"}
```

## Develop

```
cd lein-plugin
lein test      # no network: releases are served from a temporary directory
lein install   # into ~/.m2, for a project to use
```

## Releasing

When greenshift releases `vX.Y.Z`, after its release workflow has
published the binary and its `.sha256` file:

1. From the repository root, run

   ```
   lein-plugin/scripts/bump-greenshift.sh vX.Y.Z
   ```

   It reads each target's checksum from the release's `.sha256` file,
   cross-checks it against the digest GitHub's API reports for the asset
   (when `gh` is signed in), adds it to `src/lein_greenshift/pins.clj`,
   makes it the default and sets the plugin's version to `X.Y.Z` in
   `project.clj`, this README and the repository README. Older releases
   stay pinned, for `:version`.
2. Check the checksum independently of the release page, for example
   against the `sha256sum` the release job printed in its log. Both
   sources the script reads are GitHub's.
3. `lein test`, commit, and publish with `lein deploy clojars` from
   `lein-plugin/` (needs Clojars credentials for the `org.clojars.paceheart`
   group). Publishing is not wired into CI.

If the release workflow starts building another target, add it to
`TARGETS` in the script and to `lein-greenshift.core/target`.
