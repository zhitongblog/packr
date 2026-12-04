//! End-to-end tests for the Ziplark engine: every create format round-trips,
//! encryption works, the zip-slip guard holds, and RAR extraction works.

use ziplark_core::*;
use std::fs;
use std::path::{Path, PathBuf};

/// Build a small source tree and return its directory.
fn make_src(root: &Path) -> PathBuf {
    let src = root.join("src");
    fs::create_dir_all(src.join("sub")).unwrap();
    fs::write(src.join("a.txt"), b"hello ziplark").unwrap();
    fs::write(src.join("sub/b.txt"), b"second file, somewhat compressible content ".repeat(20))
        .unwrap();
    src
}

fn tmp(name: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("ziplark-it-{}-{name}", std::process::id()));
    let _ = fs::remove_dir_all(&d);
    fs::create_dir_all(&d).unwrap();
    d
}

fn dirs_equal(a: &Path, b: &Path) -> bool {
    fn collect(base: &Path, dir: &Path, out: &mut Vec<(String, Vec<u8>)>) {
        for e in fs::read_dir(dir).unwrap() {
            let e = e.unwrap();
            let p = e.path();
            if p.is_dir() {
                collect(base, &p, out);
            } else {
                let rel = p.strip_prefix(base).unwrap().to_string_lossy().to_string();
                out.push((rel, fs::read(&p).unwrap()));
            }
        }
    }
    let (mut va, mut vb) = (Vec::new(), Vec::new());
    collect(a, a, &mut va);
    collect(b, b, &mut vb);
    va.sort();
    vb.sort();
    va == vb
}

fn roundtrip(format: Format, ext: &str) {
    let root = tmp(ext);
    let src = make_src(&root);
    let archive = root.join(format!("out.{ext}"));

    let report = create(&archive, &[src.clone()], &CreateOptions::new(format), None).unwrap();
    assert!(report.entries_added >= 2, "{ext}: entries");
    assert!(archive.exists(), "{ext}: archive written");

    let info = list(&archive, &ListOptions::default()).unwrap();
    assert_eq!(info.format, format, "{ext}: detected format");

    let t = test(&archive, &ListOptions::default(), None).unwrap();
    assert!(t.ok, "{ext}: integrity test failed: {:?}", t.bad_entries);

    let ex = root.join("ex");
    extract(&archive, &ExtractOptions::new(&ex), None).unwrap();
    assert!(dirs_equal(&src, &ex.join("src")), "{ext}: roundtrip mismatch");
}

#[test]
fn roundtrip_zip() {
    roundtrip(Format::Zip, "zip");
}
#[test]
fn roundtrip_7z() {
    roundtrip(Format::SevenZ, "7z");
}
#[test]
fn roundtrip_tar() {
    roundtrip(Format::Tar, "tar");
}
#[test]
fn roundtrip_tar_gz() {
    roundtrip(Format::TarGz, "tar.gz");
}
#[test]
fn roundtrip_tar_bz2() {
    roundtrip(Format::TarBz2, "tar.bz2");
}
#[test]
fn roundtrip_tar_xz() {
    roundtrip(Format::TarXz, "tar.xz");
}
#[test]
fn roundtrip_tar_zst() {
    roundtrip(Format::TarZst, "tar.zst");
}

#[test]
fn zip_aes_roundtrip_and_wrong_password() {
    let root = tmp("aes");
    let src = make_src(&root);
    let archive = root.join("sec.zip");
    let mut opts = CreateOptions::new(Format::Zip);
    opts.password = Some("hunter2".into());
    create(&archive, &[src.clone()], &opts, None).unwrap();

    // No password (or empty string) -> PasswordRequired, without creating dest.
    let no_dest = root.join("no");
    for pw in [None, Some(String::new())] {
        let mut xopts = ExtractOptions::new(&no_dest);
        xopts.password = pw;
        assert!(matches!(extract(&archive, &xopts, None), Err(Error::PasswordRequired)));
        assert!(!no_dest.exists());
    }
    assert!(matches!(test(&archive, &ListOptions::default(), None), Err(Error::PasswordRequired)));

    // Wrong password -> BadPassword, and retrying into the same dest succeeds.
    let dest = root.join("good");
    let mut bad = ExtractOptions::new(&dest);
    bad.password = Some("nope".into());
    assert!(matches!(extract(&archive, &bad, None), Err(Error::BadPassword)));

    // Correct password -> success.
    let mut good = ExtractOptions::new(&dest);
    good.password = Some("hunter2".into());
    extract(&archive, &good, None).unwrap();
    assert!(dirs_equal(&src, &dest.join("src")));
}

