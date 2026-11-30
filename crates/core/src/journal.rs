//! Undo journal.
//!
//! Before each commit-stage write, the original bytes of the target range are
//! appended to the journal file and synced to disk. If the grow is interrupted,
//! [`rollback`] writes the saved originals back in reverse order, restoring the
//! old volume exactly. The journal must live on a different device.
//!
//! File layout (little endian):
//! ```text
//! header : "EXGROWJ1" | u32 body_len | body | u32 crc32(body)
//! body   : u32 volume_serial | u64 volume_offset | u64 volume_bytes | [512] old main boot sector
//!          | u32 desc_len | desc (UTF-8)
//! record : "REC1" | u64 offset | u32 len | u32 crc32(data) | data
//! done   : "DONE"
//! ```
//! A truncated or corrupt final record means its write never started (the
//! record is synced before writing), so it is ignored.

use std::fs::{File, OpenOptions};
use std::io::{self, BufReader, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

use crate::device::BlockDevice;
use crate::{Error, Result};

const MAGIC: &[u8; 8] = b"EXGROWJ1";
const REC: &[u8; 4] = b"REC1";
const DONE: &[u8; 4] = b"DONE";
const CHUNK: u64 = 4 << 20;

pub fn crc32(data: &[u8]) -> u32 {
    static TABLE: std::sync::OnceLock<[u32; 256]> = std::sync::OnceLock::new();
    let t = TABLE.get_or_init(|| {
        let mut t = [0u32; 256];
        for (i, e) in t.iter_mut().enumerate() {
            let mut c = i as u32;
            for _ in 0..8 {
                c = if c & 1 != 0 { 0xEDB8_8320 ^ (c >> 1) } else { c >> 1 };
            }
            *e = c;
        }
        t
    });
    !data.iter().fold(!0u32, |c, &b| t[((c ^ b as u32) & 0xFF) as usize] ^ (c >> 8))
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct JournalHeader {
    pub volume_serial: u32,
    /// Byte offset of the volume on its disk (0 for a plain image).
    pub volume_offset: u64,
    /// Size of the device the volume was on (volume-relative window).
    pub volume_bytes: u64,
    pub old_boot_sector: Vec<u8>,
    pub description: String,
}

impl JournalHeader {
    fn encode(&self) -> Vec<u8> {
        let mut body = Vec::new();
        body.extend(self.volume_serial.to_le_bytes());
        body.extend(self.volume_offset.to_le_bytes());
        body.extend(self.volume_bytes.to_le_bytes());
        let mut boot = self.old_boot_sector.clone();
        boot.resize(512, 0);
        body.extend(boot);
        body.extend((self.description.len() as u32).to_le_bytes());
        body.extend(self.description.as_bytes());
        let mut out = MAGIC.to_vec();
        out.extend((body.len() as u32).to_le_bytes());
        out.extend(crc32(&body).to_le_bytes());
        out.extend(body);
        out
    }

    fn decode(r: &mut impl Read) -> Result<Self> {
        let bad = |m: &str| Error::Corrupt(format!("journal: {m}"));
        let mut magic = [0u8; 8];
        r.read_exact(&mut magic)?;
        if &magic != MAGIC {
            return Err(bad("not an partition-manager journal"));
        }
        let mut b4 = [0u8; 4];
        r.read_exact(&mut b4)?;
        let len = u32::from_le_bytes(b4) as usize;
        if len > 1 << 20 {
            return Err(bad("header too large"));
        }
        r.read_exact(&mut b4)?;
        let crc = u32::from_le_bytes(b4);
        let mut body = vec![0u8; len];
        r.read_exact(&mut body)?;
        if crc32(&body) != crc || len < 4 + 8 + 8 + 512 + 4 {
            return Err(bad("header checksum mismatch"));
        }
        let u32_at = |o: usize| u32::from_le_bytes(body[o..o + 4].try_into().unwrap());
        let u64_at = |o: usize| u64::from_le_bytes(body[o..o + 8].try_into().unwrap());
        let dlen = u32_at(532) as usize;
        let desc = body.get(536..536 + dlen).ok_or_else(|| bad("bad description length"))?;
        Ok(Self {
            volume_serial: u32_at(0),
            volume_offset: u64_at(4),
            volume_bytes: u64_at(12),
            old_boot_sector: body[20..532].to_vec(),
            description: String::from_utf8_lossy(desc).into_owned(),
        })
    }
}

/// An open journal being written.
pub struct Journal {
    file: File,
    path: PathBuf,
    records: u64,
    bytes: u64,
}

impl Journal {
    /// Creates a new journal; fails if the file already exists.
    pub fn create(path: impl AsRef<Path>, header: &JournalHeader) -> Result<Self> {
        let path = path.as_ref().to_path_buf();
        let mut file = OpenOptions::new().write(true).create_new(true).open(&path)?;
        file.write_all(&header.encode())?;
        file.sync_all()?;
        Ok(Self { file, path, records: 0, bytes: 0 })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Saves the current contents of `[offset, offset + len)` and syncs.
    pub fn record<D: BlockDevice + ?Sized>(&mut self, dev: &mut D, offset: u64, len: u64) -> Result<()> {
        let mut done = 0;
        while done < len {
            let n = (len - done).min(CHUNK);
            let mut data = vec![0u8; n as usize];
            dev.read_at(offset + done, &mut data)?;
            let mut rec = Vec::with_capacity(data.len() + 20);
            rec.extend(REC);
            rec.extend((offset + done).to_le_bytes());
            rec.extend((n as u32).to_le_bytes());
            rec.extend(crc32(&data).to_le_bytes());
            rec.extend(&data);
            self.file.write_all(&rec)?;
            done += n;
            self.records += 1;
            self.bytes += n;
        }
        self.file.sync_data()?;
        Ok(())
    }

    /// Marks the operation as completed.
    pub fn finish(&mut self) -> Result<()> {
        self.file.write_all(DONE)?;
        self.file.sync_all()?;
        Ok(())
    }

    pub fn stats(&self) -> (u64, u64) {
        (self.records, self.bytes)
    }
}

#[derive(Clone, Debug)]
struct RecordRef {
    file_pos: u64,
    offset: u64,
    len: u32,
}

/// A journal read back from disk.
pub struct JournalFile {
    pub header: JournalHeader,
    /// True when the operation finished (nothing to roll back).
    pub complete: bool,
    /// True when a trailing partial record was ignored.
    pub torn_tail: bool,
    records: Vec<RecordRef>,
    file: File,
}

impl JournalFile {
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        let file = File::open(path)?;
        let mut r = BufReader::new(file.try_clone()?);
        let header = JournalHeader::decode(&mut r)?;
        let mut pos = r.stream_position()?;
        let mut records = Vec::new();
        let (mut complete, mut torn_tail) = (false, false);
        loop {
            let mut tag = [0u8; 4];
            match r.read_exact(&mut tag) {
                Ok(()) => {}
                Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => {
                    torn_tail = pos != r.stream_position()?;
                    break;
                }
                Err(e) => return Err(e.into()),
            }
            if &tag == DONE {
                complete = true;
                break;
            }
            if &tag != REC {
                torn_tail = true;
                break;
            }
            let mut h = [0u8; 16];
            if r.read_exact(&mut h).is_err() {
                torn_tail = true;
                break;
            }
            let offset = u64::from_le_bytes(h[0..8].try_into().unwrap());
            let len = u32::from_le_bytes(h[8..12].try_into().unwrap());
            let crc = u32::from_le_bytes(h[12..16].try_into().unwrap());
            let mut data = vec![0u8; len as usize];
            if r.read_exact(&mut data).is_err() || crc32(&data) != crc {
                torn_tail = true;
                break;
            }
            records.push(RecordRef { file_pos: pos + 20, offset, len });
            pos += 20 + len as u64;
        }
        Ok(Self { header, complete, torn_tail, records, file })
    }

    pub fn record_count(&self) -> usize {
        self.records.len()
    }

    pub fn saved_bytes(&self) -> u64 {
        self.records.iter().map(|r| r.len as u64).sum()
    }

    /// Writes all saved originals back, newest first, then flushes.
    pub fn rollback<D: BlockDevice + ?Sized>(&mut self, dev: &mut D) -> Result<()> {
        for rec in self.records.iter().rev() {
            let mut data = vec![0u8; rec.len as usize];
            self.file.seek(SeekFrom::Start(rec.file_pos))?;
            self.file.read_exact(&mut data)?;
            dev.write_at(rec.offset, &data)?;
        }
        dev.flush()?;
        Ok(())
    }
}
