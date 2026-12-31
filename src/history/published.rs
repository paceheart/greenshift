//! The published form of history in git, and its cache copy.
//!
//! The history ref's tip holds the manifest and the recent chunks. The
//! archived chunks are in a commit of their own, which the manifest names
//! and the tip has as a parent, so that a shallow fetch of the tip does not
//! bring them and garbage collection does not take them. The tip's other
//! parent is the manifest commit it replaced.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::Read;
use std::path::Path;

use super::manifest::{Chunk, Packed, MANIFEST};
use super::snapshot::{self, packed, Data};
use super::{bounded_read, cached_file, decompress, error, valid_oid, HistoryError, Remote, BLOB};

/// The cache copy's file for the tip's tree, as `git ls-tree` prints it.
const TREE: &str = "tree";

/// A tree's regular files: the blob each name holds.
type Entries = BTreeMap<String, String>;

/// History as the remote holds it.
#[derive(Default)]
pub(super) struct Published {
    packed: Packed,
    /// What `packed` holds, decoded no further than its chunks.
    stream: Vec<u8>,
    /// The blobs of `packed`'s files.
    blobs: Entries,
    /// The commit read, if it holds a manifest: the next one's parent.
    manifest_commit: Option<String>,
}

/// History as a commit made here, not pushed yet.
pub(super) struct Candidate {
    pub(super) commit: String,
    packed: Packed,
}

impl Remote {
    /// Write the canonical history at the commit `oid` to a snapshot at
    /// `path`, whichever form it is published in.
    pub(super) fn read_published(&self, oid: &str, path: &Path) -> Result<(), HistoryError> {
        self.fetch(oid)?;
        match self.read_packed(oid)? {
            Some(published) => packed::unpack(&published.stream, path).map_err(error),
            None => self.read_fetched(oid, path).map(|_| ()),
        }
    }

    /// The canonical history at the commit `oid`, for a publish on top of it:
    /// its published form, empty if that is not packed, and what it holds. A
    /// database it is published as is written to `path`.
    pub(super) fn read_to_extend(
        &self,
        oid: &str,
        path: &Path,
    ) -> Result<(Published, Data), HistoryError> {
        self.fetch_with_parents(oid)?;
        match self.read_packed(oid)? {
            Some(published) => {
                self.check_nothing_dropped(oid, &published.packed)?;
                let data = packed::read(&published.stream).map_err(error)?;
                Ok((published, data))
            }
            // One gzipped SQLite database, which this publish converts. Its
            // commit is no parent of the next one, which would keep the whole
            // database reachable for good.
            None => Ok((Published::default(), self.read_fetched(oid, path)?)),
        }
    }

    /// Fetch the canonical commit `oid` and its parents, for a publish on top
    /// of it. A push leaves out only what git can see the remote has, and
    /// git does not look past a commit fetched without its parents: it would
    /// send the archive whole with every publish.
    fn fetch_with_parents(&self, oid: &str) -> Result<(), HistoryError> {
        match self.git(["fetch", "--no-tags", "--depth=2", &self.url, oid], None) {
            Ok(_) => Ok(()),
            // The tip alone may still be there, and says what is missing.
            Err(HistoryError::Git { .. }) => self.fetch(oid),
            Err(err) => Err(err),
        }
    }

    /// Refuse to publish on top of the commit `oid` if its manifest, `packed`,
    /// lists less than the manifest before it. A publish only ever adds, so
    /// that is history dropped, and another publish on top would hide it. The
    /// manifest before came with [`Self::fetch_with_parents`]; if it did not,
    /// or cannot be read, there is nothing to compare with.
    fn check_nothing_dropped(&self, oid: &str, packed: &Packed) -> Result<(), HistoryError> {
        let commit = self.git(["cat-file", "commit", oid], None)?;
        let Some(previous) = parents(&commit)
            .next()
            .filter(|parent| Some(*parent) != packed.archive.as_deref())
        else {
            return Ok(());
        };
        let manifest = format!("{previous}:{MANIFEST}");
        let manifest = match self.git(["cat-file", "blob", &manifest], None) {
            Ok(manifest) => manifest,
            Err(HistoryError::Git { .. }) => return Ok(()),
            Err(err) => return Err(err),
        };
        match Packed::parse(&manifest) {
            Ok(before) if !packed.continues(&before) => Err(HistoryError::Incomplete(format!(
                "its manifest lists less than the one before it, at commit {previous}"
            ))),
            _ => Ok(()),
        }
    }

