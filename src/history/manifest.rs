//! The published form of history, whatever stores it: a manifest that lists
//! compressed chunks, whose contents, joined in order, are the packed stream
//! (see `snapshot::packed`).

use std::collections::{BTreeMap, BTreeSet};
use std::io::{Read, Write};
use std::num::NonZeroUsize;

use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use super::HistoryError;

/// The manifest's file name.
pub(super) const MANIFEST: &str = "manifest.json";

/// The published format this release writes, and the only one it reads. A
/// change to the manifest's meaning or to the packed stream takes the next
/// number; a field older readers may ignore does not.
const FORMAT: u64 = 1;

/// How many recent chunks merged equally often are merged into one. It
/// bounds both how many recent chunks there are and how often a run is
/// written again: each by the logarithm, in this base, of the publishes
/// since a chunk was last sealed.
const MERGED_TOGETHER: usize = 8;

/// One chunk, as the manifest lists it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Chunk {
    /// The SHA-256 of the chunk's file, which names it.
    sha256: String,
    /// How many bytes of the packed stream it holds.
    bytes: usize,
    /// How many times it was merged with chunks before it while recent.
    merges: u32,
}

impl Chunk {
    pub(super) fn file(&self) -> String {
        format!("chunk-{}.gz", self.sha256)
    }

    fn parse(value: &Value) -> Option<Self> {
        let sha256 = value["sha256"].as_str()?;
        let hex = sha256.len() == 64
            && sha256
                .bytes()
                .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte));
        Some(Self {
            sha256: hex.then(|| sha256.to_owned())?,
            bytes: usize::try_from(value["bytes"].as_u64()?).ok()?,
            merges: match &value["merges"] {
                Value::Null => 0,
                merges => u32::try_from(merges.as_u64()?).ok()?,
            },
        })
    }
}

/// A history's chunks in order, archived ones first, and their files.
///
/// Archived chunks are sealed: none ever changes, moves or goes. Each recent
/// chunk holds whole records; an archived one may begin or end inside one,
/// but the last archived chunk ends where a record does.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(super) struct Packed {
    /// Where the store keeps the archived chunks: a commit, for git. None
    /// when there are none, or when they are not stored yet.
    pub(super) archive: Option<String>,
    pub(super) archived: Vec<Chunk>,
    pub(super) recent: Vec<Chunk>,
    /// The chunks' compressed files, by name.
    pub(super) files: BTreeMap<String, Vec<u8>>,
}

impl Packed {
    /// The history `manifest` lists, its files not yet read.
    pub(super) fn parse(manifest: &[u8]) -> Result<Self, HistoryError> {
        let manifest: Value = serde_json::from_slice(manifest)
            .map_err(|_| HistoryError::Invalid("history manifest is not JSON"))?;
        match manifest["format"].as_u64() {
            Some(FORMAT) => (),
            Some(format) => return Err(HistoryError::Format { format }),
            None => return Err(HistoryError::Invalid("history manifest names no format")),
        }
        let chunks = |tier: &str| -> Option<Vec<Chunk>> {
            manifest[tier]
                .as_array()?
                .iter()
                .map(Chunk::parse)
                .collect()
        };
        let archive = match &manifest["archive"] {
            Value::Null => Some(None),
            archive => archive.as_str().map(|archive| Some(archive.to_owned())),
        };
        let (Some(archive), Some(archived), Some(recent)) =
            (archive, chunks("archived"), chunks("recent"))
        else {
            return Err(HistoryError::Invalid("history manifest is malformed"));
        };
        if archive.is_some() == archived.is_empty() {
            return Err(HistoryError::Invalid(
                "history manifest must name an archive exactly when it lists archived chunks",
            ));
        }
        Ok(Self {
            archive,
            archived,
            recent,
            files: BTreeMap::new(),
        })
    }

