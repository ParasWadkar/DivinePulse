//! Unpacking a real zip, built here, onto a real disk.
//!
//! `unpack`'s own tests cover `safe_name`, which is where the rules live,
//! and they prove the rules without touching a file system. What they
//! cannot prove is that the rules are reached: a checker nothing calls
//! passes every test it has. So this writes archives containing the names
//! that matter and then looks at what ended up on disk — including, for the
//! traversal case, at what did *not* end up outside the folder.

use std::io::{Cursor, Write};
use std::path::Path;

use idm_engine::unpack::{self, Unpacked};
use zip::write::SimpleFileOptions;

/// A zip holding exactly the entries given, stored rather than deflated.
///
/// Stored because the entry *names* are what is being tested and inflate
/// would only slow it down — except where a test wants compression, which
/// says so.
fn zip_of(entries: &[(&str, &[u8])]) -> Vec<u8> {
    let mut out = Vec::new();
    {
        let mut writer = zip::ZipWriter::new(Cursor::new(&mut out));
        let options =
            SimpleFileOptions::default().compression_method(zip::CompressionMethod::Stored);
        for (name, body) in entries {
            writer.start_file(*name, options).unwrap();
            writer.write_all(body).unwrap();
        }
        writer.finish().unwrap();
    }
    out
}

fn written(dir: &Path, bytes: &[u8]) -> std::path::PathBuf {
    let archive = dir.join("pack.zip");
    std::fs::write(&archive, bytes).unwrap();
    archive
}

#[tokio::test]
async fn an_ordinary_archive_is_unpacked_beside_itself() {
    let dir = tempfile::tempdir().unwrap();
    let archive =
        written(dir.path(), &zip_of(&[("readme.txt", b"hello"), ("docs/guide.txt", b"more")]));

    match unpack::unpack(&archive).await {
        Unpacked::Into { folder, files, skipped } => {
            assert_eq!((files, skipped), (2, 0));
            assert_eq!(folder, dir.path().join("pack"));
            assert_eq!(std::fs::read(folder.join("readme.txt")).unwrap(), b"hello");
            assert_eq!(std::fs::read(folder.join("docs/guide.txt")).unwrap(), b"more");
        }
        other => panic!("expected it to unpack: {other:?}"),
    }

    // Never removed. Somebody may want the archive as well as its contents,
    // and deleting what was just downloaded is not this feature's to do.
    assert!(archive.is_file());
}

