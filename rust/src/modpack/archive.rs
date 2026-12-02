//! Pinned Zig read-only ZIP semantics, including first-match lookup and no CRC check,
//! plus seekable ZIP32/ZIP64 streaming support for large modpack archives.
use super::Error;
use std::io::{Read, Seek, SeekFrom, Write};
type Result<T> = std::result::Result<T, Error>;
pub const MAX_CENTRAL_DIR_BYTES: u64 = 64 * 1024 * 1024;
pub const MAX_ARCHIVE_ENTRIES: u64 = 262_144;
fn io_err(e: std::io::Error) -> Error {
    Error(crate::instances::cli_error_name(&e))
}
fn bytes(b: &[u8], at: usize, n: usize) -> Result<&[u8]> {
    b.get(at..at.checked_add(n).ok_or(Error::from("ZipTruncated"))?)
        .ok_or("ZipTruncated".into())
}
fn u16at(b: &[u8], at: usize) -> Result<u16> {
    Ok(u16::from_le_bytes(bytes(b, at, 2)?.try_into().unwrap()))
}
fn u32at(b: &[u8], at: usize) -> Result<u32> {
    Ok(u32::from_le_bytes(bytes(b, at, 4)?.try_into().unwrap()))
}
fn u64at(b: &[u8], at: usize) -> Result<u64> {
    Ok(u64::from_le_bytes(bytes(b, at, 8)?.try_into().unwrap()))
}
#[derive(Debug, Clone)]
pub struct Entry<'a> {
    pub name: &'a [u8],
    method: u16,
    compressed: usize,
    pub size: usize,
    local: usize,
}
pub struct Entries<'a> {
    b: &'a [u8],
    at: usize,
    remaining: u16,
}
impl<'a> Entries<'a> {
    pub fn new(b: &'a [u8]) -> Result<Self> {
        let end = b
            .windows(4)
            .rposition(|v| v == b"PK\x05\x06")
            .ok_or(Error::from("ZipNoEndRecord"))?;
        bytes(b, end, 22)?;
        let count = u16at(b, end + 10)?;
        let size = u32at(b, end + 12)?;
        let offset = u32at(b, end + 16)?;
        if count == u16::MAX
            || size == u32::MAX
            || offset == u32::MAX
            || u16at(b, end + 8)? == u16::MAX
        {
            return Err("Zip64Unsupported".into());
        }
        bytes(b, offset as usize, size as usize)?;
        Ok(Self {
            b,
            at: offset as usize,
            remaining: count,
        })
    }
    pub fn next_entry(&mut self) -> Result<Option<Entry<'a>>> {
        if self.remaining == 0 {
            return Ok(None);
        }
        let h = bytes(self.b, self.at, 46)?;
        if &h[..4] != b"PK\x01\x02" {
            return Err("ZipTruncated".into());
        }
        if u16at(h, 8)? & 1 != 0 {
            return Err("ZipEntryEncrypted".into());
        }
        let n = u16at(h, 28)? as usize;
        if n == 0 || n > 4096 {
            return Err("ZipUnsafeEntryName".into());
        }
        let extra = u16at(h, 30)? as usize;
        let comment = u16at(h, 32)? as usize;
        let name = bytes(self.b, self.at + 46, n)?;
        bytes(self.b, self.at + 46, n + extra + comment)?;
        if name.contains(&b'\\') {
            return Err("ZipUnsafeEntryName".into());
        }
        self.at += 46 + n + extra + comment;
        self.remaining -= 1;
        Ok(Some(Entry {
            name,
            method: u16at(h, 10)?,
            compressed: u32at(h, 20)? as usize,
            size: u32at(h, 24)? as usize,
            local: u32at(h, 42)? as usize,
        }))
    }
}
pub fn find<'a>(b: &'a [u8], name: &str) -> Result<Option<Entry<'a>>> {
    let mut it = Entries::new(b)?;
    while let Some(e) = it.next_entry()? {
        if e.name == name.as_bytes() {
            return Ok(Some(e));
        }
    }
    Ok(None)
}
pub fn read(b: &[u8], e: &Entry<'_>, max: usize) -> Result<Vec<u8>> {
    if e.size > max {
        return Err("ZipEntryTooLarge".into());
    }
    let h = bytes(b, e.local, 30)?;
    if &h[..4] != b"PK\x03\x04" {
        return Err("ZipTruncated".into());
    }
    if u16at(h, 6)? & 1 != 0 {
        return Err("ZipEntryEncrypted".into());
    }
    let start = e.local + 30 + u16at(h, 26)? as usize + u16at(h, 28)? as usize;
    let compressed = bytes(b, start, e.compressed)?;
    match e.method {
        0 => {
            if compressed.len() != e.size {
                return Err("ZipTruncated".into());
            }
            Ok(compressed.to_vec())
        }
        8 => {
            let mut decoder = flate2::read::DeflateDecoder::new(compressed);
            let mut out = vec![0; e.size];
            decoder
                .read_exact(&mut out)
                .map_err(|_| Error::from("ZipTruncated"))?;
            // The original reader checks one extra byte, treating an extra zero as EOF.
            let mut extra = [0];
            if decoder
                .read(&mut extra)
                .map_err(|_| Error::from("ZipTruncated"))?
                != 0
                && extra[0] != 0
            {
                return Err("ZipTruncated".into());
            }
            Ok(out)
        }
        _ => Err("ZipUnsupportedCompression".into()),
    }
}
pub fn read_named(b: &[u8], name: &str, max: usize) -> Result<Option<Vec<u8>>> {
    find(b, name)?.map(|e| read(b, &e, max)).transpose()
}