    pub(super) fn manifest(&self) -> Vec<u8> {
        let archived: Vec<_> = self
            .archived
            .iter()
            .map(|chunk| json!({"sha256": chunk.sha256, "bytes": chunk.bytes}))
            .collect();
        let recent: Vec<_> = self
            .recent
            .iter()
            .map(|chunk| {
                json!({"sha256": chunk.sha256, "bytes": chunk.bytes, "merges": chunk.merges})
            })
            .collect();
        let mut text = json!({
            "format": FORMAT,
            "archive": self.archive,
            "archived": archived,
            "recent": recent,
        })
        .to_string();
        text.push('\n');
        text.into_bytes()
    }

    pub(super) fn chunks(&self) -> impl Iterator<Item = &Chunk> {
        self.archived.iter().chain(&self.recent)
    }

    /// Whether this may be `before` with records added, as far as the two
    /// manifests tell: every chunk sealed then still is, in its place, and
    /// the chunks hold no fewer bytes in all. How many chunks there are does
    /// not tell, since recent ones merge.
    pub(super) fn continues(&self, before: &Self) -> bool {
        let bytes =
            |packed: &Self| -> u128 { packed.chunks().map(|chunk| chunk.bytes as u128).sum() };
        self.archived.starts_with(&before.archived) && bytes(self) >= bytes(before)
    }

    /// The packed stream, all of it: a chunk that is not there, or is not
    /// what the manifest lists, is an error.
    pub(super) fn stream(&self) -> Result<Vec<u8>, HistoryError> {
        let count = self.archived.len() + self.recent.len();
        let mut stream = Vec::new();
        for (index, chunk) in self.chunks().enumerate() {
            let number = index + 1;
            let Some(file) = self.files.get(&chunk.file()) else {
                return Err(HistoryError::Incomplete(format!(
                    "chunk {number} of {count} is missing"
                )));
            };
            if digest(file) != chunk.sha256 || !inflate(file, chunk.bytes, &mut stream) {
                return Err(HistoryError::Incomplete(format!(
                    "chunk {number} of {count} does not match its manifest"
                )));
            }
        }
        Ok(stream)
    }

    /// Append `records`, whole ones, to this history, whose packed stream is
    /// `stream`. No chunk made here holds more than `limit` bytes of it.
    ///
    /// The recent chunks are sealed, as one, once they and `records` would
    /// not fit in one chunk; `records` too large for one are cut to size and
    /// sealed at once. Sealing drops [`Self::archive`], for the caller to
    /// store the archived chunks and name where.
    pub(super) fn append(
        &mut self,
        stream: &[u8],
        records: &[u8],
        limit: NonZeroUsize,
    ) -> Result<(), HistoryError> {
        if records.is_empty() {
            return Ok(());
        }
        let limit = limit.get();
        let sealed = self.archived.iter().map(|chunk| chunk.bytes).sum();
        let tail = stream
            .get(sealed..)
            .ok_or(HistoryError::Invalid("history stream is short"))?;
        if tail.len() + records.len() > limit {
            self.recent.clear();
            let large = if records.len() > limit { records } else { &[] };
            for piece in tail.chunks(limit).chain(large.chunks(limit)) {
                let chunk = self.pack(piece, 0)?;
                self.archived.push(chunk);
                self.archive = None;
            }
            if large.is_empty() {
                let chunk = self.pack(records, 0)?;
                self.recent.push(chunk);
            }
        } else {
            let tail = [tail, records].concat();
            let mut length = records.len();
            let mut merges = 0;
            while let Some(first) = self.recent.len().checked_sub(MERGED_TOGETHER - 1) {
                if self.recent[first..]
                    .iter()
                    .any(|chunk| chunk.merges != merges)
                {
                    break;
                }
                length += self
                    .recent
                    .drain(first..)
                    .map(|chunk| chunk.bytes)
                    .sum::<usize>();
                merges += 1;
            }
            let chunk = self.pack(&tail[tail.len() - length..], merges)?;
            self.recent.push(chunk);
        }
        let listed: BTreeSet<_> = self.chunks().map(Chunk::file).collect();
        self.files.retain(|name, _| listed.contains(name));
        Ok(())
    }

