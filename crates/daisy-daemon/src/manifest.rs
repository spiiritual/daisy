//! Ubisoft download manifests (`*.manifest`, `uplay_install.manifest`) and install state (`uplay_install.state`).
//!
//! # Container
//! ```text
//! u32 LE  version          = 1
//! u32 LE  signature_len    (344 for UNO: base64 of a 256-byte RSA-2048 signature)
//! u32 LE  payload_len
//! signature_len bytes      base64 signature (what it signs is not known yet; it is kept, not checked)
//! payload_len bytes        zlib stream -> protobuf `mg.protocol.download.Manifest`
//! ```
//! The manifest id the launcher records (`uplay_install.state` field 1, `OwnedGame.latest_manifest`) is the upper-case
//! hex SHA1 of the **compressed** payload bytes.
//!
//! # Files and slices
//! Each `File` lists `slices` (field 4): the SHA1 of each uncompressed slice of the file as it is on disk. `sliceList`
//! (field 7) gives each slice's uncompressed `size`, and for content-defined slicing (`slicerConfig` set) its
//! `fileOffset`; without offsets slices are back to back, and without a `sliceList` every slice but the last is
//! `sliceSizeDeprecated` bytes long. [`slice_layout`] turns that into byte ranges.
//!
//! File names come from the network: every one goes through [`safe_relative_path`] before it touches the disk.
//!
//! Schemas: read from upc.exe build 13423 (`proto_download/download.proto`,
//! `proto_download_install_state/download_install_state.proto`); field names keep their proto spelling in snake case.

use std::fmt;
use std::io::Read;
use std::path::{Path, PathBuf};

use base64::Engine;
use prost::Message;

/// The only container version seen so far.
pub const CONTAINER_VERSION: u32 = 1;
/// Container header: version, signature length, payload length.
pub const HEADER_LEN: usize = 12;
/// Upper bound on a decompressed manifest (UNO's is 600 KB; the largest games' are tens of MB). Guards against a
/// corrupt or hostile payload inflating without end.
pub const MAX_MANIFEST_BYTES: u64 = 512 * 1024 * 1024;
/// Slice size when a manifest says nothing at all (the launcher's historical 2 MiB, as UNO's `sliceSizeDeprecated`).
pub const DEFAULT_SLICE_SIZE: u32 = 2 * 1024 * 1024;
/// File names the launcher writes into an install directory.
pub const INSTALL_MANIFEST: &str = "uplay_install.manifest";
pub const INSTALL_STATE: &str = "uplay_install.state";

// ───────────────────────────── mg.protocol.download ─────────────────────────────

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, prost::Enumeration)]
#[repr(i32)]
pub enum CompressionMethod {
    Deflate = 1,
    Lzham = 2,
    Zstd = 3,
}

impl CompressionMethod {
    pub fn name(self) -> &'static str {
        match self {
            CompressionMethod::Deflate => "deflate",
            CompressionMethod::Lzham => "lzham",
            CompressionMethod::Zstd => "zstd",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, prost::Enumeration)]
#[repr(i32)]
pub enum ChunkType {
    Required = 0,
    Optional = 1,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, prost::Enumeration)]
#[repr(i32)]
pub enum SlicerType {
    Fsc = 1,
    FastCdc = 2,
}

#[derive(Clone, PartialEq, Message)]
pub struct LicenseLocale {
    #[prost(string, required, tag = "1")]
    pub language: String,
    #[prost(bytes = "vec", required, tag = "2")]
    pub sha1: Vec<u8>,
    #[prost(string, optional, tag = "3")]
    pub text: Option<String>,
    #[prost(string, optional, tag = "4")]
    pub name: Option<String>,
}

#[derive(Clone, PartialEq, Message)]
pub struct License {
    #[prost(string, required, tag = "1")]
    pub identifier: String,
    #[prost(uint32, required, tag = "2")]
    pub version: u32,
    #[prost(message, repeated, tag = "3")]
    pub locales: Vec<LicenseLocale>,
    /// `LicenseFormat`: 1 text, 2 html.
    #[prost(int32, optional, tag = "4")]
    pub format: Option<i32>,
}

#[derive(Clone, PartialEq, Message)]
pub struct InstallRun {
    #[prost(string, required, tag = "1")]
    pub exe: String,
    #[prost(string, required, tag = "2")]
    pub working_dir: String,
    #[prost(string, required, tag = "3")]
    pub arguments: String,
    #[prost(string, required, tag = "4")]
    pub description: String,
    #[prost(string, optional, tag = "5")]
    pub identifier: Option<String>,
    #[prost(uint32, optional, tag = "6")]
    pub version: Option<u32>,
    #[prost(int32, optional, tag = "7")]
    pub platform: Option<i32>,
    #[prost(int32, optional, tag = "8")]
    pub platform_type: Option<i32>,
    #[prost(bool, optional, tag = "9")]
    pub ignore_all_exit_codes: Option<bool>,
    #[prost(bool, optional, tag = "10")]
    pub restart_required: Option<bool>,
}

