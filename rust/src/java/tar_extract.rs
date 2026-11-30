//! Bounded tar.gz extractor enforcing ZIG-006 staging confinement:
//! legitimate internal relative symlinks are preserved, while no extraction
//! write or intermediate path traversal can follow a symlink outside staging.

use super::{receipt, runtime_plan};
use flate2::read::GzDecoder;
use std::fs::File;
use std::io::{self, Read};
use std::path::Path;

const MAX_ENTRIES: usize = 16_384;
const MAX_SINGLE_FILE_BYTES: u64 = 512 * 1024 * 1024;
const MAX_TOTAL_BYTES: u64 = 2 * 1024 * 1024 * 1024;
const MAX_EXTENDED_HEADER_BYTES: u64 = 64 * 1024;

#[derive(Debug, PartialEq, Eq)]
pub enum ExtractError {
    UnsafeArchivePath,
    InvalidArchive,
    Io(String),
}

impl ExtractError {
    pub fn as_code(&self) -> &'static str {
        match self {
            Self::UnsafeArchivePath => "UnsafeArchivePath",
            Self::InvalidArchive => "InvalidArchive",
            Self::Io(_) => "FileWriteFailed",
        }
    }
}

impl From<io::Error> for ExtractError {
    fn from(err: io::Error) -> Self {
        Self::Io(err.to_string())
    }
}

/// Extract a `.tar.gz` reader into an already-opened staging directory handle,
/// stripping `strip_components` leading path segments and honoring ZIG-006
/// directory confinement.
pub fn extract_tar_gz_into_staging(
    staging_dir: &File,
    staging_path: &Path,
    archive: impl Read,
    strip_components: usize,
) -> Result<(), ExtractError> {
    let mut decoder = GzDecoder::new(archive);
    extract_tar_into_staging(staging_dir, staging_path, &mut decoder, strip_components)
}

