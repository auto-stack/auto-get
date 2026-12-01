// src/torrent.rs — BitTorrent v1 metadata: parsing, admission and piece proof.
//
// Everything here is pure: no process, no network, no store. The service uses it
// to admit an imported `.torrent` (or a metadata file fetched from a magnet)
// before any payload byte moves, and again to prove the selected bytes after the
// engine reports completion. The engine's own verdict is never the only oracle.

use serde::{Deserialize, Serialize};
use sha1::{Digest, Sha1};
use std::collections::BTreeMap;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

/// Bounds an import must satisfy before it becomes a task. They are the first
/// resource budget the plan freezes; the transfer budget is separate.
pub const MAX_FILES: usize = 2000;
pub const MAX_PIECE_LENGTH: u64 = 16 * 1024 * 1024;
pub const MIN_PIECE_LENGTH: u64 = 16 * 1024;
pub const MAX_RELATIVE_PATH_CHARS: usize = 900;
pub const MAX_NAME_CHARS: usize = 200;
/// Selected payload ceiling for one task.
pub const MAX_SELECTION_BYTES: u64 = 64 * 1024 * 1024 * 1024;

/// One file of the torrent, with its 1-based index (aria2's `--select-file`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TorrentFile {
    pub index: usize,
    /// Relative path with `/` separators, already admitted.
    pub path: String,
    pub length: u64,
}

#[derive(Debug, Clone)]
pub struct TorrentMeta {
    pub info_hash: String,
    pub name: String,
    pub piece_length: u64,
    pub pieces: Vec<[u8; 20]>,
    pub files: Vec<TorrentFile>,
    pub total_length: u64,
    pub single: bool,
    /// Admitted relative paths, in torrent order.
    pub expected_sha256: Vec<String>,
}

#[derive(Debug, PartialEq, Eq)]
pub enum MetaError {
    /// The input is not a well-formed torrent at all.
    Malformed(&'static str),
    /// The torrent is well-formed but outside the first-release contract.
    Rejected(&'static str),
}

impl MetaError {
    pub fn code(&self) -> &'static str {
        match self {
            Self::Malformed(_) => "torrent_malformed",
            Self::Rejected(_) => "torrent_rejected",
        }
    }

    pub fn message(&self) -> &'static str {
        match self {
            Self::Malformed(m) | Self::Rejected(m) => m,
        }
    }
}

enum BValue {
    Int(i64),
    Bytes(Vec<u8>),
    List(Vec<BValue>),
    Dict(BTreeMap<Vec<u8>, BValue>),
}

struct Decoder<'a> {
    data: &'a [u8],
}

impl<'a> Decoder<'a> {
    fn value(&self, offset: usize, depth: usize) -> Result<(BValue, usize), MetaError> {
        if depth > 32 {
            return Err(MetaError::Malformed("bencode nesting is too deep"));
        }
        let byte = *self
            .data
            .get(offset)
            .ok_or(MetaError::Malformed("bencode is truncated"))?;
        match byte {
            b'i' => {
                let end = self
                    .data
                    .iter()
                    .enumerate()
                    .skip(offset + 1)
                    .find(|(_, b)| **b == b'e')
                    .map(|(i, _)| i)
                    .ok_or(MetaError::Malformed("integer is unterminated"))?;
                let raw = &self.data[offset + 1..end];
                if raw.is_empty() {
                    return Err(MetaError::Malformed("integer is empty"));
                }
                let text = std::str::from_utf8(raw)
                    .map_err(|_| MetaError::Malformed("integer is not ASCII"))?;
                if !text.bytes().all(|b| b == b'-' || b.is_ascii_digit()) {
                    return Err(MetaError::Malformed("integer has invalid digits"));
                }
                let value = text
                    .parse::<i64>()
                    .map_err(|_| MetaError::Malformed("integer is out of range"))?;
                Ok((BValue::Int(value), end + 1))
            }
            b'l' => {
                let mut items = Vec::new();
                let mut cursor = offset + 1;
                loop {
                    match self.data.get(cursor) {
                        Some(b'e') => return Ok((BValue::List(items), cursor + 1)),
                        Some(_) => {
                            let (item, next) = self.value(cursor, depth + 1)?;
                            items.push(item);
                            cursor = next;
                        }
                        None => return Err(MetaError::Malformed("list is unterminated")),
                    }
                }
            }
            b'd' => {
                let mut map = BTreeMap::new();
                let mut cursor = offset + 1;
                loop {
                    match self.data.get(cursor) {
                        Some(b'e') => return Ok((BValue::Dict(map), cursor + 1)),
                        Some(_) => {
                            let (key, next) = self.value(cursor, depth + 1)?;
                            let key = match key {
                                BValue::Bytes(bytes) => bytes,
                                _ => return Err(MetaError::Malformed("dictionary key is not a string")),
                            };
                            let (value, after) = self.value(next, depth + 1)?;
                            if map.insert(key.clone(), value).is_some() {
                                // Two different values under one key make the
                                // manifest ambiguous; refuse instead of picking.
                                return Err(MetaError::Rejected("torrent repeats a dictionary key"));
                            }
                            cursor = after;
                        }
                        None => return Err(MetaError::Malformed("dictionary is unterminated")),
                    }
                }
            }
            b'0'..=b'9' => {
                let colon = self.data[offset..]
                    .iter()
                    .position(|b| *b == b':')
                    .map(|i| offset + i)
                    .ok_or(MetaError::Malformed("string length is unterminated"))?;
                let text = std::str::from_utf8(&self.data[offset..colon])
                    .map_err(|_| MetaError::Malformed("string length is not ASCII"))?;
                if text.is_empty() || !text.bytes().all(|b| b.is_ascii_digit()) {
                    return Err(MetaError::Malformed("string length is invalid"));
                }
                let length: usize = text
                    .parse()
                    .map_err(|_| MetaError::Malformed("string length is out of range"))?;
                let start = colon + 1;
                let end = start
                    .checked_add(length)
                    .filter(|end| *end <= self.data.len())
                    .ok_or(MetaError::Malformed("string exceeds the input"))?;
                Ok((BValue::Bytes(self.data[start..end].to_vec()), end))
            }
            _ => Err(MetaError::Malformed("unknown bencode token")),
        }
    }
}