    /// The packed history at a commit already fetched, if that is the form
    /// it holds. Its archive is fetched if it did not come with it.
    fn read_packed(&self, oid: &str) -> Result<Option<Published>, HistoryError> {
        let mut entries = self.entries(oid)?;
        let Some(manifest) = entries.get(MANIFEST) else {
            return Ok(None);
        };
        let manifest = self.blobs(std::slice::from_ref(manifest))?;
        let mut packed = Packed::parse(&manifest[0])?;
        if let Some(archive) = &packed.archive {
            if !valid_oid(archive) {
                return Err(error("history manifest names an invalid archive"));
            }
            let commit = self.git(["cat-file", "commit", oid], None)?;
            if !parents(&commit).any(|parent| parent == archive) {
                return Err(error(
                    "history manifest names an archive that is not a parent of its commit",
                ));
            }
            if self.git(["cat-file", "-e", archive], None).is_err() {
                self.fetch(archive).map_err(|err| match err {
                    HistoryError::Git { .. } => HistoryError::Incomplete(format!(
                        "its archive, commit {archive}, could not be fetched"
                    )),
                    err => err,
                })?;
            }
            entries.append(&mut self.entries(archive)?);
        }
        let listed: BTreeSet<_> = packed.chunks().map(Chunk::file).collect();
        entries.retain(|name, _| listed.contains(name));
        let oids: Vec<_> = entries.values().cloned().collect();
        packed.files = entries.keys().cloned().zip(self.blobs(&oids)?).collect();
        let stream = packed.stream()?;
        Ok(Some(Published {
            packed,
            stream,
            blobs: entries,
            manifest_commit: Some(oid.to_owned()),
        }))
    }

    /// Commit the history `candidate` on top of `published`, which holds
    /// `current` unless it is empty, as before the first packed publish.
    /// `candidate` must hold all of `current`. If it holds nothing more and
    /// `keep` is set, that is the commit `published` was read from.
    pub(super) fn commit_published(
        &self,
        published: Published,
        current: &Data,
        candidate: &Data,
        keep: bool,
    ) -> Result<Candidate, HistoryError> {
        let Published {
            mut packed,
            stream,
            mut blobs,
            manifest_commit,
        } = published;
        let nothing = Data::default();
        let held = if manifest_commit.is_some() {
            current
        } else {
            &nothing
        };
        let records = packed::additions(held, candidate).map_err(error)?;
        if let (true, true, Some(commit)) = (keep, records.is_empty(), &manifest_commit) {
            let commit = commit.clone();
            return Ok(Candidate { commit, packed });
        }
        packed.append(&stream, &records, self.chunk_bytes)?;
        self.write_blobs(&packed.files, &mut blobs)?;
        let entries = |chunks: &[Chunk]| -> Entries {
            chunks
                .iter()
                .map(|chunk| (chunk.file(), blobs[&chunk.file()].clone()))
                .collect()
        };
        if packed.archive.is_none() && !packed.archived.is_empty() {
            let archive = self.write_commit(&entries(&packed.archived), &[])?;
            packed.archive = Some(archive.commit);
        }
        let mut tip = entries(&packed.recent);
        tip.insert(MANIFEST.to_owned(), self.write_blob(&packed.manifest())?);
        let parents: Vec<_> = manifest_commit
            .iter()
            .chain(&packed.archive)
            .map(String::as_str)
            .collect();
        let commit = self.write_commit(&tip, &parents)?.commit;
        Ok(Candidate { commit, packed })
    }

    /// Keep a copy of `candidate`, archive and all, in the cache directory
    /// `dir`.
    pub(super) fn write_cache(
        &self,
        dir: &Path,
        candidate: &Candidate,
    ) -> Result<(), HistoryError> {
        let Candidate { commit, packed } = candidate;
        let path = dir.join(commit);
        fs::create_dir_all(&path)?;
        for (name, file) in &packed.files {
            fs::write(path.join(name), file)?;
        }
        fs::write(path.join(MANIFEST), packed.manifest())?;
        fs::write(path.join(TREE), self.git(["ls-tree", commit], None)?)?;
        let raw = self.git(["cat-file", "commit", commit], None)?;
        fs::write(path.join("commit"), raw)?;
        Ok(())
    }

