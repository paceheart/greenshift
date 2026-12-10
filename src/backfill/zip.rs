//! Reading the files out of a CI artifact, which forges serve as a zip
//! archive.
//!
//! The `zip` crate parses the archive and inflates its files; this module
//! decides which files are read and how much of them. Only stored and
//! deflated files the caller wants are read: one that is encrypted, uses
//! another compression method or needs zip64's sizes is refused, and a
//! file it does not want is passed over unread. Directory entries are left
//! out. Three caps hold however the archive describes itself: it may list
//! at most [`MAX_ENTRIES`] entries, each file read may hold at most
//! [`MAX_ENTRY`] bytes, and the files read at most [`MAX_WANTED`] between
//! them. Each file is inflated no further than one byte past the size it
//! records, which those caps bound, so one that inflates past what it
//! claims stops there. And the data of the files read may take no more
//! bytes between them than the archive holds, so no share of it is decoded
//! over and over.
//!
//! An archive refused here is unreadable, and a run left with no verdicts
//! by an unreadable file is noted by backfill for good under its readers'
//! version: a change that reads an archive refused before, here (a raised
//! cap or a new format) or in the `zip` crate pinned in `Cargo.toml`,
//! raises [`crate::backfill::READER`].

use std::io::{Cursor, Read};

use ::zip::{CompressionMethod, ZipArchive};

/// Why an archive could not be read.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ZipError {
    #[error("not a zip archive: no end of central directory")]
    NoDirectory,
    #[error("zip archive is truncated or malformed")]
    Malformed,
    #[error("zip entry needs zip64's sizes or offsets, which are not supported")]
    Zip64,
    #[error("zip entry is encrypted")]
    Encrypted,
    #[error("zip entry uses compression method {0}; only stored and deflated are supported")]
    Method(u16),
    #[error("zip entry does not inflate to its recorded size and CRC-32")]
    Inflate,
    #[error("the zip archive's wanted files hold more than {0} bytes")]
    TooLarge(u64),
    #[error("the zip archive lists more than {0} entries")]
    TooMany(usize),
}

/// The most bytes the files [`entries`] is asked for may hold between them.
pub const MAX_WANTED: u64 = 256 << 20;

/// The most bytes any one file [`entries`] is asked for may hold: a test
/// report past this is a bomb, not results, and it leaves room for others
/// within [`MAX_WANTED`].
pub const MAX_ENTRY: u64 = 64 << 20;

/// The most entries, wanted or not, an archive [`entries`] reads may list:
/// as many as a directory without zip64 can count, far more than an
/// artifact of test output needs.
pub const MAX_ENTRIES: usize = 65_535;

/// One file in an archive: its path there and its bytes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    pub name: String,
    pub bytes: Vec<u8>,
}

/// The signature opening the end of central directory record.
const END_OF_DIRECTORY: u32 = 0x0605_4b50;

/// The caps an archive is read within.
#[derive(Debug, Clone, Copy)]
struct Caps {
    /// The most bytes the wanted files may hold between them.
    wanted: u64,
    /// The most bytes any one wanted file may hold.
    entry: u64,
    /// The most entries the archive may list.
    entries: usize,
}

/// The files in the archive whose names `wanted` accepts, in directory
/// order. Only those are inflated, each no further than its recorded size,
/// so an artifact's other files (a build's output, say) cost nothing and no
/// entry inflates past what it claims to hold. Those files may hold at
/// most [`MAX_WANTED`] bytes between them and [`MAX_ENTRY`] each, and the
/// archive may list at most [`MAX_ENTRIES`] entries.
pub fn entries(archive: &[u8], wanted: impl Fn(&str) -> bool) -> Result<Vec<Entry>, ZipError> {
    entries_within(archive, wanted, MAX_WANTED)
}

/// [`entries`], with the wanted files holding at most `most` bytes.
fn entries_within(
    archive: &[u8],
    wanted: impl Fn(&str) -> bool,
    most: u64,
) -> Result<Vec<Entry>, ZipError> {
    entries_capped(
        archive,
        wanted,
        Caps {
            wanted: most,
            entry: MAX_ENTRY,
            entries: MAX_ENTRIES,
        },
    )
}