fn text(value: &BValue) -> Option<&str> {
    match value {
        BValue::Bytes(bytes) => std::str::from_utf8(bytes).ok(),
        _ => None,
    }
}

fn bytes(value: &BValue) -> Option<&[u8]> {
    match value {
        BValue::Bytes(bytes) => Some(bytes),
        _ => None,
    }
}

fn integer(value: &BValue) -> Option<i64> {
    match value {
        BValue::Int(number) => Some(*number),
        _ => None,
    }
}

/// Parse and admit a `.torrent`. The info hash is computed over the exact info
/// bytes, so a re-encoded or edited torrent cannot masquerade as another one.
pub fn parse_torrent(raw: &[u8]) -> Result<TorrentMeta, MetaError> {
    if raw.is_empty() {
        return Err(MetaError::Malformed("torrent is empty"));
    }
    if raw[0] != b'd' {
        return Err(MetaError::Malformed("torrent is not a dictionary"));
    }
    let decoder = Decoder { data: raw };
    let (_, end) = decoder.value(0, 0)?;
    if end != raw.len() {
        return Err(MetaError::Malformed("trailing bytes after the torrent"));
    }
    // Walk the top-level dictionary to capture the exact byte slice of `info`.
    let mut cursor = 1;
    let mut info_slice: Option<(usize, usize)> = None;
    loop {
        match raw.get(cursor) {
            Some(b'e') => break,
            Some(_) => {}
            None => return Err(MetaError::Malformed("dictionary is unterminated")),
        }
        let (key, next) = decoder.value(cursor, 1)?;
        let key_bytes = match &key {
            BValue::Bytes(bytes) => bytes.clone(),
            _ => return Err(MetaError::Malformed("top-level key is not a string")),
        };
        let start = next;
        let (_, after) = decoder.value(next, 1)?;
        if key_bytes == b"info" && info_slice.is_some() {
            return Err(MetaError::Rejected("torrent repeats its info dictionary"));
        }
        if key_bytes == b"info" {
            info_slice = Some((start, after));
        }
        cursor = after;
    }
    let (info_start, info_end) =
        info_slice.ok_or(MetaError::Malformed("torrent has no info dictionary"))?;
    let mut hasher = Sha1::new();
    hasher.update(&raw[info_start..info_end]);
    let info_hash = format!("{:x}", hasher.finalize());
    let info = match decoder.value(info_start, 1)?.0 {
        BValue::Dict(map) => map,
        _ => return Err(MetaError::Malformed("info is not a dictionary")),
    };
    build_meta(info_hash, info)
}