#[derive(Debug, Clone)]
pub struct OwnedEntry {
    pub name: Vec<u8>,
    method: u16,
    pub compressed: u64,
    pub size: u64,
    local: u64,
}

#[derive(Debug, Clone, Copy)]
pub struct CentralDirCursor {
    at: usize,
    remaining: u64,
}

pub struct FileArchive<R> {
    reader: R,
    length: u64,
    central_dir: Vec<u8>,
    entry_count: u64,
}

fn find_eocd(tail: &[u8]) -> Option<usize> {
    let min_tail = tail.len().checked_sub(22)?;
    (0..=min_tail)
        .rev()
        .find(|&i| {
            &tail[i..i + 4] == b"PK\x05\x06"
                && i + 22 + u16::from_le_bytes([tail[i + 20], tail[i + 21]]) as usize == tail.len()
        })
        .or_else(|| tail.windows(4).rposition(|v| v == b"PK\x05\x06"))
}

fn find_zip64_extra(extra: &[u8]) -> Result<Option<&[u8]>> {
    let mut pos = 0usize;
    while pos < extra.len() {
        let header = bytes(extra, pos, 4)?;
        let id = u16::from_le_bytes([header[0], header[1]]);
        let len = u16::from_le_bytes([header[2], header[3]]) as usize;
        let payload = bytes(extra, pos + 4, len)?;
        if id == 0x0001 {
            return Ok(Some(payload));
        }
        pos += 4 + len;
    }
    Ok(None)
}

fn parse_zip64_fields(
    extra: &[u8],
    compressed32: u32,
    size32: u32,
    local32: u32,
    disk32: u16,
) -> Result<(u64, u64, u64, u32)> {
    let need_size = size32 == u32::MAX;
    let need_comp = compressed32 == u32::MAX;
    let need_local = local32 == u32::MAX;
    let need_disk = disk32 == u16::MAX;
    if !need_size && !need_comp && !need_local && !need_disk {
        return Ok((
            compressed32 as u64,
            size32 as u64,
            local32 as u64,
            disk32 as u32,
        ));
    }
    let payload = find_zip64_extra(extra)?.ok_or(Error::from("ZipTruncated"))?;
    let mut off = 0usize;
    let size = if need_size {
        let v = u64at(payload, off)?;
        off += 8;
        v
    } else {
        size32 as u64
    };
    let compressed = if need_comp {
        let v = u64at(payload, off)?;
        off += 8;
        v
    } else {
        compressed32 as u64
    };
    let local = if need_local {
        let v = u64at(payload, off)?;
        off += 8;
        v
    } else {
        local32 as u64
    };
    let disk = if need_disk {
        u32at(payload, off)?
    } else {
        disk32 as u32
    };
    Ok((compressed, size, local, disk))
}