#[derive(Clone, PartialEq, Message)]
pub struct RegistryStringEntry {
    #[prost(string, required, tag = "1")]
    pub value: String,
    #[prost(string, optional, tag = "2")]
    pub language: Option<String>,
}

#[derive(Clone, PartialEq, Message)]
pub struct RegistryNumberEntry {
    #[prost(uint32, required, tag = "1")]
    pub value: u32,
    #[prost(string, optional, tag = "2")]
    pub language: Option<String>,
}

#[derive(Clone, PartialEq, Message)]
pub struct InstallRegistry {
    #[prost(string, required, tag = "1")]
    pub key: String,
    /// `ValueType`: 0 string, 1 number.
    #[prost(int32, required, tag = "2")]
    pub r#type: i32,
    #[prost(message, repeated, tag = "3")]
    pub registry_string_entry: Vec<RegistryStringEntry>,
    #[prost(message, repeated, tag = "4")]
    pub registry_number_entry: Vec<RegistryNumberEntry>,
}

#[derive(Clone, PartialEq, Message)]
pub struct InstallGameExplorer {
    #[prost(string, required, tag = "1")]
    pub gdf_path: String,
    #[prost(uint32, optional, tag = "2")]
    pub version: Option<u32>,
}

#[derive(Clone, PartialEq, Message)]
pub struct InstallFirewallRule {
    #[prost(string, required, tag = "1")]
    pub name: String,
    #[prost(string, required, tag = "2")]
    pub exe: String,
    /// `FirewallProfile`: 1 domain, 2 private, 3 public, 4 all.
    #[prost(int32, required, tag = "3")]
    pub profile: i32,
    /// `FirewallProtocol`: 1 TCP, 2 UDP.
    #[prost(int32, required, tag = "4")]
    pub protocol: i32,
    #[prost(string, optional, tag = "5")]
    pub ports: Option<String>,
    #[prost(uint32, optional, tag = "6")]
    pub version: Option<u32>,
}

#[derive(Clone, PartialEq, Message)]
pub struct InstallCompatibility {
    #[prost(string, required, tag = "1")]
    pub exe: String,
    #[prost(string, required, tag = "2")]
    pub options: String,
    #[prost(int32, optional, tag = "3")]
    pub platform: Option<i32>,
}

#[derive(Clone, PartialEq, Message)]
pub struct UninstallRun {
    #[prost(string, required, tag = "1")]
    pub exe: String,
    #[prost(string, required, tag = "2")]
    pub working_dir: String,
    #[prost(string, required, tag = "3")]
    pub arguments: String,
    #[prost(int32, optional, tag = "5")]
    pub platform: Option<i32>,
    #[prost(int32, optional, tag = "6")]
    pub platform_type: Option<i32>,
}

#[derive(Clone, PartialEq, Message)]
pub struct UninstallRegistry {
    #[prost(string, required, tag = "1")]
    pub key: String,
}

#[derive(Clone, PartialEq, Message)]
pub struct Slice {
    /// Uncompressed size.
    #[prost(uint32, required, tag = "1")]
    pub size: u32,
    /// Size of the blob on the CDN (compressed per `Manifest.compression_method`).
    #[prost(uint32, optional, tag = "2")]
    pub download_size: Option<u32>,
    /// SHA1 of the blob on the CDN (not of the uncompressed data; that is `File.slices[i]`).
    #[prost(bytes = "vec", optional, tag = "3")]
    pub download_sha1: Option<Vec<u8>>,
    /// Where the slice starts in the file; absent for fixed-size slicing (slices are then back to back).
    #[prost(uint64, optional, tag = "4")]
    pub file_offset: Option<u64>,
}

#[derive(Clone, PartialEq, Message)]
pub struct File {
    /// Relative to the install directory, backslash-separated. Untrusted: see [`safe_relative_path`].
    #[prost(string, required, tag = "1")]
    pub name: String,
    #[prost(uint64, required, tag = "2")]
    pub size: u64,
    #[prost(bool, required, tag = "3")]
    pub is_dir: bool,
    /// SHA1 of each uncompressed slice, in file order.
    #[prost(bytes = "vec", repeated, tag = "4")]
    pub slices: Vec<Vec<u8>>,
    #[prost(uint32, optional, tag = "5")]
    pub version: Option<u32>,
    #[prost(message, repeated, tag = "7")]
    pub slice_list: Vec<Slice>,
}

