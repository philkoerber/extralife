// SPDX-License-Identifier: MIT

//! Bounded, seek-based PS2 boot-file discovery in cooked ISO9660 images.
//!
//! Independently implemented from the ECMA-119 / ISO9660 primary-volume and
//! directory-record formats, using only Rust's standard library. This is a file
//! loader, NOT a CDVD device, BIOS boot implementation, or promise of playability.
//! The returned ELF still needs the core's full `load_elf` validation.
//!
//! Only 2048-byte logical blocks, a single volume, and contiguous file extents
//! are supported. Joliet/Rock Ridge names and directory system-use data are not
//! interpreted. Extended attributes, interleaving, multi-extent/associated files,
//! record-format files, and protected files are rejected. Primary identifiers
//! must be ASCII letters, digits, `_`, `-`, or `.`, with an optional ISO version
//! in 1..=32767. Lookup folds ASCII case and treats an omitted version as `;1`;
//! other versions must match explicitly. Ambiguous normalized names are errors.
//! Directory byte lengths may end in a partial logical block; records must fit
//! both the block and the declared directory length.
//!
//! Limits are 64 descriptors, 1 MiB per directory, 4096 records per directory,
//! 16384 records per lookup, 16 path components, 1024 path bytes, 16 KiB for
//! SYSTEM.CNF, and 32 MiB for any requested file (including the boot ELF).
//! Only descriptors, traversed directories, and requested file extents are read.
//! The reader must represent a stable image while this object is in use.

use std::collections::HashSet;
use std::fmt;
use std::io::{self, Read, Seek, SeekFrom};

const SECTOR_SIZE: usize = 2048;
const FIRST_DESCRIPTOR: u64 = 16;
const MAX_DESCRIPTORS: u64 = 64;
const MAX_DIRECTORY_BYTES: usize = 1024 * 1024;
const MAX_DIRECTORY_RECORDS: usize = 4096;
const MAX_LOOKUP_RECORDS: usize = 16384;
const MAX_PATH_DEPTH: usize = 16;
const MAX_PATH_BYTES: usize = 1024;
const MAX_CONFIG_BYTES: usize = 16 * 1024;
const MAX_FILE_BYTES: usize = 32 * 1024 * 1024;

/// Bytes discovered through SYSTEM.CNF, not yet installed or executed.
#[derive(Debug, PartialEq, Eq)]
pub struct BootExecutable {
    /// Trimmed BOOT2 value, retaining its spelling, device prefix, and version.
    /// This is a disc path, never a host filesystem path.
    pub boot_path: String,
    /// ELF-magic-checked bytes. Full ELF validation belongs to `load_elf`.
    pub elf: Vec<u8>,
    /// Optional, normalized `PAL` or `NTSC` metadata; it changes no hardware state.
    pub video_mode: Option<String>,
}

/// Invalid, unsupported, or resource-limited disc input.
#[derive(Debug)]
pub enum DiscError {
    Io(io::Error),
    InvalidIso(&'static str),
    Unsupported(&'static str),
    OutOfBounds {
        region: &'static str,
        offset: u64,
        size: u64,
        limit: u64,
    },
    LimitExceeded {
        resource: &'static str,
        size: u64,
        limit: u64,
    },
    InvalidPath(&'static str),
    NotFound(String),
    NotDirectory(String),
    IsDirectory(String),
    InvalidConfig(&'static str),
    InvalidElfMagic,
    AllocationFailed(&'static str),
}

impl fmt::Display for DiscError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(error) => write!(f, "disc I/O failed: {error}"),
            Self::InvalidIso(reason) => write!(f, "invalid ISO9660 image: {reason}"),
            Self::Unsupported(reason) => write!(f, "unsupported ISO9660 feature: {reason}"),
            Self::OutOfBounds {
                region,
                offset,
                size,
                limit,
            } => write!(
                f,
                "{region} at byte {offset} with length {size} exceeds byte boundary {limit}"
            ),
            Self::LimitExceeded {
                resource,
                size,
                limit,
            } => {
                write!(f, "{resource} size/count {size} exceeds limit {limit}")
            }
            Self::InvalidPath(reason) => write!(f, "invalid disc path: {reason}"),
            Self::NotFound(name) => write!(f, "disc path component not found: {name}"),
            Self::NotDirectory(name) => write!(f, "disc path component is not a directory: {name}"),
            Self::IsDirectory(name) => write!(f, "requested disc file is a directory: {name}"),
            Self::InvalidConfig(reason) => write!(f, "invalid SYSTEM.CNF: {reason}"),
            Self::InvalidElfMagic => f.write_str("BOOT2 file does not have ELF magic"),
            Self::AllocationFailed(resource) => write!(f, "could not allocate bounded {resource}"),
        }
    }
}

impl std::error::Error for DiscError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(error) => Some(error),
            _ => None,
        }
    }
}

impl From<io::Error> for DiscError {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Entry {
    extent: u32,
    size: u32,
    directory: bool,
}

#[derive(Debug, PartialEq, Eq)]
enum Identifier {
    Current,
    Parent,
    Name(String),
}

/// A seekable, cooked ISO9660 image. No image-sized allocation or host path access.
pub struct Iso9660<R: Read + Seek> {
    reader: R,
    image_len: u64,
    volume_len: u64,
    root: Entry,
}

impl<R: Read + Seek> Iso9660<R> {
    /// Find a primary volume descriptor and terminator in sectors 16..80.
    /// Validates the declared volume and root record against the actual length.
    /// Directory contents are validated when traversed, not eagerly read here.
    pub fn open(mut reader: R) -> Result<Self, DiscError> {
        let image_len = reader.seek(SeekFrom::End(0))?;
        let mut primary: Option<(u64, Entry)> = None;
        let mut descriptor = [0; SECTOR_SIZE];
        for sector in FIRST_DESCRIPTOR..FIRST_DESCRIPTOR + MAX_DESCRIPTORS {
            let offset = sector_offset(sector)?;
            let boundary = primary.as_ref().map_or(image_len, |(len, _)| *len);
            read_at(
                &mut reader,
                offset,
                &mut descriptor,
                boundary,
                "volume descriptor",
            )?;
            if &descriptor[1..6] != b"CD001" || descriptor[6] != 1 {
                return Err(DiscError::InvalidIso(
                    "descriptor must have CD001 signature and version 1",
                ));
            }
            match descriptor[0] {
                // These descriptors do not change the primary namespace.
                0 | 2 | 3 => {}
                1 => {
                    if primary.is_some() {
                        return Err(DiscError::InvalidIso("duplicate primary volume descriptor"));
                    }
                    let (volume_len, root) = parse_primary(&descriptor, image_len)?;
                    check_range(offset, SECTOR_SIZE as u64, volume_len, "primary descriptor")?;
                    primary = Some((volume_len, root));
                }
                255 => {
                    let (volume_len, root) = primary.ok_or(DiscError::InvalidIso(
                        "descriptor set has no primary volume descriptor",
                    ))?;
                    return Ok(Self {
                        reader,
                        image_len,
                        volume_len,
                        root,
                    });
                }
                _ => return Err(DiscError::Unsupported("unknown volume descriptor type")),
            }
        }
        Err(DiscError::LimitExceeded {
            resource: "volume descriptors (no terminator)",
            size: MAX_DESCRIPTORS + 1,
            limit: MAX_DESCRIPTORS,
        })
    }