impl<R: Read + Seek> FileArchive<R> {
    pub fn open(mut reader: R, max_bytes: u64) -> Result<Self> {
        let length = reader.seek(SeekFrom::End(0)).map_err(io_err)?;
        if length > max_bytes {
            return Err("ModpackTooLarge".into());
        }
        if length < 22 {
            return Err("ZipNoEndRecord".into());
        }
        let tail_len = length.min(65_557) as usize;
        reader
            .seek(SeekFrom::End(-(tail_len as i64)))
            .map_err(io_err)?;
        let mut tail = vec![0u8; tail_len];
        reader.read_exact(&mut tail).map_err(io_err)?;
        let end = find_eocd(&tail).ok_or(Error::from("ZipNoEndRecord"))?;
        bytes(&tail, end, 22)?;
        let eocd_pos = length - tail_len as u64 + end as u64;
        let disk_num = u16at(&tail, end + 4)?;
        let cd_disk = u16at(&tail, end + 6)?;
        let disk_entries = u16at(&tail, end + 8)?;
        let total_entries = u16at(&tail, end + 10)?;
        let cd_size32 = u32at(&tail, end + 12)?;
        let cd_offset32 = u32at(&tail, end + 16)?;
        let needs_zip64 = disk_num == u16::MAX
            || cd_disk == u16::MAX
            || disk_entries == u16::MAX
            || total_entries == u16::MAX
            || cd_size32 == u32::MAX
            || cd_offset32 == u32::MAX;
        let mut loc = [0u8; 20];
        let has_locator = if eocd_pos >= 20 {
            reader
                .seek(SeekFrom::Start(eocd_pos - 20))
                .map_err(io_err)?;
            reader.read_exact(&mut loc).map_err(io_err)?;
            &loc[..4] == b"PK\x06\x07"
        } else {
            false
        };
        let (entry_count, cd_size, cd_offset) = if has_locator {
            let loc_disk = u32at(&loc, 4)?;
            let eocd64_offset = u64at(&loc, 8)?;
            let total_disks = u32at(&loc, 16)?;
            if loc_disk != 0 || total_disks != 1 {
                return Err("ZipUnsupportedMultiDisk".into());
            }
            let eocd64_limit = eocd_pos - 20;
            if eocd64_offset
                .checked_add(56)
                .is_none_or(|v| v > eocd64_limit)
            {
                return Err("ZipTruncated".into());
            }
            reader
                .seek(SeekFrom::Start(eocd64_offset))
                .map_err(io_err)?;
            let mut eocd64 = [0u8; 56];
            reader.read_exact(&mut eocd64).map_err(io_err)?;
            if &eocd64[..4] != b"PK\x06\x06" {
                return Err("ZipTruncated".into());
            }
            let record_size = u64at(&eocd64, 4)?;
            if record_size < 44
                || eocd64_offset
                    .checked_add(12)
                    .and_then(|v| v.checked_add(record_size))
                    .is_none_or(|v| v > eocd64_limit)
            {
                return Err("ZipTruncated".into());
            }
            let disk64 = u32at(&eocd64, 16)?;
            let cd_disk64 = u32at(&eocd64, 20)?;
            let disk_entries64 = u64at(&eocd64, 24)?;
            let total_entries64 = u64at(&eocd64, 32)?;
            let cd_size64 = u64at(&eocd64, 40)?;
            let cd_offset64 = u64at(&eocd64, 48)?;
            if disk64 != 0 || cd_disk64 != 0 || disk_entries64 != total_entries64 {
                return Err("ZipUnsupportedMultiDisk".into());
            }
            (total_entries64, cd_size64, cd_offset64)
        } else if needs_zip64 {
            return Err("ZipTruncated".into());
        } else {
            if disk_num != 0 || cd_disk != 0 || disk_entries != total_entries {
                return Err("ZipUnsupportedMultiDisk".into());
            }
            (total_entries as u64, cd_size32 as u64, cd_offset32 as u64)
        };
        if entry_count > MAX_ARCHIVE_ENTRIES || cd_size > MAX_CENTRAL_DIR_BYTES {
            return Err("ZipCentralDirectoryTooLarge".into());
        }
        if cd_offset.checked_add(cd_size).is_none_or(|v| v > length) {
            return Err("ZipTruncated".into());
        }
        reader.seek(SeekFrom::Start(cd_offset)).map_err(io_err)?;
        let mut central_dir = vec![0u8; cd_size as usize];
        reader.read_exact(&mut central_dir).map_err(io_err)?;
        Ok(Self {
            reader,
            length,
            central_dir,
            entry_count,
        })
    }

    pub fn cursor(&self) -> CentralDirCursor {
        CentralDirCursor {
            at: 0,
            remaining: self.entry_count,
        }
    }