/// [`entries`], within `caps`.
fn entries_capped(
    archive: &[u8],
    wanted: impl Fn(&str) -> bool,
    caps: Caps,
) -> Result<Vec<Entry>, ZipError> {
    let mut zip = ZipArchive::new(Cursor::new(archive)).map_err(|_| {
        if has_end_signature(archive) {
            ZipError::Malformed
        } else {
            ZipError::NoDirectory
        }
    })?;
    if zip.len() > caps.entries {
        return Err(ZipError::TooMany(caps.entries));
    }
    // The crate keeps one file of each name: the others would go unseen.
    if zip.has_duplicate_names() {
        return Err(ZipError::Malformed);
    }
    let mut entries = Vec::new();
    let mut held = 0u64;
    let mut stored = 0u64;
    for index in 0..zip.len() {
        let file = zip.by_index_data(index).map_err(|_| ZipError::Malformed)?;
        let name = String::from_utf8_lossy(file.name_raw()).into_owned();
        if name.ends_with('/') || !wanted(&name) {
            continue;
        }
        let (size, compressed) = (file.size(), file.compressed_size());
        let zip32 = u64::from(u32::MAX);
        if size >= zip32 || compressed >= zip32 || file.header_start() >= zip32 {
            return Err(ZipError::Zip64);
        }
        if file.encrypted() {
            return Err(ZipError::Encrypted);
        }
        held += size;
        if held > caps.wanted {
            return Err(ZipError::TooLarge(caps.wanted));
        }
        if size > caps.entry {
            return Err(ZipError::TooLarge(caps.entry));
        }
        // Files of their own hold no more data between them than the
        // archive does; ones sharing data would have it decoded again.
        stored += compressed;
        if stored > archive.len() as u64 {
            return Err(ZipError::Malformed);
        }
        if !matches!(
            file.compression(),
            CompressionMethod::Stored | CompressionMethod::Deflated
        ) {
            return Err(ZipError::Method(method(
                archive,
                file.central_header_start(),
            )?));
        }
        // However the file lies about its size, reading stops at the caps.
        let most = size.min(caps.entry).min(caps.wanted - (held - size));
        let reading = zip.by_index(index).map_err(|_| ZipError::Malformed)?;
        let bytes = inflate(reading, most)?;
        if bytes.len() as u64 != size {
            return Err(ZipError::Inflate);
        }
        entries.push(Entry { name, bytes });
    }
    Ok(entries)
}

/// What `inflating` gives, read no further than one byte past `size`:
/// enough to tell that an entry inflates to more than it records.
fn inflate(inflating: impl Read, size: u64) -> Result<Vec<u8>, ZipError> {
    let mut bytes = Vec::new();
    inflating
        .take(size + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| ZipError::Inflate)?;
    Ok(bytes)
}

/// Whether the archive's tail, where the end of central directory record
/// and its comment of up to 65535 bytes would be, holds its signature.
fn has_end_signature(archive: &[u8]) -> bool {
    let earliest = archive.len().saturating_sub(22 + usize::from(u16::MAX));
    archive[earliest..]
        .windows(4)
        .any(|window| window == END_OF_DIRECTORY.to_le_bytes())
}