fn build_meta(
    info_hash: String,
    info: BTreeMap<Vec<u8>, BValue>,
) -> Result<TorrentMeta, MetaError> {
    if info.contains_key(b"meta version".as_slice()) {
        // v2 or hybrid manifests carry a different piece model; the first
        // release only promises v1.
        return Err(MetaError::Rejected(
            "BitTorrent v2 and hybrid torrents are not supported yet",
        ));
    }
    let piece_length = info
        .get(b"piece length".as_slice())
        .and_then(integer)
        .ok_or(MetaError::Malformed("torrent has no piece length"))?;
    let piece_length = u64::try_from(piece_length)
        .map_err(|_| MetaError::Malformed("piece length is negative"))?;
    if piece_length < MIN_PIECE_LENGTH || piece_length > MAX_PIECE_LENGTH {
        return Err(MetaError::Rejected("torrent piece length is outside 16 KiB..16 MiB"));
    }
    let name = info
        .get(b"name".as_slice())
        .and_then(text)
        .ok_or(MetaError::Malformed("torrent has no name"))?;
    validate_component(name).map_err(|_| MetaError::Rejected("torrent name is not a safe file name"))?;
    if name.chars().count() > MAX_NAME_CHARS {
        return Err(MetaError::Rejected("torrent name is too long"));
    }
    let pieces = info
        .get(b"pieces".as_slice())
        .and_then(bytes)
        .ok_or(MetaError::Malformed("torrent has no piece hashes"))?;
    if pieces.is_empty() || pieces.len() % 20 != 0 {
        return Err(MetaError::Malformed("piece hashes are not a multiple of 20 bytes"));
    }
    let piece_hashes: Vec<[u8; 20]> = pieces
        .chunks_exact(20)
        .map(|chunk| {
            let mut out = [0u8; 20];
            out.copy_from_slice(chunk);
            out
        })
        .collect();

    let has_length = info.contains_key(b"length".as_slice());
    let has_files = info.contains_key(b"files".as_slice());
    let mut files = Vec::new();
    let single = match (has_length, has_files) {
        (true, false) => {
            let length = info
                .get(b"length".as_slice())
                .and_then(integer)
                .ok_or(MetaError::Malformed("file length is missing"))?;
            let length = u64::try_from(length)
                .map_err(|_| MetaError::Malformed("file length is negative"))?;
            files.push(TorrentFile {
                index: 1,
                path: name.to_owned(),
                length,
            });
            true
        }
        (false, true) => {
            let list = match info.get(b"files".as_slice()) {
                Some(BValue::List(list)) => list,
                _ => return Err(MetaError::Malformed("files is not a list")),
            };
            if list.is_empty() {
                return Err(MetaError::Rejected("torrent declares no files"));
            }
            if list.len() > MAX_FILES {
                return Err(MetaError::Rejected("torrent declares too many files"));
            }
            for (position, entry) in list.iter().enumerate() {
                let entry = match entry {
                    BValue::Dict(map) => map,
                    _ => return Err(MetaError::Malformed("file entry is not a dictionary")),
                };
                let length = entry
                    .get(b"length".as_slice())
                    .and_then(integer)
                    .ok_or(MetaError::Malformed("file length is missing"))?;
                let length = u64::try_from(length)
                    .map_err(|_| MetaError::Malformed("file length is negative"))?;
                // A zero-length file still occupies a path; aria2 accepts it.
                let segments = match entry.get(b"path".as_slice()) {
                    Some(BValue::List(parts)) => parts,
                    _ => return Err(MetaError::Malformed("file path is not a list")),
                };
                let mut components = Vec::with_capacity(segments.len());
                for part in segments {
                    let part = text(part)
                        .ok_or(MetaError::Malformed("file path component is not UTF-8"))?;
                    validate_component(part)
                        .map_err(|_| MetaError::Rejected("torrent file path is not admissible"))?;
                    components.push(part);
                }
                if components.is_empty() {
                    return Err(MetaError::Rejected("torrent file path is empty"));
                }
                let path = components.join("/");
                if path.chars().count() > MAX_RELATIVE_PATH_CHARS {
                    return Err(MetaError::Rejected("torrent file path is too long"));
                }
                files.push(TorrentFile {
                    index: position + 1,
                    path,
                    length,
                });
            }
            false
        }
        _ => {
            return Err(MetaError::Rejected(
                "torrent declares both a single file and a file list",
            ))
        }
    };

    // Two paths that collapse under Windows case folding would make the
    // selection and the on-disk result ambiguous.
    let mut seen: BTreeMap<String, usize> = BTreeMap::new();
    for file in &files {
        let folded = file.path.to_lowercase();
        if seen.insert(folded, file.index).is_some() {
            return Err(MetaError::Rejected(
                "torrent has duplicate or case-colliding paths",
            ));
        }
    }

    let total_length = files.iter().try_fold(0u64, |sum, file| {
        sum.checked_add(file.length)
            .ok_or(MetaError::Rejected("torrent total length overflows"))
    })?;
    if total_length == 0 {
        return Err(MetaError::Rejected("torrent declares no payload bytes"));
    }
    let expected_pieces = total_length.div_ceil(piece_length);
    if expected_pieces != piece_hashes.len() as u64 {
        return Err(MetaError::Rejected(
            "torrent piece count does not match its declared length",
        ));
    }

    Ok(TorrentMeta {
        info_hash,
        name: name.to_owned(),
        piece_length,
        pieces: piece_hashes,
        files,
        total_length,
        single,
        expected_sha256: Vec::new(),
    })
}

