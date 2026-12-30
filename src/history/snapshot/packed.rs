//! The packed stream: history as records, appended to and never rewritten.
//!
//! Each record is a tag byte and its fields. A [`TESTS`] record names tests,
//! which take the next free ids in the order given. A [`RUN`] record is one
//! whole run. Its results are one outcome byte for each test id from 0, 0
//! where the run has no result, up to the last test it has one for; then,
//! for each result, its duration as a number: 0 for none recorded, `n + 1`
//! for `n` milliseconds.
//!
//! A number is an unsigned LEB128 integer. Text and bytes are their length
//! and themselves. Text that may be missing is 0, or its length plus one and
//! itself. Identities and digests, hexadecimal in SQLite, are raw bytes.
//!
//! A record names no version: whatever lists the stream does, and a tag this
//! module does not know is refused.

use std::path::Path;

use super::dictionary::{DictionaryBuilder, TestDictionary, TestId, TestKey};
use super::frozen::{FrozenBytes, FrozenRuns, ResultRow, Run};
use super::text::FrozenText;
use super::{
    freeze_runs, invalid, load, remap_runs, write, Data, Destination, RunBuilder,
    RunMetadataBuilder, SnapshotError,
};
use crate::junit::Outcome;
use crate::report_key::ReportKey;

const TESTS: u8 = 1;
const RUN: u8 = 2;

/// The outcome of each result byte from 1; 0 is no result.
const OUTCOMES: [Outcome; 4] = [
    Outcome::Passed,
    Outcome::Failed,
    Outcome::Error,
    Outcome::Skipped,
];

/// Write the history in `stream` as a canonical snapshot at `output`. The
/// snapshot depends on what the stream holds, not on the order or the
/// batches it was appended in.
pub(in crate::history) fn unpack(stream: &[u8], output: &Path) -> Result<(), SnapshotError> {
    write(
        &canonical(decode(stream)?.data)?,
        output,
        Destination::Replace,
    )
}

/// The records that, appended to `stream`, make it hold exactly what the
/// snapshot at `candidate` does; empty when it already does. An error if no
/// append can: a run or a test of `stream` is missing from `candidate`, or
/// is there with other contents.
pub(in crate::history) fn additions(
    stream: &[u8],
    candidate: &Path,
) -> Result<Vec<u8>, SnapshotError> {
    let wanted = load(candidate)?;
    let mut held = decode(stream)?;
    let mut added = Vec::new();
    let mut missing: Vec<_> = wanted
        .tests
        .iter()
        .filter(|key| held.ids.id_for(key).is_none())
        .collect();
    missing.sort();
    if !missing.is_empty() {
        added.push(TESTS);
        put_number(&mut added, missing.len() as u64);
        for key in missing {
            put_bytes(&mut added, key.suite().as_str().as_bytes());
            put_bytes(&mut added, key.name().as_str().as_bytes());
            held.ids.insert(key.clone());
        }
    }
    let known: std::collections::HashSet<_> = held
        .data
        .runs
        .iter()
        .map(|run| run.metadata().history_id().as_str())
        .collect();
    for run in wanted.runs.iter() {
        if !known.contains(run.metadata().history_id().as_str()) {
            put_run(&mut added, run, &wanted.tests, &held.ids)?;
        }
    }
    // Read back before anything is published: what a reader will decode is
    // the candidate, or nothing is pushed.
    let whole = decode(&[stream, &added].concat())?;
    if !same(canonical(whole.data)?, canonical(wanted)?) {
        return Err(invalid(
            "the packed form does not hold exactly the history to publish",
        ));
    }
    Ok(added)
}

/// `data` with its tests numbered in key order.
fn canonical(data: Data) -> Result<Data, SnapshotError> {
    let mut keys: Vec<_> = data.tests.iter().cloned().collect();
    keys.sort();
    let mut builder = DictionaryBuilder::default();
    for key in keys {
        builder.insert(key);
    }
    let mapping = data
        .tests
        .iter()
        .map(|key| {
            builder
                .id_for(key)
                .ok_or_else(|| invalid("test missing from sorted dictionary"))
        })
        .collect::<Result<Vec<_>, _>>()?;
    let tests = builder.freeze();
    let runs = remap_runs(&data.runs, &mapping, &tests)?;
    Ok(Data {
        tests,
        runs: freeze_runs(runs.into_iter()),
    })
}