#[derive(Clone, PartialEq, Message)]
pub struct Chunk {
    #[prost(uint32, required, tag = "1")]
    pub id: u32,
    #[prost(enumeration = "ChunkType", required, tag = "2")]
    pub r#type: i32,
    #[prost(message, repeated, tag = "3")]
    pub files: Vec<File>,
    #[prost(uint32, optional, tag = "4")]
    pub uplay_id: Option<u32>,
    #[prost(string, optional, tag = "5")]
    pub language: Option<String>,
    #[prost(string, optional, tag = "6")]
    pub disc: Option<String>,
    #[prost(string, optional, tag = "7")]
    pub tags: Option<String>,
    #[prost(uint32, repeated, packed = "false", tag = "8")]
    pub uplay_ids: Vec<u32>,
}

#[derive(Clone, PartialEq, Message)]
pub struct TextFileEntry {
    #[prost(string, required, tag = "1")]
    pub file_name: String,
    #[prost(string, required, tag = "2")]
    pub locale: String,
}

#[derive(Clone, PartialEq, Message)]
pub struct TextFileList {
    #[prost(string, optional, tag = "1")]
    pub root_path: Option<String>,
    #[prost(message, repeated, tag = "2")]
    pub files: Vec<TextFileEntry>,
}

#[derive(Clone, PartialEq, Message)]
pub struct Language {
    #[prost(string, optional, tag = "1")]
    pub code: Option<String>,
    #[prost(uint32, repeated, packed = "false", tag = "2")]
    pub uplay_ids: Vec<u32>,
}

#[derive(Clone, PartialEq, Message)]
pub struct SlicerConfig {
    #[prost(enumeration = "SlicerType", optional, tag = "1")]
    pub slicer_type: Option<i32>,
    #[prost(uint32, optional, tag = "2")]
    pub min_slice_size_bytes: Option<u32>,
    #[prost(uint32, optional, tag = "3")]
    pub expected_slice_size_bytes: Option<u32>,
    #[prost(uint32, optional, tag = "4")]
    pub max_slice_size_bytes: Option<u32>,
    #[prost(uint32, optional, tag = "5")]
    pub config_version: Option<u32>,
}

/// `mg.protocol.download.Manifest`.
#[derive(Clone, PartialEq, Message)]
pub struct Manifest {
    #[prost(message, repeated, tag = "1")]
    pub licenses: Vec<License>,
    #[prost(message, repeated, tag = "2")]
    pub install_runs: Vec<InstallRun>,
    #[prost(message, repeated, tag = "3")]
    pub uninstall_runs: Vec<UninstallRun>,
    #[prost(message, repeated, tag = "4")]
    pub chunks: Vec<Chunk>,
    #[prost(message, repeated, tag = "5")]
    pub install_registry: Vec<InstallRegistry>,
    #[prost(message, repeated, tag = "6")]
    pub uninstall_registry: Vec<UninstallRegistry>,
    #[prost(uint32, optional, tag = "7")]
    pub chunks_version: Option<u32>,
    #[prost(uint32, optional, tag = "8")]
    pub slice_size_deprecated: Option<u32>,
    #[prost(message, repeated, tag = "9")]
    pub install_game_explorer: Vec<InstallGameExplorer>,
    #[prost(message, repeated, tag = "10")]
    pub install_firewall_rules: Vec<InstallFirewallRule>,
    #[prost(message, repeated, tag = "11")]
    pub install_compatibility: Vec<InstallCompatibility>,
    #[prost(string, optional, tag = "12")]
    pub legacy_installer: Option<String>,
    #[prost(string, repeated, tag = "13")]
    pub deprecated_languages: Vec<String>,
    #[prost(bool, optional, tag = "16")]
    pub patch_required: Option<bool>,
    #[prost(bool, optional, tag = "17")]
    pub is_compressed: Option<bool>,
    #[prost(message, optional, tag = "18")]
    pub readme_files: Option<TextFileList>,
    #[prost(message, optional, tag = "19")]
    pub manual_files: Option<TextFileList>,
    #[prost(string, optional, tag = "20")]
    pub game_version: Option<String>,
    #[prost(enumeration = "CompressionMethod", optional, tag = "21")]
    pub compression_method: Option<i32>,
    #[prost(uint32, optional, tag = "22")]
    pub version: Option<u32>,
    #[prost(message, repeated, tag = "23")]
    pub languages: Vec<Language>,
    #[prost(message, optional, tag = "24")]
    pub slicer_config: Option<SlicerConfig>,
}

impl Manifest {
    /// Every file entry (directories included), chunk by chunk.
    pub fn files(&self) -> impl Iterator<Item = &File> {
        self.chunks.iter().flat_map(|c| c.files.iter())
    }

    /// The compression of the CDN slice blobs: `Ok(None)` when the manifest says they aren't compressed,
    /// `Err(raw)` for a method this build doesn't know.
    pub fn compression(&self) -> Result<Option<CompressionMethod>, i32> {
        match (self.is_compressed, self.compression_method) {
            (Some(false), _) | (None, None) => Ok(None),
            // proto2: an unset enum reads as its first value, Deflate.
            (Some(true), None) => Ok(Some(CompressionMethod::Deflate)),
            (_, Some(raw)) => CompressionMethod::try_from(raw).map(Some).map_err(|_| raw),
        }
    }