    /// Read SYSTEM.CNF and its single BOOT2 target. BOOT2 must use `cdrom0:\...` or
    /// `cdrom0:/...`; no executable arguments, quotes, or host paths are accepted.
    pub fn boot_executable(&mut self) -> Result<BootExecutable, DiscError> {
        let config = self.read_file("SYSTEM.CNF;1", MAX_CONFIG_BYTES)?;
        let (boot_path, video_mode) = parse_config(&config)?;
        let elf = self.read_file(&boot_path, MAX_FILE_BYTES)?;
        if !elf.starts_with(b"\x7fELF") {
            return Err(DiscError::InvalidElfMagic);
        }
        Ok(BootExecutable {
            boot_path,
            elf,
            video_mode,
        })
    }

    /// Read one file with a caller-supplied limit, capped at 32 MiB even if the
    /// caller supplies a larger limit. Paths are disc-relative (`DIR/FILE;1`) or
    /// device-qualified (`cdrom0:\DIR\FILE;1`). Both separators are supported.
    /// Empty components, `.`/`..`, absolute host paths, and directory targets fail.
    pub fn read_file(&mut self, path: &str, limit: usize) -> Result<Vec<u8>, DiscError> {
        let components = parse_path(path, false)?;
        let mut directory = self.root;
        let mut parent = self.root;
        let mut visited = vec![self.root.extent];
        let mut remaining = MAX_LOOKUP_RECORDS;
        for (index, name) in components.iter().enumerate() {
            let entry = self.find_child(directory, parent, name, &mut remaining)?;
            if index + 1 == components.len() {
                if entry.directory {
                    return Err(DiscError::IsDirectory(name.clone()));
                }
                return self.read_extent(entry, limit.min(MAX_FILE_BYTES), "file bytes");
            }
            if !entry.directory {
                return Err(DiscError::NotDirectory(name.clone()));
            }
            if visited.contains(&entry.extent) {
                return Err(DiscError::InvalidIso("cyclic directory path"));
            }
            visited.push(entry.extent);
            parent = directory;
            directory = entry;
        }
        Err(DiscError::InvalidPath("empty path"))
    }

    fn read_extent(
        &mut self,
        entry: Entry,
        limit: usize,
        resource: &'static str,
    ) -> Result<Vec<u8>, DiscError> {
        check_limit(u64::from(entry.size), limit, resource)?;
        let offset = sector_offset(u64::from(entry.extent))?;
        check_range(offset, u64::from(entry.size), self.volume_len, resource)?;
        check_range(offset, u64::from(entry.size), self.image_len, resource)?;
        // Conversion and allocation follow all size and range checks.
        let size =
            usize::try_from(entry.size).map_err(|_| DiscError::AllocationFailed(resource))?;
        let mut bytes = Vec::new();
        bytes
            .try_reserve_exact(size)
            .map_err(|_| DiscError::AllocationFailed(resource))?;
        bytes.resize(size, 0);
        read_at(
            &mut self.reader,
            offset,
            &mut bytes,
            self.volume_len,
            resource,
        )?;
        Ok(bytes)
    }