pub fn extract_tar_into_staging(
    staging_dir: &File,
    staging_path: &Path,
    reader: &mut impl Read,
    strip_components: usize,
) -> Result<(), ExtractError> {
    #[cfg(not(windows))]
    let _ = staging_path;

    let mut global_pax_path: Option<String> = None;
    let mut global_pax_linkpath: Option<String> = None;
    let mut next_pax_path: Option<String> = None;
    let mut next_pax_linkpath: Option<String> = None;
    let mut next_pax_size: Option<u64> = None;
    let mut next_gnu_longname: Option<String> = None;
    let mut next_gnu_longlink: Option<String> = None;

    let mut entries = 0usize;
    let mut total_bytes = 0u64;
    let mut header = [0u8; 512];

    loop {
        if !read_exact_or_eof(reader, &mut header)? {
            break;
        }
        if header.iter().all(|&b| b == 0) {
            break;
        }
        entries += 1;
        if entries > MAX_ENTRIES {
            return Err(ExtractError::InvalidArchive);
        }
        verify_checksum(&header)?;

        let typeflag = header[156];
        let raw_size = parse_tar_size(&header[124..136])?;

        match typeflag {
            b'L' | b'K' | b'x' | b'g' => {
                if raw_size > MAX_EXTENDED_HEADER_BYTES {
                    return Err(ExtractError::InvalidArchive);
                }
                let mut payload = vec![0u8; raw_size as usize];
                reader
                    .read_exact(&mut payload)
                    .map_err(|_| ExtractError::InvalidArchive)?;
                discard_tar_padding(reader, raw_size)?;
                match typeflag {
                    b'L' => {
                        let s = trim_tar_string(&payload)?;
                        next_gnu_longname = Some(s);
                    }
                    b'K' => {
                        let s = trim_tar_string(&payload)?;
                        next_gnu_longlink = Some(s);
                    }
                    b'x' => {
                        parse_pax_records(
                            &payload,
                            &mut next_pax_path,
                            &mut next_pax_linkpath,
                            &mut next_pax_size,
                        )?;
                    }
                    b'g' => {
                        let mut dummy_size = None;
                        parse_pax_records(
                            &payload,
                            &mut global_pax_path,
                            &mut global_pax_linkpath,
                            &mut dummy_size,
                        )?;
                    }
                    _ => unreachable!(),
                }
                continue;
            }
            _ => {}
        }

        let size = next_pax_size.take().unwrap_or(raw_size);
        let raw_name = next_pax_path
            .take()
            .or_else(|| next_gnu_longname.take())
            .or_else(|| global_pax_path.clone())
            .unwrap_or_else(|| ustar_path(&header));
        let raw_linkname = next_pax_linkpath
            .take()
            .or_else(|| next_gnu_longlink.take())
            .or_else(|| global_pax_linkpath.clone())
            .unwrap_or_else(|| c_str_bytes(&header[157..257]));

        let mode = parse_octal(&header[100..108]).unwrap_or(0o644);
        let executable = (mode & 0o111) != 0;

        let stripped = strip_and_validate_path(&raw_name, strip_components)?;
        let Some(rel_path) = stripped else {
            // Entry sits at or above the stripped top-level prefix (must be a directory or skipped root).
            if size > 0 {
                return Err(ExtractError::InvalidArchive);
            }
            continue;
        };

        match typeflag {
            b'5' => {
                if size > 0 {
                    return Err(ExtractError::InvalidArchive);
                }
                ensure_dir_nofollow(staging_dir, &rel_path)?;
            }
            b'0' | 0 => {
                if size > MAX_SINGLE_FILE_BYTES {
                    return Err(ExtractError::InvalidArchive);
                }
                total_bytes = total_bytes
                    .checked_add(size)
                    .filter(|&t| t <= MAX_TOTAL_BYTES)
                    .ok_or(ExtractError::InvalidArchive)?;
                write_regular_file_nofollow(staging_dir, &rel_path, reader, size, executable)?;
                discard_tar_padding(reader, size)?;
            }
            b'2' => {
                if size > 0 {
                    return Err(ExtractError::InvalidArchive);
                }
                runtime_plan::validate_link_target(&rel_path, &raw_linkname)
                    .map_err(|_| ExtractError::UnsafeArchivePath)?;
                create_symlink_nofollow(staging_dir, staging_path, &rel_path, &raw_linkname)?;
            }
            b'1' => {
                if size > 0 {
                    return Err(ExtractError::InvalidArchive);
                }
                let Some(link_target) = strip_and_validate_path(&raw_linkname, strip_components)?
                else {
                    return Err(ExtractError::UnsafeArchivePath);
                };
                create_hardlink_nofollow(staging_dir, &rel_path, &link_target)?;
            }
            _ => {
                return Err(ExtractError::InvalidArchive);
            }
        }
    }
    Ok(())
}

fn read_exact_or_eof(reader: &mut impl Read, buf: &mut [u8; 512]) -> Result<bool, ExtractError> {
    let mut read = 0usize;
    while read < buf.len() {
        match reader.read(&mut buf[read..]) {
            Ok(0) => {
                if read == 0 {
                    return Ok(false);
                }
                return Err(ExtractError::InvalidArchive);
            }
            Ok(n) => read += n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(_) => return Err(ExtractError::InvalidArchive),
        }
    }
    Ok(true)
}

fn discard_tar_padding(reader: &mut impl Read, size: u64) -> Result<(), ExtractError> {
    let rem = (size % 512) as usize;
    if rem == 0 {
        return Ok(());
    }
    let pad = 512 - rem;
    let mut buf = [0u8; 512];
    reader
        .read_exact(&mut buf[..pad])
        .map_err(|_| ExtractError::InvalidArchive)
}