    /// Size of each fixed slice (`sliceSizeDeprecated`, else [`DEFAULT_SLICE_SIZE`]).
    pub fn slice_size(&self) -> u32 {
        self.slice_size_deprecated.filter(|&s| s > 0).unwrap_or(DEFAULT_SLICE_SIZE)
    }

    /// Totals for `manifest`-style reports.
    pub fn summary(&self) -> ManifestSummary {
        let (mut files, mut dirs, mut slices, mut disk, mut download, mut dl_known) = (0u64, 0u64, 0u64, 0u64, 0u64, true);
        for f in self.files() {
            if f.is_dir {
                dirs += 1;
                continue;
            }
            files += 1;
            // Sizes come from the network: saturate rather than overflow (a panic in debug builds).
            disk = disk.saturating_add(f.size);
            slices = slices.saturating_add(f.slices.len() as u64);
            if f.slice_list.len() == f.slices.len() {
                download = f
                    .slice_list
                    .iter()
                    .map(|s| u64::from(s.download_size.unwrap_or(s.size)))
                    .fold(download, u64::saturating_add);
            } else if !f.slices.is_empty() {
                dl_known = false;
            }
        }
        ManifestSummary {
            manifest_id: None,
            version: self.version,
            game_version: self.game_version.clone(),
            chunks: self.chunks.len() as u64,
            files,
            dirs,
            slices,
            bytes_on_disk: disk,
            download_size: dl_known.then_some(download),
            compression: match self.compression() {
                Ok(Some(m)) => m.name().into(),
                Ok(None) => "none".into(),
                Err(raw) => format!("unknown({raw})"),
            },
            slice_size: self.slice_size(),
            slicer: self.slicer_config.as_ref().map(|c| match c.slicer_type.and_then(|t| SlicerType::try_from(t).ok()) {
                Some(SlicerType::Fsc) => "fsc".into(),
                Some(SlicerType::FastCdc) => "fastcdc".into(),
                None => "unknown".into(),
            }),
            languages: self.languages.iter().filter_map(|l| l.code.clone()).collect(),
        }
    }
}

/// What a manifest holds, in numbers.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct ManifestSummary {
    /// Set when the summary comes from a container ([`ManifestFile::summary`]).
    pub manifest_id: Option<String>,
    pub version: Option<u32>,
    pub game_version: Option<String>,
    pub chunks: u64,
    pub files: u64,
    pub dirs: u64,
    pub slices: u64,
    pub bytes_on_disk: u64,
    /// Sum of the CDN blob sizes; `None` if some file has no `sliceList` to say.
    pub download_size: Option<u64>,
    pub compression: String,
    pub slice_size: u32,
    /// `fsc` / `fastcdc` when the manifest has a `slicerConfig`.
    pub slicer: Option<String>,
    pub languages: Vec<String>,
}

// ───────────────────────────── container ─────────────────────────────

#[derive(Debug)]
pub enum ManifestError {
    Io(std::io::Error),
    /// Shorter than the 12-byte header.
    Truncated { len: usize },
    UnsupportedVersion(u32),
    /// The header's lengths don't add up to the file's.
    LengthMismatch { file_len: usize, signature_len: u32, payload_len: u32 },
    BadSignatureEncoding,
    Zlib(std::io::Error),
    TooLarge,
    Protobuf(prost::DecodeError),
    UnsafePath { name: String, reason: &'static str },
}

impl fmt::Display for ManifestError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ManifestError::Io(e) => write!(f, "{e}"),
            ManifestError::Truncated { len } => write!(f, "manifest is truncated ({len} bytes, header needs {HEADER_LEN})"),
            ManifestError::UnsupportedVersion(v) => write!(f, "unsupported manifest container version {v}"),
            ManifestError::LengthMismatch { file_len, signature_len, payload_len } => write!(
                f,
                "manifest header says {HEADER_LEN} + {signature_len} + {payload_len} bytes but the file has {file_len}"
            ),
            ManifestError::BadSignatureEncoding => write!(f, "manifest signature is not base64"),
            ManifestError::Zlib(e) => write!(f, "manifest payload does not inflate: {e}"),
            ManifestError::TooLarge => write!(f, "manifest payload inflates past {MAX_MANIFEST_BYTES} bytes"),
            ManifestError::Protobuf(e) => write!(f, "manifest payload is not a Manifest: {e}"),
            ManifestError::UnsafePath { name, reason } => write!(f, "unsafe path {name:?} in manifest: {reason}"),
        }
    }
}

impl std::error::Error for ManifestError {}

impl From<std::io::Error> for ManifestError {
    fn from(e: std::io::Error) -> Self {
        ManifestError::Io(e)
    }
}

