use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use daisy_daemon::commands::{self, CommandError};
use daisy_daemon::games::InstallEntry;
use daisy_daemon::manifest::{
    encode_container, state, Chunk, DownloadInstallState, File, Manifest, ManifestFile, Slice, INSTALL_MANIFEST,
    INSTALL_STATE,
};
use daisy_daemon::verify::{format_report, verify_install, Issue, Progress, VerifyError, VerifyOptions, VerifyReport};
use prost::Message;

const SLICE: u32 = 16;

fn sha1(data: &[u8]) -> Vec<u8> {
    sha1_smol::Sha1::from(data).digest().bytes().to_vec()
}

/// Deterministic, slice-distinguishable content.
fn content(seed: u8, len: usize) -> Vec<u8> {
    (0..len).map(|i| seed.wrapping_mul(31).wrapping_add(i as u8).wrapping_mul(7)).collect()
}

/// A manifest `File` for `data`, sliced the fixed way (no sliceList), like UNO.
fn fixed_entry(name: &str, data: &[u8]) -> File {
    File {
        name: name.into(),
        size: data.len() as u64,
        slices: data.chunks(SLICE as usize).map(sha1).collect(),
        ..Default::default()
    }
}

/// A manifest `File` with an explicit sliceList and offsets (content-defined slicing) cut at `cuts`.
fn cdc_entry(name: &str, data: &[u8], cuts: &[usize]) -> File {
    let mut bounds = vec![0];
    bounds.extend_from_slice(cuts);
    bounds.push(data.len());
    let ranges: Vec<(usize, usize)> = bounds.windows(2).map(|w| (w[0], w[1])).collect();
    File {
        name: name.into(),
        size: data.len() as u64,
        slices: ranges.iter().map(|&(a, b)| sha1(&data[a..b])).collect(),
        slice_list: ranges
            .iter()
            .map(|&(a, b)| Slice { size: (b - a) as u32, file_offset: Some(a as u64), ..Default::default() })
            .collect(),
        ..Default::default()
    }
}

fn dir_entry(name: &str) -> File {
    File { name: name.into(), is_dir: true, ..Default::default() }
}

struct Install {
    _tmp: tempfile::TempDir,
    dir: PathBuf,
    manifest: Manifest,
}

impl Install {
    fn path(&self, rel: &str) -> PathBuf {
        self.dir.join(rel)
    }

    fn write_manifest(&self, m: &Manifest) -> String {
        let bytes = encode_container(m, &[0x42; 256]);
        fs::write(self.dir.join(INSTALL_MANIFEST), &bytes).unwrap();
        ManifestFile::parse(&bytes).unwrap().id
    }

    fn write_state(&self, st: &DownloadInstallState) {
        fs::write(self.dir.join(INSTALL_STATE), st.encode_to_vec()).unwrap();
    }
}