    fn pack(&mut self, bytes: &[u8], merges: u32) -> Result<Chunk, HistoryError> {
        let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::best());
        encoder.write_all(bytes)?;
        let file = encoder.finish()?;
        let chunk = Chunk {
            sha256: digest(&file),
            bytes: bytes.len(),
            merges,
        };
        self.files.insert(chunk.file(), file);
        Ok(chunk)
    }
}

/// Append what `file` decompresses to, and say whether that is `bytes` bytes.
/// It stops one byte past them, so a file that holds more than the manifest
/// claims costs no more memory than the claim.
fn inflate(file: &[u8], bytes: usize, stream: &mut Vec<u8>) -> bool {
    let start = stream.len();
    let most = (bytes as u64).saturating_add(1);
    flate2::read::GzDecoder::new(file)
        .take(most)
        .read_to_end(stream)
        .is_ok()
        && stream.len() - start == bytes
}

fn digest(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Append each of `batches`, of the lengths given, and return the history
    /// and its stream after each.
    fn grown(lengths: &[usize], limit: usize) -> Vec<(Packed, Vec<u8>)> {
        let mut packed = Packed::default();
        let mut stream = Vec::new();
        let mut next = 0u32;
        lengths
            .iter()
            .map(|length| {
                let records: Vec<u8> = std::iter::repeat_with(|| {
                    next = next.wrapping_mul(1_103_515_245).wrapping_add(12_345);
                    (next >> 16) as u8
                })
                .take(*length)
                .collect();
                packed
                    .append(&stream, &records, NonZeroUsize::new(limit).unwrap())
                    .unwrap();
                stream.extend(records);
                (packed.clone(), stream.clone())
            })
            .collect()
    }

    fn sizes(chunks: &[Chunk]) -> Vec<usize> {
        chunks.iter().map(|chunk| chunk.bytes).collect()
    }

    #[test]
    fn test_append_seals_what_fits_one_chunk_and_cuts_what_does_not() {
        let steps = grown(&[40, 60, 1, 250, 100, 0], 100);
        let shapes: Vec<_> = steps
            .iter()
            .map(|(packed, _)| (sizes(&packed.archived), sizes(&packed.recent)))
            .collect();
        assert_eq!(
            shapes,
            [
                (vec![], vec![40]),
                // Exactly full is not over.
                (vec![], vec![40, 60]),
                (vec![100], vec![1]),
                (vec![100, 1, 100, 100, 50], vec![]),
                (vec![100, 1, 100, 100, 50], vec![100]),
                (vec![100, 1, 100, 100, 50], vec![100]),
            ]
        );
        for (packed, stream) in &steps {
            assert_eq!(&packed.stream().unwrap(), stream);
            assert_eq!(packed.files.len(), packed.chunks().count());
        }
    }

    #[test]
    fn test_append_merges_eight_recent_chunks_at_a_time() {
        let steps = grown(&[1; 64], 1_000);
        assert_eq!(sizes(&steps[6].0.recent), [1; 7]);
        assert_eq!(sizes(&steps[7].0.recent), [8]);
        assert_eq!(sizes(&steps[8].0.recent), [8, 1]);
        assert_eq!(
            sizes(&steps[62].0.recent),
            [vec![8; 7], vec![1; 7]].concat()
        );
        assert_eq!(sizes(&steps[63].0.recent), [64]);
        for (packed, stream) in &steps {
            assert_eq!(&packed.stream().unwrap(), stream);
        }
    }

    #[test]
    fn test_continues_holds_for_every_append_and_no_loss() {
        let steps = grown(&[40, 60, 1, 250, 100, 0, 1, 1, 1, 1, 1, 1, 1, 1], 100);
        for (index, (later, _)) in steps.iter().enumerate() {
            for (before, _) in &steps[..=index] {
                assert!(later.continues(before));
            }
        }
        let whole = &steps.last().unwrap().0;
        let lossy = |lose: fn(&mut Packed)| {
            let mut packed = whole.clone();
            lose(&mut packed);
            packed
        };
        for packed in [
            lossy(|packed| drop(packed.recent.pop())),
            lossy(|packed| packed.recent.clear()),
            lossy(|packed| drop(packed.archived.pop())),
            // As many bytes, but not what was sealed.
            lossy(|packed| packed.archived.swap(0, 1)),
        ] {
            assert!(!packed.continues(whole));
        }
    }

    #[test]
    fn test_append_after_the_limit_shrank_cuts_the_recent_chunks_too() {
        let (mut packed, stream) = grown(&[90], 100).pop().unwrap();
        packed
            .append(&stream, &[1; 10], NonZeroUsize::new(40).unwrap())
            .unwrap();
        assert_eq!(sizes(&packed.archived), [40, 40, 10]);
        assert_eq!(sizes(&packed.recent), [10]);
    }

    #[test]
    fn test_stream_refuses_a_chunk_of_the_same_length_holding_something_else() {
        let (mut packed, _) = grown(&[5], 100).pop().unwrap();
        let (other, _) = grown(&[3, 5], 6).pop().unwrap();
        let name = packed.recent[0].file();
        let substitute = other.files[&other.recent[0].file()].clone();
        assert_eq!(other.recent[0].bytes, packed.recent[0].bytes);
        packed.files.insert(name, substitute);
        assert!(matches!(
            packed.stream(),
            Err(HistoryError::Incomplete(why)) if why == "chunk 1 of 1 does not match its manifest"
        ));
    }

    #[test]
    fn test_stream_stops_one_byte_past_what_the_manifest_claims() {
        let mut packed = Packed::default();
        let zeros = vec![0; 1 << 20];
        let mut chunk = packed.pack(&zeros, 0).unwrap();
        let file = packed.files[&chunk.file()].clone();
        assert!(file.len() < 2_000, "a small file that holds much more");
        for (claimed, intact, held) in [
            (10, false, 11),
            (zeros.len() - 1, false, zeros.len()),
            (zeros.len(), true, zeros.len()),
            (zeros.len() + 1, false, zeros.len()),
            (usize::MAX, false, zeros.len()),
        ] {
            let mut stream = b"before".to_vec();
            assert_eq!(inflate(&file, claimed, &mut stream), intact, "{claimed}");
            assert_eq!(stream.len(), b"before".len() + held, "{claimed}");
        }
        // The end of the file is still read, and its checksum checked.
        let mut damaged = file.clone();
        let checksum = damaged.len() - 8;
        damaged[checksum] ^= 1;
        assert!(!inflate(&damaged, zeros.len(), &mut Vec::new()));

        chunk.bytes = 10;
        packed.recent = vec![chunk];
        assert!(matches!(
            packed.stream(),
            Err(HistoryError::Incomplete(why)) if why == "chunk 1 of 1 does not match its manifest"
        ));
    }

    #[test]
    fn test_manifest_round_trips_and_refuses_what_it_cannot_mean() {
        let (mut packed, _) = grown(&[250, 5, 5], 100).pop().unwrap();
        assert_eq!(packed.archive, None);
        packed.archive = Some("somewhere".to_owned());
        let text = packed.manifest();
        let read = Packed::parse(&text).unwrap();
        packed.files.clear();
        assert_eq!(read, packed);
        assert!(matches!(
            read.stream(),
            Err(HistoryError::Incomplete(why)) if why == "chunk 1 of 5 is missing"
        ));
        let good: Value = serde_json::from_slice(&text).unwrap();
        let changed = |field: &str, value: Value| {
            let mut manifest = good.clone();
            manifest[field] = value;
            Packed::parse(manifest.to_string().as_bytes())
        };
        assert!(changed("later-field", json!(1)).is_ok());
        assert!(matches!(
            changed("format", json!(2)),
            Err(HistoryError::Format { format: 2 })
        ));
        for (field, value) in [
            ("format", json!("1")),
            ("archive", Value::Null),
            ("archive", json!(7)),
            ("archived", json!([])),
            ("recent", Value::Null),
            ("recent", json!([{"sha256": "../escape", "bytes": 1}])),
            ("recent", json!([{"sha256": "0".repeat(64), "bytes": -1}])),
        ] {
            assert!(
                matches!(changed(field, value.clone()), Err(HistoryError::Invalid(_))),
                "{field}: {value}"
            );
        }
    }
}