/// The container's three parts, borrowed from the file bytes (nothing decoded yet).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Container<'a> {
    pub version: u32,
    /// The base64 text as stored.
    pub signature: &'a [u8],
    /// The zlib stream; its SHA1 is the manifest id.
    pub payload: &'a [u8],
}

fn u32_at(b: &[u8], at: usize) -> u32 {
    u32::from_le_bytes([b[at], b[at + 1], b[at + 2], b[at + 3]])
}

/// Split a `.manifest` file into header, signature and payload, checking that the lengths add up exactly.
pub fn split_container(bytes: &[u8]) -> Result<Container<'_>, ManifestError> {
    if bytes.len() < HEADER_LEN {
        return Err(ManifestError::Truncated { len: bytes.len() });
    }
    let (version, signature_len, payload_len) = (u32_at(bytes, 0), u32_at(bytes, 4), u32_at(bytes, 8));
    if version != CONTAINER_VERSION {
        return Err(ManifestError::UnsupportedVersion(version));
    }
    let expected = (HEADER_LEN as u64) + u64::from(signature_len) + u64::from(payload_len);
    if expected != bytes.len() as u64 {
        return Err(ManifestError::LengthMismatch { file_len: bytes.len(), signature_len, payload_len });
    }
    let sig_end = HEADER_LEN + signature_len as usize;
    Ok(Container { version, signature: &bytes[HEADER_LEN..sig_end], payload: &bytes[sig_end..] })
}

/// Upper-case hex SHA1 of `data`.
pub fn sha1_hex(data: &[u8]) -> String {
    hex_upper(&sha1_smol::Sha1::from(data).digest().bytes())
}

/// Upper-case hex.
pub fn hex_upper(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let mut s = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        s.push(HEX[(b >> 4) as usize] as char);
        s.push(HEX[(b & 15) as usize] as char);
    }
    s
}

/// The manifest id: upper-case hex SHA1 of the compressed payload (as `uplay_install.state` records it).
pub fn manifest_id(payload: &[u8]) -> String {
    sha1_hex(payload)
}

/// Inflate a zlib payload, refusing to grow past [`MAX_MANIFEST_BYTES`].
pub fn inflate(payload: &[u8]) -> Result<Vec<u8>, ManifestError> {
    let mut out = Vec::with_capacity(payload.len().saturating_mul(2));
    flate2::read::ZlibDecoder::new(payload)
        .take(MAX_MANIFEST_BYTES + 1)
        .read_to_end(&mut out)
        .map_err(ManifestError::Zlib)?;
    if out.len() as u64 > MAX_MANIFEST_BYTES {
        return Err(ManifestError::TooLarge);
    }
    Ok(out)
}

/// A parsed `.manifest` file.
#[derive(Debug, Clone, PartialEq)]
pub struct ManifestFile {
    pub container_version: u32,
    /// The decoded signature (256 bytes for RSA-2048). Not verified.
    pub signature: Vec<u8>,
    /// Upper-case hex SHA1 of the compressed payload.
    pub id: String,
    /// Size of the compressed payload.
    pub payload_len: usize,
    pub manifest: Manifest,
}

impl ManifestFile {
    /// Parse a whole `.manifest` file. File names are *not* checked here (a manifest with one bad name is still
    /// worth reporting on); callers that touch the disk go through [`safe_relative_path`], or [`Self::check_paths`].
    pub fn parse(bytes: &[u8]) -> Result<Self, ManifestError> {
        let c = split_container(bytes)?;
        let sig_text: Vec<u8> = c.signature.iter().copied().filter(|b| !b.is_ascii_whitespace()).collect();
        let signature = base64::engine::general_purpose::STANDARD
            .decode(&sig_text)
            .map_err(|_| ManifestError::BadSignatureEncoding)?;
        let raw = inflate(c.payload)?;
        let manifest = Manifest::decode(raw.as_slice()).map_err(ManifestError::Protobuf)?;
        Ok(ManifestFile { container_version: c.version, signature, id: manifest_id(c.payload), payload_len: c.payload.len(), manifest })
    }

    pub fn read(path: &Path) -> Result<Self, ManifestError> {
        Self::parse(&std::fs::read(path)?)
    }

    /// [`Manifest::summary`] with the id filled in.
    pub fn summary(&self) -> ManifestSummary {
        ManifestSummary { manifest_id: Some(self.id.clone()), ..self.manifest.summary() }
    }

    /// Every file name through [`safe_relative_path`]; the first unsafe one is the error.
    pub fn check_paths(&self) -> Result<(), ManifestError> {
        self.manifest.files().try_for_each(|f| safe_relative_path(&f.name).map(drop))
    }
}

// ───────────────────────────── paths ─────────────────────────────