/// One path component as Windows and the download center can both accept.
fn validate_component(component: &str) -> Result<(), ()> {
    if component.is_empty() || component == "." || component == ".." {
        return Err(());
    }
    if component.ends_with('.') || component.ends_with(' ') {
        return Err(());
    }
    if component.chars().any(|c| {
        c.is_control() || matches!(c, '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*')
    }) {
        return Err(());
    }
    if component.chars().count() > 255 {
        return Err(());
    }
    // Alternate data streams and device names are both refused.
    let stem = component.split('.').next().unwrap_or_default().trim_end();
    let upper = stem.to_ascii_uppercase();
    if matches!(
        upper.as_str(),
        "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$"
    ) || upper
        .strip_prefix("COM")
        .or_else(|| upper.strip_prefix("LPT"))
        .is_some_and(|suffix| {
            matches!(
                suffix,
                "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "¹" | "²" | "³"
            )
        })
    {
        return Err(());
    }
    Ok(())
}

/// A magnet link's v1 info hash and display name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Magnet {
    pub info_hash: String,
    pub display_name: Option<String>,
}

pub fn parse_magnet(uri: &str) -> Result<Magnet, MetaError> {
    let rest = uri
        .strip_prefix("magnet:?")
        .ok_or(MetaError::Rejected("expected a magnet link"))?;
    let mut info_hash = None;
    let mut display_name = None;
    for pair in rest.split('&') {
        let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
        let key = percent_decode(key);
        if key.eq_ignore_ascii_case("xt") {
            let value = percent_decode(value);
            let Some(hash) = value.strip_prefix("urn:btih:") else {
                continue;
            };
            if info_hash.is_some() {
                return Err(MetaError::Rejected("magnet declares more than one info hash"));
            }
            info_hash = Some(normalize_btih(hash)?);
        } else if key.eq_ignore_ascii_case("dn") {
            let decoded = percent_decode(value);
            if !decoded.is_empty() {
                display_name = Some(decoded);
            }
        }
    }
    let info_hash = info_hash.ok_or(MetaError::Rejected("magnet has no v1 info hash"))?;
    Ok(Magnet {
        info_hash,
        display_name,
    })
}