/// Whether two canonical histories hold the same tests and runs, whatever
/// order their runs are in.
fn same(a: Data, b: Data) -> bool {
    fn by_id(runs: &FrozenRuns) -> Vec<&Run> {
        let mut runs: Vec<_> = runs.iter().collect();
        runs.sort_by(|a, b| a.metadata().history_id().cmp(b.metadata().history_id()));
        runs
    }
    a.tests.iter().eq(b.tests.iter()) && by_id(&a.runs) == by_id(&b.runs)
}

/// A decoded stream, its tests numbered as the stream numbers them.
struct Decoded {
    data: Data,
    ids: DictionaryBuilder,
}

fn decode(stream: &[u8]) -> Result<Decoded, SnapshotError> {
    let mut input = Input(stream);
    let mut ids = DictionaryBuilder::default();
    let mut tests: Vec<TestId> = Vec::new();
    let mut runs = Vec::new();
    while !input.0.is_empty() {
        match input.byte()? {
            TESTS => {
                for _ in 0..input.number()? {
                    let key = TestKey::new(input.text()?, input.text()?);
                    let id = ids.insert(key);
                    if id.index() != tests.len() {
                        return Err(invalid("packed history names a test twice"));
                    }
                    tests.push(id);
                }
            }
            RUN => runs.push(take_run(&mut input, &tests)?),
            _ => return Err(invalid(
                "packed history holds a record this greenshift does not know; upgrade greenshift",
            )),
        }
    }
    Ok(Decoded {
        data: Data {
            tests: ids.snapshot(),
            runs: freeze_runs(runs.into_iter()),
        },
        ids,
    })
}

fn put_run(
    out: &mut Vec<u8>,
    run: &Run,
    tests: &TestDictionary,
    ids: &DictionaryBuilder,
) -> Result<(), SnapshotError> {
    let metadata = run.metadata();
    out.push(RUN);
    put_hex(out, metadata.history_id().as_str())?;
    put_optional(out, metadata.commit());
    put_bytes(out, metadata.source().as_str().as_bytes());
    put_bytes(out, metadata.at().as_str().as_bytes());
    put_bytes(out, metadata.started_at().as_str().as_bytes());
    put_signed(out, metadata.partial())?;
    put_optional(out, metadata.branch());
    put_optional(out, metadata.tag());
    match metadata.ci_run() {
        Some(digest) => {
            out.push(1);
            put_hex(out, digest.as_str())?;
        }
        None => out.push(0),
    }
    put_number(out, run.files().len() as u64);
    for (position, path) in run.files().iter() {
        put_signed(out, *position)?;
        put_bytes(out, path.as_bytes());
    }
    put_number(out, run.reports().as_slice().len() as u64);
    for report in run.reports().as_slice() {
        put_bytes(out, report.namespace().as_bytes());
        put_signed(out, report.version())?;
        put_hex(out, report.digest())?;
    }
    let mut results = run
        .results()
        .iter()
        .map(|result| {
            let id = tests
                .get(result.test())
                .and_then(|key| ids.id_for(key))
                .ok_or_else(|| invalid("result test missing from packed history"))?;
            Ok((id.index(), result))
        })
        .collect::<Result<Vec<_>, SnapshotError>>()?;
    results.sort_unstable_by_key(|(id, _)| *id);
    let mut outcomes = vec![0; results.last().map_or(0, |(id, _)| id + 1)];
    for (id, result) in &results {
        let code = OUTCOMES
            .iter()
            .position(|outcome| *outcome == result.outcome())
            .ok_or_else(|| invalid("outcome has no packed form"))?;
        outcomes[*id] = code as u8 + 1;
    }
    put_bytes(out, &outcomes);
    for (_, result) in results {
        match result.duration() {
            None => out.push(0),
            Some(ms) => put_number(
                out,
                u64::try_from(ms).map_err(|_| invalid("negative duration"))? + 1,
            ),
        }
    }
    Ok(())
}