/// Names Windows maps to devices in any directory (with or without an extension).
const RESERVED: &[&str] = &[
    "CON", "PRN", "AUX", "NUL", "CONIN$", "CONOUT$", "COM0", "COM1", "COM2", "COM3", "COM4", "COM5", "COM6", "COM7",
    "COM8", "COM9", "LPT0", "LPT1", "LPT2", "LPT3", "LPT4", "LPT5", "LPT6", "LPT7", "LPT8", "LPT9",
];

/// A manifest file name as a path relative to the install directory, or why it may not be one.
///
/// Accepts `\` and `/` separators and one trailing separator (directory entries). Rejects: empty names, NUL and
/// control characters, rooted paths (`\x`, `/x`, `\\server\share`, `\\?\…`), drive letters and anything else with a
/// `:` (also NTFS alternate streams), `.` / `..` / empty components, characters Windows doesn't allow in names
/// (`<>"|?*`), components ending in a dot or space (Windows strips them, so two names could alias), and device
/// names (`CON`, `NUL.txt`, `COM1`, …).
pub fn safe_relative_path(name: &str) -> Result<PathBuf, ManifestError> {
    let bad = |reason| Err(ManifestError::UnsafePath { name: name.into(), reason });
    if name.is_empty() {
        return bad("empty");
    }
    if name.chars().any(|c| c == '\0') {
        return bad("NUL byte");
    }
    if name.chars().any(char::is_control) {
        return bad("control character");
    }
    if name.starts_with(['\\', '/']) {
        return bad("rooted");
    }
    if name.contains(':') {
        return bad("drive letter or stream (':')");
    }
    if name.contains(['<', '>', '"', '|', '?', '*']) {
        return bad("character not allowed in Windows names");
    }
    let trimmed = name.strip_suffix(['\\', '/']).unwrap_or(name);
    let mut out = PathBuf::new();
    for comp in trimmed.split(['\\', '/']) {
        match comp {
            "" => return bad("empty component"),
            "." => return bad("'.' component"),
            ".." => return bad("'..' component"),
            _ => {}
        }
        if comp.ends_with(['.', ' ']) {
            return bad("component ends in '.' or ' '");
        }
        let stem = comp.split('.').next().unwrap_or(comp).trim_end();
        if RESERVED.iter().any(|r| r.eq_ignore_ascii_case(stem)) {
            return bad("Windows device name");
        }
        out.push(comp);
    }
    Ok(out)
}

/// `install_dir` joined with the checked form of `name`.
pub fn install_path(install_dir: &Path, name: &str) -> Result<PathBuf, ManifestError> {
    Ok(install_dir.join(safe_relative_path(name)?))
}

// ───────────────────────────── slices ─────────────────────────────

/// One slice of a file on disk: where it is and the SHA1 its bytes must have.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SliceRange {
    pub offset: u64,
    pub len: u64,
    pub sha1: [u8; 20],
}

/// Why a file's slices don't describe the file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LayoutError {
    /// A `slices` entry isn't 20 bytes.
    BadHash { index: usize, len: usize },
    /// `sliceList` and `slices` have different lengths.
    CountMismatch { hashes: usize, slice_list: usize },
    /// The slices run past the file's end, or a slice is empty.
    OutOfBounds { index: usize },
    /// The slices don't cover the whole file.
    Coverage { covered: u64, size: u64 },
    /// A slice doesn't start where the previous one ended (overlap or gap).
    NotContiguous { index: usize, offset: u64, expected: u64 },
}

impl fmt::Display for LayoutError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            LayoutError::BadHash { index, len } => write!(f, "slice {index} hash is {len} bytes, not 20"),
            LayoutError::CountMismatch { hashes, slice_list } => {
                write!(f, "{hashes} slice hashes but {slice_list} sliceList entries")
            }
            LayoutError::OutOfBounds { index } => write!(f, "slice {index} is empty or runs past the end of the file"),
            LayoutError::Coverage { covered, size } => write!(f, "slices cover {covered} of {size} bytes"),
            LayoutError::NotContiguous { index, offset, expected } => {
                write!(f, "slice {index} starts at {offset}, expected {expected} (overlap or gap)")
            }
        }
    }
}