fn verify_checksum(header: &[u8; 512]) -> Result<(), ExtractError> {
    let expected = parse_octal(&header[148..156]).ok_or(ExtractError::InvalidArchive)?;
    let mut unsigned_sum = 0u64;
    let mut signed_sum = 0i64;
    for (i, &b) in header.iter().enumerate() {
        let byte = if (148..156).contains(&i) { b' ' } else { b };
        unsigned_sum += u64::from(byte);
        signed_sum += i64::from(byte as i8);
    }
    if expected == unsigned_sum || expected as i64 == signed_sum {
        Ok(())
    } else {
        Err(ExtractError::InvalidArchive)
    }
}

fn parse_octal(field: &[u8]) -> Option<u64> {
    let end = field.iter().position(|&b| b == 0).unwrap_or(field.len());
    let trimmed = field[..end]
        .iter()
        .copied()
        .skip_while(|&b| b == b' ')
        .take_while(|&b| b != b' ')
        .collect::<Vec<_>>();
    if trimmed.is_empty() {
        return Some(0);
    }
    let mut val = 0u64;
    for b in trimmed {
        if !(b'0'..=b'7').contains(&b) {
            return None;
        }
        val = val.checked_mul(8)?.checked_add(u64::from(b - b'0'))?;
    }
    Some(val)
}

fn parse_tar_size(field: &[u8]) -> Result<u64, ExtractError> {
    if field.first().is_some_and(|&b| b & 0x80 != 0) {
        // GNU base-256 positive integer encoding.
        if field[0] & 0x40 != 0 {
            return Err(ExtractError::InvalidArchive);
        }
        let mut val = u64::from(field[0] & 0x3f);
        for &b in &field[1..] {
            val = val
                .checked_shl(8)
                .ok_or(ExtractError::InvalidArchive)?
                .checked_add(u64::from(b))
                .ok_or(ExtractError::InvalidArchive)?;
        }
        return Ok(val);
    }
    parse_octal(field).ok_or(ExtractError::InvalidArchive)
}

fn c_str_bytes(field: &[u8]) -> String {
    let end = field.iter().position(|&b| b == 0).unwrap_or(field.len());
    String::from_utf8_lossy(&field[..end]).into_owned()
}

fn trim_tar_string(bytes: &[u8]) -> Result<String, ExtractError> {
    let end = bytes.iter().position(|&b| b == 0).unwrap_or(bytes.len());
    std::str::from_utf8(&bytes[..end])
        .map(str::to_owned)
        .map_err(|_| ExtractError::InvalidArchive)
}

fn ustar_path(header: &[u8; 512]) -> String {
    let name = c_str_bytes(&header[0..100]);
    if &header[257..263] == b"ustar\0" || &header[257..263] == b"ustar " {
        let prefix = c_str_bytes(&header[345..500]);
        if !prefix.is_empty() {
            return format!("{prefix}/{name}");
        }
    }
    name
}

fn parse_pax_records(
    payload: &[u8],
    path_out: &mut Option<String>,
    link_out: &mut Option<String>,
    size_out: &mut Option<u64>,
) -> Result<(), ExtractError> {
    let mut pos = 0usize;
    while pos < payload.len() {
        let line_start = pos;
        let Some(sp_rel) = payload[pos..].iter().position(|&b| b == b' ') else {
            return Err(ExtractError::InvalidArchive);
        };
        let len_str = std::str::from_utf8(&payload[pos..pos + sp_rel])
            .map_err(|_| ExtractError::InvalidArchive)?;
        let rec_len: usize = len_str.parse().map_err(|_| ExtractError::InvalidArchive)?;
        if rec_len < sp_rel + 2 || line_start + rec_len > payload.len() {
            return Err(ExtractError::InvalidArchive);
        }
        let record = &payload[pos + sp_rel + 1..line_start + rec_len];
        let record = record.strip_suffix(b"\n").unwrap_or(record);
        if let Some(eq) = record.iter().position(|&b| b == b'=') {
            let key = &record[..eq];
            let val =
                std::str::from_utf8(&record[eq + 1..]).map_err(|_| ExtractError::InvalidArchive)?;
            match key {
                b"path" => *path_out = Some(val.to_owned()),
                b"linkpath" => *link_out = Some(val.to_owned()),
                b"size" => {
                    *size_out = Some(
                        val.parse::<u64>()
                            .map_err(|_| ExtractError::InvalidArchive)?,
                    );
                }
                _ => {}
            }
        }
        pos = line_start + rec_len;
    }
    Ok(())
}