fn take_run(input: &mut Input<'_>, tests: &[TestId]) -> Result<RunBuilder, SnapshotError> {
    let metadata = RunMetadataBuilder {
        history_id: input.hex(16)?,
        commit: input.optional()?,
        source: input.text()?,
        at: input.text()?,
        started_at: input.text()?,
        partial: input.signed()?,
        branch: input.optional()?,
        tag: input.optional()?,
        ci_run: match input.byte()? {
            0 => None,
            1 => Some(input.hex(32)?),
            _ => return Err(invalid("packed history holds an invalid CI run")),
        },
    };
    let mut files = Vec::new();
    for _ in 0..input.number()? {
        files.push((input.signed()?, FrozenBytes::copy_from(input.bytes()?)));
    }
    let mut reports = Vec::new();
    for _ in 0..input.number()? {
        let namespace = input.text()?;
        let version = input.signed()?;
        let digest = input.hex(32)?;
        reports.push(
            ReportKey::new(namespace.as_str(), version, digest.as_str())
                .map_err(|_| invalid("invalid report membership key"))?,
        );
    }
    let outcomes = input.bytes()?;
    let mut results = Vec::new();
    for (id, code) in outcomes.iter().enumerate() {
        let Some(code) = code.checked_sub(1) else {
            continue;
        };
        let outcome = *OUTCOMES
            .get(usize::from(code))
            .ok_or_else(|| invalid("packed history holds an unknown outcome"))?;
        let test = *tests
            .get(id)
            .ok_or_else(|| invalid("packed history has a result for an unnamed test"))?;
        let duration = match input.number()? {
            0 => None,
            more => Some(
                i64::try_from(more - 1).map_err(|_| invalid("packed duration is out of range"))?,
            ),
        };
        results.push(ResultRow::new(test, outcome, duration));
    }
    Ok(RunBuilder {
        metadata,
        files,
        results,
        reports,
    })
}

fn put_number(out: &mut Vec<u8>, mut number: u64) {
    while number >= 0x80 {
        out.push(number as u8 | 0x80);
        number >>= 7;
    }
    out.push(number as u8);
}

/// A number SQLite holds signed but history never has below 0.
fn put_signed(out: &mut Vec<u8>, number: i64) -> Result<(), SnapshotError> {
    put_number(
        out,
        u64::try_from(number).map_err(|_| invalid("negative number has no packed form"))?,
    );
    Ok(())
}

fn put_bytes(out: &mut Vec<u8>, bytes: &[u8]) {
    put_number(out, bytes.len() as u64);
    out.extend_from_slice(bytes);
}

fn put_optional(out: &mut Vec<u8>, text: Option<&FrozenText>) {
    match text {
        None => out.push(0),
        Some(text) => {
            put_number(out, text.len() as u64 + 1);
            out.extend_from_slice(text.as_str().as_bytes());
        }
    }
}

/// Lowercase hexadecimal, as raw bytes.
fn put_hex(out: &mut Vec<u8>, text: &str) -> Result<(), SnapshotError> {
    let digit = |byte: u8| match byte {
        b'0'..=b'9' => Ok(byte - b'0'),
        b'a'..=b'f' => Ok(byte - b'a' + 10),
        _ => Err(invalid("expected lowercase hexadecimal")),
    };
    for pair in text.as_bytes().chunks(2) {
        let [high, low] = pair else {
            return Err(invalid("expected an even count of hexadecimal digits"));
        };
        out.push(digit(*high)? << 4 | digit(*low)?);
    }
    Ok(())
}

/// What is left of a stream. A read past its end is an error, so a record
/// cut short never yields a run.
struct Input<'a>(&'a [u8]);