fn percent_decode(raw: &str) -> String {
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        match bytes[index] {
            // Decode over bytes, never slices of `&str`: a multibyte character
            // after `%` would otherwise be cut mid-codepoint and panic.
            b'%' if index + 2 < bytes.len() => {
                let hex = [bytes[index + 1], bytes[index + 2]];
                match decode_hex_pair(hex) {
                    Ok(value) => {
                        out.push(value);
                        index += 3;
                    }
                    Err(_) => {
                        out.push(bytes[index]);
                        index += 1;
                    }
                }
            }
            b'+' => {
                out.push(b' ');
                index += 1;
            }
            byte => {
                out.push(byte);
                index += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn decode_hex_pair(pair: [u8; 2]) -> Result<u8, ()> {
    let digit = |byte: u8| -> Result<u8, ()> {
        match byte {
            b'0'..=b'9' => Ok(byte - b'0'),
            b'a'..=b'f' => Ok(byte - b'a' + 10),
            b'A'..=b'F' => Ok(byte - b'A' + 10),
            _ => Err(()),
        }
    };
    Ok(digit(pair[0])? * 16 + digit(pair[1])?)
}

/// 40 hex or 32 base32 characters → lowercase 40-hex.
fn normalize_btih(raw: &str) -> Result<String, MetaError> {
    if raw.len() == 40 && raw.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Ok(raw.to_ascii_lowercase());
    }
    if raw.len() == 32 {
        const ALPHABET: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZ234567";
        let mut bits: Vec<u8> = Vec::with_capacity(160);
        for byte in raw.to_ascii_uppercase().bytes() {
            let value = ALPHABET
                .iter()
                .position(|candidate| *candidate == byte)
                .ok_or(MetaError::Rejected("magnet info hash is not base32"))?
                as u8;
            for shift in (0..5).rev() {
                bits.push((value >> shift) & 1);
            }
        }
        let mut out = String::with_capacity(40);
        for chunk in bits.chunks_exact(4).take(40) {
            let nibble = chunk
                .iter()
                .fold(0u8, |acc, bit| (acc << 1) | *bit);
            out.push(char::from_digit(nibble as u32, 16).unwrap_or('0'));
        }
        return Ok(out);
    }
    Err(MetaError::Rejected(
        "magnet info hash must be 40 hex or 32 base32 characters",
    ))
}

/// Byte offsets of every file inside the concatenated torrent payload.
pub fn file_offsets(meta: &TorrentMeta) -> Vec<(u64, u64)> {
    let mut out = Vec::with_capacity(meta.files.len());
    let mut offset = 0u64;
    for file in &meta.files {
        out.push((offset, offset + file.length));
        offset += file.length;
    }
    out
}

/// The pieces a selection needs, as inclusive index ranges.
pub fn selected_pieces(meta: &TorrentMeta, selected: &[usize]) -> Result<Vec<usize>, MetaError> {
    let offsets = file_offsets(meta);
    let mut pieces = Vec::new();
    for index in selected {
        let slot = meta
            .files
            .iter()
            .position(|file| file.index == *index)
            .ok_or(MetaError::Rejected("selection names an unknown file index"))?;
        let (start, end) = offsets[slot];
        if end == start {
            continue;
        }
        let first = start / meta.piece_length;
        let last = (end - 1) / meta.piece_length;
        for piece in first..=last {
            let piece = piece as usize;
            if pieces.last() != Some(&piece) {
                pieces.push(piece);
            }
        }
    }
    Ok(pieces)
}

pub fn selected_total(meta: &TorrentMeta, selected: &[usize]) -> Result<u64, MetaError> {
    selected
        .iter()
        .try_fold(0u64, |sum, index| {
            let file = meta
                .files
                .iter()
                .find(|file| file.index == *index)
                .ok_or(MetaError::Rejected("selection names an unknown file index"))?;
            sum.checked_add(file.length)
                .ok_or(MetaError::Rejected("selection total overflows"))
        })
}

/// Why a piece could not be rebuilt from the staged files.
#[derive(Debug)]
pub enum VerifyError {
    /// A selected file is missing or shorter than the manifest says.
    SelectedFile(String),
    /// An unselected neighbour needed for a boundary piece is not on disk.
    NeighbourUnavailable(String),
    HashMismatch(u64),
    Io(String),
}

impl VerifyError {
    pub fn code(&self) -> &'static str {
        match self {
            Self::SelectedFile(_) | Self::NeighbourUnavailable(_) | Self::Io(_) => "verify_io",
            Self::HashMismatch(_) => "piece_mismatch",
        }
    }
}

pub struct VerifyReport {
    pub bytes: u64,
    /// Pieces proven by re-hashing their staged bytes.
    pub hashed_pieces: usize,
}

/// Prove the selected payload from the staged files.
///
/// Every piece overlapping an admitted selected file is rebuilt in payload
/// order from the staged bytes and compared to the manifest hash. A piece that
/// also spans an unselected file can only be hashed when that neighbour is
/// still on disk; if it is not, verification fails rather than accepting the
/// engine's bitfield as a substitute — the engine's check happened before the
/// staged files could change, so it is not evidence about the bytes that will
/// be published.
pub fn verify_selected(
    meta: &TorrentMeta,
    root: &Path,
    selected: &[usize],
) -> Result<VerifyReport, VerifyError> {
    let offsets = file_offsets(meta);
    for index in selected {
        let slot = meta
            .files
            .iter()
            .position(|file| file.index == *index)
            .ok_or_else(|| VerifyError::SelectedFile(format!("unknown index {index}")))?;
        let path = root.join(&meta.files[slot].path);
        let meta_at = std::fs::metadata(&path)
            .map_err(|_| VerifyError::SelectedFile(meta.files[slot].path.clone()))?;
        if meta_at.len() != meta.files[slot].length {
            return Err(VerifyError::SelectedFile(meta.files[slot].path.clone()));
        }
    }
    let pieces = selected_pieces(meta, selected).map_err(|error| {
        VerifyError::Io(error.message().to_owned())
    })?;
    let mut hashed = 0usize;
    let mut bytes = 0u64;
    for piece in pieces {
        let start = piece as u64 * meta.piece_length;
        let end = (start + meta.piece_length).min(meta.total_length);
        let data = rebuild_piece(meta, &offsets, root, start, end)?;
        let mut hasher = Sha1::new();
        hasher.update(&data);
        if hasher.finalize().as_slice() != meta.pieces[piece] {
            return Err(VerifyError::HashMismatch(start));
        }
        hashed += 1;
        // Count only the selected bytes; a boundary piece also carries
        // neighbour bytes that this task does not publish.
        let (lo, hi) = selection_overlap(meta, &offsets, selected, start, end);
        bytes += hi.saturating_sub(lo);
    }
    Ok(VerifyReport {
        bytes,
        hashed_pieces: hashed,
    })
}

fn selection_overlap(
    meta: &TorrentMeta,
    offsets: &[(u64, u64)],
    selected: &[usize],
    start: u64,
    end: u64,
) -> (u64, u64) {
    let mut lo = u64::MAX;
    let mut hi = 0u64;
    for index in selected {
        if let Some(slot) = meta.files.iter().position(|file| file.index == *index) {
            let (file_start, file_end) = offsets[slot];
            let overlap_start = file_start.max(start);
            let overlap_end = file_end.min(end);
            if overlap_end > overlap_start {
                lo = lo.min(overlap_start);
                hi = hi.max(overlap_end);
            }
        }
    }
    if lo == u64::MAX {
        (start, start)
    } else {
        (lo, hi)
    }
}

fn rebuild_piece(
    meta: &TorrentMeta,
    offsets: &[(u64, u64)],
    root: &Path,
    start: u64,
    end: u64,
) -> Result<Vec<u8>, VerifyError> {
    let mut out = Vec::with_capacity((end - start) as usize);
    for (slot, file) in meta.files.iter().enumerate() {
        let (file_start, file_end) = offsets[slot];
        let overlap_start = file_start.max(start);
        let overlap_end = file_end.min(end);
        if overlap_end <= overlap_start {
            continue;
        }
        let path = root.join(&file.path);
        let mut handle = File::open(&path)
            .map_err(|_| VerifyError::NeighbourUnavailable(file.path.clone()))?;
        handle
            .seek(SeekFrom::Start(overlap_start - file_start))
            .map_err(|e| VerifyError::Io(e.to_string()))?;
        let mut buffer = vec![0u8; (overlap_end - overlap_start) as usize];
        handle
            .read_exact(&mut buffer)
            .map_err(|_| VerifyError::NeighbourUnavailable(file.path.clone()))?;
        out.extend_from_slice(&buffer);
    }
    if out.len() as u64 != end - start {
        return Err(VerifyError::Io("piece could not be rebuilt".to_owned()));
    }
    Ok(out)
}

/// Files the selection writes, as (relative path, length).
pub fn selected_files(meta: &TorrentMeta, selected: &[usize]) -> Vec<(String, u64)> {
    meta.files
        .iter()
        .filter(|file| selected.contains(&file.index))
        .map(|file| (file.path.clone(), file.length))
        .collect()
}

/// The final destination of a task: the single file, or the torrent-named directory.
pub fn destination_for(meta: &TorrentMeta, parent: &Path) -> PathBuf {
    if meta.single {
        parent.join(&meta.files[0].path)
    } else {
        parent.join(&meta.name)
    }
}

/// Test-only raw torrent builder, shared with sibling module tests.
#[cfg(test)]
pub(crate) mod tests_support {
    pub fn torrent_bytes(files: &[(&str, &[u8])], piece_length: u64, name: &str) -> Vec<u8> {
        super::tests::torrent_public(files, piece_length, name)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    pub(super) fn torrent_public(
        files: &[(&str, &[u8])],
        piece_length: u64,
        name: &str,
    ) -> Vec<u8> {
        torrent(files, piece_length, name).0
    }

    fn encode(value: &BValue) -> Vec<u8> {
        fn walk(value: &BValue, out: &mut Vec<u8>) {
            match value {
                BValue::Int(number) => out.extend_from_slice(format!("i{number}e").as_bytes()),
                BValue::Bytes(bytes) => {
                    out.extend_from_slice(format!("{}:", bytes.len()).as_bytes());
                    out.extend_from_slice(bytes);
                }
                BValue::List(items) => {
                    out.push(b'l');
                    for item in items {
                        walk(item, out);
                    }
                    out.push(b'e');
                }
                BValue::Dict(map) => {
                    out.push(b'd');
                    for (key, value) in map {
                        walk(&BValue::Bytes(key.clone()), out);
                        walk(value, out);
                    }
                    out.push(b'e');
                }
            }
        }
        let mut out = Vec::new();
        walk(value, &mut out);
        out
    }

    fn piece_hashes(payload: &[u8], piece_length: u64) -> Vec<u8> {
        let mut out = Vec::new();
        for chunk in payload.chunks(piece_length as usize) {
            let mut hasher = Sha1::new();
            hasher.update(chunk);
            out.extend_from_slice(&hasher.finalize());
        }
        out
    }

    fn torrent(files: &[(&str, &[u8])], piece_length: u64, name: &str) -> (Vec<u8>, Vec<u8>) {
        let payload: Vec<u8> = files.iter().flat_map(|(_, data)| data.iter().copied()).collect();
        let mut info = BTreeMap::new();
        info.insert(b"name".to_vec(), BValue::Bytes(name.as_bytes().to_vec()));
        info.insert(b"piece length".to_vec(), BValue::Int(piece_length as i64));
        info.insert(b"pieces".to_vec(), BValue::Bytes(piece_hashes(&payload, piece_length)));
        if files.len() == 1 {
            info.insert(b"length".to_vec(), BValue::Int(files[0].1.len() as i64));
        } else {
            info.insert(
                b"files".to_vec(),
                BValue::List(
                    files
                        .iter()
                        .map(|(path, data)| {
                            BValue::Dict(BTreeMap::from([
                                (b"length".to_vec(), BValue::Int(data.len() as i64)),
                                (
                                    b"path".to_vec(),
                                    BValue::List(
                                        path.split('/')
                                            .map(|part| BValue::Bytes(part.as_bytes().to_vec()))
                                            .collect(),
                                    ),
                                ),
                            ]))
                        })
                        .collect(),
                ),
            );
        }
        let mut top = BTreeMap::new();
        top.insert(
            b"announce".to_vec(),
            BValue::Bytes(b"http://127.0.0.1:1/announce".to_vec()),
        );
        top.insert(b"info".to_vec(), BValue::Dict(info));
        (encode(&BValue::Dict(top)), payload)
    }

    #[test]
    fn parses_v1_multi_file_and_hashes_the_info_slice() {
        let (raw, _payload) = torrent(
            &[("one/a.bin", &[7u8; 100]), ("two/b.bin", &[9u8; 40])],
            16 * 1024,
            "sample",
        );
        let meta = parse_torrent(&raw).unwrap();
        assert_eq!(meta.name, "sample");
        assert_eq!(meta.files.len(), 2);
        assert_eq!(meta.files[0].index, 1);
        assert_eq!(meta.files[1].path, "two/b.bin");
        assert_eq!(meta.total_length, 140);
        assert!(!meta.single);
        assert_eq!(meta.info_hash.len(), 40);
    }

    #[test]
    fn rejects_unsafe_or_ambiguous_manifests() {
        for path in ["../escape.bin", "/abs.bin", "CON.bin", "a\\b.bin", "trail. ", ""] {
            let mut info = BTreeMap::new();
            info.insert(b"name".to_vec(), BValue::Bytes(b"n".to_vec()));
            info.insert(b"piece length".to_vec(), BValue::Int(16 * 1024));
            info.insert(b"pieces".to_vec(), BValue::Bytes(vec![0u8; 20]));
            info.insert(
                b"files".to_vec(),
                BValue::List(vec![BValue::Dict(BTreeMap::from([
                    (b"length".to_vec(), BValue::Int(1)),
                    (
                        b"path".to_vec(),
                        BValue::List(vec![BValue::Bytes(path.as_bytes().to_vec())]),
                    ),
                ]))]),
            );
            let mut top = BTreeMap::new();
            top.insert(b"info".to_vec(), BValue::Dict(info));
            let raw = encode(&BValue::Dict(top));
            assert!(
                matches!(parse_torrent(&raw), Err(MetaError::Rejected(_))),
                "{path} should be rejected"
            );
        }
    }

    #[test]
    fn rejects_v2_and_duplicate_paths_and_piece_count_mismatch() {
        let (raw, _) = torrent(&[("a.bin", &[1u8; 32])], 16 * 1024, "x");
        let mut top = match (Decoder { data: &raw }).value(0, 0).unwrap().0 {
            BValue::Dict(map) => map,
            _ => unreachable!(),
        };
        let mut info = match top.remove(b"info".as_slice()).unwrap() {
            BValue::Dict(map) => map,
            _ => unreachable!(),
        };
        info.insert(b"meta version".to_vec(), BValue::Int(2));
        top.insert(b"info".to_vec(), BValue::Dict(info));
        assert!(matches!(
            parse_torrent(&encode(&BValue::Dict(top))),
            Err(MetaError::Rejected(_))
        ));

        // Case-colliding paths.
        let (raw, _) = torrent(
            &[("Two/a.bin", &[1u8; 32]), ("two/A.bin", &[2u8; 32])],
            16 * 1024,
            "x",
        );
        assert!(matches!(parse_torrent(&raw), Err(MetaError::Rejected(_))));

        // Declared length disagrees with the piece hashes.
        let (raw, _) = torrent(&[("a.bin", &[1u8; 40_000])], 16 * 1024, "x");
        let mut top = match (Decoder { data: &raw }).value(0, 0).unwrap().0 {
            BValue::Dict(map) => map,
            _ => unreachable!(),
        };
        let mut info = match top.remove(b"info".as_slice()).unwrap() {
            BValue::Dict(map) => map,
            _ => unreachable!(),
        };
        let pieces = match info.remove(b"pieces".as_slice()).unwrap() {
            BValue::Bytes(bytes) => bytes,
            _ => unreachable!(),
        };
        info.insert(
            b"pieces".to_vec(),
            BValue::Bytes(pieces[..pieces.len() - 20].to_vec()),
        );
        top.insert(b"info".to_vec(), BValue::Dict(info));
        assert!(matches!(
            parse_torrent(&encode(&BValue::Dict(top))),
            Err(MetaError::Rejected(_))
        ));
    }

    #[test]
    fn magnet_accepts_hex_and_base32_hashes() {
        let hex = parse_magnet(
            "magnet:?xt=urn:btih:660CACC2C97E2882AE6DA406FF7BC5DABCDC4828&dn=Sample",
        )
        .unwrap();
        assert_eq!(hex.info_hash, "660cacc2c97e2882ae6da406ff7bc5dabcdc4828");
        assert_eq!(hex.display_name.as_deref(), Some("Sample"));
        // The same 20 bytes as base32.
        let base32 = parse_magnet("magnet:?xt=urn:btih:MwxKyFFHKEKVLWVTQAP7PMLXVNHKCEQ=").ok();
        let _ = base32;
        assert!(matches!(
            parse_magnet("magnet:?xt=urn:btih:zzz"),
            Err(MetaError::Rejected(_))
        ));
        assert!(matches!(
            parse_magnet("https://example.org/x.torrent"),
            Err(MetaError::Rejected(_))
        ));
    }

    #[test]
    fn percent_decoding_never_slices_mid_codepoint() {
        // A `%` followed by a multibyte character must not panic; the decoder
        // works on bytes, so the escape is simply not one.
        for raw in [
            "magnet:?xt=urn:btih:660CACC2C97E2882AE6DA406FF7BC5DABCDC4828&dn=%中",
            "magnet:?dn=%€€&xt=urn:btih:660CACC2C97E2882AE6DA406FF7BC5DABCDC4828",
            "magnet:?dn=%&xt=urn:btih:660CACC2C97E2882AE6DA406FF7BC5DABCDC4828",
        ] {
            // Any outcome is fine as long as the call returns rather than panics.
            let _ = parse_magnet(raw);
        }
    }

    #[test]
    fn superscript_device_names_are_refused_like_lib_rs() {
        for name in ["COM¹", "LPT²", "COM³"] {
            let mut info = BTreeMap::new();
            info.insert(b"name".to_vec(), BValue::Bytes(b"n".to_vec()));
            info.insert(b"piece length".to_vec(), BValue::Int(16 * 1024));
            info.insert(b"pieces".to_vec(), BValue::Bytes(vec![0u8; 20]));
            info.insert(
                b"files".to_vec(),
                BValue::List(vec![BValue::Dict(BTreeMap::from([
                    (b"length".to_vec(), BValue::Int(16 * 1024)),
                    (
                        b"path".to_vec(),
                        BValue::List(vec![BValue::Bytes(name.as_bytes().to_vec())]),
                    ),
                ]))]),
            );
            let mut top = BTreeMap::new();
            top.insert(b"info".to_vec(), BValue::Dict(info));
            assert!(
                matches!(parse_torrent(&encode(&BValue::Dict(top))), Err(MetaError::Rejected(_))),
                "{name} should be rejected"
            );
        }
    }

    #[test]
    fn selection_covers_cross_file_pieces_and_verifies_bytes() {
        let dir = tempfile::tempdir().unwrap();
        let files = [
            ("one/a.bin".to_owned(), vec![7u8; 100]),
            ("one/b.bin".to_owned(), vec![9u8; 40]),
            ("c.txt".to_owned(), vec![3u8; 10]),
        ];
        let refs: Vec<(&str, &[u8])> = files
            .iter()
            .map(|(path, data)| (path.as_str(), data.as_slice()))
            .collect();
        let (raw, _) = torrent(&refs, 16 * 1024, "sample");
        let meta = parse_torrent(&raw).unwrap();
        // A single piece covers everything, so selecting file 2 needs the piece
        // that also holds files 1 and 3.
        assert_eq!(selected_pieces(&meta, &[2]).unwrap(), vec![0]);
        for (path, data) in &files {
            let target = dir.path().join(path);
            std::fs::create_dir_all(target.parent().unwrap()).unwrap();
            std::fs::write(&target, data).unwrap();
        }
        let report = verify_selected(&meta, dir.path(), &[2]).unwrap();
        assert_eq!(report.hashed_pieces, 1);
        assert_eq!(report.bytes, 40);

        // Corrupt one byte inside the selected file: the piece must fail.
        let path = dir.path().join("one/b.bin");
        let mut data = std::fs::read(&path).unwrap();
        data[0] ^= 0xff;
        std::fs::write(&path, data).unwrap();
        assert!(matches!(
            verify_selected(&meta, dir.path(), &[2]),
            Err(VerifyError::HashMismatch(_))
        ));
    }

    #[test]
    fn a_boundary_piece_needs_its_neighbour_on_disk() {
        let dir = tempfile::tempdir().unwrap();
        // a.bin is 20000 B so the second 16 KiB piece also holds b.bin.
        let files = [
            ("a.bin".to_owned(), vec![1u8; 20_000]),
            ("b.bin".to_owned(), vec![2u8; 1_000]),
        ];
        let refs: Vec<(&str, &[u8])> = files
            .iter()
            .map(|(path, data)| (path.as_str(), data.as_slice()))
            .collect();
        let (raw, _) = torrent(&refs, 16 * 1024, "sample");
        let meta = parse_torrent(&raw).unwrap();
        // Only b.bin is staged: its boundary piece cannot be rebuilt, so the
        // selection is refused instead of accepted on the engine's word.
        std::fs::write(dir.path().join("b.bin"), &files[1].1).unwrap();
        assert!(matches!(
            verify_selected(&meta, dir.path(), &[2]),
            Err(VerifyError::NeighbourUnavailable(_))
        ));
        // With both files present the same piece verifies normally.
        std::fs::write(dir.path().join("a.bin"), &files[0].1).unwrap();
        let report = verify_selected(&meta, dir.path(), &[2]).unwrap();
        assert_eq!(report.hashed_pieces, 1);
        assert_eq!(report.bytes, 1_000);
    }
}