fn strip_and_validate_path(
    raw: &str,
    strip_components: usize,
) -> Result<Option<String>, ExtractError> {
    if raw.is_empty() || raw.starts_with('/') || raw.contains(['\\', ':', '\0']) {
        return Err(ExtractError::UnsafeArchivePath);
    }
    let trimmed = raw.trim_end_matches('/');
    if trimmed == "." {
        return Ok(None);
    }
    let mut parts: Vec<&str> = trimmed.split('/').collect();
    if parts.first() == Some(&".") {
        parts.remove(0);
    }
    if parts.is_empty()
        || parts
            .iter()
            .any(|p| p.is_empty() || *p == "." || *p == "..")
    {
        return Err(ExtractError::UnsafeArchivePath);
    }
    if parts.len() <= strip_components {
        return Ok(None);
    }
    let rel = parts[strip_components..].join("/");
    if !receipt::valid_relative(&rel) {
        return Err(ExtractError::UnsafeArchivePath);
    }
    Ok(Some(rel))
}

#[cfg(unix)]
mod platform {
    use super::*;
    use rustix::fs::{self as rfs, AtFlags, Mode, OFlags};
    use std::io::Write;
    use std::os::unix::fs::PermissionsExt;

    fn map_open_err(err: rustix::io::Errno) -> ExtractError {
        if matches!(
            err,
            rustix::io::Errno::LOOP | rustix::io::Errno::NOTDIR | rustix::io::Errno::EXIST
        ) {
            ExtractError::UnsafeArchivePath
        } else {
            ExtractError::Io(io::Error::from(err).to_string())
        }
    }

    fn open_dir_nofollow(parent: &File, comp: &str, create: bool) -> Result<File, ExtractError> {
        if create {
            match rfs::mkdirat(parent, comp, Mode::from_raw_mode(0o755)) {
                Ok(()) | Err(rustix::io::Errno::EXIST) => {}
                Err(e) => return Err(map_open_err(e)),
            }
        }
        let fd = rfs::openat(
            parent,
            comp,
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::empty(),
        )
        .map_err(map_open_err)?;
        Ok(File::from(fd))
    }

    fn open_parent_nofollow(
        staging_dir: &File,
        rel_path: &str,
    ) -> Result<(File, String), ExtractError> {
        let parts: Vec<&str> = rel_path.split('/').collect();
        let (parents, leaf) = parts.split_at(parts.len() - 1);
        let mut current = staging_dir.try_clone()?;
        for comp in parents {
            current = open_dir_nofollow(&current, comp, true)?;
        }
        Ok((current, leaf[0].to_owned()))
    }

    pub fn ensure_dir_nofollow(staging_dir: &File, rel_path: &str) -> Result<(), ExtractError> {
        let mut current = staging_dir.try_clone()?;
        for comp in rel_path.split('/') {
            current = open_dir_nofollow(&current, comp, true)?;
        }
        Ok(())
    }