/// Byte ranges of `file`'s slices, each with its expected SHA1. Uses `sliceList` sizes (and offsets, for
/// content-defined slicing) when present, else `slice_size`-byte slices back to back. Checks that the slices stay
/// inside the file and cover all of it.
pub fn slice_layout(file: &File, slice_size: u32) -> Result<Vec<SliceRange>, LayoutError> {
    let n = file.slices.len();
    let use_list = !file.slice_list.is_empty();
    if use_list && file.slice_list.len() != n {
        return Err(LayoutError::CountMismatch { hashes: n, slice_list: file.slice_list.len() });
    }
    let mut out = Vec::with_capacity(n);
    // Slices must tile the file exactly: each starts where the previous one ended. Overlaps or gaps would let part of
    // a file go unhashed while the byte count still added up.
    let mut cursor = 0u64;
    for (i, h) in file.slices.iter().enumerate() {
        let sha1: [u8; 20] = h.as_slice().try_into().map_err(|_| LayoutError::BadHash { index: i, len: h.len() })?;
        let (offset, len) = if use_list {
            let s = &file.slice_list[i];
            (s.file_offset.unwrap_or(cursor), u64::from(s.size))
        } else {
            (cursor, u64::from(slice_size).min(file.size.saturating_sub(cursor)))
        };
        if offset != cursor {
            return Err(LayoutError::NotContiguous { index: i, offset, expected: cursor });
        }
        let end = offset.checked_add(len).ok_or(LayoutError::OutOfBounds { index: i })?;
        if len == 0 || end > file.size {
            return Err(LayoutError::OutOfBounds { index: i });
        }
        cursor = end;
        out.push(SliceRange { offset, len, sha1 });
    }
    if cursor != file.size {
        return Err(LayoutError::Coverage { covered: cursor, size: file.size });
    }
    Ok(out)
}

// ───────────────────────────── CDN paths ─────────────────────────────

/// `manifests/<ID>.manifest` (and `.metadata`, `.licenses`), relative to the product's CDN root.
pub fn manifest_path(manifest_id: &str, ext: &str) -> String {
    format!("manifests/{}.{ext}", manifest_id.to_ascii_uppercase())
}

/// Where a slice's CDN blob lives, relative to the product's CDN root, for manifest `version`.
///
/// Version 3 (confirmed live for UNO, December 2026, on six slices with different first bytes):
/// `slices_v3/<c>/<HEX(downloadSha1)>`, where `c` is `0123456789abcdefghijklmnopqrstuv[downloadSha1[0] & 31]`.
/// Versions 2 and 1 (`slices_v2/`, `slices/` in upc.exe) are not confirmed: the same layout under `slices_v2/`, and
/// a flat `slices/<HEX>`.
pub fn slice_path(manifest_version: Option<u32>, download_sha1: &[u8]) -> Option<String> {
    const DIRS: &[u8; 32] = b"0123456789abcdefghijklmnopqrstuv";
    if download_sha1.len() != 20 {
        return None;
    }
    let id = hex_upper(download_sha1);
    let c = DIRS[(download_sha1[0] & 31) as usize] as char;
    Some(match manifest_version.unwrap_or(0) {
        v if v >= 3 => format!("slices_v3/{c}/{id}"),
        2 => format!("slices_v2/{c}/{id}"),
        _ => format!("slices/{id}"),
    })
}

// ───────────────────────────── mg.protocol.download_install_state ─────────────────────────────

pub mod state {
    use prost::Message;

    #[derive(Clone, PartialEq, Message)]
    pub struct License {
        #[prost(string, required, tag = "1")]
        pub identifier: String,
        #[prost(uint32, required, tag = "2")]
        pub version: u32,
    }

    #[derive(Clone, PartialEq, Message)]
    pub struct Installer {
        #[prost(string, required, tag = "1")]
        pub identifier: String,
        #[prost(uint32, optional, tag = "2")]
        pub manifest_version: Option<u32>,
        #[prost(uint32, optional, tag = "3")]
        pub installed_version: Option<u32>,
    }

    #[derive(Clone, PartialEq, Message)]
    pub struct RegistryEntry {
        #[prost(string, required, tag = "1")]
        pub key: String,
        #[prost(string, optional, tag = "2")]
        pub language: Option<String>,
        #[prost(string, optional, tag = "3")]
        pub string_value: Option<String>,
        #[prost(uint32, optional, tag = "4")]
        pub number_value: Option<u32>,
    }

    #[derive(Clone, PartialEq, Message)]
    pub struct Chunk {
        #[prost(uint32, required, tag = "1")]
        pub chunk_id: u32,
        #[prost(bool, required, tag = "2")]
        pub is_required: bool,
        #[prost(bool, required, tag = "3")]
        pub is_downloaded: bool,
        #[prost(string, optional, tag = "4")]
        pub language: Option<String>,
        #[prost(uint32, optional, tag = "5")]
        pub uplay_id: Option<u32>,
        #[prost(string, optional, tag = "6")]
        pub tags: Option<String>,
        #[prost(uint32, repeated, packed = "false", tag = "7")]
        pub uplay_ids: Vec<u32>,
    }

    #[derive(Clone, PartialEq, Message)]
    pub struct Shortcut {
        #[prost(string, required, tag = "1")]
        pub name: String,
    }

    #[derive(Clone, PartialEq, Message)]
    pub struct TextFileEntry {
        #[prost(string, required, tag = "1")]
        pub file_name: String,
        #[prost(string, required, tag = "2")]
        pub locale: String,
    }

    #[derive(Clone, PartialEq, Message)]
    pub struct TextFileList {
        #[prost(string, optional, tag = "1")]
        pub root_path: Option<String>,
        #[prost(message, repeated, tag = "2")]
        pub files: Vec<TextFileEntry>,
    }