    pub fn next_entry(&self, cursor: &mut CentralDirCursor) -> Result<Option<OwnedEntry>> {
        if cursor.remaining == 0 {
            return Ok(None);
        }
        let h = bytes(&self.central_dir, cursor.at, 46)?;
        if &h[..4] != b"PK\x01\x02" {
            return Err("ZipTruncated".into());
        }
        if u16at(h, 8)? & 1 != 0 {
            return Err("ZipEntryEncrypted".into());
        }
        let n = u16at(h, 28)? as usize;
        if n == 0 || n > 4096 {
            return Err("ZipUnsafeEntryName".into());
        }
        let extra_len = u16at(h, 30)? as usize;
        let comment_len = u16at(h, 32)? as usize;
        let disk_start = u16at(h, 34)?;
        let name = bytes(&self.central_dir, cursor.at + 46, n)?;
        let tail_len = extra_len
            .checked_add(comment_len)
            .ok_or(Error::from("ZipTruncated"))?;
        bytes(&self.central_dir, cursor.at + 46 + n, tail_len)?;
        if name.contains(&b'\\') {
            return Err("ZipUnsafeEntryName".into());
        }
        let extra = &self.central_dir[cursor.at + 46 + n..cursor.at + 46 + n + extra_len];
        let (compressed, size, local, disk) = parse_zip64_fields(
            extra,
            u32at(h, 20)?,
            u32at(h, 24)?,
            u32at(h, 42)?,
            disk_start,
        )?;
        if disk != 0 {
            return Err("ZipUnsupportedMultiDisk".into());
        }
        cursor.at += 46 + n + tail_len;
        cursor.remaining -= 1;
        Ok(Some(OwnedEntry {
            name: name.to_vec(),
            method: u16at(h, 10)?,
            compressed,
            size,
            local,
        }))
    }

    pub fn find(&self, name: &str) -> Result<Option<OwnedEntry>> {
        let mut cursor = self.cursor();
        while let Some(e) = self.next_entry(&mut cursor)? {
            if e.name == name.as_bytes() {
                return Ok(Some(e));
            }
        }
        Ok(None)
    }

    pub fn stream_entry(
        &mut self,
        e: &OwnedEntry,
        max: u64,
        writer: &mut dyn Write,
    ) -> Result<u64> {
        if e.size > max {
            return Err("ZipEntryTooLarge".into());
        }
        if e.local.checked_add(30).is_none_or(|v| v > self.length) {
            return Err("ZipTruncated".into());
        }
        self.reader.seek(SeekFrom::Start(e.local)).map_err(io_err)?;
        let mut h = [0u8; 30];
        self.reader.read_exact(&mut h).map_err(io_err)?;
        if &h[..4] != b"PK\x03\x04" {
            return Err("ZipTruncated".into());
        }
        if u16::from_le_bytes([h[6], h[7]]) & 1 != 0 {
            return Err("ZipEntryEncrypted".into());
        }
        let fname_len = u16::from_le_bytes([h[26], h[27]]) as u64;
        let extra_len = u16::from_le_bytes([h[28], h[29]]) as u64;
        let data_start = e
            .local
            .checked_add(30)
            .and_then(|v| v.checked_add(fname_len))
            .and_then(|v| v.checked_add(extra_len))
            .ok_or(Error::from("ZipTruncated"))?;
        if data_start
            .checked_add(e.compressed)
            .is_none_or(|v| v > self.length)
        {
            return Err("ZipTruncated".into());
        }
        self.reader
            .seek(SeekFrom::Start(data_start))
            .map_err(io_err)?;
        let mut buf = [0u8; 64 * 1024];
        match e.method {
            0 => {
                if e.compressed != e.size {
                    return Err("ZipTruncated".into());
                }
                let mut limited = (&mut self.reader).take(e.size);
                let mut written = 0u64;
                while written < e.size {
                    let want = buf.len().min((e.size - written) as usize);
                    let n = limited.read(&mut buf[..want]).map_err(io_err)?;
                    if n == 0 {
                        return Err("ZipTruncated".into());
                    }
                    writer.write_all(&buf[..n]).map_err(io_err)?;
                    written += n as u64;
                }
                Ok(e.size)
            }
            8 => {
                let limited = (&mut self.reader).take(e.compressed);
                let mut decoder = flate2::read::DeflateDecoder::new(limited);
                let mut written = 0u64;
                while written < e.size {
                    let want = buf.len().min((e.size - written) as usize);
                    let n = decoder
                        .read(&mut buf[..want])
                        .map_err(|_| Error::from("ZipTruncated"))?;
                    if n == 0 {
                        return Err("ZipTruncated".into());
                    }
                    writer.write_all(&buf[..n]).map_err(io_err)?;
                    written += n as u64;
                }
                // Match legacy reader semantics: check one extra byte, treating a single trailing zero as EOF.
                let mut extra = [0u8; 1];
                if decoder
                    .read(&mut extra)
                    .map_err(|_| Error::from("ZipTruncated"))?
                    != 0
                    && extra[0] != 0
                {
                    return Err("ZipTruncated".into());
                }
                Ok(e.size)
            }
            _ => Err("ZipUnsupportedCompression".into()),
        }
    }

    pub fn read_entry(&mut self, e: &OwnedEntry, max: usize) -> Result<Vec<u8>> {
        if e.size > max as u64 {
            return Err("ZipEntryTooLarge".into());
        }
        let mut out = Vec::with_capacity(e.size as usize);
        self.stream_entry(e, max as u64, &mut out)?;
        Ok(out)
    }
}