#[test]
fn sevenz_encrypted_roundtrip() {
    let root = tmp("7zaes");
    let src = make_src(&root);
    let archive = root.join("sec.7z");
    let mut opts = CreateOptions::new(Format::SevenZ);
    opts.password = Some("s3cret".into());
    create(&archive, &[src.clone()], &opts, None).unwrap();

    // Ziplark encrypts 7z headers too: listing requires the password.
    assert!(matches!(list(&archive, &ListOptions::default()), Err(Error::PasswordRequired)));
    assert!(matches!(
        list(&archive, &ListOptions { password: Some("nope".into()), encoding: None }),
        Err(Error::BadPassword)
    ));
    let info = list(&archive, &ListOptions { password: Some("s3cret".into()), encoding: None }).unwrap();
    assert!(info.encrypted);

    // Missing or empty password -> PasswordRequired without touching dest.
    let no_dest = root.join("no");
    for pw in [None, Some(String::new())] {
        let mut xopts = ExtractOptions::new(&no_dest);
        xopts.password = pw;
        assert!(matches!(extract(&archive, &xopts, None), Err(Error::PasswordRequired)));
        assert!(!no_dest.exists());
    }
    assert!(matches!(test(&archive, &ListOptions::default(), None), Err(Error::PasswordRequired)));
    assert!(matches!(grep(&archive, "hello", &GrepOptions::default(), None), Err(Error::PasswordRequired)));

    // Wrong password -> BadPassword, leaving no 0-byte files so retry succeeds.
    let dest = root.join("good");
    let mut bad = ExtractOptions::new(&dest);
    bad.password = Some("nope".into());
    let err = extract(&archive, &bad, None);
    assert!(matches!(err, Err(Error::BadPassword)), "got {err:?}");
    assert!(matches!(
        test(&archive, &ListOptions { password: Some("nope".into()), encoding: None }, None),
        Err(Error::BadPassword)
    ));

    let mut good = ExtractOptions::new(&dest);
    good.password = Some("s3cret".into());
    extract(&archive, &good, None).unwrap();
    assert!(dirs_equal(&src, &dest.join("src")));
}

#[test]
fn single_stream_gz_roundtrip() {
    let root = tmp("gz");
    let file = root.join("data.txt");
    fs::write(&file, b"single stream payload ".repeat(100)).unwrap();
    let archive = root.join("data.txt.gz");
    create(&archive, &[file.clone()], &CreateOptions::new(Format::Gz), None).unwrap();

    let ex = root.join("ex");
    extract(&archive, &ExtractOptions::new(&ex), None).unwrap();
    assert_eq!(fs::read(&file).unwrap(), fs::read(ex.join("data.txt")).unwrap());
}

#[test]
fn rejects_zip_slip() {
    // A hand-built zip whose entry name escapes the destination must be refused.
    let root = tmp("slip");
    let archive = root.join("evil.zip");
    {
        use std::io::Write;
        let f = fs::File::create(&archive).unwrap();
        let mut zw = zip::ZipWriter::new(f);
        zw.start_file::<_, ()>(
            "../../escape.txt",
            zip::write::SimpleFileOptions::default(),
        )
        .unwrap();
        zw.write_all(b"pwned").unwrap();
        zw.finish().unwrap();
    }
    let err = extract(&archive, &ExtractOptions::new(root.join("ex")), None);
    assert!(matches!(err, Err(Error::PathTraversal(_))), "got {err:?}");
}

#[test]
fn rar_list_and_extract() {
    let rar = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/sample.rar");
    let info = list(&rar, &ListOptions::default()).unwrap();
    assert_eq!(info.format, Format::Rar);
    assert!(!info.entries.is_empty());

    let root = tmp("rar");
    let report = extract(&rar, &ExtractOptions::new(&root), None).unwrap();
    assert!(report.files_written >= 1);
}

#[test]
fn rar_create_is_unsupported() {
    let root = tmp("rarcreate");
    let src = make_src(&root);
    let err = create(root.join("x.rar"), &[src], &CreateOptions::new(Format::Rar), None);
    assert!(matches!(err, Err(Error::CreateUnsupported(_))));
}