    /// `mg.protocol.download_install_state.DownloadInstallState` (`uplay_install.state`, a bare protobuf).
    #[derive(Clone, PartialEq, Message)]
    pub struct DownloadInstallState {
        /// Upper-case hex SHA1 of the installed manifest's compressed payload.
        #[prost(string, optional, tag = "1")]
        pub manifest_sha1: Option<String>,
        #[prost(uint32, optional, tag = "2")]
        pub version: Option<u32>,
        #[prost(string, optional, tag = "3")]
        pub selected_language: Option<String>,
        #[prost(message, repeated, tag = "4")]
        pub licenses: Vec<License>,
        #[prost(message, repeated, tag = "5")]
        pub installers: Vec<Installer>,
        #[prost(message, repeated, tag = "6")]
        pub chunks: Vec<Chunk>,
        #[prost(string, optional, tag = "10")]
        pub downloading_sha1: Option<String>,
        #[prost(string, optional, tag = "11")]
        pub shortcut_name: Option<String>,
        #[prost(message, repeated, tag = "13")]
        pub shortcuts: Vec<Shortcut>,
        #[prost(message, repeated, tag = "15")]
        pub registry_entries: Vec<RegistryEntry>,
        #[prost(string, repeated, tag = "17")]
        pub languages: Vec<String>,
        #[prost(string, repeated, tag = "18")]
        pub downloading_languages: Vec<String>,
        #[prost(bool, optional, tag = "19")]
        pub patch_required: Option<bool>,
        #[prost(uint64, optional, tag = "20")]
        pub bytes_downloaded_on_patch_start: Option<u64>,
        #[prost(uint64, optional, tag = "21")]
        pub required_bytes_downloaded_on_patch_start: Option<u64>,
        #[prost(string, optional, tag = "22")]
        pub game_name: Option<String>,
        #[prost(message, optional, tag = "23")]
        pub readme_files: Option<TextFileList>,
        #[prost(message, optional, tag = "24")]
        pub manual_files: Option<TextFileList>,
        #[prost(string, optional, tag = "25")]
        pub game_version: Option<String>,
        #[prost(string, repeated, tag = "26")]
        pub installed_languages: Vec<String>,
        #[prost(uint32, repeated, packed = "false", tag = "27")]
        pub installed_addons: Vec<u32>,
        #[prost(uint32, optional, tag = "28")]
        pub uplay_id: Option<u32>,
        #[prost(bool, optional, tag = "29")]
        pub invalidate_game_token_required: Option<bool>,
        #[prost(bool, optional, tag = "30")]
        pub epic_run_installation: Option<bool>,
        #[prost(bool, optional, tag = "31")]
        pub force_check_licenses_on_next_launch: Option<bool>,
        /// Windows FILETIME.
        #[prost(uint64, optional, tag = "32")]
        pub install_date: Option<u64>,
    }

    impl DownloadInstallState {
        /// Whether the state marks chunk `id` downloaded; `None` if the state doesn't list it.
        pub fn chunk_downloaded(&self, id: u32) -> Option<bool> {
            self.chunks.iter().find(|c| c.chunk_id == id).map(|c| c.is_downloaded)
        }
    }
}

pub use state::DownloadInstallState;

/// Parse `uplay_install.state`.
pub fn parse_install_state(bytes: &[u8]) -> Result<DownloadInstallState, ManifestError> {
    DownloadInstallState::decode(bytes).map_err(ManifestError::Protobuf)
}

pub fn read_install_state(path: &Path) -> Result<DownloadInstallState, ManifestError> {
    parse_install_state(&std::fs::read(path)?)
}

// ───────────────────────────── writing (tests, and later the installer) ─────────────────────────────

/// Build a `.manifest` container around `manifest` (zlib level 9, like the launcher's `78 DA`) with `signature`
/// base64-encoded. The launcher's signature can't be produced here; installs written by daisy carry whatever
/// signature the CDN manifest had.
pub fn encode_container(manifest: &Manifest, signature: &[u8]) -> Vec<u8> {
    use std::io::Write;
    let mut z = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::best());
    z.write_all(&manifest.encode_to_vec()).expect("writing to a Vec cannot fail");
    let payload = z.finish().expect("writing to a Vec cannot fail");
    let sig = base64::engine::general_purpose::STANDARD.encode(signature);
    let mut out = Vec::with_capacity(HEADER_LEN + sig.len() + payload.len());
    out.extend_from_slice(&CONTAINER_VERSION.to_le_bytes());
    out.extend_from_slice(&(sig.len() as u32).to_le_bytes());
    out.extend_from_slice(&(payload.len() as u32).to_le_bytes());
    out.extend_from_slice(sig.as_bytes());
    out.extend_from_slice(&payload);
    out
}