    fn find_child(
        &mut self,
        directory: Entry,
        parent: Entry,
        wanted: &str,
        remaining: &mut usize,
    ) -> Result<Entry, DiscError> {
        let bytes = self.read_extent(directory, MAX_DIRECTORY_BYTES, "directory bytes")?;
        let mut position = 0;
        let mut count = 0;
        let mut names = HashSet::new();
        let mut found = None;
        while position < bytes.len() {
            let sector_end = ((position / SECTOR_SIZE + 1) * SECTOR_SIZE).min(bytes.len());
            let length = usize::from(bytes[position]);
            if length == 0 {
                if count < 2 {
                    return Err(DiscError::InvalidIso(
                        "padding before directory self/parent records",
                    ));
                }
                if bytes[position..sector_end].iter().any(|byte| *byte != 0) {
                    return Err(DiscError::InvalidIso("nonzero directory sector padding"));
                }
                position = sector_end;
                continue;
            }
            if length < 34 {
                return Err(DiscError::InvalidIso(
                    "directory record is shorter than 34 bytes",
                ));
            }
            if length > SECTOR_SIZE - position % SECTOR_SIZE {
                return Err(DiscError::InvalidIso(
                    "directory record crosses a sector boundary",
                ));
            }
            if length > bytes.len() - position {
                return Err(DiscError::InvalidIso(
                    "directory record exceeds declared directory length",
                ));
            }
            count += 1;
            check_limit(count as u64, MAX_DIRECTORY_RECORDS, "directory records")?;
            if *remaining == 0 {
                return Err(DiscError::LimitExceeded {
                    resource: "records per path lookup",
                    size: MAX_LOOKUP_RECORDS as u64 + 1,
                    limit: MAX_LOOKUP_RECORDS as u64,
                });
            }
            *remaining -= 1;
            let (entry, identifier) =
                parse_record(&bytes[position..position + length], self.volume_len)?;
            match (count, identifier) {
                (1, Identifier::Current) if entry == directory => {}
                (2, Identifier::Parent) if entry == parent => {}
                (1 | 2, _) => {
                    return Err(DiscError::InvalidIso(
                        "directory self/parent records are missing or inconsistent",
                    ))
                }
                (_, Identifier::Current | Identifier::Parent) => {
                    return Err(DiscError::InvalidIso(
                        "misplaced directory self/parent record",
                    ));
                }
                (_, Identifier::Name(name)) => {
                    if name == wanted {
                        found = Some(entry);
                    }
                    names
                        .try_reserve(1)
                        .map_err(|_| DiscError::AllocationFailed("directory name index"))?;
                    if !names.insert(name) {
                        return Err(DiscError::InvalidIso(
                            "duplicate or ambiguous normalized directory name",
                        ));
                    }
                }
            }
            position += length;
        }
        if count < 2 {
            return Err(DiscError::InvalidIso(
                "directory has no self/parent records",
            ));
        }
        // Scan the entire directory even after a match: later records may make
        // that match ambiguous or reveal an unsupported multi-extent layout.
        found.ok_or_else(|| DiscError::NotFound(wanted.to_owned()))
    }
}

fn check_limit(size: u64, limit: usize, resource: &'static str) -> Result<(), DiscError> {
    if size > limit as u64 {
        return Err(DiscError::LimitExceeded {
            resource,
            size,
            limit: limit as u64,
        });
    }
    Ok(())
}

fn check_range(offset: u64, size: u64, limit: u64, region: &'static str) -> Result<(), DiscError> {
    match offset.checked_add(size) {
        Some(end) if end <= limit => Ok(()),
        _ => Err(DiscError::OutOfBounds {
            region,
            offset,
            size,
            limit,
        }),
    }
}

fn sector_offset(sector: u64) -> Result<u64, DiscError> {
    sector
        .checked_mul(SECTOR_SIZE as u64)
        .ok_or(DiscError::InvalidIso("sector byte offset overflows u64"))
}

fn read_at<R: Read + Seek>(
    reader: &mut R,
    offset: u64,
    bytes: &mut [u8],
    boundary: u64,
    region: &'static str,
) -> Result<(), DiscError> {
    check_range(offset, bytes.len() as u64, boundary, region)?;
    if !bytes.is_empty() {
        reader.seek(SeekFrom::Start(offset))?;
        reader.read_exact(bytes)?;
    }
    Ok(())
}

fn both_u16(bytes: &[u8], field: &'static str) -> Result<u16, DiscError> {
    if bytes.len() != 4 {
        return Err(DiscError::InvalidIso("truncated both-endian u16"));
    }
    let little = u16::from_le_bytes([bytes[0], bytes[1]]);
    let big = u16::from_be_bytes([bytes[2], bytes[3]]);
    if little != big {
        return Err(DiscError::InvalidIso(field));
    }
    Ok(little)
}

fn both_u32(bytes: &[u8], field: &'static str) -> Result<u32, DiscError> {
    if bytes.len() != 8 {
        return Err(DiscError::InvalidIso("truncated both-endian u32"));
    }
    let little = u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
    let big = u32::from_be_bytes([bytes[4], bytes[5], bytes[6], bytes[7]]);
    if little != big {
        return Err(DiscError::InvalidIso(field));
    }
    Ok(little)
}

fn parse_primary(bytes: &[u8; SECTOR_SIZE], image_len: u64) -> Result<(u64, Entry), DiscError> {
    let blocks = both_u32(&bytes[80..88], "volume size endian copies disagree")?;
    let volume_len = sector_offset(u64::from(blocks))?;
    if blocks == 0 {
        return Err(DiscError::InvalidIso("zero-sized volume"));
    }
    check_range(0, volume_len, image_len, "declared volume")?;
    let set_size = both_u16(&bytes[120..124], "volume set size endian copies disagree")?;
    let sequence = both_u16(&bytes[124..128], "volume sequence endian copies disagree")?;
    if set_size != 1 || sequence != 1 {
        return Err(DiscError::Unsupported(
            "multiple volumes or a volume sequence other than 1",
        ));
    }
    if both_u16(
        &bytes[128..132],
        "logical block size endian copies disagree",
    )? != SECTOR_SIZE as u16
    {
        return Err(DiscError::Unsupported(
            "logical blocks other than 2048 bytes",
        ));
    }
    // Path tables are not used for traversal, but their redundant size must agree.
    both_u32(&bytes[132..140], "path table size endian copies disagree")?;
    if bytes[881] != 1 {
        return Err(DiscError::Unsupported(
            "file structure version other than 1",
        ));
    }
    if bytes[156] != 34 {
        return Err(DiscError::InvalidIso(
            "primary root record must be 34 bytes",
        ));
    }
    let (root, identifier) = parse_record(&bytes[156..190], volume_len)?;
    if !root.directory || identifier != Identifier::Current {
        return Err(DiscError::InvalidIso(
            "primary root record is not a root directory",
        ));
    }
    check_limit(
        u64::from(root.size),
        MAX_DIRECTORY_BYTES,
        "root directory bytes",
    )?;
    Ok((volume_len, root))
}

fn parse_record(bytes: &[u8], volume_len: u64) -> Result<(Entry, Identifier), DiscError> {
    if bytes.len() < 34 || usize::from(bytes[0]) != bytes.len() || !bytes.len().is_multiple_of(2) {
        return Err(DiscError::InvalidIso("invalid directory record length"));
    }
    if bytes[1] != 0 {
        return Err(DiscError::Unsupported("extended attribute records"));
    }
    if bytes[26] != 0 || bytes[27] != 0 {
        return Err(DiscError::Unsupported("interleaved file extents"));
    }
    let flags = bytes[25];
    if flags & 0x80 != 0 {
        return Err(DiscError::Unsupported("multi-extent files"));
    }
    if flags & 0x1c != 0 {
        return Err(DiscError::Unsupported(
            "associated, record-format, or protected files",
        ));
    }
    if flags & 0x60 != 0 {
        return Err(DiscError::InvalidIso(
            "reserved directory record flags are set",
        ));
    }
    let extent = both_u32(&bytes[2..10], "extent location endian copies disagree")?;
    let size = both_u32(&bytes[10..18], "extent size endian copies disagree")?;
    if both_u16(
        &bytes[28..32],
        "record volume sequence endian copies disagree",
    )? != 1
    {
        return Err(DiscError::Unsupported(
            "directory record refers to another volume",
        ));
    }
    let directory = flags & 2 != 0;
    if directory && size == 0 {
        return Err(DiscError::InvalidIso("directory length must be nonzero"));
    }
    check_range(
        sector_offset(u64::from(extent))?,
        u64::from(size),
        volume_len,
        "directory record extent",
    )?;
    let name_len = usize::from(bytes[32]);
    let name_end = 33 + name_len;
    let padding = usize::from(name_len.is_multiple_of(2));
    if name_len == 0 || name_end + padding > bytes.len() {
        return Err(DiscError::InvalidIso(
            "empty or truncated directory identifier",
        ));
    }
    if padding != 0 && bytes[name_end] != 0 {
        return Err(DiscError::InvalidIso("nonzero identifier padding byte"));
    }
    let identifier = match &bytes[33..name_end] {
        [0] if directory => Identifier::Current,
        [1] if directory => Identifier::Parent,
        name => {
            let name = std::str::from_utf8(name)
                .map_err(|_| DiscError::InvalidIso("non-ASCII directory identifier"))?;
            let name = normalize_component(name)
                .map_err(|_| DiscError::InvalidIso("invalid directory identifier or version"))?;
            Identifier::Name(name)
        }
    };
    Ok((
        Entry {
            extent,
            size,
            directory,
        },
        identifier,
    ))
}

fn normalize_component(name: &str) -> Result<String, DiscError> {
    if name.is_empty() || name.len() > 255 {
        return Err(DiscError::InvalidPath(
            "component length must be 1..=255 bytes",
        ));
    }
    let (stem, version) = match name.split_once(';') {
        Some((stem, version)) => {
            if version.is_empty() || !version.bytes().all(|byte| byte.is_ascii_digit()) {
                return Err(DiscError::InvalidPath("invalid ISO file version"));
            }
            let version: u16 = version
                .parse()
                .map_err(|_| DiscError::InvalidPath("invalid ISO file version"))?;
            if version == 0 || version > 32767 {
                return Err(DiscError::InvalidPath("ISO file version must be 1..=32767"));
            }
            (stem, version)
        }
        None => (name, 1),
    };
    if stem.is_empty() || stem == "." || stem == ".." {
        return Err(DiscError::InvalidPath(
            "empty, current, or parent components are forbidden",
        ));
    }
    if !stem
        .bytes()
        .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-' | b'.'))
    {
        return Err(DiscError::InvalidPath(
            "component contains a forbidden character",
        ));
    }
    let mut normalized = stem.to_ascii_uppercase();
    if version != 1 {
        normalized.push(';');
        normalized.push_str(&version.to_string());
    }
    Ok(normalized)
}

fn parse_path(path: &str, require_device: bool) -> Result<Vec<String>, DiscError> {
    check_limit(path.len() as u64, MAX_PATH_BYTES, "path bytes")?;
    if !path.is_ascii() {
        return Err(DiscError::InvalidPath(
            "only ASCII primary-volume paths are supported",
        ));
    }
    let has_device = path
        .get(..7)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("cdrom0:"));
    let relative = if has_device {
        let rest = &path[7..];
        if !rest.starts_with(['/', '\\']) {
            return Err(DiscError::InvalidPath(
                "cdrom0: must be followed by one root separator",
            ));
        }
        &rest[1..]
    } else {
        if require_device {
            return Err(DiscError::InvalidPath("BOOT2 must use the cdrom0: device"));
        }
        path
    };
    let mut components = Vec::new();
    for component in relative.split(['/', '\\']) {
        check_limit(
            components.len() as u64 + 1,
            MAX_PATH_DEPTH,
            "path components",
        )?;
        components.push(normalize_component(component)?);
    }
    Ok(components)
}