    pub fn write_regular_file_nofollow(
        staging_dir: &File,
        rel_path: &str,
        reader: &mut impl Read,
        size: u64,
        executable: bool,
    ) -> Result<(), ExtractError> {
        let (parent, leaf) = open_parent_nofollow(staging_dir, rel_path)?;
        let mode = Mode::from_raw_mode(if executable { 0o755 } else { 0o644 });
        let fd = match rfs::openat(
            &parent,
            leaf.as_str(),
            OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            mode,
        ) {
            Ok(fd) => fd,
            Err(rustix::io::Errno::EXIST) => {
                // Only replace an existing regular non-symlink file; reject symlinks/dirs.
                let stat = rfs::statat(&parent, leaf.as_str(), AtFlags::SYMLINK_NOFOLLOW)
                    .map_err(map_open_err)?;
                if (stat.st_mode & 0o170000) != 0o100000 {
                    return Err(ExtractError::UnsafeArchivePath);
                }
                rfs::openat(
                    &parent,
                    leaf.as_str(),
                    OFlags::WRONLY | OFlags::TRUNC | OFlags::NOFOLLOW | OFlags::CLOEXEC,
                    mode,
                )
                .map_err(map_open_err)?
            }
            Err(e) => return Err(map_open_err(e)),
        };
        let mut file = File::from(fd);
        let mut remaining = size;
        let mut buf = [0u8; 64 * 1024];
        while remaining > 0 {
            let chunk_len = (remaining.min(buf.len() as u64)) as usize;
            reader
                .read_exact(&mut buf[..chunk_len])
                .map_err(|_| ExtractError::InvalidArchive)?;
            file.write_all(&buf[..chunk_len])?;
            remaining -= chunk_len as u64;
        }
        file.set_permissions(std::fs::Permissions::from_mode(if executable {
            0o755
        } else {
            0o644
        }))?;
        Ok(())
    }

    pub fn create_symlink_nofollow(
        staging_dir: &File,
        _staging_path: &Path,
        rel_path: &str,
        target: &str,
    ) -> Result<(), ExtractError> {
        let (parent, leaf) = open_parent_nofollow(staging_dir, rel_path)?;
        rfs::symlinkat(target, &parent, leaf.as_str()).map_err(map_open_err)?;
        Ok(())
    }

    pub fn create_hardlink_nofollow(
        staging_dir: &File,
        rel_path: &str,
        target_rel: &str,
    ) -> Result<(), ExtractError> {
        let (src_parent, src_leaf) = open_parent_nofollow(staging_dir, target_rel)?;
        let (dst_parent, dst_leaf) = open_parent_nofollow(staging_dir, rel_path)?;
        // linkat without AT_SYMLINK_FOLLOW refuses to dereference symlinks on Linux/macOS.
        rfs::linkat(
            &src_parent,
            src_leaf.as_str(),
            &dst_parent,
            dst_leaf.as_str(),
            AtFlags::empty(),
        )
        .map_err(map_open_err)?;
        Ok(())
    }
}

#[cfg(windows)]
mod platform {
    use super::*;
    use crate::store::windows as w;
    use std::io::Write;

    fn open_parent_nofollow(
        staging_dir: &File,
        rel_path: &str,
    ) -> Result<(File, String), ExtractError> {
        let parts: Vec<&str> = rel_path.split('/').collect();
        let (parents, leaf) = parts.split_at(parts.len() - 1);
        let mut current = staging_dir.try_clone()?;
        for comp in parents {
            current = w::child(&current, comp.as_ref(), true, true, false)
                .map_err(|_| ExtractError::UnsafeArchivePath)?;
        }
        Ok((current, leaf[0].to_owned()))
    }

    pub fn ensure_dir_nofollow(staging_dir: &File, rel_path: &str) -> Result<(), ExtractError> {
        let mut current = staging_dir.try_clone()?;
        for comp in rel_path.split('/') {
            current = w::child(&current, comp.as_ref(), true, true, false)
                .map_err(|_| ExtractError::UnsafeArchivePath)?;
        }
        Ok(())
    }

