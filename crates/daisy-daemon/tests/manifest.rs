use std::path::{Path, PathBuf};

use daisy_daemon::manifest::{
    encode_container, hex_upper, inflate, manifest_id, parse_install_state, safe_relative_path, sha1_hex,
    slice_layout, split_container, state, Chunk, CompressionMethod, DownloadInstallState, File, LayoutError, Manifest,
    ManifestError, ManifestFile, Slice, SliceRange, CONTAINER_VERSION, HEADER_LEN, INSTALL_MANIFEST, INSTALL_STATE,
};
use prost::Message;

fn sha1(data: &[u8]) -> Vec<u8> {
    sha1_smol::Sha1::from(data).digest().bytes().to_vec()
}

fn file(name: &str, size: u64, slices: usize) -> File {
    File { name: name.into(), size, slices: vec![vec![7u8; 20]; slices], ..Default::default() }
}

/// `file` with this sliceList (one hash per entry).
fn listed(name: &str, size: u64, slice_list: Vec<Slice>) -> File {
    File { slices: vec![vec![7u8; 20]; slice_list.len()], slice_list, ..file(name, size, 0) }
}

/// A sliceList entry: `size` bytes, at `offset` when given.
fn slice(size: u32, offset: Option<u64>) -> Slice {
    Slice { size, file_offset: offset, ..Default::default() }
}