/// The compression method the central directory entry at `at` records,
/// which the crate names only for the methods it was built to read.
fn method(archive: &[u8], at: u64) -> Result<u16, ZipError> {
    let at = usize::try_from(at).map_err(|_| ZipError::Malformed)?;
    archive
        .get(at + 10..at + 12)
        .map(|field| u16::from_le_bytes([field[0], field[1]]))
        .ok_or(ZipError::Malformed)
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;

    const DIRECTORY_ENTRY: u32 = 0x0201_4b50;
    const LOCAL_HEADER: u32 = 0x0403_4b50;

    fn u32_at(bytes: &[u8], at: usize) -> Option<u32> {
        Some(u32::from_le_bytes(bytes.get(at..at + 4)?.try_into().ok()?))
    }

    /// The CRC-32 a file stored as `data` by `method` records: that of
    /// what it inflates to, or none for data that does not inflate.
    fn crc(method: u16, data: &[u8]) -> u32 {
        let mut plain = Vec::new();
        let read = match method {
            8 => flate2::read::DeflateDecoder::new(data).read_to_end(&mut plain),
            _ => Read::read_to_end(&mut &data[..], &mut plain),
        };
        let mut crc = flate2::Crc::new();
        if read.is_ok() {
            crc.update(&plain);
        }
        crc.sum()
    }

    fn fixture() -> Vec<u8> {
        std::fs::read(
            std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("fixtures/backfill/github/repos/acme/widgets/actions/artifacts/3031/zip"),
        )
        .unwrap()
    }

    /// An archive of `(name, method, data, recorded size)` entries, the
    /// data as it is stored in the archive.
    pub(in crate::backfill) fn archive(files: &[(&str, u16, &[u8], u32)]) -> Vec<u8> {
        let mut archive = Vec::new();
        let mut directory = Vec::new();
        for &(name, method, data, size) in files {
            let local = u32::try_from(archive.len()).unwrap();
            let name_len = u16::try_from(name.len()).unwrap();
            let compressed = u32::try_from(data.len()).unwrap();
            archive.extend_from_slice(&LOCAL_HEADER.to_le_bytes());
            archive.extend_from_slice(&[0; 22]);
            archive.extend_from_slice(&name_len.to_le_bytes());
            archive.extend_from_slice(&0u16.to_le_bytes());
            archive.extend_from_slice(name.as_bytes());
            archive.extend_from_slice(data);
            directory.extend_from_slice(&DIRECTORY_ENTRY.to_le_bytes());
            directory.extend_from_slice(&[0; 4]); // versions
            directory.extend_from_slice(&0u16.to_le_bytes()); // flags
            directory.extend_from_slice(&method.to_le_bytes());
            directory.extend_from_slice(&[0; 4]); // time, date
            directory.extend_from_slice(&crc(method, data).to_le_bytes());
            directory.extend_from_slice(&compressed.to_le_bytes());
            directory.extend_from_slice(&size.to_le_bytes());
            directory.extend_from_slice(&name_len.to_le_bytes());
            directory.extend_from_slice(&[0; 12]); // extra, comment, disk, attributes
            directory.extend_from_slice(&local.to_le_bytes());
            directory.extend_from_slice(name.as_bytes());
        }
        let offset = u32::try_from(archive.len()).unwrap();
        let count = u16::try_from(files.len()).unwrap();
        let directory_len = u32::try_from(directory.len()).unwrap();
        archive.extend_from_slice(&directory);
        archive.extend_from_slice(&END_OF_DIRECTORY.to_le_bytes());
        archive.extend_from_slice(&[0; 4]);
        archive.extend_from_slice(&count.to_le_bytes());
        archive.extend_from_slice(&count.to_le_bytes());
        archive.extend_from_slice(&directory_len.to_le_bytes());
        archive.extend_from_slice(&offset.to_le_bytes());
        archive.extend_from_slice(&0u16.to_le_bytes());
        archive
    }

    fn deflated(bytes: &[u8]) -> Vec<u8> {
        use std::io::Write;
        let mut encoder =
            flate2::write::DeflateEncoder::new(Vec::new(), flate2::Compression::best());
        encoder.write_all(bytes).unwrap();
        encoder.finish().unwrap()
    }

    #[test]
    fn test_entries_a_file_not_wanted_is_never_inflated() {
        // The build output is not deflate at all: inflating it would fail.
        let junit = b"<testsuites/>";
        let archive = archive(&[
            ("build/app.bin", 8, b"\xff\xff not deflate", 64),
            ("junit/a.xml", 0, junit, 13),
        ]);
        assert_eq!(entries(&archive, |_| true), Err(ZipError::Inflate));
        let read = entries(&archive, |name| name.ends_with(".xml")).unwrap();
        assert_eq!(
            read,
            [Entry {
                name: "junit/a.xml".to_owned(),
                bytes: junit.to_vec()
            }]
        );
    }

    #[test]
    fn test_inflate_reads_no_further_than_one_byte_past_the_recorded_size() {
        // An endless stream: read to its end, this would never return.
        assert_eq!(inflate(std::io::repeat(7), 16).unwrap(), [7; 17]);
    }

    #[test]
    fn test_entries_a_file_inflating_past_its_recorded_size_is_refused() {
        let bomb = deflated(&vec![0; 1 << 20]);
        let lying = archive(&[("junit/a.xml", 8, &bomb, 16)]);
        assert_eq!(entries(&lying, |_| true), Err(ZipError::Inflate));
        let honest = archive(&[("junit/a.xml", 8, &bomb, 1 << 20)]);
        assert_eq!(entries(&honest, |_| true).unwrap()[0].bytes.len(), 1 << 20);
    }

    #[test]
    fn test_entries_wanted_files_holding_more_than_the_most_are_refused() {
        let megabyte = deflated(&vec![0; 1 << 20]);
        let two = archive(&[
            ("junit/a.xml", 8, &megabyte, 1 << 20),
            ("junit/b.xml", 8, &megabyte, 1 << 20),
        ]);
        assert_eq!(
            entries_within(&two, |_| true, 3 << 19),
            Err(ZipError::TooLarge(3 << 19))
        );
        assert_eq!(entries_within(&two, |_| true, 2 << 20).unwrap().len(), 2);
        // Files not wanted count for nothing.
        let one = entries_within(&two, |name| name.ends_with("a.xml"), 3 << 19).unwrap();
        assert_eq!(one.len(), 1);
        // One file recording more than MAX_WANTED is refused unread.
        let huge = u32::try_from(MAX_WANTED + 1).unwrap();
        let claimed = archive(&[("junit/a.xml", 8, &megabyte, huge)]);
        assert_eq!(
            entries(&claimed, |_| true),
            Err(ZipError::TooLarge(MAX_WANTED))
        );
    }

    #[test]
    fn test_entries_wanted_files_sharing_one_stream_past_the_archive_are_refused() {
        // A stream inflating to nothing, recorded as 4096 bytes of data:
        // four files naming it claim more data than the archive holds.
        let mut stream = deflated(b"");
        stream.resize(4096, 0);
        let mut shared = archive(&[("junit/a.xml", 8, &stream, 0)]);
        // Repeat its directory entry, each copy naming the one stream.
        let end = shared.len() - 22;
        let at = usize::try_from(u32_at(&shared, end + 16).unwrap()).unwrap();
        let entry = shared[at..end].to_vec();
        let mut tail = shared.split_off(end);
        for _ in 0..3 {
            shared.extend_from_slice(&entry);
        }
        tail[8..12].copy_from_slice(&[4, 0, 4, 0]);
        let directory_len = u32::try_from(4 * entry.len()).unwrap();
        tail[12..16].copy_from_slice(&directory_len.to_le_bytes());
        shared.extend_from_slice(&tail);
        assert_eq!(entries(&shared, |_| true), Err(ZipError::Malformed));
        // One file naming it is read.
        let one = archive(&[("junit/a.xml", 8, &stream, 0)]);
        assert_eq!(entries(&one, |_| true).unwrap()[0].bytes, b"");
    }

    #[test]
    fn stored_and_deflated_files_are_read_and_directories_left_out() {
        let entries = entries(&fixture(), |_| true).unwrap();
        let names: Vec<&str> = entries.iter().map(|entry| entry.name.as_str()).collect();
        assert_eq!(names, ["junit/widgets.xml", "notes.txt", "coverage.xml"]);
        assert!(std::str::from_utf8(&entries[0].bytes)
            .unwrap()
            .contains(r#"name="links-snap""#));
        assert_eq!(entries[1].bytes, b"built on a runner with 4 cores\n");
    }

    #[test]
    fn what_is_not_a_whole_archive_is_refused() {
        assert_eq!(entries(b"not a zip", |_| true), Err(ZipError::NoDirectory));
        let archive = fixture();
        let cut = &archive[archive.len() / 3..];
        assert!(entries(cut, |_| true).is_err());
    }

    /// Caps of `wanted` bytes in all, `entry` bytes a file and `entries`
    /// entries listed.
    fn caps(wanted: u64, entry: u64, entries: usize) -> Caps {
        Caps {
            wanted,
            entry,
            entries,
        }
    }

    #[test]
    fn test_entries_a_wanted_file_holding_more_than_the_entry_cap_is_refused() {
        let megabyte = deflated(&vec![0; 1 << 20]);
        let one = archive(&[("junit/a.xml", 8, &megabyte, 1 << 20)]);
        assert_eq!(
            entries_capped(&one, |_| true, caps(4 << 20, 1 << 19, 8)),
            Err(ZipError::TooLarge(1 << 19))
        );
        assert_eq!(
            entries_capped(&one, |_| true, caps(4 << 20, 1 << 20, 8)).unwrap()[0]
                .bytes
                .len(),
            1 << 20
        );
        // A file not wanted is not held to it.
        assert_eq!(
            entries_capped(&one, |_| false, caps(4 << 20, 1 << 19, 8)),
            Ok(Vec::new())
        );
    }

    #[test]
    fn test_entries_wanted_files_each_within_the_entry_cap_past_the_total_cap_are_refused() {
        let kilobyte = deflated(&[0; 1 << 10]);
        let files: Vec<(String, u16, &[u8], u32)> = (0..8)
            .map(|n| (format!("junit/{n}.xml"), 8, &kilobyte[..], 1 << 10))
            .collect();
        let files: Vec<(&str, u16, &[u8], u32)> = files
            .iter()
            .map(|&(ref name, method, data, size)| (name.as_str(), method, data, size))
            .collect();
        let eight = archive(&files);
        assert_eq!(
            entries_capped(&eight, |_| true, caps(7 << 10, 1 << 10, 8)),
            Err(ZipError::TooLarge(7 << 10))
        );
        assert_eq!(
            entries_capped(&eight, |_| true, caps(8 << 10, 1 << 10, 8))
                .unwrap()
                .len(),
            8
        );
    }

    #[test]
    fn test_entries_an_archive_listing_more_than_the_entry_count_cap_is_refused() {
        let junit = b"<testsuites/>";
        let four = archive(&[
            ("junit/a.xml", 0, junit, 13),
            ("junit/b.xml", 0, junit, 13),
            ("build/app.bin", 0, b"binary", 6),
            ("notes.txt", 0, b"notes", 5),
        ]);
        let xml = |name: &str| name.ends_with(".xml");
        // Entries not wanted count too: listing them costs memory.
        assert_eq!(
            entries_capped(&four, xml, caps(1 << 20, 1 << 20, 3)),
            Err(ZipError::TooMany(3))
        );
        assert_eq!(
            entries_capped(&four, xml, caps(1 << 20, 1 << 20, 4))
                .unwrap()
                .len(),
            2
        );
    }

    #[test]
    fn test_entries_a_file_recording_a_small_size_but_inflating_large_stops_at_it() {
        // Eight megabytes recorded as one kilobyte, under every cap: read
        // by the record, it is refused one byte past that.
        let bomb = deflated(&vec![0; 8 << 20]);
        let lying = archive(&[("junit/a.xml", 8, &bomb, 1 << 10)]);
        assert_eq!(
            entries_capped(&lying, |_| true, caps(1 << 20, 1 << 20, 8)),
            Err(ZipError::Inflate)
        );
        // Recorded at its true size, the caps refuse it unread.
        let honest = archive(&[("junit/a.xml", 8, &bomb, 8 << 20)]);
        assert_eq!(
            entries_capped(&honest, |_| true, caps(16 << 20, 1 << 20, 8)),
            Err(ZipError::TooLarge(1 << 20))
        );
    }

    #[test]
    fn test_entries_a_wanted_file_whose_crc_does_not_match_its_data_is_refused() {
        let junit = b"<testsuites/>";
        for method in [0, 8] {
            let data = if method == 8 {
                deflated(junit)
            } else {
                junit.to_vec()
            };
            let honest = archive(&[("junit/a.xml", method, &data, 13)]);
            assert_eq!(entries(&honest, |_| true).unwrap()[0].bytes, junit);
            // The directory entry's CRC-32, 16 bytes into it, one bit off.
            let mut corrupt = honest;
            let end = corrupt.len() - 22;
            let at = usize::try_from(u32_at(&corrupt, end + 16).unwrap()).unwrap();
            corrupt[at + 16] ^= 1;
            assert_eq!(entries(&corrupt, |_| true), Err(ZipError::Inflate));
            // A file not wanted is not read, so its CRC is never checked.
            assert_eq!(entries(&corrupt, |_| false), Ok(Vec::new()));
        }
    }

    #[test]
    fn test_zip_error_says_what_was_refused() {
        // A zip64 archive is read; only a wanted file needing its sizes or
        // offsets is refused.
        let zip64 = ZipError::Zip64.to_string();
        assert!(zip64.starts_with("zip entry needs zip64"), "{zip64}");
        // A wrong CRC-32 is refused as Inflate too.
        let inflate = ZipError::Inflate.to_string();
        assert!(inflate.contains("CRC-32"), "{inflate}");
    }

    #[test]
    fn test_entries_wanted_files_of_their_own_names_sharing_one_stream_are_refused() {
        // As files of one name sharing a stream are, but with names of
        // their own, so the crate lists all four.
        let mut stream = deflated(b"");
        stream.resize(4096, 0);
        let mut shared = archive(&[("junit/a.xml", 8, &stream, 0)]);
        let end = shared.len() - 22;
        let at = usize::try_from(u32_at(&shared, end + 16).unwrap()).unwrap();
        let entry = shared[at..end].to_vec();
        let mut tail = shared.split_off(end);
        for letter in *b"bcd" {
            let mut renamed = entry.clone();
            renamed[46 + "junit/".len()] = letter;
            shared.extend_from_slice(&renamed);
        }
        tail[8..12].copy_from_slice(&[4, 0, 4, 0]);
        let directory_len = u32::try_from(4 * entry.len()).unwrap();
        tail[12..16].copy_from_slice(&directory_len.to_le_bytes());
        shared.extend_from_slice(&tail);
        assert_eq!(entries(&shared, |_| true), Err(ZipError::Malformed));
        // Wanting only one of them, it is read.
        let one = entries(&shared, |name| name.ends_with("b.xml")).unwrap();
        assert_eq!(one.len(), 1);
    }
}
