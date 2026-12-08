//! Reading the files out of a CI artifact, which forges serve as a zip
//! archive.
//!
//! Only what artifact uploads write is read: entries stored or deflated,
//! listed in the central directory at the archive's end. Encrypted
//! entries, other compression methods and zip64 archives are refused.
//! Directory entries are left out.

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
}

/// One file in an archive: its path there and its bytes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    pub name: String,
    pub bytes: Vec<u8>,
}

const END_OF_DIRECTORY: u32 = 0x0605_4b50;
const DIRECTORY_ENTRY: u32 = 0x0201_4b50;
const LOCAL_HEADER: u32 = 0x0403_4b50;

/// The files in the archive, in directory order.
pub fn entries(archive: &[u8]) -> Result<Vec<Entry>, ZipError> {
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
        if name.ends_with('/') {
            continue;
        }
        if [compressed, size, local].contains(&u32::MAX) {
            return Err(ZipError::Zip64);
        }
        if flags & 1 != 0 {
            return Err(ZipError::Encrypted);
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
            8 => {
                let mut bytes = Vec::new();
                flate2::read::DeflateDecoder::new(data)
                    .read_to_end(&mut bytes)
                    .map_err(|_| ZipError::Inflate)?;
                bytes
            }
            other => return Err(ZipError::Method(other)),
        };
        if bytes.len() != size as usize {
            return Err(ZipError::Inflate);
        }
        entries.push(Entry { name, bytes });
    }
    Ok(entries)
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

    #[test]
    fn stored_and_deflated_files_are_read_and_directories_left_out() {
        let entries = entries(&fixture()).unwrap();
        let names: Vec<&str> = entries.iter().map(|entry| entry.name.as_str()).collect();
        assert_eq!(names, ["junit/widgets.xml", "notes.txt", "coverage.xml"]);
        assert!(std::str::from_utf8(&entries[0].bytes)
            .unwrap()
            .contains(r#"name="links-snap""#));
        assert_eq!(entries[1].bytes, b"built on a runner with 4 cores\n");
    }

    #[test]
    fn what_is_not_a_whole_archive_is_refused() {
        assert_eq!(entries(b"not a zip"), Err(ZipError::NoDirectory));
        let archive = fixture();
        let cut = &archive[archive.len() / 3..];
        assert!(entries(cut).is_err());
    }
}