impl<'a> Input<'a> {
    fn take(&mut self, length: u64) -> Result<&'a [u8], SnapshotError> {
        let taken = usize::try_from(length)
            .ok()
            .and_then(|length| self.0.split_at_checked(length));
        let Some((taken, rest)) = taken else {
            return Err(invalid("packed history ends inside a record"));
        };
        self.0 = rest;
        Ok(taken)
    }

    fn byte(&mut self) -> Result<u8, SnapshotError> {
        Ok(self.take(1)?[0])
    }

    fn number(&mut self) -> Result<u64, SnapshotError> {
        let mut number = 0;
        for shift in (0..64).step_by(7) {
            let byte = self.byte()?;
            let bits = u64::from(byte & 0x7f);
            if bits << shift >> shift != bits {
                break;
            }
            number |= bits << shift;
            if byte & 0x80 == 0 {
                return Ok(number);
            }
        }
        Err(invalid("packed number is out of range"))
    }

    fn signed(&mut self) -> Result<i64, SnapshotError> {
        i64::try_from(self.number()?).map_err(|_| invalid("packed number is out of range"))
    }

    fn bytes(&mut self) -> Result<&'a [u8], SnapshotError> {
        let length = self.number()?;
        self.take(length)
    }

    fn text(&mut self) -> Result<FrozenText, SnapshotError> {
        frozen(self.bytes()?)
    }

    fn optional(&mut self) -> Result<Option<FrozenText>, SnapshotError> {
        match self.number()?.checked_sub(1) {
            None => Ok(None),
            Some(length) => frozen(self.take(length)?).map(Some),
        }
    }

    fn hex(&mut self, length: u64) -> Result<FrozenText, SnapshotError> {
        use std::fmt::Write;
        let mut text = String::new();
        for byte in self.take(length)? {
            let _ = write!(text, "{byte:02x}");
        }
        Ok(FrozenText::new(text))
    }
}