    /// Write the cache copy in `dir` of the canonical commit `oid` to a
    /// snapshot at `stage`. Each file is checked against what names it: the
    /// commit against `oid`, its tree against the commit, the manifest
    /// against the tree, and every chunk against the manifest.
    pub(super) fn cached(&self, dir: &Path, oid: &str, stage: &Path) -> Result<(), HistoryError> {
        let directory = dir.join(oid);
        let commit = bounded_read(&directory.join("commit"), 16 * 1024)?;
        let identity = self.git(["hash-object", "-t", "commit", "--stdin"], Some(&commit))?;
        if identity.strip_suffix(b"\n") != Some(oid.as_bytes()) {
            return Err(error("cached commit identity mismatch"));
        }
        let commit = std::str::from_utf8(&commit).map_err(error)?;
        let tree = commit
            .lines()
            .next()
            .and_then(|line| line.strip_prefix("tree "))
            .filter(|tree| valid_oid(tree))
            .ok_or_else(|| error("cached commit has no tree"))?;
        let read = |name: &str| -> Result<Vec<u8>, HistoryError> {
            let mut bytes = Vec::new();
            cached_file(&directory.join(name))?.read_to_end(&mut bytes)?;
            Ok(bytes)
        };
        let blob = |bytes: &[u8]| -> Result<String, HistoryError> {
            let blob = self.git(["hash-object", "--stdin"], Some(bytes))?;
            Ok(std::str::from_utf8(&blob).map_err(error)?.trim().to_owned())
        };
        let check_tree = |listing: &[u8]| {
            let expected = self.git(["mktree", "--missing"], Some(listing))?;
            if expected.strip_suffix(b"\n") == Some(tree.as_bytes()) {
                Ok(())
            } else {
                Err(error("cached snapshot does not match canonical commit"))
            }
        };
        if directory.join(BLOB).symlink_metadata().is_ok() {
            // A copy of history published as one gzipped SQLite database.
            let bytes = read(BLOB)?;
            check_tree(format!("100644 blob {}\t{BLOB}\n", blob(&bytes)?).as_bytes())?;
            decompress(&bytes, stage)?;
            return snapshot::validate_published(stage).map_err(error);
        }
        let listing = read(TREE)?;
        check_tree(&listing)?;
        let manifest = read(MANIFEST)?;
        if parse_entries(&listing)?.get(MANIFEST) != Some(&blob(&manifest)?) {
            return Err(error("cached manifest does not match canonical commit"));
        }
        let mut packed = Packed::parse(&manifest)?;
        let names: Vec<_> = packed.chunks().map(Chunk::file).collect();
        for name in names {
            let file = read(&name)?;
            packed.files.insert(name, file);
        }
        packed::unpack(&packed.stream()?, stage).map_err(error)
    }

    /// Store each of `files` that `blobs` lacks, and add its blob there. One
    /// git process stores them all.
    fn write_blobs(
        &self,
        files: &BTreeMap<String, Vec<u8>>,
        blobs: &mut Entries,
    ) -> Result<(), HistoryError> {
        let new: Vec<_> = files
            .iter()
            .filter(|(name, _)| !blobs.contains_key(*name))
            .collect();
        if new.is_empty() {
            return Ok(());
        }
        let directory = tempfile::tempdir_in(self.scratch.path())?;
        let mut paths = String::new();
        for (name, file) in &new {
            let path = directory.path().join(name);
            fs::write(&path, file)?;
            // Git runs in the scratch directory, whose own path may hold a
            // line feed; these names never do.
            let path = path
                .strip_prefix(self.scratch.path())
                .ok()
                .and_then(Path::to_str)
                .ok_or_else(|| error("scratch path is not UTF-8"))?;
            paths.push_str(path);
            paths.push('\n');
        }
        let output = self.git(
            ["hash-object", "-w", "--no-filters", "--stdin-paths"],
            Some(paths.as_bytes()),
        )?;
        let oids: Vec<_> = std::str::from_utf8(&output)
            .map_err(error)?
            .lines()
            .collect();
        if oids.len() != new.len() {
            return Err(error("history chunks could not be stored"));
        }
        for ((name, _), oid) in new.iter().zip(oids) {
            blobs.insert((*name).clone(), oid.to_owned());
        }
        Ok(())
    }

    /// The regular files in the tree of a commit already fetched.
    fn entries(&self, commit: &str) -> Result<Entries, HistoryError> {
        parse_entries(&self.git(["ls-tree", commit], None)?)
    }

    /// The contents of each of `oids`, blobs already fetched, in order.
    fn blobs(&self, oids: &[String]) -> Result<Vec<Vec<u8>>, HistoryError> {
        let mut wanted = oids.join("\n");
        wanted.push('\n');
        let output = self.git(["cat-file", "--batch"], Some(wanted.as_bytes()))?;
        let mut rest = output.as_slice();
        oids.iter()
            .map(|oid| {
                // `<oid> blob <size>`, the contents, and a line feed.
                let blob = (|| {
                    let end = rest.iter().position(|&byte| byte == b'\n')?;
                    let header = std::str::from_utf8(&rest[..end]).ok()?;
                    let size = header.strip_prefix(oid.as_str())?.strip_prefix(" blob ")?;
                    let (blob, after) = rest[end + 1..].split_at_checked(size.parse().ok()?)?;
                    rest = after.strip_prefix(b"\n")?;
                    Some(blob.to_vec())
                })();
                blob.ok_or_else(|| error("history object could not be read"))
            })
            .collect()
    }
}

/// The regular files `git ls-tree` lists; anything else is left out, and so
/// missing to whoever needs it.
fn parse_entries(listing: &[u8]) -> Result<Entries, HistoryError> {
    let listing = std::str::from_utf8(listing).map_err(error)?;
    Ok(listing
        .lines()
        .filter_map(|line| {
            let (object, name) = line.split_once('\t')?;
            let oid = object.strip_prefix("100644 blob ")?;
            valid_oid(oid).then(|| (name.to_owned(), oid.to_owned()))
        })
        .collect())
}

/// The parents a raw commit names.
fn parents(commit: &[u8]) -> impl Iterator<Item = &str> {
    commit
        .split(|&byte| byte == b'\n')
        .take_while(|line| !line.is_empty())
        .filter_map(|line| std::str::from_utf8(line.strip_prefix(b"parent ")?).ok())
}