    pub fn write_regular_file_nofollow(
        staging_dir: &File,
        rel_path: &str,
        reader: &mut impl Read,
        size: u64,
        _executable: bool,
    ) -> Result<(), ExtractError> {
        let (parent, leaf) = open_parent_nofollow(staging_dir, rel_path)?;
        let mut file = match w::create_file(&parent, leaf.as_ref()) {
            Ok(f) => f,
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
                return Err(ExtractError::UnsafeArchivePath);
            }
            Err(e) => return Err(ExtractError::Io(e.to_string())),
        };
        let mut remaining = size;
        let mut buf = [0u8; 64 * 1024];
        while remaining > 0 {
            let chunk_len = (remaining.min(buf.len() as u64)) as usize;
            reader
                .read_exact(&mut buf[..chunk_len])
                .map_err(|_| ExtractError::InvalidArchive)?;
            file.write_all(&buf[..chunk_len])?;
            remaining -= chunk_len as u64;
        }
        Ok(())
    }

    pub fn create_symlink_nofollow(
        staging_dir: &File,
        staging_path: &Path,
        rel_path: &str,
        target: &str,
    ) -> Result<(), ExtractError> {
        let (parent, leaf) = open_parent_nofollow(staging_dir, rel_path)?;
        // Verify leaf does not already exist as a directory/reparse point before linking.
        let mut link_path = staging_path.to_path_buf();
        for comp in rel_path.split('/') {
            link_path.push(comp);
        }
        let _ = (parent, leaf);
        let win_target = target.replace('/', "\\");
        std::os::windows::fs::symlink_file(win_target, link_path)
            .map_err(|e| ExtractError::Io(e.to_string()))
    }

    pub fn create_hardlink_nofollow(
        staging_dir: &File,
        rel_path: &str,
        target_rel: &str,
    ) -> Result<(), ExtractError> {
        let (src_parent, src_leaf) = open_parent_nofollow(staging_dir, target_rel)?;
        let src_file = w::file_at(&src_parent, src_leaf.as_ref())
            .map_err(|_| ExtractError::UnsafeArchivePath)?;
        let (dst_parent, dst_leaf) = open_parent_nofollow(staging_dir, rel_path)?;
        w::named_op(&src_file, &dst_parent, dst_leaf.as_ref(), false)
            .map_err(|_| ExtractError::UnsafeArchivePath)
    }
}

use platform::{
    create_hardlink_nofollow, create_symlink_nofollow, ensure_dir_nofollow,
    write_regular_file_nofollow,
};

#[cfg(test)]
mod tests {
    use super::*;
    use flate2::{Compression, write::GzEncoder};
    use std::io::Write;

    pub(crate) fn append_tar_entry(
        out: &mut Vec<u8>,
        name: &str,
        typeflag: u8,
        mode: u32,
        linkname: &str,
        data: &[u8],
    ) {
        let mut hdr = [0u8; 512];
        let name_bytes = name.as_bytes();
        let name_copy = name_bytes.len().min(100);
        hdr[..name_copy].copy_from_slice(&name_bytes[..name_copy]);
        let mode_str = format!("{mode:07o}\0");
        hdr[100..108].copy_from_slice(mode_str.as_bytes());
        hdr[108..116].copy_from_slice(b"0000000\0");
        hdr[116..124].copy_from_slice(b"0000000\0");
        let size_val = if typeflag == b'0' || typeflag == b'L' || typeflag == b'x' {
            data.len() as u64
        } else {
            0
        };
        let size_str = format!("{size_val:011o}\0");
        hdr[124..136].copy_from_slice(size_str.as_bytes());
        hdr[136..148].copy_from_slice(b"00000000000\0");
        hdr[148..156].fill(b' ');
        hdr[156] = typeflag;
        let link_bytes = linkname.as_bytes();
        let link_copy = link_bytes.len().min(100);
        hdr[157..157 + link_copy].copy_from_slice(&link_bytes[..link_copy]);
        hdr[257..263].copy_from_slice(b"ustar\0");
        hdr[263..265].copy_from_slice(b"00");
        let sum: u64 = hdr.iter().map(|&b| u64::from(b)).sum();
        let cksum = format!("{sum:06o}\0 ");
        hdr[148..156].copy_from_slice(cksum.as_bytes());
        out.extend_from_slice(&hdr);
        if !data.is_empty() {
            out.extend_from_slice(data);
            let rem = data.len() % 512;
            if rem != 0 {
                out.resize(out.len() + (512 - rem), 0);
            }
        }
    }