#[test]
fn roundtrip_tar_lz4() {
    roundtrip(Format::TarLz4, "tar.lz4");
}

#[test]
fn single_stream_lz4_roundtrip() {
    let root = tmp("lz4");
    let file = root.join("data.txt");
    fs::write(&file, b"lz4 single stream payload ".repeat(100)).unwrap();
    let archive = root.join("data.txt.lz4");
    create(&archive, &[file.clone()], &CreateOptions::new(Format::Lz4), None).unwrap();
    let info = list(&archive, &ListOptions::default()).unwrap();
    assert_eq!(info.format, Format::Lz4);
    let ex = root.join("ex");
    extract(&archive, &ExtractOptions::new(&ex), None).unwrap();
    assert_eq!(fs::read(&file).unwrap(), fs::read(ex.join("data.txt")).unwrap());
}


fn iso_extract_check(fixture: &str) {
    let iso = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures").join(fixture);
    let info = list(&iso, &ListOptions::default()).unwrap();
    assert_eq!(info.format, Format::Iso, "{fixture}: detected format");
    assert!(info.entries.iter().any(|e| !e.is_dir), "{fixture}: should list files");

    let root = tmp(&format!("iso-{fixture}"));
    let report = extract(&iso, &ExtractOptions::new(&root), None).unwrap();
    assert!(report.files_written >= 2, "{fixture}: files {}", report.files_written);

    // Match on content, not path (ISO 9660 may upper-case names without Joliet).
    fn find_payload(dir: &Path, needle: &[u8]) -> bool {
        fs::read_dir(dir).unwrap().any(|e| {
            let p = e.unwrap().path();
            if p.is_dir() {
                find_payload(&p, needle)
            } else {
                fs::read(&p).map(|b| b.windows(needle.len()).any(|w| w == needle)).unwrap_or(false)
            }
        })
    }
    assert!(find_payload(&root, b"hello from inside an iso"), "{fixture}: payload missing");
}

#[test]
fn iso_joliet_list_and_extract() {
    iso_extract_check("sample.iso");
}

#[test]
fn iso_plain_list_and_extract() {
    iso_extract_check("plain.iso");
}

#[test]
fn iso_create_is_unsupported() {
    let root = tmp("isocreate");
    let src = make_src(&root);
    let r = create(&root.join("x.iso"), &[src], &CreateOptions::new(Format::Iso), None);
    assert!(matches!(r, Err(Error::CreateUnsupported(_))));
}

/// A caller can stop a running operation by answering `false` from the progress
/// callback, and the engine reports that as cancellation rather than success.
#[test]
fn extraction_stops_when_the_caller_asks_it_to() {
    let root = tmp("cancel");
    let src = make_src(&root);
    let archive = root.join("out.zip");
    create(&archive, &[src], &CreateOptions::new(Format::Zip), None).unwrap();

    let mut seen = 0;
    let mut stop_after_first = |_: Progress| {
        seen += 1;
        false
    };
    let dest = root.join("ex");
    let r = extract(&archive, &ExtractOptions::new(&dest), Some(&mut stop_after_first));

    assert!(matches!(r, Err(Error::Cancelled)), "got {r:?}");
    assert_eq!(seen, 1, "the engine kept going after being told to stop");
}

/// Progress has to arrive *during* a large entry, not only when it finishes —
/// otherwise a long extraction shows nothing and cannot be interrupted.
#[test]
fn progress_arrives_part_way_through_a_large_entry() {
    let root = tmp("midfile");
    let src = root.join("big.bin");
    // Comfortably more than the engine's copy chunk, and compressible so the
    // archive stays small.
    fs::write(&src, vec![b'z'; 4 * 1024 * 1024]).unwrap();
    let archive = root.join("big.zip");
    create(&archive, &[src], &CreateOptions::new(Format::Zip), None).unwrap();

    let mut ticks = Vec::new();
    let mut record = |p: Progress| {
        ticks.push(p.bytes_done);
        true
    };
    extract(
        &archive,
        &ExtractOptions::new(root.join("ex")),
        Some(&mut record),
    )
    .unwrap();

    assert!(ticks.len() > 1, "only {} progress report(s)", ticks.len());
    assert!(
        ticks.iter().any(|&b| b > 0 && b < 4 * 1024 * 1024),
        "no report landed mid-entry: {ticks:?}"
    );
}
