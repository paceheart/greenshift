//! Reading the files out of a CI artifact, which forges serve as a zip
//! archive.
//!
//! Only what artifact uploads write is read: entries stored or deflated,
//! listed in the central directory at the archive's end. Zip64 archives
//! are refused, and so is a file the caller wants that is encrypted, uses
//! another compression method or is zip64; a file it does not want is
//! passed over unread. Directory entries are left out. The files wanted
//! may hold at most [`MAX_WANTED`] bytes between them, by the sizes the
//! archive records, so a small archive cannot ask for more memory than
//! that, however its entries inflate or share their data; and their data
//! may take no more bytes between them than the archive holds, so no
//! share of it is decoded over and over.

use std::io::Read;

/// Why an archive could not be read.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ZipError {
    #[error("not a zip archive: no end of central directory")]
    NoDirectory,
    #[error("zip archive is truncated or malformed")]
    Malformed,
    #[error("zip64 archives are not supported")]
    Zip64,
    #[error("zip entry is encrypted")]
    Encrypted,
    #[error("zip entry uses compression method {0}; only stored and deflated are supported")]
    Method(u16),
    #[error("zip entry does not inflate to its recorded size")]
    Inflate,
    #[error("the zip archive's wanted files hold more than {0} bytes")]
    TooLarge(u64),
}

/// The most bytes the files [`entries`] is asked for may hold between them.
pub const MAX_WANTED: u64 = 256 << 20;

/// One file in an archive: its path there and its bytes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    pub name: String,
    pub bytes: Vec<u8>,
}

const END_OF_DIRECTORY: u32 = 0x0605_4b50;
const DIRECTORY_ENTRY: u32 = 0x0201_4b50;
const LOCAL_HEADER: u32 = 0x0403_4b50;

/// The files in the archive whose names `wanted` accepts, in directory
/// order. Only those are inflated, each no further than its recorded size,
/// so an artifact's other files (a build's output, say) cost nothing and no
/// entry inflates past what it claims to hold. Those files may hold at
/// most [`MAX_WANTED`] bytes between them.
pub fn entries(archive: &[u8], wanted: impl Fn(&str) -> bool) -> Result<Vec<Entry>, ZipError> {
    entries_within(archive, wanted, MAX_WANTED)
}

/// [`entries`], with the wanted files holding at most `most` bytes.
fn entries_within(
    archive: &[u8],
    wanted: impl Fn(&str) -> bool,
    most: u64,
) -> Result<Vec<Entry>, ZipError> {
    // The end record is 22 bytes and may be followed by a comment of up
    // to 65535 bytes; search back from the end for its signature.
    let earliest = archive.len().saturating_sub(22 + usize::from(u16::MAX));
    let end = (earliest..=archive.len().saturating_sub(22))
        .rev()
        .find(|&at| u32_at(archive, at) == Some(END_OF_DIRECTORY))
        .ok_or(ZipError::NoDirectory)?;
    let count = u16_at(archive, end + 10).ok_or(ZipError::Malformed)?;
    let offset = u32_at(archive, end + 16).ok_or(ZipError::Malformed)?;
    if count == u16::MAX || offset == u32::MAX {
        return Err(ZipError::Zip64);
    }
    let mut at = offset as usize;
    let mut entries = Vec::new();
    let mut held = 0u64;
    let mut stored = 0u64;
    for _ in 0..count {
        if u32_at(archive, at) != Some(DIRECTORY_ENTRY) {
            return Err(ZipError::Malformed);
        }
        let field = |offset: usize| u16_at(archive, at + offset).ok_or(ZipError::Malformed);
        let wide = |offset: usize| u32_at(archive, at + offset).ok_or(ZipError::Malformed);
        let flags = field(8)?;
        let method = field(10)?;
        let compressed = wide(20)?;
        let size = wide(24)?;
        let name_len = usize::from(field(28)?);
        let extra_len = usize::from(field(30)?);
        let comment_len = usize::from(field(32)?);
        let local = wide(42)?;
        let name = archive
            .get(at + 46..at + 46 + name_len)
            .ok_or(ZipError::Malformed)?;
        let name = String::from_utf8_lossy(name).into_owned();
        at += 46 + name_len + extra_len + comment_len;
        if name.ends_with('/') || !wanted(&name) {
            continue;
        }
        if [compressed, size, local].contains(&u32::MAX) {
            return Err(ZipError::Zip64);
        }
        if flags & 1 != 0 {
            return Err(ZipError::Encrypted);
        }
        held += u64::from(size);
        if held > most {
            return Err(ZipError::TooLarge(most));
        }
        // Files of their own hold no more data between them than the
        // archive does; ones sharing data would have it decoded again.
        stored += u64::from(compressed);
        if stored > archive.len() as u64 {
            return Err(ZipError::Malformed);
        }
        let local = local as usize;
        if u32_at(archive, local) != Some(LOCAL_HEADER) {
            return Err(ZipError::Malformed);
        }
        let local_name = usize::from(u16_at(archive, local + 26).ok_or(ZipError::Malformed)?);
        let local_extra = usize::from(u16_at(archive, local + 28).ok_or(ZipError::Malformed)?);
        let start = local + 30 + local_name + local_extra;
        let data = archive
            .get(start..start + compressed as usize)
            .ok_or(ZipError::Malformed)?;
        let bytes = match method {
            0 => data.to_vec(),
            8 => inflate(flate2::read::DeflateDecoder::new(data), size)?,
            other => return Err(ZipError::Method(other)),
        };
        if bytes.len() != size as usize {
            return Err(ZipError::Inflate);
        }
        entries.push(Entry { name, bytes });
    }
    Ok(entries)
}

/// What `inflating` gives, read no further than one byte past `size`:
/// enough to tell that an entry inflates to more than it records.
fn inflate(inflating: impl Read, size: u32) -> Result<Vec<u8>, ZipError> {
    let mut bytes = Vec::new();
    inflating
        .take(u64::from(size) + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| ZipError::Inflate)?;
    Ok(bytes)
}

fn u16_at(bytes: &[u8], at: usize) -> Option<u16> {
    Some(u16::from_le_bytes(bytes.get(at..at + 2)?.try_into().ok()?))
}

fn u32_at(bytes: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_le_bytes(bytes.get(at..at + 4)?.try_into().ok()?))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture() -> Vec<u8> {
        std::fs::read(
            std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("fixtures/backfill/github/repos/acme/widgets/actions/artifacts/3031/zip"),
        )
        .unwrap()
    }

    /// An archive of `(name, method, data, recorded size)` entries, the
    /// data as it is stored in the archive.
    fn archive(files: &[(&str, u16, &[u8], u32)]) -> Vec<u8> {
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
            directory.extend_from_slice(&[0; 8]); // time, date, crc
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
}