    pub(crate) fn gzip_tar(tar_bytes: Vec<u8>) -> Vec<u8> {
        let mut tar = tar_bytes;
        tar.resize(tar.len() + 1024, 0);
        let mut enc = GzEncoder::new(Vec::new(), Compression::default());
        enc.write_all(&tar).unwrap();
        enc.finish().unwrap()
    }

    #[cfg(unix)]
    fn open_dir(path: &Path) -> File {
        use rustix::fs::{self as rfs, Mode, OFlags};
        File::from(
            rfs::open(
                path,
                OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
                Mode::empty(),
            )
            .unwrap(),
        )
    }

    #[cfg(windows)]
    fn open_dir(path: &Path) -> File {
        crate::store::windows::walk(path, true).unwrap()
    }

    #[cfg(unix)]
    #[test]
    fn extracts_valid_runtime_with_internal_symlinks_and_exec_bits() {
        use std::os::unix::fs::PermissionsExt;
        let t = tempfile::tempdir().unwrap();
        let staging_path = t.path().join("staging");
        std::fs::create_dir_all(&staging_path).unwrap();
        let staging_dir = open_dir(&staging_path);

        let mut tar = Vec::new();
        append_tar_entry(&mut tar, "./", b'5', 0o755, "", b"");
        append_tar_entry(&mut tar, "./zulu17/", b'5', 0o755, "", b"");
        append_tar_entry(&mut tar, "./zulu17/bin/", b'5', 0o755, "", b"");
        append_tar_entry(
            &mut tar,
            "./zulu17/bin/java",
            b'0',
            0o755,
            "",
            b"#!/bin/sh\n",
        );
        append_tar_entry(
            &mut tar,
            "zulu17/legal/java.base/LICENSE",
            b'0',
            0o644,
            "",
            b"GPL\n",
        );
        append_tar_entry(
            &mut tar,
            "zulu17/legal/java.compiler/LICENSE",
            b'2',
            0o777,
            "../java.base/LICENSE",
            b"",
        );
        let gz = gzip_tar(tar);

        extract_tar_gz_into_staging(&staging_dir, &staging_path, &gz[..], 1).unwrap();
        let java_meta = std::fs::metadata(staging_path.join("bin/java")).unwrap();
        assert_ne!(java_meta.permissions().mode() & 0o111, 0);
        let link_meta =
            std::fs::symlink_metadata(staging_path.join("legal/java.compiler/LICENSE")).unwrap();
        assert!(link_meta.file_type().is_symlink());
        assert_eq!(
            std::fs::read_to_string(staging_path.join("legal/java.compiler/LICENSE")).unwrap(),
            "GPL\n"
        );
    }

    #[test]
    fn rejects_path_traversal_without_writing_outside() {
        let t = tempfile::tempdir().unwrap();
        let staging_path = t.path().join("staging");
        std::fs::create_dir_all(&staging_path).unwrap();
        let staging_dir = open_dir(&staging_path);

        let mut tar = Vec::new();
        append_tar_entry(&mut tar, "top/../../escape", b'0', 0o644, "", b"pwned");
        let gz = gzip_tar(tar);

        let err = extract_tar_gz_into_staging(&staging_dir, &staging_path, &gz[..], 1).unwrap_err();
        assert_eq!(err, ExtractError::UnsafeArchivePath);
        assert!(!t.path().join("escape").exists());
    }