/// A small install: files across two chunks, a nested directory, a multi-slice file with a short tail, an empty file,
/// and a content-defined-sliced file.
fn install() -> Install {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("games").join("Fake Game");
    let files: Vec<(&str, Vec<u8>)> = vec![
        ("Game.exe", content(1, 100)), // 6 full slices + 4-byte tail
        (r"Data\level1.pak", content(2, 48)), // exactly 3 slices
        (r"Data\Sub\tiny.txt", content(3, 5)),
        ("empty.cfg", Vec::new()),
        ("cdc.bin", content(4, 70)),
    ];
    for (name, data) in &files {
        let p = dir.join(name.replace('\\', std::path::MAIN_SEPARATOR_STR));
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(p, data).unwrap();
    }
    fs::create_dir_all(dir.join("Saves")).unwrap();
    let manifest = Manifest {
        chunks: vec![
            Chunk {
                id: 10,
                files: vec![
                    fixed_entry("Game.exe", &files[0].1),
                    dir_entry(r"Data\"),
                    fixed_entry(r"Data\level1.pak", &files[1].1),
                    dir_entry(r"Data\Sub"),
                    fixed_entry(r"Data\Sub\tiny.txt", &files[2].1),
                ],
                ..Default::default()
            },
            Chunk {
                id: 11,
                files: vec![fixed_entry("empty.cfg", &files[3].1), cdc_entry("cdc.bin", &files[4].1, &[9, 40])],
                ..Default::default()
            },
        ],
        slice_size_deprecated: Some(SLICE),
        ..Default::default()
    };
    let inst = Install { _tmp: tmp, dir, manifest };
    let id = inst.write_manifest(&inst.manifest);
    inst.write_state(&DownloadInstallState {
        manifest_sha1: Some(id),
        uplay_id: Some(4242),
        chunks: vec![
            state::Chunk { chunk_id: 10, is_required: true, is_downloaded: true, ..Default::default() },
            state::Chunk { chunk_id: 11, is_required: true, is_downloaded: true, ..Default::default() },
        ],
        ..Default::default()
    });
    inst
}

fn run(inst: &Install) -> VerifyReport {
    verify_install(&inst.dir, &VerifyOptions { product_id: Some(4242), threads: 3, progress: None }).unwrap()
}

fn issues(r: &VerifyReport) -> Vec<(&str, &Issue)> {
    r.problems.iter().map(|p| (p.path.as_str(), &p.issue)).collect()
}

#[test]
fn clean_install_verifies() {
    let inst = install();
    let r = run(&inst);
    assert!(r.is_clean(), "{r:#?}");
    assert_eq!(r.product_id, Some(4242));
    assert_eq!((r.files_total, r.files_ok, r.dirs_total, r.dirs_ok), (5, 5, 2, 2));
    // Game.exe 7 + level1 3 + tiny 1 + empty 0 + cdc 3.
    assert_eq!((r.slices_total, r.slices_ok), (14, 14));
    assert_eq!((r.bytes_expected, r.bytes_hashed), (223, 223));
    assert_eq!(r.state_matches_manifest, Some(true));
    assert_eq!(r.state_uplay_id, Some(4242));
    assert_eq!((r.chunks_total, r.chunks_skipped), (2, 0));
    assert!(format_report(&r).contains("OK — every file matches the manifest"), "{}", format_report(&r));
}

#[test]
fn corrupted_slice_is_pinpointed() {
    let inst = install();
    let p = inst.path("Game.exe");
    let mut data = fs::read(&p).unwrap();
    data[2 * SLICE as usize + 3] ^= 0xFF; // slice 2
    data[99] ^= 0x01; // the 4-byte tail, slice 6
    fs::write(&p, data).unwrap();
    // And the middle content-defined slice (bytes 9..40) of cdc.bin.
    let p = inst.path("cdc.bin");
    let mut data = fs::read(&p).unwrap();
    data[20] ^= 0x80;
    fs::write(&p, data).unwrap();

    let r = run(&inst);
    assert!(!r.is_clean());
    assert_eq!(
        issues(&r),
        vec![
            ("Game.exe", &Issue::CorruptSlices { slices: vec![2, 6], total: 7 }),
            ("cdc.bin", &Issue::CorruptSlices { slices: vec![1], total: 3 }),
        ]
    );
    assert_eq!(r.files_ok, 3);
    assert_eq!(r.slices_ok, 14 - 3);
    assert_eq!(r.bytes_hashed, 223, "corrupt files are still read to the end");
    let text = format_report(&r);
    assert!(text.contains("Game.exe  — 2 of 7 slices corrupt: 2, 6"), "{text}");
}

#[test]
fn missing_resized_and_wrong_type_entries() {
    let inst = install();
    fs::remove_file(inst.path("Data/level1.pak")).unwrap();
    fs::write(inst.path("Game.exe"), content(1, 101)).unwrap(); // one byte too many
    fs::remove_dir_all(inst.path("Data/Sub")).unwrap();
    fs::write(inst.path("Data/Sub"), b"x").unwrap(); // a file where a directory should be

    let r = run(&inst);
    assert_eq!(
        issues(&r)[..3],
        [
            ("Game.exe", &Issue::SizeMismatch { expected: 100, actual: 101 }),
            (r"Data\level1.pak", &Issue::Missing),
            (r"Data\Sub", &Issue::WrongType { expected: "directory" }),
        ]
    );
    // Under a file, the OS says "path not found" (or "not a directory"): either way it is reported.
    assert_eq!(r.problems.len(), 4, "{r:#?}");
    assert_eq!(r.problems[3].path, r"Data\Sub\tiny.txt");
    assert!(matches!(r.problems[3].issue, Issue::Missing | Issue::Unreadable { .. }), "{:?}", r.problems[3]);
    assert_eq!((r.files_ok, r.dirs_ok), (2, 1));
}

#[test]
fn file_replaced_by_directory() {
    let inst = install();
    fs::remove_file(inst.path("empty.cfg")).unwrap();
    fs::create_dir(inst.path("empty.cfg")).unwrap();
    let r = run(&inst);
    assert_eq!(issues(&r), vec![("empty.cfg", &Issue::WrongType { expected: "file" })]);
}

#[test]
fn unsafe_names_are_never_opened() {
    let inst = install();
    // A file outside the install that a traversing name would reach, with the content the manifest expects.
    let outside = inst.dir.parent().unwrap().join("secret.txt");
    fs::write(&outside, b"hello").unwrap();
    let mut m = inst.manifest.clone();
    m.chunks[1].files.push(fixed_entry(r"..\secret.txt", b"hello"));
    m.chunks[1].files.push(fixed_entry(&format!("{}", outside.display()), b"hello"));
    let id = inst.write_manifest(&m);
    inst.write_state(&DownloadInstallState { manifest_sha1: Some(id), ..Default::default() });

    let r = run(&inst);
    assert_eq!(r.problems.len(), 2, "{r:#?}");
    assert!(r.problems.iter().all(|p| matches!(p.issue, Issue::UnsafePath { .. })), "{r:#?}");
    assert_eq!(r.bytes_hashed, 223, "neither outside file was read");
}

#[test]
fn bad_layout_is_reported_not_hashed() {
    let inst = install();
    let mut m = inst.manifest.clone();
    m.chunks[0].files[0].slices.pop(); // Game.exe: 6 slices can't cover 100 bytes of 16-byte slices
    let id = inst.write_manifest(&m);
    inst.write_state(&DownloadInstallState { manifest_sha1: Some(id), ..Default::default() });
    let r = run(&inst);
    assert_eq!(r.problems.len(), 1);
    assert!(matches!(&r.problems[0].issue, Issue::BadLayout { error } if error.contains("cover 96 of 100")), "{r:#?}");
}

/// Slices bigger than the 1 MiB read buffer are hashed across several reads; a flipped byte past the first read
/// of a slice is still caught, in the right slice.
#[test]
fn large_slices_hash_across_reads() {
    const BIG: u32 = 2 * 1024 * 1024 + 123;
    let inst = install();
    let data: Vec<u8> = (0..(2 * BIG as usize + 1000)).map(|i| (i % 251) as u8).collect();
    fs::write(inst.path("big.bin"), &data).unwrap();
    let mut m = inst.manifest.clone();
    m.slice_size_deprecated = Some(BIG);
    // Re-slice every file with the big slice size (the small ones become single slices).
    for f in m.chunks.iter_mut().flat_map(|c| c.files.iter_mut()).filter(|f| !f.is_dir && f.slice_list.is_empty()) {
        let content = fs::read(inst.path(&f.name.replace('\\', "/"))).unwrap();
        *f = File { name: f.name.clone(), ..fixed_entry_sized(&content, BIG) };
    }
    m.chunks[1].files.push(File { name: "big.bin".into(), ..fixed_entry_sized(&data, BIG) });
    let id = inst.write_manifest(&m);
    inst.write_state(&DownloadInstallState { manifest_sha1: Some(id), ..Default::default() });

    let r = run(&inst);
    assert!(r.is_clean(), "{r:#?}");
    assert_eq!(r.bytes_hashed, 223 + data.len() as u64);

    let mut bad = data.clone();
    bad[BIG as usize + 1024 * 1024 + 7] ^= 0xFF; // slice 1, in its second 1 MiB read
    fs::write(inst.path("big.bin"), &bad).unwrap();
    let r = run(&inst);
    assert_eq!(issues(&r), vec![("big.bin", &Issue::CorruptSlices { slices: vec![1], total: 3 })]);
}

fn fixed_entry_sized(data: &[u8], slice: u32) -> File {
    File { size: data.len() as u64, slices: data.chunks(slice as usize).map(sha1).collect(), ..Default::default() }
}

/// A manifest claiming absurd sizes is reported, without overflowing the totals.
#[test]
fn hostile_sizes_do_not_overflow() {
    let inst = install();
    let mut m = inst.manifest.clone();
    for name in ["huge1", "huge2"] {
        fs::write(inst.path(name), b"x").unwrap();
        m.chunks[1].files.push(File { name: name.into(), size: u64::MAX, slices: vec![vec![0; 20]], ..Default::default() });
    }
    let id = inst.write_manifest(&m);
    inst.write_state(&DownloadInstallState { manifest_sha1: Some(id), ..Default::default() });
    let r = run(&inst);
    assert_eq!(r.bytes_expected, u64::MAX);
    assert_eq!(r.problems.len(), 2);
    assert!(r.problems.iter().all(|p| matches!(p.issue, Issue::SizeMismatch { expected: u64::MAX, actual: 1 })));
}

#[test]
fn chunks_not_downloaded_are_skipped() {
    let inst = install();
    fs::remove_file(inst.path("cdc.bin")).unwrap();
    let id = ManifestFile::read(&inst.path(INSTALL_MANIFEST)).unwrap().id;
    inst.write_state(&DownloadInstallState {
        manifest_sha1: Some(id),
        chunks: vec![state::Chunk { chunk_id: 11, is_required: false, is_downloaded: false, ..Default::default() }],
        ..Default::default()
    });
    let r = run(&inst);
    assert!(r.is_clean(), "{r:#?}");
    assert_eq!((r.chunks_skipped, r.files_total), (1, 3));
}

#[test]
fn state_is_optional_and_compared() {
    let inst = install();
    fs::remove_file(inst.path(INSTALL_STATE)).unwrap();
    let r = run(&inst);
    assert!(r.is_clean());
    assert_eq!((r.state_matches_manifest, r.state_manifest_sha1.as_deref()), (None, None));
    assert!(format_report(&r).contains("no uplay_install.state"));

    inst.write_state(&DownloadInstallState { manifest_sha1: Some("0".repeat(40)), ..Default::default() });
    let r = run(&inst);
    assert_eq!(r.state_matches_manifest, Some(false));
    assert!(r.is_clean(), "a stale state is reported, not a file problem");
    assert!(format_report(&r).contains("names a different manifest"));

    // A lower-case id in the state still matches.
    let id = ManifestFile::read(&inst.path(INSTALL_MANIFEST)).unwrap().id;
    inst.write_state(&DownloadInstallState { manifest_sha1: Some(id.to_lowercase()), ..Default::default() });
    assert_eq!(run(&inst).state_matches_manifest, Some(true));

    fs::write(inst.path(INSTALL_STATE), [0x0A, 0x7F]).unwrap();
    assert!(matches!(verify_install(&inst.dir, &VerifyOptions::default()), Err(VerifyError::State { .. })));
}

#[test]
fn missing_or_broken_manifest_is_an_error() {
    let inst = install();
    fs::write(inst.path(INSTALL_MANIFEST), b"nope").unwrap();
    assert!(matches!(verify_install(&inst.dir, &VerifyOptions::default()), Err(VerifyError::Manifest { .. })));
    fs::remove_file(inst.path(INSTALL_MANIFEST)).unwrap();
    let e = verify_install(&inst.dir, &VerifyOptions::default()).unwrap_err();
    assert!(matches!(e, VerifyError::NoManifest(_)));
    assert!(e.to_string().starts_with("no uplay_install.manifest in "), "{e}");
    assert!(matches!(
        verify_install(&inst.dir.join("nowhere"), &VerifyOptions::default()),
        Err(VerifyError::NotADirectory(_))
    ));
}

#[test]
fn progress_reaches_the_total() {
    let inst = install();
    let (files, bytes) = (AtomicU64::new(0), AtomicU64::new(0));
    let cb = |p: Progress| {
        files.fetch_max(p.files_done, Ordering::Relaxed);
        bytes.fetch_max(p.bytes_hashed, Ordering::Relaxed);
        assert_eq!((p.files_total, p.bytes_total), (5, 223));
    };
    let r = verify_install(&inst.dir, &VerifyOptions { progress: Some(&cb), ..Default::default() }).unwrap();
    assert!(r.is_clean());
    assert_eq!((files.into_inner(), bytes.into_inner()), (5, 223));
    assert!(r.threads >= 1);
}

#[test]
fn json_shape() {
    let inst = install();
    fs::remove_file(inst.path("Game.exe")).unwrap();
    let r = run(&inst);
    let v: serde_json::Value = serde_json::from_str(&commands::ascii_json(&r)).unwrap();
    assert_eq!(v["ok"], false);
    assert_eq!(v["product_id"], 4242);
    assert_eq!(v["manifest_id"].as_str().unwrap().len(), 40);
    assert_eq!(v["problems"][0], serde_json::json!({"path": "Game.exe", "chunk_id": 10, "kind": "missing"}));
    for key in ["files_total", "files_ok", "slices_total", "slices_ok", "bytes_expected", "bytes_hashed", "elapsed_ms"] {
        assert!(v[key].is_u64(), "{key}");
    }

    fs::write(inst.path("Game.exe"), content(9, 100)).unwrap();
    let v = serde_json::to_value(run(&inst)).unwrap();
    assert_eq!(v["problems"][0]["kind"], "corrupt_slices");
    assert_eq!(v["problems"][0]["total"], 7);
    assert!(v["problems"][0]["slices"].as_array().unwrap().len() >= 6);
}

#[test]
fn command_resolves_the_install_dir() {
    let inst = install();
    let registry = vec![InstallEntry {
        key: "4242".into(),
        install_dir: Some(format!("{}/", inst.dir.display().to_string().replace('\\', "/"))),
    }];
    let r = commands::verify(4242, None, &registry, &VerifyOptions::default()).unwrap();
    assert!(r.is_clean());
    assert_eq!(r.product_id, Some(4242));
    assert_eq!(Path::new(&r.install_dir), inst.dir.as_path());

    // --dir wins over the registry.
    let r = commands::verify(1, Some(inst.dir.clone()), &Vec::<InstallEntry>::new(), &VerifyOptions::default()).unwrap();
    assert_eq!(r.product_id, Some(1));

    let e = commands::verify(5, None, &registry, &VerifyOptions::default()).unwrap_err();
    assert!(matches!(e, CommandError::Input(_)), "{e:?}");
    assert!(e.to_string().contains("--dir"), "{e}");
    let e = commands::verify(5, Some(inst.dir.join("x")), &registry, &VerifyOptions::default()).unwrap_err();
    assert!(matches!(e, CommandError::Verify(VerifyError::NotADirectory(_))), "{e:?}");
}

/// The whole real UNO install (5 GB): `cargo test -p daisy-daemon --release --test verify -- --ignored`.
/// Run in release: unoptimised SHA1 takes minutes.
#[test]
#[ignore = "hashes the real UNO install (~5 GB); run with --ignored, preferably --release"]
fn real_uno_install_verifies() {
    let dir = std::env::var_os("DAISY_TEST_UNO_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(r"C:\Program Files (x86)\Ubisoft\Ubisoft Game Launcher\games\UNO"));
    if !dir.join(INSTALL_MANIFEST).is_file() {
        eprintln!("skipped: no UNO install at {}", dir.display());
        return;
    }
    let r = verify_install(&dir, &VerifyOptions { product_id: Some(3352), ..Default::default() }).unwrap();
    eprintln!("{}", format_report(&r));
    assert!(r.is_clean(), "{:#?}", r.problems);
    assert_eq!(r.state_matches_manifest, Some(true));
    assert_eq!(r.state_uplay_id, Some(3352));
    assert_eq!(r.slices_ok, r.slices_total);
    assert_eq!(r.bytes_hashed, r.bytes_expected);
}