fn frozen(bytes: &[u8]) -> Result<FrozenText, SnapshotError> {
    std::str::from_utf8(bytes)
        .map(FrozenText::copy_from)
        .map_err(|_| invalid("expected UTF-8 text field"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::junit::TestCase;
    use crate::store::{NewRun, Store};
    use crate::tainted::Tainted;

    fn record(db: &Path, source: &str, tests: &[(&str, Outcome, Option<i64>)]) {
        let cases: Vec<_> = tests
            .iter()
            .map(|(name, outcome, ms)| {
                TestCase::new(Tainted::raw("gears"), Tainted::raw(*name), *outcome, *ms)
            })
            .collect();
        Store::open(db)
            .unwrap()
            .record_run(
                &NewRun {
                    commit: None,
                    source,
                    files: &[],
                    partial: false,
                    branch: None,
                    tag: None,
                    ci_run: None,
                    started_at: None,
                },
                &cases,
            )
            .unwrap();
    }

    fn message<T>(result: Result<T, SnapshotError>) -> String {
        match result {
            Ok(_) => panic!("unexpectedly read"),
            Err(error) => error.to_string(),
        }
    }

    #[test]
    fn test_number_round_trips_at_every_width_and_refuses_overflow() {
        for number in (0..64)
            .map(|bits| 1u64 << bits)
            .flat_map(|power| [power - 1, power])
            .chain([u64::MAX])
        {
            let mut out = Vec::new();
            put_number(&mut out, number);
            let mut input = Input(&out);
            assert_eq!(input.number().unwrap(), number);
            assert!(input.0.is_empty());
        }
        let mut over = vec![0xff; 9];
        over.push(2);
        assert!(message(Input(&over).number()).contains("out of range"));
        assert!(message(Input(&[0x80; 11]).number()).contains("out of range"));
    }

    /// The bytes themselves: a change to them needs a new format number.
    #[test]
    fn test_additions_golden_bytes_of_a_run() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("db");
        record(
            &db,
            "s",
            &[
                ("a", Outcome::Passed, None),
                ("b", Outcome::Failed, Some(0)),
                ("c", Outcome::Error, Some(127)),
                ("d", Outcome::Skipped, Some(299)),
            ],
        );
        rusqlite::Connection::open(&db)
            .unwrap()
            .execute_batch(
                "UPDATE runs SET history_id='000102030405060708090a0b0c0d0e0f',
                     ingested_at='t', started_at='u', commit_sha='c', tag='v';
                 INSERT INTO run_files VALUES (1,0,X'FF');
                 INSERT INTO tests(suite,name) VALUES ('gears','aa');",
            )
            .unwrap();
        let mut expected = vec![1, 5];
        for name in ["a", "aa", "b", "c", "d"] {
            expected.extend(b"\x05gears");
            expected.push(name.len() as u8);
            expected.extend(name.as_bytes());
        }
        expected.push(2);
        expected.extend(0..16);
        // Commit, source, recorded at, started at, whole, no branch, a tag,
        // no CI run, one file, no reports.
        expected.extend(b"\x02c\x01s\x01t\x01u\x00\x00\x02v\x00\x01\x00\x01\xff\x00");
        expected.extend([5, 1, 0, 2, 3, 4, 0, 1, 0x80, 1, 0xac, 2]);
        assert_eq!(additions(&[], &db).unwrap(), expected);
    }

    #[test]
    fn test_decode_a_stream_cut_anywhere_yields_no_part_of_a_run() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("db");
        record(&db, "first", &[("turns", Outcome::Passed, Some(3))]);
        let first = additions(&[], &db).unwrap();
        record(&db, "second", &[("holds", Outcome::Failed, Some(400))]);
        let second = additions(&first, &db).unwrap();
        let stream = [first.clone(), second].concat();
        assert_eq!(decode(&stream).unwrap().data.runs.len(), 2);
        let mut whole = 0;
        for length in 0..stream.len() {
            match decode(&stream[..length]) {
                Ok(decoded) => {
                    // A cut between records leaves whole runs.
                    whole += 1;
                    assert!(decoded.data.runs.len() < 2);
                    assert_eq!(decoded.data.runs.len(), usize::from(length >= first.len()));
                }
                Err(error) => assert!(error.to_string().contains("ends inside a record")),
            }
        }
        // Nothing, after each record of the first batch, and after the
        // second batch's names.
        assert_eq!(whole, 4);
    }

    #[test]
    fn test_decode_refuses_what_it_does_not_know() {
        for (stream, expected) in [
            (&[9][..], "upgrade greenshift"),
            (&[TESTS, 2, 0, 1, b'a', 0, 1, b'a'], "names a test twice"),
            (&[TESTS, 1, 1, 0xff, 0], "UTF-8"),
        ] {
            assert!(message(decode(stream)).contains(expected), "{stream:?}");
        }
        // A run with the outcome bytes given, of a stream naming one test.
        let run = |outcomes: &[u8]| {
            let mut stream = vec![TESTS, 1, 0, 1, b'a', RUN];
            stream.extend([0; 16]);
            stream.extend([0, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
            put_bytes(&mut stream, outcomes);
            stream.extend([0; 4]);
            stream.truncate(stream.len() - 4 + outcomes.iter().filter(|code| **code != 0).count());
            stream
        };
        assert_eq!(decode(&run(&[1])).unwrap().data.runs.len(), 1);
        assert!(message(decode(&run(&[5]))).contains("unknown outcome"));
        assert!(message(decode(&run(&[0, 1]))).contains("unnamed test"));
    }

    #[test]
    fn test_additions_refuses_a_candidate_missing_or_changing_a_held_run() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("db");
        record(&db, "first", &[("turns", Outcome::Passed, Some(3))]);
        record(&db, "second", &[("turns", Outcome::Passed, Some(4))]);
        let stream = additions(&[], &db).unwrap();
        assert_eq!(additions(&stream, &db).unwrap(), Vec::<u8>::new());
        for change in [
            "UPDATE results SET duration_ms=5 WHERE run_id=1",
            "DELETE FROM results WHERE run_id=1; DELETE FROM runs WHERE id=1",
        ] {
            let changed = dir.path().join("changed");
            std::fs::copy(&db, &changed).unwrap();
            rusqlite::Connection::open(&changed)
                .unwrap()
                .execute_batch(change)
                .unwrap();
            assert!(message(additions(&stream, &changed)).contains("exactly the history"));
        }
    }
}