fn parse_config(bytes: &[u8]) -> Result<(String, Option<String>), DiscError> {
    check_limit(bytes.len() as u64, MAX_CONFIG_BYTES, "SYSTEM.CNF bytes")?;
    if bytes.iter().any(|byte| {
        !byte.is_ascii() || (byte.is_ascii_control() && !matches!(byte, b'\t' | b'\r' | b'\n'))
    }) {
        return Err(DiscError::InvalidConfig(
            "expected ASCII text without NUL or control bytes",
        ));
    }
    let text = std::str::from_utf8(bytes)
        .map_err(|_| DiscError::InvalidConfig("invalid text encoding"))?;
    let mut boot_path = None;
    let mut video_mode = None;
    for line in text.split_inclusive('\n') {
        let line = match line.strip_suffix('\n') {
            Some(line) => line.strip_suffix('\r').unwrap_or(line),
            None => line,
        };
        if line.contains('\r') {
            return Err(DiscError::InvalidConfig("expected LF or CRLF line endings"));
        }
        let line = line.trim_matches([' ', '\t']);
        if line.is_empty() {
            continue;
        }
        let (key, value) = line
            .split_once('=')
            .ok_or(DiscError::InvalidConfig("expected KEY = VALUE"))?;
        let key = key.trim_matches([' ', '\t']);
        let value = value.trim_matches([' ', '\t']);
        if key.is_empty()
            || !key
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
            || value.is_empty()
        {
            return Err(DiscError::InvalidConfig("empty value or invalid key"));
        }
        if key.eq_ignore_ascii_case("BOOT2") {
            if boot_path.is_some() {
                return Err(DiscError::InvalidConfig("duplicate BOOT2 entry"));
            }
            parse_path(value, true)?;
            boot_path = Some(value.to_owned());
        } else if key.eq_ignore_ascii_case("VMODE") {
            if video_mode.is_some() {
                return Err(DiscError::InvalidConfig("duplicate VMODE entry"));
            }
            if !value.eq_ignore_ascii_case("PAL") && !value.eq_ignore_ascii_case("NTSC") {
                return Err(DiscError::InvalidConfig("VMODE must be PAL or NTSC"));
            }
            video_mode = Some(value.to_ascii_uppercase());
        }
        // Other well-formed keys (e.g. VER) are metadata, never commands.
    }
    let boot_path = boot_path.ok_or(DiscError::InvalidConfig("missing BOOT2 entry"))?;
    Ok((boot_path, video_mode))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    const PVD: usize = 17 * SECTOR_SIZE;
    const ROOT: u32 = 20;
    const ELF: u32 = 23;
    const CONFIG: &[u8] = b"BOOT2 = cdrom0:\\DIR\\GAME.ELF;1\nVER = 1.00\nVMODE = NTSC\n";
    const ELF_BYTES: &[u8] = b"\x7fELF\x01\x01\x01\0synthetic payload, not a fully validated ELF";

    fn put16(bytes: &mut [u8], offset: usize, value: u16) {
        bytes[offset..offset + 2].copy_from_slice(&value.to_le_bytes());
        bytes[offset + 2..offset + 4].copy_from_slice(&value.to_be_bytes());
    }

    fn put32(bytes: &mut [u8], offset: usize, value: u32) {
        bytes[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
        bytes[offset + 4..offset + 8].copy_from_slice(&value.to_be_bytes());
    }

    fn record(name: &[u8], extent: u32, size: u32, directory: bool) -> Vec<u8> {
        let length = 33 + name.len() + usize::from(name.len().is_multiple_of(2));
        assert!(length <= 254);
        let mut bytes = vec![0; length];
        bytes[0] = length as u8;
        put32(&mut bytes, 2, extent);
        put32(&mut bytes, 10, size);
        bytes[25] = if directory { 2 } else { 0 };
        put16(&mut bytes, 28, 1);
        bytes[32] = name.len() as u8;
        bytes[33..33 + name.len()].copy_from_slice(name);
        bytes
    }

    fn directory(records: &[Vec<u8>], size: usize) -> Vec<u8> {
        let mut bytes = vec![0; size];
        let mut position = 0;
        for record in records {
            if position % SECTOR_SIZE + record.len() > SECTOR_SIZE {
                position += SECTOR_SIZE - position % SECTOR_SIZE;
            }
            bytes[position..position + record.len()].copy_from_slice(record);
            position += record.len();
        }
        bytes
    }

    fn descriptor(kind: u8) -> Vec<u8> {
        let mut bytes = vec![0; SECTOR_SIZE];
        bytes[0] = kind;
        bytes[1..6].copy_from_slice(b"CD001");
        bytes[6] = 1;
        bytes
    }

    /// A virtual zero-filled image with just a few synthetic data regions.
    /// Its declared length can exceed 2 GiB without an image-sized allocation.
    struct SparseReader {
        len: u64,
        position: u64,
        pieces: Vec<(u64, Vec<u8>)>,
        bytes_read: u64,
        read_budget: u64,
        max_chunk: usize,
        reads: Vec<(u64, usize)>,
    }

    impl Read for SparseReader {
        fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
            let length = (buffer.len().min(self.max_chunk) as u64)
                .min(self.len.saturating_sub(self.position)) as usize;
            if self.bytes_read + length as u64 > self.read_budget {
                return Err(io::Error::other("synthetic read budget exceeded"));
            }
            buffer[..length].fill(0);
            let end = self.position + length as u64;
            for (offset, bytes) in &self.pieces {
                let start = self.position.max(*offset);
                let stop = end.min(*offset + bytes.len() as u64);
                if start < stop {
                    buffer[(start - self.position) as usize..(stop - self.position) as usize]
                        .copy_from_slice(
                            &bytes[(start - offset) as usize..(stop - offset) as usize],
                        );
                }
            }
            self.reads.push((self.position, length));
            self.position = end;
            self.bytes_read += length as u64;
            Ok(length)
        }
    }

    impl Seek for SparseReader {
        fn seek(&mut self, from: SeekFrom) -> io::Result<u64> {
            let next = match from {
                SeekFrom::Start(offset) => i128::from(offset),
                SeekFrom::End(delta) => i128::from(self.len) + i128::from(delta),
                SeekFrom::Current(delta) => i128::from(self.position) + i128::from(delta),
            };
            self.position = u64::try_from(next).map_err(|_| {
                io::Error::new(io::ErrorKind::InvalidInput, "invalid synthetic seek")
            })?;
            Ok(self.position)
        }
    }

    fn sparse_image(root: u32, elf: u32, config: &[u8]) -> SparseReader {
        let subdir = root + 1;
        let cnf = root + 2;
        let blocks = (root + 3).max(elf + 1).max(64);
        let mut pvd = descriptor(1);
        put32(&mut pvd, 80, blocks);
        put16(&mut pvd, 120, 1);
        put16(&mut pvd, 124, 1);
        put16(&mut pvd, 128, SECTOR_SIZE as u16);
        pvd[156..190].copy_from_slice(&record(&[0], root, SECTOR_SIZE as u32, true));
        pvd[881] = 1;
        let root_bytes = directory(
            &[
                record(&[0], root, SECTOR_SIZE as u32, true),
                record(&[1], root, SECTOR_SIZE as u32, true),
                record(b"SYSTEM.CNF;1", cnf, config.len() as u32, false),
                record(b"DIR", subdir, SECTOR_SIZE as u32, true),
                record(b"TOP.ELF;1", elf, ELF_BYTES.len() as u32, false),
                record(b"EMPTY;1", 0, 0, false),
            ],
            SECTOR_SIZE,
        );
        let subdir_bytes = directory(
            &[
                record(&[0], subdir, SECTOR_SIZE as u32, true),
                record(&[1], root, SECTOR_SIZE as u32, true),
                record(b"GAME.ELF;1", elf, ELF_BYTES.len() as u32, false),
            ],
            SECTOR_SIZE,
        );
        SparseReader {
            len: u64::from(blocks) * SECTOR_SIZE as u64,
            position: 0,
            pieces: vec![
                (16 * SECTOR_SIZE as u64, descriptor(0)),
                (PVD as u64, pvd),
                (18 * SECTOR_SIZE as u64, descriptor(255)),
                (u64::from(root) * SECTOR_SIZE as u64, root_bytes),
                (u64::from(subdir) * SECTOR_SIZE as u64, subdir_bytes),
                (u64::from(cnf) * SECTOR_SIZE as u64, config.to_vec()),
                (u64::from(elf) * SECTOR_SIZE as u64, ELF_BYTES.to_vec()),
            ],
            bytes_read: 0,
            read_budget: 64 * 1024,
            max_chunk: usize::MAX,
            reads: Vec::new(),
        }
    }

    fn image(config: &[u8]) -> Vec<u8> {
        let sparse = sparse_image(ROOT, ELF, config);
        assert!(sparse.len <= 1024 * 1024);
        let mut bytes = vec![0; sparse.len as usize];
        for (offset, piece) in sparse.pieces {
            bytes[offset as usize..offset as usize + piece.len()].copy_from_slice(&piece);
        }
        bytes
    }

    fn record_offset(bytes: &[u8], sector: u32, name: &[u8]) -> usize {
        let start = sector as usize * SECTOR_SIZE;
        let mut position = start;
        while position < start + SECTOR_SIZE && bytes[position] != 0 {
            let name_len = usize::from(bytes[position + 32]);
            if &bytes[position + 33..position + 33 + name_len] == name {
                return position;
            }
            position += usize::from(bytes[position]);
        }
        panic!("synthetic record not found");
    }

    fn set_directory_lengths(bytes: &mut [u8], root_size: u32, nested_size: u32) {
        let root_start = ROOT as usize * SECTOR_SIZE;
        let nested_start = (ROOT + 1) as usize * SECTOR_SIZE;
        let child = record_offset(bytes, ROOT, b"DIR");
        for offset in [
            PVD + 166,
            root_start + 10,
            root_start + 34 + 10,
            nested_start + 34 + 10,
        ] {
            put32(bytes, offset, root_size);
        }
        for offset in [child + 10, nested_start + 10] {
            put32(bytes, offset, nested_size);
        }
    }

    fn boot(bytes: Vec<u8>) -> Result<BootExecutable, DiscError> {
        Iso9660::open(Cursor::new(bytes))?.boot_executable()
    }

    #[test]
    fn boots_nested_case_insensitive_versioned_path_with_crlf() {
        let config =
            b" \tBoOt2 \t= \tCdRoM0:\\dir\\game.elf;1 \t\r\nVER=1.00\r\nvMoDe= pAl\r\n\r\n";
        let result = boot(image(config)).unwrap();
        assert_eq!(result.boot_path, "CdRoM0:\\dir\\game.elf;1");
        assert_eq!(result.elf, ELF_BYTES);
        assert_eq!(result.video_mode.as_deref(), Some("PAL"));
    }

    #[test]
    fn boots_top_level_lf_and_optional_video_mode() {
        let result = boot(image(b"BOOT2=cdrom0:/top.elf\n")).unwrap();
        assert_eq!(result.elf, ELF_BYTES);
        assert_eq!(result.video_mode, None);
        assert_eq!(
            boot(image(CONFIG)).unwrap().video_mode.as_deref(),
            Some("NTSC")
        );
    }

    #[test]
    fn lookup_normalizes_names_but_preserves_other_versions() {
        let mut bytes = image(CONFIG);
        let entry = record_offset(&bytes, ROOT + 1, b"GAME.ELF;1");
        bytes[entry + 33..entry + 43].copy_from_slice(b"game.elf;2");
        let mut iso = Iso9660::open(Cursor::new(bytes)).unwrap();
        assert_eq!(iso.read_file("dir/GAME.ELF;2", 1024).unwrap(), ELF_BYTES);
        assert!(matches!(
            iso.read_file("dir/GAME.ELF", 1024),
            Err(DiscError::NotFound(_))
        ));
        assert!(matches!(
            iso.read_file("dir/GAME.ELF;1", 1024),
            Err(DiscError::NotFound(_))
        ));
        assert_eq!(
            iso.read_file("CdRoM0:\\top.elf;01", 1024).unwrap(),
            ELF_BYTES
        );
        assert_eq!(iso.read_file("empty", 0).unwrap(), Vec::<u8>::new());
    }

    #[test]
    fn missing_duplicate_and_malformed_boot_entries_fail() {
        for config in [
            "VER=1.00\n",
            "BOOT=cdrom0:\\TOP.ELF;1\n",
            "BOOT2=\n",
            "BOOT2 cdrom0:\\TOP.ELF;1\n",
            "BOOT2=cdrom0:\\TOP.ELF;1\nboot2=cdrom0:\\TOP.ELF;1\n",
            "BOOT2=cdrom0:\\TOP.ELF;1\nVMODE=PAL\nvmode=NTSC\n",
            "BOOT2=cdrom0:\\TOP.ELF;1\nVMODE=AUTO\n",
            "BOOT2=cdrom0:\\TOP.ELF;1\0\n",
            "BOOT2=cdrom0:\\TOP.ELF;1\rVMODE=PAL",
            "BOOT2=cdrom0:\\TOP.ELF;1\nmalformed metadata\n",
            "BOOT2=cdrom0:\\TOP.ELF;1\nVMODE=PÄL\n",
        ] {
            assert!(
                boot(image(config.as_bytes())).is_err(),
                "accepted {config:?}"
            );
        }
    }

    #[test]
    fn config_size_and_line_endings_are_strict() {
        for ending in ["", "\n", "\r\n"] {
            let config = format!("BOOT2=cdrom0:\\TOP.ELF;1{ending}");
            assert!(parse_config(config.as_bytes()).is_ok());
        }
        for ending in ["\r", "\r\r\n", "\n\r"] {
            let config = format!("BOOT2=cdrom0:\\TOP.ELF;1{ending}");
            assert!(matches!(
                parse_config(config.as_bytes()),
                Err(DiscError::InvalidConfig(_))
            ));
        }
        let mut config = CONFIG.to_vec();
        config.resize(MAX_CONFIG_BYTES, b' ');
        assert!(parse_config(&config).is_ok());
        config.push(b' ');
        assert!(matches!(
            parse_config(&config),
            Err(DiscError::LimitExceeded { .. })
        ));
    }

    #[test]
    fn rejects_traversal_host_paths_arguments_and_bad_versions() {
        for path in [
            "",
            "cdrom0:",
            "cdrom0:TOP.ELF",
            "cdrom0:\\\\TOP.ELF",
            "cdrom1:\\TOP.ELF",
            "host:TOP.ELF",
            "C:\\TOP.ELF",
            "/tmp/TOP.ELF",
            "TOP.ELF",
            "cdrom0:\\..\\TOP.ELF",
            "cdrom0:\\DIR\\..\\TOP.ELF",
            "cdrom0:\\.\\TOP.ELF",
            "cdrom0:\\..;1\\TOP.ELF",
            "cdrom0:\\DIR\\\\GAME.ELF",
            "cdrom0:\\TOP.ELF\\",
            "cdrom0:\\TOP.ELF;0",
            "cdrom0:\\TOP.ELF;32768",
            "cdrom0:\\TOP.ELF;999999999999999999",
            "cdrom0:\\TOP.ELF;1;2",
            "cdrom0:\\TOP.ELF;1 argument",
            "\"cdrom0:\\TOP.ELF;1\"",
            "cdrom0:\\GÄME.ELF",
        ] {
            let config = format!("BOOT2={path}\n");
            assert!(
                parse_config(config.as_bytes()).is_err(),
                "accepted {path:?}"
            );
        }
        for path in [
            "/TOP.ELF",
            "\\TOP.ELF",
            "DIR//GAME.ELF",
            "..;1/TOP.ELF",
            "TOP.ELF/",
        ] {
            assert!(parse_path(path, false).is_err());
        }
        assert!(parse_path(&vec!["D"; MAX_PATH_DEPTH + 1].join("/"), false).is_err());
        assert!(parse_path(&"A".repeat(MAX_PATH_BYTES + 1), false).is_err());
        assert!(parse_path(&"A".repeat(256), false).is_err());
    }

    #[test]
    fn rejects_missing_files_and_directory_path_misuse() {
        let mut iso = Iso9660::open(Cursor::new(image(CONFIG))).unwrap();
        assert!(matches!(
            iso.read_file("MISSING", 1024),
            Err(DiscError::NotFound(_))
        ));
        assert!(matches!(
            iso.read_file("DIR", 1024),
            Err(DiscError::IsDirectory(_))
        ));
        assert!(matches!(
            iso.read_file("TOP.ELF/CHILD", 1024),
            Err(DiscError::NotDirectory(_))
        ));
        assert!(matches!(
            boot(image(b"BOOT2=cdrom0:\\DIR\n")),
            Err(DiscError::IsDirectory(_))
        ));
        let mut bytes = image(CONFIG);
        let entry = record_offset(&bytes, ROOT, b"SYSTEM.CNF;1");
        bytes[entry + 33] = b'X';
        assert!(matches!(boot(bytes), Err(DiscError::NotFound(_))));
        let mut bytes = image(CONFIG);
        let entry = record_offset(&bytes, ROOT, b"SYSTEM.CNF;1");
        bytes[entry + 25] = 2;
        put32(&mut bytes, entry + 10, SECTOR_SIZE as u32);
        assert!(matches!(boot(bytes), Err(DiscError::IsDirectory(_))));
    }

    #[test]
    fn rejects_non_elf_boot_file() {
        let mut bytes = image(CONFIG);
        bytes[ELF as usize * SECTOR_SIZE] = 0;
        assert!(matches!(boot(bytes), Err(DiscError::InvalidElfMagic)));
    }

    #[test]
    fn validates_descriptor_headers_and_required_primary() {
        for (offset, value) in [(1, b'X'), (6, 2), (0, 42)] {
            let mut bytes = image(CONFIG);
            bytes[16 * SECTOR_SIZE + offset] = value;
            assert!(Iso9660::open(Cursor::new(bytes)).is_err());
        }
        let mut bytes = image(CONFIG);
        bytes[PVD] = 2;
        assert!(Iso9660::open(Cursor::new(bytes)).is_err());
        let mut bytes = image(CONFIG);
        let duplicate = bytes[PVD..PVD + SECTOR_SIZE].to_vec();
        bytes[18 * SECTOR_SIZE..19 * SECTOR_SIZE].copy_from_slice(&duplicate);
        assert!(Iso9660::open(Cursor::new(bytes)).is_err());
    }

    #[test]
    fn descriptor_scan_is_bounded_and_requires_terminator() {
        let mut bytes = image(CONFIG);
        bytes.resize(80 * SECTOR_SIZE, 0);
        put32(&mut bytes, PVD + 80, 80);
        for sector in 18..80 {
            bytes[sector * SECTOR_SIZE..(sector + 1) * SECTOR_SIZE].copy_from_slice(&descriptor(0));
        }
        assert!(matches!(
            Iso9660::open(Cursor::new(bytes)),
            Err(DiscError::LimitExceeded { .. })
        ));
        let mut bytes = image(CONFIG);
        bytes[18 * SECTOR_SIZE] = 0;
        assert!(Iso9660::open(Cursor::new(bytes)).is_err());
    }

    #[test]
    fn rejects_truncated_and_inconsistent_volumes() {
        let base = image(CONFIG);
        for length in [0, 16 * SECTOR_SIZE, PVD + 100, base.len() - 1] {
            assert!(Iso9660::open(Cursor::new(base[..length].to_vec())).is_err());
        }
        for (field, value) in [(80, 0), (80, 19), (80, u32::MAX)] {
            let mut bytes = base.clone();
            put32(&mut bytes, PVD + field, value);
            assert!(Iso9660::open(Cursor::new(bytes)).is_err());
        }
        for field in [80, 120, 124, 128, 132, 158, 166, 184] {
            let mut bytes = base.clone();
            bytes[PVD + field] ^= 1;
            assert!(Iso9660::open(Cursor::new(bytes)).is_err(), "field {field}");
        }
        for (field, value) in [(120, 2), (124, 2), (128, 512)] {
            let mut bytes = base.clone();
            put16(&mut bytes, PVD + field, value);
            assert!(Iso9660::open(Cursor::new(bytes)).is_err());
        }
        let mut bytes = base;
        bytes[PVD + 881] = 2;
        assert!(Iso9660::open(Cursor::new(bytes)).is_err());
    }

    #[test]
    fn root_record_validation_rejects_bad_layouts() {
        for (offset, value) in [
            (0, 33),
            (1, 1),
            (25, 0),
            (25, 0x82),
            (26, 1),
            (27, 1),
            (32, 0),
            (33, 1),
        ] {
            let mut bytes = image(CONFIG);
            bytes[PVD + 156 + offset] = value;
            assert!(
                Iso9660::open(Cursor::new(bytes)).is_err(),
                "root byte {offset}"
            );
        }
        for size in [0, u32::MAX] {
            let mut bytes = image(CONFIG);
            put32(&mut bytes, PVD + 166, size);
            assert!(Iso9660::open(Cursor::new(bytes)).is_err());
        }
        let mut bytes = image(CONFIG);
        put32(&mut bytes, PVD + 158, u32::MAX);
        assert!(Iso9660::open(Cursor::new(bytes)).is_err());
    }

    #[test]
    fn rejects_malformed_records_even_after_the_matching_entry() {
        // TOP.ELF follows SYSTEM.CNF, so finding the latter must not return early.
        for (offset, value) in [
            (0, 1),
            (0, 33),
            (0, 43),
            (1, 1),
            (2, 0xff),
            (10, 0xff),
            (25, 0x80),
            (25, 4),
            (25, 8),
            (25, 16),
            (25, 32),
            (25, 64),
            (26, 1),
            (27, 1),
            (28, 2),
            (32, 0),
            (32, 255),
            (33, b'/'),
            (33, b'\\'),
            (33, 0),
            (33, 0xff),
            (33, b':'),
        ] {
            let mut bytes = image(CONFIG);
            let entry = record_offset(&bytes, ROOT, b"TOP.ELF;1");
            bytes[entry + offset] = value;
            assert!(boot(bytes).is_err(), "record byte {offset}={value}");
        }
        let mut bytes = image(CONFIG);
        let entry = record_offset(&bytes, ROOT, b"SYSTEM.CNF;1");
        bytes[entry + 45] = 1;
        assert!(boot(bytes).is_err(), "identifier padding");
        for name in [
            b".;1".as_slice(),
            b"..;1",
            b"BAD;0",
            b"BAD;X",
            b"BAD;32768",
            b"BAD;1;2",
        ] {
            let mut bytes = image(CONFIG);
            let entry = record_offset(&bytes, ROOT, b"TOP.ELF;1");
            bytes[entry + 32] = name.len() as u8;
            bytes[entry + 33..entry + 42].fill(0);
            bytes[entry + 33..entry + 33 + name.len()].copy_from_slice(name);
            assert!(boot(bytes).is_err());
        }
    }

    #[test]
    fn rejects_cross_sector_records_and_nonzero_sector_padding() {
        let mut bytes = image(CONFIG);
        let mut records = vec![
            record(&[0], ROOT, SECTOR_SIZE as u32, true),
            record(&[1], ROOT, SECTOR_SIZE as u32, true),
        ];
        for index in 0..51 {
            records.push(record(format!("F{index:04}").as_bytes(), ELF, 0, false));
        }
        let start = ROOT as usize * SECTOR_SIZE;
        bytes[start..start + SECTOR_SIZE].fill(0);
        let mut position = start;
        for entry in records {
            bytes[position..position + entry.len()].copy_from_slice(&entry);
            position += entry.len();
        }
        assert_eq!(position - start, 2006);
        let crossing = record(b"SYSTEM.CNF;1", ROOT + 2, CONFIG.len() as u32, false);
        let remaining = start + SECTOR_SIZE - position;
        bytes[position..start + SECTOR_SIZE].copy_from_slice(&crossing[..remaining]);
        assert!(matches!(
            boot(bytes),
            Err(DiscError::InvalidIso(
                "directory record crosses a sector boundary"
            ))
        ));
        let mut bytes = image(CONFIG);
        bytes[start + SECTOR_SIZE - 1] = 1;
        assert!(matches!(
            boot(bytes),
            Err(DiscError::InvalidIso("nonzero directory sector padding"))
        ));
    }

    #[test]
    fn validates_dot_records_and_detects_cycles_and_ambiguity() {
        for offset in [0, 34] {
            let mut bytes = image(CONFIG);
            bytes[ROOT as usize * SECTOR_SIZE + offset + 33] = b'X';
            assert!(boot(bytes).is_err());
        }
        let mut bytes = image(CONFIG);
        let entry = record_offset(&bytes, ROOT, b"DIR");
        put32(&mut bytes, entry + 2, ROOT);
        assert!(matches!(
            boot(bytes),
            Err(DiscError::InvalidIso("cyclic directory path"))
        ));
        let mut bytes = image(CONFIG);
        let entry = record_offset(&bytes, ROOT, b"EMPTY;1");
        let duplicate = record(b"system.cnf", ROOT + 2, CONFIG.len() as u32, false);
        bytes[entry..entry + duplicate.len()].copy_from_slice(&duplicate);
        assert!(matches!(
            boot(bytes),
            Err(DiscError::InvalidIso(
                "duplicate or ambiguous normalized directory name"
            ))
        ));
        let mut bytes = image(CONFIG);
        put32(
            &mut bytes,
            (ROOT + 1) as usize * SECTOR_SIZE + 34 + 2,
            ROOT + 1,
        );
        assert!(boot(bytes).is_err(), "wrong parent extent");
    }

    #[test]
    fn bounds_extents_against_declared_volume_not_trailing_bytes() {
        for (field, value) in [(2, u32::MAX), (10, u32::MAX), (2, 64)] {
            let mut bytes = image(CONFIG);
            let entry = record_offset(&bytes, ROOT, b"TOP.ELF;1");
            put32(&mut bytes, entry + field, value);
            bytes.resize(70 * SECTOR_SIZE, 0);
            assert!(matches!(boot(bytes), Err(DiscError::OutOfBounds { .. })));
        }
        assert!(check_range(u64::MAX - 1, 4, u64::MAX, "test").is_err());
        assert!(sector_offset(u64::MAX).is_err());
    }

    #[test]
    fn enforces_config_caller_and_hard_file_limits_before_reading_data() {
        let mut bytes = image(CONFIG);
        let entry = record_offset(&bytes, ROOT, b"SYSTEM.CNF;1");
        put32(&mut bytes, entry + 10, MAX_CONFIG_BYTES as u32 + 1);
        assert!(matches!(
            boot(bytes),
            Err(DiscError::LimitExceeded { limit: 16384, .. })
        ));
        let mut iso = Iso9660::open(sparse_image(ROOT, ELF, CONFIG)).unwrap();
        assert!(matches!(
            iso.read_file("TOP.ELF", 3),
            Err(DiscError::LimitExceeded { limit: 3, .. })
        ));
        assert!(!iso
            .reader
            .reads
            .iter()
            .any(|(offset, _)| *offset == u64::from(ELF) * SECTOR_SIZE as u64));

        let mut reader = sparse_image(ROOT, ELF, CONFIG);
        reader.len = 64 * 1024 * 1024;
        put32(
            &mut reader.pieces[1].1,
            80,
            (reader.len / SECTOR_SIZE as u64) as u32,
        );
        let root = &mut reader.pieces[3].1;
        let entry = record_offset(root, 0, b"TOP.ELF;1");
        put32(root, entry + 10, MAX_FILE_BYTES as u32 + 1);
        let mut iso = Iso9660::open(reader).unwrap();
        assert!(matches!(
            iso.read_file("TOP.ELF", usize::MAX),
            Err(DiscError::LimitExceeded {
                limit: 33554432,
                ..
            })
        ));
        assert!(!iso
            .reader
            .reads
            .iter()
            .any(|(offset, _)| *offset == u64::from(ELF) * SECTOR_SIZE as u64));
        // An unrelated, in-bounds large file does not prevent a small boot read.
        assert_eq!(iso.boot_executable().unwrap().elf, ELF_BYTES);
    }

    #[test]
    fn oversized_boot_executable_is_rejected_before_reading_its_extent() {
        let mut reader = sparse_image(ROOT, ELF, CONFIG);
        reader.len = 64 * 1024 * 1024;
        put32(
            &mut reader.pieces[1].1,
            80,
            (reader.len / SECTOR_SIZE as u64) as u32,
        );
        let subdir = &mut reader.pieces[4].1;
        let entry = record_offset(subdir, 0, b"GAME.ELF;1");
        put32(subdir, entry + 10, MAX_FILE_BYTES as u32 + 1);
        let expected_reads = 6 * SECTOR_SIZE as u64 + CONFIG.len() as u64;
        reader.read_budget = expected_reads;
        let mut iso = Iso9660::open(reader).unwrap();
        assert!(matches!(
            iso.boot_executable(),
            Err(DiscError::LimitExceeded {
                limit: 33554432,
                ..
            })
        ));
        assert_eq!(iso.reader.bytes_read, expected_reads);
        assert!(!iso
            .reader
            .reads
            .iter()
            .any(|(offset, _)| *offset == u64::from(ELF) * SECTOR_SIZE as u64));
    }

    #[test]
    fn enforces_directory_size_and_record_budgets() {
        let mut reader = sparse_image(ROOT, ELF, CONFIG);
        reader.len = 2 * 1024 * 1024;
        put32(&mut reader.pieces[1].1, 80, 1024);
        put32(
            &mut reader.pieces[1].1,
            166,
            MAX_DIRECTORY_BYTES as u32 + SECTOR_SIZE as u32,
        );
        assert!(matches!(
            Iso9660::open(reader),
            Err(DiscError::LimitExceeded { .. })
        ));

        let size = 256 * 1024;
        let mut reader = sparse_image(ROOT, ELF, CONFIG);
        reader.len = 2 * 1024 * 1024;
        reader.read_budget = 1024 * 1024;
        put32(&mut reader.pieces[1].1, 80, 1024);
        put32(&mut reader.pieces[1].1, 166, size);
        let mut records = vec![
            record(&[0], ROOT, size, true),
            record(&[1], ROOT, size, true),
        ];
        for index in 0..MAX_DIRECTORY_RECORDS {
            records.push(record(format!("F{index:04}").as_bytes(), 0, 0, false));
        }
        reader.pieces.truncate(4);
        reader.pieces[3].1 = directory(&records, size as usize);
        let mut iso = Iso9660::open(reader).unwrap();
        assert!(matches!(
            iso.read_file("F0000", 0),
            Err(DiscError::LimitExceeded {
                resource: "directory records",
                ..
            })
        ));
        let mut iso = Iso9660::open(Cursor::new(image(CONFIG))).unwrap();
        assert!(matches!(
            iso.find_child(iso.root, iso.root, "DIR", &mut 1),
            Err(DiscError::LimitExceeded {
                resource: "records per path lookup",
                ..
            })
        ));
    }

    #[test]
    fn rejects_padding_before_required_self_and_parent_records() {
        for initial_records in 0..2 {
            let mut bytes = image(CONFIG);
            let root = 40;
            let size = 2 * SECTOR_SIZE as u32;
            put32(&mut bytes, PVD + 158, root);
            put32(&mut bytes, PVD + 166, size);
            let records = [
                record(&[0], root, size, true),
                record(&[1], root, size, true),
                record(b"TOP.ELF;1", ELF, ELF_BYTES.len() as u32, false),
            ];
            let start = root as usize * SECTOR_SIZE;
            bytes[start..start + SECTOR_SIZE]
                .copy_from_slice(&directory(&records[..initial_records], SECTOR_SIZE));
            bytes[start + SECTOR_SIZE..start + 2 * SECTOR_SIZE]
                .copy_from_slice(&directory(&records[initial_records..], SECTOR_SIZE));
            let mut iso = Iso9660::open(Cursor::new(bytes)).unwrap();
            assert!(matches!(
                iso.read_file("TOP.ELF", 1024),
                Err(DiscError::InvalidIso(
                    "padding before directory self/parent records"
                ))
            ));
        }
    }

    #[test]
    fn boots_with_partial_root_directory_lengths() {
        for size in [496_u32, 497, 2047] {
            let mut bytes = image(CONFIG);
            set_directory_lengths(&mut bytes, size, SECTOR_SIZE as u32);
            let start = ROOT as usize * SECTOR_SIZE;
            // Bytes outside the declared extent must not be read as padding.
            bytes[start + size as usize..start + SECTOR_SIZE].fill(0xa5);
            assert_eq!(boot(bytes).unwrap().elf, ELF_BYTES);
        }
    }

    #[test]
    fn boots_with_partial_nested_directory_lengths() {
        let base = image(CONFIG);
        let start = (ROOT + 1) as usize * SECTOR_SIZE;
        let entry = record_offset(&base, ROOT + 1, b"GAME.ELF;1");
        let used = entry - start + usize::from(base[entry]);
        for size in [used, used + 1, 496, 2047] {
            let mut bytes = base.clone();
            set_directory_lengths(&mut bytes, 496, size as u32);
            bytes[start + size..start + SECTOR_SIZE].fill(0xa5);
            assert_eq!(boot(bytes).unwrap().elf, ELF_BYTES);
        }
    }

    #[test]
    fn rejects_truncated_records_in_partial_directories() {
        let base = image(CONFIG);
        for (sector, last_name) in [
            (ROOT, b"EMPTY;1".as_slice()),
            (ROOT + 1, b"GAME.ELF;1".as_slice()),
        ] {
            let entry = record_offset(&base, sector, last_name);
            let offset = entry - sector as usize * SECTOR_SIZE;
            let length = usize::from(base[entry]);
            // Truncate either the initial self record or the final file record.
            // Complete backing bytes remain present beyond the declared length.
            for size in [1, 33, offset + 1, offset + 33, offset + length - 1] {
                let mut bytes = base.clone();
                let (root_size, nested_size) = if sector == ROOT {
                    (size as u32, SECTOR_SIZE as u32)
                } else {
                    (496, size as u32)
                };
                set_directory_lengths(&mut bytes, root_size, nested_size);
                let mut iso = Iso9660::open(Cursor::new(bytes)).unwrap();
                assert!(matches!(
                    iso.boot_executable(),
                    Err(DiscError::InvalidIso(
                        "directory record exceeds declared directory length"
                    ))
                ));
            }
        }
    }

    #[test]
    fn accepts_sector_padding_and_records_in_later_directory_sectors() {
        let file = record(b"TOP.ELF;1", ELF, ELF_BYTES.len() as u32, false);
        for size in [
            2 * SECTOR_SIZE,
            SECTOR_SIZE + file.len(),
            SECTOR_SIZE + file.len() + 1,
        ] {
            let mut bytes = image(CONFIG);
            let new_root = 40;
            put32(&mut bytes, PVD + 158, new_root);
            put32(&mut bytes, PVD + 166, size as u32);
            let first = directory(
                &[
                    record(&[0], new_root, size as u32, true),
                    record(&[1], new_root, size as u32, true),
                ],
                SECTOR_SIZE,
            );
            let start = new_root as usize * SECTOR_SIZE;
            bytes[start..start + SECTOR_SIZE].copy_from_slice(&first);
            bytes[start + SECTOR_SIZE..start + SECTOR_SIZE + file.len()].copy_from_slice(&file);
            bytes[start + size..start + 2 * SECTOR_SIZE].fill(0xa5);
            let mut iso = Iso9660::open(Cursor::new(bytes)).unwrap();
            assert_eq!(iso.read_file("TOP.ELF", 1024).unwrap(), ELF_BYTES);
        }
    }

    #[test]
    fn sparse_image_seeks_beyond_two_gib_with_small_exact_read_budget() {
        let root = 1_048_600;
        let elf = root + 3;
        let mut reader = sparse_image(root, elf, CONFIG);
        let expected = 6 * SECTOR_SIZE as u64 + CONFIG.len() as u64 + ELF_BYTES.len() as u64;
        reader.read_budget = expected;
        assert!(reader.len > 2 * 1024 * 1024 * 1024);
        assert!(
            reader
                .pieces
                .iter()
                .map(|(_, piece)| piece.len())
                .sum::<usize>()
                < 16 * 1024
        );
        let mut iso = Iso9660::open(reader).unwrap();
        assert_eq!(iso.boot_executable().unwrap().elf, ELF_BYTES);
        assert_eq!(iso.reader.bytes_read, expected);
        assert!(iso
            .reader
            .reads
            .contains(&(u64::from(elf) * SECTOR_SIZE as u64, ELF_BYTES.len())));
        assert!(iso
            .reader
            .reads
            .iter()
            .all(|(offset, _)| *offset >= 16 * SECTOR_SIZE as u64));
    }

    #[test]
    fn handles_short_reads_and_propagates_io_failures() {
        let mut reader = sparse_image(ROOT, ELF, CONFIG);
        reader.max_chunk = 7;
        let mut iso = Iso9660::open(reader).unwrap();
        assert_eq!(iso.boot_executable().unwrap().elf, ELF_BYTES);
        let mut iso = Iso9660::open(Cursor::new(image(CONFIG))).unwrap();
        iso.reader
            .get_mut()
            .truncate(ROOT as usize * SECTOR_SIZE + 100);
        let error = iso.boot_executable().unwrap_err();
        assert!(
            matches!(&error, DiscError::Io(inner) if inner.kind() == io::ErrorKind::UnexpectedEof)
        );
        assert!(std::error::Error::source(&error).is_some());
        assert!(error.to_string().contains("disc I/O"));
        let mut reader = sparse_image(ROOT, ELF, CONFIG);
        reader.read_budget = 0;
        assert!(matches!(Iso9660::open(reader), Err(DiscError::Io(_))));
    }

    #[test]
    fn deterministic_synthetic_mutations_and_truncations_do_not_panic() {
        let base = image(CONFIG);
        for length in (0..base.len()).step_by(137) {
            assert!(Iso9660::open(Cursor::new(base[..length].to_vec())).is_err());
        }
        let regions = [
            16 * SECTOR_SIZE,
            PVD,
            ROOT as usize * SECTOR_SIZE,
            (ROOT + 1) as usize * SECTOR_SIZE,
            (ROOT + 2) as usize * SECTOR_SIZE,
        ];
        let mut state = 0x1234_5678_u32;
        for index in 0..2000 {
            state = state.wrapping_mul(1664525).wrapping_add(1013904223);
            let mut bytes = base.clone();
            let offset = regions[index % regions.len()] + state as usize % SECTOR_SIZE;
            bytes[offset] ^= (state >> 24) as u8 | 1;
            // Mutating uninterpreted metadata can succeed; every result is safe.
            let _ = boot(bytes);
        }
    }
}