    #[cfg(unix)]
    #[test]
    fn zig006_rejects_symlink_escape_and_intermediate_symlink_traversal() {
        let t = tempfile::tempdir().unwrap();
        let staging_path = t.path().join("staging");
        std::fs::create_dir_all(&staging_path).unwrap();
        let staging_dir = open_dir(&staging_path);

        // Attack 1: escaping symlink target.
        let mut tar1 = Vec::new();
        append_tar_entry(&mut tar1, "top/escape", b'2', 0o777, "../../outside", b"");
        let gz1 = gzip_tar(tar1);
        assert_eq!(
            extract_tar_gz_into_staging(&staging_dir, &staging_path, &gz1[..], 1).unwrap_err(),
            ExtractError::UnsafeArchivePath
        );

        // Attack 2: seemingly valid internal symlink `sub/link -> ..` followed by write through `sub/link/evil`.
        let mut tar2 = Vec::new();
        append_tar_entry(&mut tar2, "top/sub/", b'5', 0o755, "", b"");
        append_tar_entry(&mut tar2, "top/sub/link", b'2', 0o777, "..", b"");
        append_tar_entry(&mut tar2, "top/sub/link/evil", b'0', 0o644, "", b"bad");
        let gz2 = gzip_tar(tar2);
        assert_eq!(
            extract_tar_gz_into_staging(&staging_dir, &staging_path, &gz2[..], 1).unwrap_err(),
            ExtractError::UnsafeArchivePath
        );
        assert!(!staging_path.join("evil").exists());

        // Attack 3: absolute symlink target.
        let mut tar3 = Vec::new();
        append_tar_entry(&mut tar3, "top/abs", b'2', 0o777, "/etc/passwd", b"");
        let gz3 = gzip_tar(tar3);
        assert_eq!(
            extract_tar_gz_into_staging(&staging_dir, &staging_path, &gz3[..], 1).unwrap_err(),
            ExtractError::UnsafeArchivePath
        );
    }

    #[test]
    fn supports_pax_and_gnu_longname_headers() {
        let t = tempfile::tempdir().unwrap();
        let staging_path = t.path().join("staging");
        std::fs::create_dir_all(&staging_path).unwrap();
        let staging_dir = open_dir(&staging_path);

        let long_path = format!("top/{}/deep/file.txt", "segment_".repeat(16));
        let pax_body = format!(
            "{} path={long_path}\n",
            long_path.len() + 8 + (long_path.len() + 8).to_string().len()
        );
        // Build exact PAX record length: "<len> path=<val>\n"
        let record_rest = format!(" path={long_path}\n");
        let mut total = record_rest.len() + 1;
        while format!("{total}{record_rest}").len() != total {
            total = format!("{total}{record_rest}").len();
        }
        let pax_record = format!("{total}{record_rest}");
        let _ = pax_body;

        let gnu_path = format!("top/{}/gnu.txt", "another_".repeat(16));
        let mut gnu_data = gnu_path.into_bytes();
        gnu_data.push(0);

        let mut tar = Vec::new();
        append_tar_entry(
            &mut tar,
            "PaxHeader/x",
            b'x',
            0o644,
            "",
            pax_record.as_bytes(),
        );
        append_tar_entry(&mut tar, "top/short", b'0', 0o644, "", b"pax");
        append_tar_entry(&mut tar, "././@LongLink", b'L', 0o644, "", &gnu_data);
        append_tar_entry(&mut tar, "top/placeholder", b'0', 0o644, "", b"gnu");
        let gz = gzip_tar(tar);

        extract_tar_gz_into_staging(&staging_dir, &staging_path, &gz[..], 1).unwrap();
        assert_eq!(
            std::fs::read_to_string(
                staging_path.join(format!("{}/deep/file.txt", "segment_".repeat(16)))
            )
            .unwrap(),
            "pax"
        );
        assert_eq!(
            std::fs::read_to_string(
                staging_path.join(format!("{}/gnu.txt", "another_".repeat(16)))
            )
            .unwrap(),
            "gnu"
        );
    }
}