fn sample_manifest() -> Manifest {
    Manifest {
        chunks: vec![
            Chunk {
                id: 1,
                files: vec![
                    File { slice_list: vec![Slice { size: 4, download_size: Some(3), ..Default::default() }], ..file("a.bin", 4, 1) },
                    File { is_dir: true, ..file(r"Data\", 0, 0) },
                    File {
                        slice_list: vec![
                            Slice { size: 2, download_size: Some(1), ..Default::default() },
                            Slice { size: 1, download_size: Some(1), ..Default::default() },
                        ],
                        ..file(r"Data\b.bin", 3, 2)
                    },
                ],
                tags: Some("main".into()),
                ..Default::default()
            },
            Chunk { id: 2, files: vec![listed("c.bin", 5, vec![slice(5, None)])], ..Default::default() },
        ],
        slice_size_deprecated: Some(2 * 1024 * 1024),
        is_compressed: Some(true),
        compression_method: Some(CompressionMethod::Zstd as i32),
        version: Some(3),
        game_version: Some("1.0".into()),
        ..Default::default()
    }
}

#[test]
fn container_round_trip_and_id() {
    let m = sample_manifest();
    let sig = [0xA5u8; 256];
    let bytes = encode_container(&m, &sig);

    let c = split_container(&bytes).unwrap();
    assert_eq!(c.version, CONTAINER_VERSION);
    assert_eq!(c.signature.len(), 344, "base64 of 256 bytes, as UNO's");
    assert_eq!(&c.payload[..2], &[0x78, 0xDA], "zlib, best compression");
    assert_eq!(HEADER_LEN + c.signature.len() + c.payload.len(), bytes.len());

    let parsed = ManifestFile::parse(&bytes).unwrap();
    assert_eq!(parsed.manifest, m);
    assert_eq!(parsed.signature, sig.to_vec());
    assert_eq!(parsed.container_version, 1);
    assert_eq!(parsed.payload_len, c.payload.len());
    // The id is the upper-case hex SHA1 of the *compressed* payload, not of the protobuf.
    assert_eq!(parsed.id, hex_upper(&sha1(c.payload)));
    assert_eq!(parsed.id, manifest_id(c.payload));
    assert_ne!(parsed.id, sha1_hex(&m.encode_to_vec()));
    assert_eq!(parsed.id.len(), 40);
    assert!(parsed.id.chars().all(|ch| ch.is_ascii_digit() || ch.is_ascii_uppercase()));
}

#[test]
fn container_header_is_strict() {
    let good = encode_container(&sample_manifest(), &[1u8; 256]);

    assert!(matches!(split_container(&good[..11]), Err(ManifestError::Truncated { len: 11 })));
    assert!(matches!(split_container(&[]), Err(ManifestError::Truncated { len: 0 })));

    let mut v2 = good.clone();
    v2[0] = 2;
    assert!(matches!(split_container(&v2), Err(ManifestError::UnsupportedVersion(2))));

    // One byte short, one byte extra, and a payload length that overflows u32 arithmetic.
    assert!(matches!(split_container(&good[..good.len() - 1]), Err(ManifestError::LengthMismatch { .. })));
    let mut long = good.clone();
    long.push(0);
    assert!(matches!(split_container(&long), Err(ManifestError::LengthMismatch { .. })));
    let mut huge = good.clone();
    huge[4..8].copy_from_slice(&u32::MAX.to_le_bytes());
    huge[8..12].copy_from_slice(&u32::MAX.to_le_bytes());
    assert!(matches!(split_container(&huge), Err(ManifestError::LengthMismatch { .. })));
}

/// A container with these raw parts (lengths filled in).
fn raw_container(sig: &[u8], payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    out.extend_from_slice(&1u32.to_le_bytes());
    out.extend_from_slice(&(sig.len() as u32).to_le_bytes());
    out.extend_from_slice(&(payload.len() as u32).to_le_bytes());
    out.extend_from_slice(sig);
    out.extend_from_slice(payload);
    out
}

fn zlib(data: &[u8]) -> Vec<u8> {
    use std::io::Write;
    let mut z = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::default());
    z.write_all(data).unwrap();
    z.finish().unwrap()
}

#[test]
fn bad_parts_are_reported() {
    let payload = zlib(&sample_manifest().encode_to_vec());
    assert!(matches!(ManifestFile::parse(&raw_container(b"not base64!", &payload)), Err(ManifestError::BadSignatureEncoding)));
    assert!(matches!(ManifestFile::parse(&raw_container(b"AAAA", b"definitely not zlib")), Err(ManifestError::Zlib(_))));
    // Valid zlib around bytes that aren't a Manifest (a truncated length-delimited field).
    assert!(matches!(ManifestFile::parse(&raw_container(b"AAAA", &zlib(&[0x22, 0x7F, 0x01]))), Err(ManifestError::Protobuf(_))));
    // A truncated zlib stream.
    assert!(matches!(ManifestFile::parse(&raw_container(b"AAAA", &payload[..payload.len() / 2])), Err(ManifestError::Zlib(_))));
    // An empty signature and an empty manifest are fine.
    let ok = ManifestFile::parse(&raw_container(b"", &zlib(&[]))).unwrap();
    assert_eq!(ok.manifest, Manifest::default());
    assert!(ok.signature.is_empty());
}

#[test]
fn inflate_round_trips() {
    let data: Vec<u8> = (0..100_000u32).flat_map(|i| i.to_le_bytes()).collect();
    assert_eq!(inflate(&zlib(&data)).unwrap(), data);
}

#[test]
fn errors_display_usefully() {
    let e = ManifestFile::parse(&[1, 0, 0, 0, 0, 0, 0, 0, 9, 0, 0, 0]).unwrap_err();
    assert_eq!(e.to_string(), "manifest header says 12 + 0 + 9 bytes but the file has 12");
    let e = safe_relative_path(r"..\x").unwrap_err();
    assert!(e.to_string().contains("'..'"), "{e}");
}

#[test]
fn summary_counts_files_slices_and_sizes() {
    let parsed = ManifestFile::parse(&encode_container(&sample_manifest(), &[])).unwrap();
    let s = parsed.summary();
    assert_eq!(s.manifest_id.as_deref(), Some(parsed.id.as_str()));
    assert_eq!((s.chunks, s.files, s.dirs, s.slices), (2, 3, 1, 4));
    assert_eq!(s.bytes_on_disk, 12);
    // a: 3, b: 1 + 1, c: no download_size -> its uncompressed size 5.
    assert_eq!(s.download_size, Some(10));
    assert_eq!(s.compression, "zstd");
    assert_eq!(s.slice_size, 2 * 1024 * 1024);
    assert_eq!(s.version, Some(3));
    assert_eq!(s.game_version.as_deref(), Some("1.0"));
    assert_eq!(s.slicer, None);

    // No sliceList anywhere: the download size isn't known.
    let mut m = sample_manifest();
    m.chunks.iter_mut().flat_map(|c| c.files.iter_mut()).for_each(|f| f.slice_list.clear());
    assert_eq!(m.summary().download_size, None);
    m.is_compressed = Some(false);
    assert_eq!(m.summary().compression, "none");
    m.is_compressed = Some(true);
    m.compression_method = Some(9);
    assert_eq!(m.summary().compression, "unknown(9)");
    assert_eq!(m.compression(), Err(9));
    m.compression_method = Some(1);
    assert_eq!(m.compression(), Ok(Some(CompressionMethod::Deflate)));
    m.slice_size_deprecated = None;
    assert_eq!(m.slice_size(), 2 * 1024 * 1024);
    m.slicer_config = Some(daisy_daemon::manifest::SlicerConfig { slicer_type: Some(2), ..Default::default() });
    assert_eq!(m.summary().slicer.as_deref(), Some("fastcdc"));
}

#[test]
fn safe_paths_are_accepted() {
    assert_eq!(safe_relative_path("UNO.exe").unwrap(), PathBuf::from("UNO.exe"));
    assert_eq!(
        safe_relative_path(r"Executables\Exe\UNO.exe").unwrap(),
        Path::new("Executables").join("Exe").join("UNO.exe")
    );
    assert_eq!(safe_relative_path("UNO_Data/Managed/a.dll").unwrap(), Path::new("UNO_Data").join("Managed").join("a.dll"));
    assert_eq!(safe_relative_path(r"Support\").unwrap(), PathBuf::from("Support"), "directory entries may end in a separator");
    assert_eq!(safe_relative_path("..foo").unwrap(), PathBuf::from("..foo"), "only whole '..' components are traversal");
    assert_eq!(safe_relative_path("a..b/.hidden").unwrap(), Path::new("a..b").join(".hidden"));
    assert_eq!(safe_relative_path("console.log").unwrap(), PathBuf::from("console.log"), "CON only as a whole stem");
    assert_eq!(safe_relative_path("COM10.txt").unwrap(), PathBuf::from("COM10.txt"));
    assert_eq!(safe_relative_path("Ünïcødé ファイル.pak").unwrap(), PathBuf::from("Ünïcødé ファイル.pak"));
}

#[test]
fn traversal_and_odd_paths_are_rejected() {
    for bad in [
        "",
        "..",
        r"..\evil.dll",
        "../evil.dll",
        r"a\..\..\evil.dll",
        r"a\..",
        r"a/../b",
        ".",
        r".\a",
        r"a\.\b",
        r"\Windows\System32\x.dll",
        "/etc/passwd",
        r"\\server\share\x",
        r"\\?\C:\x",
        r"C:\Windows\x.dll",
        "C:x.dll",
        "c:/x",
        "file.txt:stream",
        "a\0b",
        "a\nb",
        "a\u{1}b",
        r"a\\b",
        "a//b",
        r"\",
        "/",
        "a<b",
        "a>b",
        "a|b",
        "a?b",
        "a*b",
        "a\"b",
        "dir./x",
        "dir /x",
        "x.",
        "x ",
        "CON",
        "con.txt",
        r"sub\NUL",
        "aux.dll",
        "COM1",
        "lpt9.log",
        "CONIN$",
        r"Data\\",
    ] {
        assert!(safe_relative_path(bad).is_err(), "{bad:?} should be rejected");
    }
}

#[test]
fn check_paths_flags_the_first_bad_name() {
    let mut m = sample_manifest();
    assert!(ManifestFile::parse(&encode_container(&m, &[])).unwrap().check_paths().is_ok());
    m.chunks[1].files.push(file(r"..\..\Windows\evil.dll", 1, 1));
    let parsed = ManifestFile::parse(&encode_container(&m, &[])).unwrap();
    match parsed.check_paths() {
        Err(ManifestError::UnsafePath { name, .. }) => assert_eq!(name, r"..\..\Windows\evil.dll"),
        other => panic!("{other:?}"),
    }
}

#[test]
fn fixed_size_slices_are_back_to_back() {
    let f = File { slices: (0..3u8).map(|i| vec![i; 20]).collect(), ..file("x", 25, 0) };
    let l = slice_layout(&f, 10).unwrap();
    assert_eq!(
        l,
        vec![
            SliceRange { offset: 0, len: 10, sha1: [0; 20] },
            SliceRange { offset: 10, len: 10, sha1: [1; 20] },
            SliceRange { offset: 20, len: 5, sha1: [2; 20] },
        ]
    );
    // Exactly a multiple of the slice size.
    assert_eq!(slice_layout(&file("x", 20, 2), 10).unwrap().len(), 2);
    // Empty file, no slices.
    assert_eq!(slice_layout(&file("x", 0, 0), 10).unwrap(), vec![]);
}

#[test]
fn slice_list_sizes_and_offsets() {
    let l = slice_layout(&listed("x", 12, vec![slice(3, None), slice(9, None)]), 1024).unwrap();
    assert_eq!((l[0].offset, l[0].len, l[1].offset, l[1].len), (0, 3, 3, 9));

    // Content-defined slicing gives offsets; they are used as given.
    let l = slice_layout(&listed("x", 12, vec![slice(5, Some(0)), slice(7, Some(5))]), 1024).unwrap();
    assert_eq!((l[1].offset, l[1].len), (5, 7));
}

#[test]
fn bad_layouts_are_errors() {
    let short_hash = File { slices: vec![vec![0; 19]], ..file("x", 1, 0) };
    assert_eq!(slice_layout(&short_hash, 10), Err(LayoutError::BadHash { index: 0, len: 19 }));

    let mismatch = File { slice_list: vec![slice(1, None)], ..file("x", 2, 2) };
    assert_eq!(slice_layout(&mismatch, 10), Err(LayoutError::CountMismatch { hashes: 2, slice_list: 1 }));

    // Too few slices for the size, too many, a slice past the end, an empty slice, an overflowing offset.
    assert_eq!(slice_layout(&file("x", 25, 2), 10), Err(LayoutError::Coverage { covered: 20, size: 25 }));
    assert_eq!(slice_layout(&file("x", 15, 3), 10), Err(LayoutError::OutOfBounds { index: 2 }));
    assert_eq!(slice_layout(&listed("x", 10, vec![slice(11, None)]), 10), Err(LayoutError::OutOfBounds { index: 0 }));
    assert_eq!(slice_layout(&listed("x", 0, vec![slice(0, None)]), 10), Err(LayoutError::OutOfBounds { index: 0 }));
    let far = listed("x", 2, vec![slice(2, Some(u64::MAX))]);
    assert_eq!(slice_layout(&far, 10), Err(LayoutError::NotContiguous { index: 0, offset: u64::MAX, expected: 0 }));
}

/// Overlapping slices whose sizes still add up to the file size would leave part of the file unhashed.
#[test]
fn overlapping_slices_are_rejected() {
    // (size, offset) per slice of a 10-byte file.
    let layout = |list: &[(u32, u64)]| {
        slice_layout(&listed("x", 10, list.iter().map(|&(n, o)| slice(n, Some(o))).collect()), 1024)
    };
    let e = layout(&[(5, 0), (5, 0)]).unwrap_err();
    assert_eq!(e, LayoutError::NotContiguous { index: 1, offset: 0, expected: 5 });
    assert_eq!(e.to_string(), "slice 1 starts at 0, expected 5 (overlap or gap)");

    // Partial overlap, a gap (then a slice past the end), and a first slice that doesn't start at 0.
    assert_eq!(layout(&[(6, 0), (4, 4)]), Err(LayoutError::NotContiguous { index: 1, offset: 4, expected: 6 }));
    assert_eq!(layout(&[(4, 0), (4, 6)]), Err(LayoutError::NotContiguous { index: 1, offset: 6, expected: 4 }));
    assert_eq!(layout(&[(5, 5)]), Err(LayoutError::NotContiguous { index: 0, offset: 5, expected: 0 }));
}

#[test]
fn hostile_sizes_saturate() {
    let m = Manifest {
        chunks: vec![Chunk {
            id: 1,
            files: ["a", "b"]
                .map(|n| {
                    let huge = Slice { size: u32::MAX, download_size: Some(u32::MAX), ..Default::default() };
                    listed(n, u64::MAX, vec![huge])
                })
                .to_vec(),
            ..Default::default()
        }],
        ..Default::default()
    };
    let s = m.summary();
    assert_eq!(s.bytes_on_disk, u64::MAX);
    assert_eq!(s.download_size, Some(2 * u64::from(u32::MAX)));
}

#[test]
fn install_state_round_trips() {
    let st = DownloadInstallState {
        manifest_sha1: Some("EBF2F9215AEBC10E0247A0BD1E12D00050DD1225".into()),
        version: Some(4),
        selected_language: Some("en-US".into()),
        chunks: vec![
            state::Chunk { chunk_id: 1, is_required: true, is_downloaded: true, tags: Some("main".into()), ..Default::default() },
            state::Chunk { chunk_id: 2, is_required: false, is_downloaded: false, language: Some("fr-FR".into()), ..Default::default() },
        ],
        shortcuts: vec![state::Shortcut { name: "UNO".into() }],
        uplay_id: Some(3352),
        install_date: Some(133_000_000_000_000_000),
        ..Default::default()
    };
    let back = parse_install_state(&st.encode_to_vec()).unwrap();
    assert_eq!(back, st);
    assert_eq!(back.chunk_downloaded(1), Some(true));
    assert_eq!(back.chunk_downloaded(2), Some(false));
    assert_eq!(back.chunk_downloaded(3), None);
    assert!(parse_install_state(&[0x0A, 0x7F]).is_err());
}

const UNO_DIR: &str = r"C:\Program Files (x86)\Ubisoft\Ubisoft Game Launcher\games\UNO";

fn uno_dir() -> Option<PathBuf> {
    let dir = std::env::var_os("DAISY_TEST_UNO_DIR").map(PathBuf::from).unwrap_or_else(|| PathBuf::from(UNO_DIR));
    if dir.join(INSTALL_MANIFEST).is_file() {
        Some(dir)
    } else {
        eprintln!("skipped: no UNO install at {} (set DAISY_TEST_UNO_DIR)", dir.display());
        None
    }
}

/// Gated (not ignored): parses UNO's real `uplay_install.manifest` and `.state` when they exist. Only checks things
/// that hold for any build of UNO, plus the build the research verified when that is the one installed.
#[test]
fn real_uno_manifest_parses() {
    let Some(dir) = uno_dir() else { return };
    let bytes = std::fs::read(dir.join(INSTALL_MANIFEST)).unwrap();
    let c = split_container(&bytes).unwrap();
    assert_eq!(c.version, 1);
    let mf = ManifestFile::parse(&bytes).unwrap();
    assert_eq!(mf.signature.len(), 256, "RSA-2048");
    mf.check_paths().expect("every real file name passes the path guard");

    let st = parse_install_state(&std::fs::read(dir.join(INSTALL_STATE)).unwrap()).unwrap();
    assert_eq!(st.manifest_sha1.as_deref(), Some(mf.id.as_str()), "the state names the installed manifest's id");
    assert_eq!(st.uplay_id, Some(3352));

    let s = mf.summary();
    assert_eq!(s.compression, "zstd");
    assert!(s.files > 1000 && s.slices >= s.files, "{s:?}");
    for f in mf.manifest.files().filter(|f| !f.is_dir) {
        slice_layout(f, mf.manifest.slice_size()).unwrap_or_else(|e| panic!("{}: {e}", f.name));
    }
    if mf.id == "EBF2F9215AEBC10E0247A0BD1E12D00050DD1225" {
        assert_eq!(bytes.len(), 322_700);
        assert_eq!((c.signature.len(), c.payload.len()), (344, 322_344));
        assert_eq!((s.chunks, s.files, s.slices), (3126, 3126, 5390));
        assert_eq!(s.bytes_on_disk, 5_475_086_195);
        assert_eq!(s.download_size, Some(3_735_562_451));
        assert_eq!(s.slice_size, 2_097_152);
        assert_eq!(s.version, Some(3));
        assert_eq!(s.slicer, None);
    }
}