#[tokio::test]
async fn one_that_nobody_is_waiting_for_stops_and_clears_up_after_itself() {
    let dir = tempfile::tempdir().unwrap();
    let body = vec![5u8; 40 << 20];
    let names: Vec<String> = (0..6).map(|n| format!("part{n}.bin")).collect();
    let entries: Vec<(&str, &[u8])> = names.iter().map(|name| (&**name, &*body)).collect();
    let archive = written(dir.path(), &zip_of(&entries));

    let folder = dir.path().join("pack");
    let going = tokio::spawn(async move { unpack::unpack(&archive).await });
    let late = std::time::Instant::now() + std::time::Duration::from_secs(20);
    while !folder.join("part0.bin").exists() {
        assert!(std::time::Instant::now() < late, "it never began");
        tokio::time::sleep(std::time::Duration::from_millis(1)).await;
    }
    going.abort();
    while folder.exists() {
        assert!(std::time::Instant::now() < late, "a half unpacked folder was left");
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
}

#[tokio::test]
async fn a_name_that_climbs_writes_nothing_outside_the_folder() {
    // The one that matters. An entry called `../escaped.txt` in a program
    // that joins names onto a folder lands one level up — and `..\..\` far
    // enough up to reach the Startup folder.
    let dir = tempfile::tempdir().unwrap();
    let inside = dir.path().join("inside");
    std::fs::create_dir(&inside).unwrap();
    let archive = written(
        &inside,
        &zip_of(&[
            ("../escaped.txt", b"out"),
            (r"..\..\escaped-too.txt", b"further"),
            ("kept.txt", b"in"),
        ]),
    );

    match unpack::unpack(&archive).await {
        Unpacked::Into { folder, files, skipped } => {
            assert_eq!((files, skipped), (1, 2));
            assert!(folder.join("kept.txt").is_file());
        }
        other => panic!("expected it to unpack what it could: {other:?}"),
    }

    assert!(!dir.path().join("escaped.txt").exists(), "it escaped the folder");
    assert!(!inside.join("escaped.txt").exists(), "it escaped the folder");
    assert!(!dir.path().parent().unwrap().join("escaped-too.txt").exists());
}

#[tokio::test]
async fn an_archive_that_claims_to_be_enormous_is_not_unpacked() {
    // A zip bomb refused on what it says about itself, before a byte of it
    // is written. Deflate of a megabyte of zeroes is about a kilobyte, so
    // this is a thousand to one -- well past the cap without taking long
    // to build.
    let mut out = Vec::new();
    {
        let mut writer = zip::ZipWriter::new(Cursor::new(&mut out));
        let options =
            SimpleFileOptions::default().compression_method(zip::CompressionMethod::Deflated);
        for n in 0..8 {
            writer.start_file(format!("zeroes{n}.bin"), options).unwrap();
            writer.write_all(&vec![0u8; 4 << 20]).unwrap();
        }
        writer.finish().unwrap();
    }

    let dir = tempfile::tempdir().unwrap();
    let archive = written(dir.path(), &out);
    match unpack::unpack(&archive).await {
        Unpacked::Not { why } => assert!(why.contains("expand"), "{why}"),
        other => panic!("a bomb must be refused: {other:?}"),
    }
    assert!(!dir.path().join("pack").exists(), "nothing should have been written");
}

#[tokio::test]
async fn something_that_is_not_a_zip_is_reported_rather_than_unpacked() {
    let dir = tempfile::tempdir().unwrap();
    let archive = written(dir.path(), b"this is not a zip");
    match unpack::unpack(&archive).await {
        Unpacked::Not { why } => assert!(why.contains("could not be read"), "{why}"),
        other => panic!("expected a refusal: {other:?}"),
    }
}

#[tokio::test]
async fn unpacking_twice_does_not_overwrite_the_first_folder() {
    let dir = tempfile::tempdir().unwrap();
    let archive = written(dir.path(), &zip_of(&[("readme.txt", b"first")]));
    let Unpacked::Into { folder: first, .. } = unpack::unpack(&archive).await else {
        panic!("the first should unpack");
    };

    std::fs::write(dir.path().join("pack.zip"), zip_of(&[("readme.txt", b"second")])).unwrap();
    let Unpacked::Into { folder: again, .. } = unpack::unpack(&archive).await else {
        panic!("the second should unpack");
    };

    assert_ne!(first, again);
    assert_eq!(std::fs::read(first.join("readme.txt")).unwrap(), b"first");
    assert_eq!(std::fs::read(again.join("readme.txt")).unwrap(), b"second");
}

/// Reads with a program that can, which a test is not.
async fn unpack_by_reader(archive: &Path) -> Unpacked {
    unpack::READER.get_or_init(|| env!("CARGO_BIN_EXE_stub-archive-reader").into());
    unpack::unpack(archive).await
}

/// Windows' own archiver, making a .7z of what is in `from`.
fn seven_zip(from: &Path, archive: &Path, more: &[&str]) {
    let tar = Path::new(&std::env::var_os("SystemRoot").unwrap()).join("System32/tar.exe");
    let made = std::process::Command::new(tar)
        .args(["-a", "-c", "-f"])
        .arg(archive)
        .args(more)
        .arg("-C")
        .arg(from)
        .arg(".")
        .status()
        .unwrap();
    assert!(made.success());
}

#[tokio::test]
async fn a_7z_is_unpacked() {
    let dir = tempfile::tempdir().unwrap();
    let from = dir.path().join("from");
    std::fs::create_dir_all(from.join("sub")).unwrap();
    std::fs::write(from.join("sub/notes.txt"), b"hello").unwrap();
    let noise: Vec<u8> =
        (0..300_000u32).map(|n| (n.wrapping_mul(2_654_435_761) >> 13) as u8).collect();
    std::fs::write(from.join("big.bin"), noise.clone()).unwrap();
    let archive = dir.path().join("pack.7z");
    seven_zip(&from, &archive, &[]);

    match unpack_by_reader(&archive).await {
        Unpacked::Into { folder, files, skipped } => {
            assert_eq!((files, skipped), (2, 0));
            let named = folder.join("sub/notes.txt");
            assert_eq!(std::fs::read(named).unwrap(), b"hello");
            assert_eq!(std::fs::read(folder.join("big.bin")).unwrap(), noise);
        }
        other => panic!("expected it to unpack: {other:?}"),
    }
}

/// A .rar of the current kind, with its files stored as they are. Nothing
/// free writes these, so this is the format written out by hand.
fn rar_of(entries: &[(&str, &[u8])]) -> Vec<u8> {
    let whole: Vec<Piece> =
        entries.iter().map(|(name, body)| (*name, *body, 0..body.len())).collect();
    rar_part(None, true, &whole)
}

/// A file, and which of its bytes are in this part.
type Piece<'a> = (&'a str, &'a [u8], std::ops::Range<usize>);

/// One .rar, or one part of one.
fn rar_part(number_of_it: Option<u64>, last: bool, pieces: &[Piece]) -> Vec<u8> {
    fn crc32(bytes: &[u8]) -> u32 {
        !bytes.iter().fold(!0u32, |crc, byte| {
            (0..8).fold(crc ^ u32::from(*byte), |crc, _| {
                if crc & 1 == 1 { (crc >> 1) ^ 0xEDB8_8320 } else { crc >> 1 }
            })
        })
    }
    fn number(out: &mut Vec<u8>, mut value: u64) {
        while value > 127 {
            out.push(value as u8 | 128);
            value >>= 7;
        }
        out.push(value as u8);
    }
    fn block(out: &mut Vec<u8>, fields: &[u8]) {
        let mut sized = Vec::new();
        number(&mut sized, fields.len() as u64);
        sized.extend_from_slice(fields);
        out.extend_from_slice(&crc32(&sized).to_le_bytes());
        out.extend_from_slice(&sized);
    }

    let mut out = b"Rar!\x1a\x07\x01\x00".to_vec();
    match number_of_it {
        None => block(&mut out, &[1, 0, 0]),
        Some(0) => block(&mut out, &[1, 0, 1]),
        Some(n) => block(&mut out, &[1, 0, 3, n as u8]),
    }
    for (name, body, range) in pieces {
        let begun = u8::from(range.start > 0) * 8;
        let goes_on = u8::from(range.end < body.len()) * 16;
        let mut fields = vec![2, 2 | begun | goes_on];
        number(&mut fields, range.len() as u64);
        fields.push(4);
        number(&mut fields, body.len() as u64);
        fields.push(0x20);
        // Of what is here, except at the end, where it is of all of it.
        let summed = if goes_on > 0 { &body[range.clone()] } else { *body };
        fields.extend_from_slice(&crc32(summed).to_le_bytes());
        fields.extend_from_slice(&[0, 0]);
        number(&mut fields, name.len() as u64);
        fields.extend_from_slice(name.as_bytes());
        block(&mut out, &fields);
        out.extend_from_slice(&body[range.clone()]);
    }
    block(&mut out, &[5, 0, u8::from(!last)]);
    out
}

#[tokio::test]
async fn a_rar_is_unpacked_and_what_climbs_out_of_it_is_not() {
    let dir = tempfile::tempdir().unwrap();
    let inner = dir.path().join("inner");
    std::fs::create_dir(&inner).unwrap();
    let archive = inner.join("pack.rar");
    let entries: [(&str, &[u8]); 5] = [
        ("docs/guide.txt", b"more"),
        ("r\u{e9}sum\u{e9} \u{65e5}\u{672c}.txt", b"named"),
        ("../../climbed.txt", b"out"),
        ("nul.txt", b"device"),
        ("readme.txt", b"hello"),
    ];
    std::fs::write(&archive, rar_of(&entries)).unwrap();

    let outcome = unpack_by_reader(&archive).await;
    let note = outcome.note().unwrap();
    assert!(note.contains("2 of 5"), "{note}");
    match outcome {
        Unpacked::Into { folder, files, skipped } => {
            assert_eq!((files, skipped), (3, 2));
            let named = folder.join("r\u{e9}sum\u{e9} \u{65e5}\u{672c}.txt");
            assert_eq!(std::fs::read(named).unwrap(), b"named");
            assert_eq!(std::fs::read(folder.join("readme.txt")).unwrap(), b"hello");
            assert_eq!(std::fs::read(folder.join("docs/guide.txt")).unwrap(), b"more");
        }
        other => panic!("expected it to unpack: {other:?}"),
    }
    assert!(!dir.path().join("climbed.txt").exists());
}

/// Puts the parts there one at a time, the first of them last, and expects
/// nothing until that one.
async fn once_they_are_all_here(dir: &Path, parts: &[(&str, Vec<u8>)]) -> std::path::PathBuf {
    let mut last = None;
    for (name, body) in parts.iter().rev() {
        let path = dir.join(name);
        std::fs::write(&path, body).unwrap();
        assert!(unpack::can_be_unpacked(&path));
        if let Some(before) = last.replace(unpack_by_reader(&path).await) {
            assert_eq!(before, Unpacked::OneOfSeveral, "before {name}");
        }
    }
    match last.unwrap() {
        Unpacked::Into { folder, skipped: 0, .. } => folder,
        other => panic!("expected it to unpack: {other:?}"),
    }
}

#[tokio::test]
async fn an_archive_in_several_parts_is_unpacked_when_the_last_one_comes() {
    let dir = tempfile::tempdir().unwrap();
    let long: Vec<u8> = (0..5000u32).map(|n| (n % 251) as u8).collect();
    let parts = |names: [&'static str; 3]| {
        let bodies = [
            rar_part(Some(0), false, &[("a.txt", b"first", 0..5), ("long.bin", &long, 0..2000)]),
            rar_part(Some(1), false, &[("long.bin", &long, 2000..4000)]),
            rar_part(Some(2), true, &[("long.bin", &long, 4000..5000), ("z.txt", b"end", 0..3)]),
        ];
        names.into_iter().zip(bodies).collect::<Vec<_>>()
    };
    let new = parts(["Pack.part1.rar", "Pack.part2.rar", "Pack.part3.rar"]);
    let old = parts(["old.rar", "old.r00", "old.r01"]);
    for (parts, called) in [(&new, "Pack"), (&old, "old")] {
        let folder = once_they_are_all_here(dir.path(), parts).await;
        assert_eq!(folder, dir.path().join(called));
        assert_eq!(std::fs::read(folder.join("long.bin")).unwrap(), long);
        assert_eq!(std::fs::read(folder.join("z.txt")).unwrap(), b"end");
    }

    // Finishing in order, where nothing but the end of the file says there is
    // more to come, and the last two in the same moment.
    let inner = dir.path().join("inner");
    std::fs::create_dir(&inner).unwrap();
    let put = |at: usize| {
        let path = inner.join(old[at].0);
        std::fs::write(&path, &old[at].1).unwrap();
        path
    };
    assert_eq!(unpack_by_reader(&put(0)).await, Unpacked::OneOfSeveral);
    let (second, third) = (put(1), put(2));
    let (one, other) = tokio::join!(unpack_by_reader(&second), unpack_by_reader(&third));
    let unpacked = |it: &Unpacked| matches!(it, Unpacked::Into { files: 3, .. });
    assert!(unpacked(&one) != unpacked(&other), "{one:?} {other:?}");
    assert!(!inner.join("old (2)").exists());
}

#[tokio::test]
async fn an_archive_that_was_cut_up_is_joined_again() {
    let dir = tempfile::tempdir().unwrap();
    let noise: Vec<u8> =
        (0..30_000u32).map(|n| (n.wrapping_mul(2_654_435_761) >> 13) as u8).collect();
    let from = dir.path().join("from");
    std::fs::create_dir(&from).unwrap();
    std::fs::write(from.join("big.bin"), &noise).unwrap();
    seven_zip(&from, &dir.path().join("whole.7z"), &[]);
    let seven = std::fs::read(dir.path().join("whole.7z")).unwrap();
    let zip = zip_of(&[("big.bin", &noise)]);

    for (whole, names) in [
        (seven, ["pack.7z.001", "pack.7z.002", "pack.7z.003"]),
        (zip, ["other.zip.001", "other.zip.002", "other.zip.003"]),
    ] {
        let each = whole.len() / 3 + 1;
        let parts: Vec<(&str, Vec<u8>)> =
            names.into_iter().zip(whole.chunks(each).map(<[u8]>::to_vec)).collect();
        // Without the last, which nothing in them says is missing.
        let inner = tempfile::tempdir().unwrap();
        for (name, body) in &parts[..2] {
            let path = inner.path().join(name);
            std::fs::write(&path, body).unwrap();
            assert_eq!(unpack_by_reader(&path).await, Unpacked::OneOfSeveral, "{name}");
        }
        let folder = once_they_are_all_here(dir.path(), &parts).await;
        assert_eq!(folder, dir.path().join(names[0].split('.').next().unwrap()));
        assert_eq!(std::fs::read(folder.join("big.bin")).unwrap(), noise);
    }
}

#[tokio::test]
async fn what_cannot_be_unpacked_says_why_and_leaves_nothing_behind() {
    let dir = tempfile::tempdir().unwrap();
    for (name, body, reason) in [
        ("broken.7z", b"not an archive at all".to_vec(), "could not be read"),
        (
            "film.part1.rar",
            rar_part(Some(0), false, &[("a", b"a", 0..1)]),
            "One part of an archive",
        ),
    ] {
        let archive = dir.path().join(name);
        std::fs::write(&archive, body).unwrap();
        let note = unpack_by_reader(&archive).await.note().unwrap();
        assert!(note.contains(reason), "{name}: {note}");
        assert!(!archive.with_extension("").exists(), "{name} left a folder");
    }
}

#[tokio::test]
async fn a_file_that_arrives_damaged_is_left_out_and_the_rest_is_kept() {
    let dir = tempfile::tempdir().unwrap();
    let from = dir.path().join("from");
    std::fs::create_dir(&from).unwrap();
    std::fs::write(from.join("bad.txt"), b"spoiled").unwrap();
    std::fs::write(from.join("good.txt"), b"fine").unwrap();
    let archive = dir.path().join("pack.7z");
    // Stored as it is, so that one letter can be changed and nothing else.
    seven_zip(&from, &archive, &["--options", "compression=store"]);
    let mut bytes = std::fs::read(&archive).unwrap();
    let at = bytes.windows(7).position(|part| part == b"spoiled").unwrap();
    bytes[at] = b'S';
    std::fs::write(&archive, bytes).unwrap();
    match unpack_by_reader(&archive).await {
        Unpacked::Into { folder, files, skipped } => {
            assert_eq!((files, skipped), (1, 1));
            assert!(!folder.join("bad.txt").exists());
            assert_eq!(std::fs::read(folder.join("good.txt")).unwrap(), b"fine");
        }
        other => panic!("expected the rest of it: {other:?}"),
    }
}
