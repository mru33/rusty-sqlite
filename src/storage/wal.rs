//! Read and write support for SQLite write-ahead logs.
//!
//! The WAL is a sequence of frames, each holding one database page. A
//! frame whose "database size" field is non-zero commits everything up to
//! it, so readers only see frames up to the last commit.
//! See <https://sqlite.org/fileformat2.html#the_write_ahead_log>.

use std::{
    collections::HashMap,
    fs::{File, OpenOptions},
    io::{Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};

use crate::error::{Error, Result};

/// Size of the WAL header.
pub const WAL_HEADER_SIZE: usize = 32;
/// Size of each frame header.
pub const FRAME_HEADER_SIZE: usize = 24;
/// The only WAL format version we understand.
pub const WAL_VERSION: u32 = 3_007_000;
/// WAL magic number; the low bit selects the checksum word order.
pub const WAL_MAGIC: u32 = 0x377f_0682;
/// Sector size used to align the tail of a committed WAL.
const WAL_SECTOR_SIZE: usize = crate::storage::pager::SECTOR_SIZE as usize;

// ---------------------------------------------------------------------------
// WAL-index (the `-shm` shared-memory file)
// ---------------------------------------------------------------------------

/// Version stored in a WAL-index header (`WALINDEX_MAX_VERSION`).
pub const WALINDEX_VERSION: u32 = 3_007_000;
/// Size of the WAL-index header: two header copies plus checkpoint info.
pub const WALINDEX_HEADER_SIZE: usize = 136;
/// Offset of the checkpoint info (after the two 48-byte header copies).
const WALINDEX_CKPT_OFFSET: usize = 96;
/// Frames covered by one hash-table block.
const HASHTABLE_NPAGE: u32 = 4096;
/// Hash slots per block: two per frame, a power of two.
const HASHTABLE_NSLOT: usize = 8192;
/// Multiplier of the page-number hash.
const HASHTABLE_HASH_1: u32 = 383;
/// Frames covered by the first hash-table block (the header shares it).
const HASHTABLE_NPAGE_ONE: u32 = HASHTABLE_NPAGE - (WALINDEX_HEADER_SIZE as u32 / 4);
/// Bytes per WAL-index page: one hash-table block.
const WALINDEX_PAGE_SIZE: usize = HASHTABLE_NSLOT * 2 + HASHTABLE_NPAGE as usize * 4;
/// Reader slots in the checkpoint info (`WAL_NREADER`).
const WAL_NREADER: usize = 5;
/// Marker for an unused reader slot.
const READMARK_NOT_USED: u32 = 0xffff_ffff;
/// Ownership marker stored in the WAL-index header's unused field.
///
/// SQLite leaves bytes 4..8 of each header copy zero. rusty-sqlite writes
/// this marker instead, so a `-shm` file can be recognized as ours across
/// processes and crashes. The stored checksum is computed with the marker
/// treated as zero, which means a real `sqlite3` process sees a checksum
/// mismatch and refuses to trust our index instead of silently sharing it.
pub const WALINDEX_OWNER_MAGIC: u32 = 0x5253_5157;

fn ne_u16(bytes: &[u8], offset: usize) -> u16 {
    u16::from_ne_bytes([bytes[offset], bytes[offset + 1]])
}

fn ne_u32(bytes: &[u8], offset: usize) -> u32 {
    u32::from_ne_bytes(bytes[offset..offset + 4].try_into().unwrap_or([0; 4]))
}

fn put_ne_u16(bytes: &mut [u8], offset: usize, value: u16) {
    bytes[offset..offset + 2].copy_from_slice(&value.to_ne_bytes());
}

fn put_ne_u32(bytes: &mut [u8], offset: usize, value: u32) {
    bytes[offset..offset + 4].copy_from_slice(&value.to_ne_bytes());
}

/// The checksum SQLite uses on the WAL-index header: native word order.
fn native_checksum(data: &[u8]) -> [u32; 2] {
    checksum(cfg!(target_endian = "big"), [0, 0], data)
}

/// Encodes a page size the way the WAL-index header stores it: `1` is 64 KiB.
fn encode_index_page_size(page_size: u32) -> u16 {
    ((page_size & 0xff00) | (page_size >> 16)) as u16
}

/// Decodes the page-size field of a WAL-index header.
fn decode_index_page_size(encoded: u16) -> u32 {
    u32::from(encoded & 0xfe00) + (u32::from(encoded & 0x0001) << 16)
}

/// Reinterprets the WAL salts the way the WAL-index stores them.
///
/// [`Wal::salt`] is read from the WAL as big-endian numbers, but SQLite
/// `memcpy`s the eight salt bytes into `u32` fields of the index header, so
/// the index holds the native interpretation of those bytes.
fn native_salt(salt: [u32; 2]) -> [u32; 2] {
    [
        u32::from_ne_bytes(salt[0].to_be_bytes()),
        u32::from_ne_bytes(salt[1].to_be_bytes()),
    ]
}

/// One copy of the 48-byte WAL-index header.
///
/// All multi-byte fields are in native byte order: the `-shm` file is
/// process-local shared memory and SQLite copies the struct verbatim.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WalIndexHeader {
    /// WAL-index format version.
    pub version: u32,
    /// Ownership marker; see [`WALINDEX_OWNER_MAGIC`].
    pub owner: u32,
    /// Counter bumped on every header update.
    pub change: u32,
    /// Whether the header has been initialized.
    pub is_init: bool,
    /// Whether WAL checksums treat words as big-endian.
    pub big_end_cksum: bool,
    /// Database page size in bytes (`1` decodes to 65536).
    pub page_size: u32,
    /// Last valid frame in the WAL.
    pub mx_frame: u32,
    /// Database size in pages.
    pub n_page: u32,
    /// Checksum of the last frame in the log.
    pub frame_checksum: [u32; 2],
    /// The two salts copied from the WAL header.
    pub salt: [u32; 2],
    /// Checksum over all prior fields.
    pub checksum: [u32; 2],
}

impl WalIndexHeader {
    fn decode(bytes: &[u8]) -> Self {
        Self {
            version: ne_u32(bytes, 0),
            owner: ne_u32(bytes, 4),
            change: ne_u32(bytes, 8),
            is_init: bytes[12] != 0,
            big_end_cksum: bytes[13] != 0,
            page_size: decode_index_page_size(ne_u16(bytes, 14)),
            mx_frame: ne_u32(bytes, 16),
            n_page: ne_u32(bytes, 20),
            frame_checksum: [ne_u32(bytes, 24), ne_u32(bytes, 28)],
            salt: [ne_u32(bytes, 32), ne_u32(bytes, 36)],
            checksum: [ne_u32(bytes, 40), ne_u32(bytes, 44)],
        }
    }

    fn encode(&self) -> [u8; 48] {
        let mut bytes = [0u8; 48];
        put_ne_u32(&mut bytes, 0, self.version);
        put_ne_u32(&mut bytes, 4, self.owner);
        put_ne_u32(&mut bytes, 8, self.change);
        bytes[12] = u8::from(self.is_init);
        bytes[13] = u8::from(self.big_end_cksum);
        put_ne_u16(&mut bytes, 14, encode_index_page_size(self.page_size));
        put_ne_u32(&mut bytes, 16, self.mx_frame);
        put_ne_u32(&mut bytes, 20, self.n_page);
        put_ne_u32(&mut bytes, 24, self.frame_checksum[0]);
        put_ne_u32(&mut bytes, 28, self.frame_checksum[1]);
        put_ne_u32(&mut bytes, 32, self.salt[0]);
        put_ne_u32(&mut bytes, 36, self.salt[1]);
        let checksum = native_checksum(&checksum_input(&bytes));
        put_ne_u32(&mut bytes, 40, checksum[0]);
        put_ne_u32(&mut bytes, 44, checksum[1]);
        bytes
    }
}

/// The bytes covered by a WAL-index header checksum.
///
/// For an ordinary (SQLite) header this is the first 40 bytes verbatim. For
/// a header owned by rusty-sqlite the ownership marker is treated as zero,
/// so the checksum deliberately differs from the one SQLite would compute
/// and SQLite rejects the header as invalid.
fn checksum_input(header: &[u8; 48]) -> [u8; 40] {
    let mut input = [0u8; 40];
    input.copy_from_slice(&header[0..40]);
    if ne_u32(header, 4) == WALINDEX_OWNER_MAGIC {
        input[4..8].fill(0);
    }
    input
}

/// Decodes and validates both copies of a WAL-index header.
///
/// Returns `None` when the index is uninitialized, torn, checksum-broken or
/// written by an unsupported version.
fn decode_index_header(data: &[u8]) -> Option<WalIndexHeader> {
    if data.len() < WALINDEX_HEADER_SIZE {
        return None;
    }
    let first = WalIndexHeader::decode(&data[0..48]);
    let second = WalIndexHeader::decode(&data[48..96]);
    if first != second || !first.is_init || first.version != WALINDEX_VERSION {
        return None;
    }
    let header_bytes: [u8; 48] = data[0..48].try_into().ok()?;
    if native_checksum(&checksum_input(&header_bytes)) != first.checksum {
        return None;
    }
    let page_size = first.page_size;
    if !(512..=65536).contains(&page_size) || !page_size.is_power_of_two() {
        return None;
    }
    Some(first)
}

/// An in-memory image of SQLite's WAL-index (`-shm`) file.
///
/// The file is a 136-byte header (two copies of [`WalIndexHeader`] followed
/// by the checkpoint info) and a sequence of 32 KiB hash-table blocks. Each
/// block maps database page numbers to WAL frame numbers so a reader can
/// find a page without scanning the log. Everything is stored in native byte
/// order, exactly like SQLite's memory-mapped structs.
#[derive(Clone, Debug)]
pub struct WalIndex {
    page_size: u32,
    /// Ownership marker copied from (and written to) the header.
    owner: u32,
    data: Vec<u8>,
    /// Decoded and validated header; `data` is only mutated through the
    /// methods below, which refresh this cache.
    cached_header: Option<WalIndexHeader>,
}

impl WalIndex {
    /// An empty index (no valid header) for a database page size.
    #[must_use]
    pub fn new(page_size: u32) -> Self {
        Self {
            page_size,
            owner: 0,
            data: vec![0; WALINDEX_PAGE_SIZE],
            cached_header: None,
        }
    }

    /// Wraps raw `-shm` bytes, padding to whole WAL-index pages.
    #[must_use]
    pub fn from_bytes(page_size: u32, bytes: &[u8]) -> Self {
        let pages = bytes.len().div_ceil(WALINDEX_PAGE_SIZE).max(1);
        let mut data = vec![0; pages * WALINDEX_PAGE_SIZE];
        data[..bytes.len()].copy_from_slice(bytes);
        let owner = if bytes.len() >= 8 {
            ne_u32(bytes, 4)
        } else {
            0
        };
        let cached_header = decode_index_header(&data);
        Self {
            page_size,
            owner,
            data,
            cached_header,
        }
    }

    /// Reads the `-shm` file next to `database`, if it exists.
    ///
    /// A shared whole-file lock is held while the bytes are read, so a
    /// concurrent rusty-sqlite writer's read-modify-write never yields a
    /// torn snapshot. The lock is released before returning; the caller
    /// validates the copy against the WAL.
    pub fn read(database: &Path, page_size: u32) -> Result<Option<Self>> {
        let path = shm_path(database);
        let mut file = match File::open(&path) {
            Ok(file) => file,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(err) => return Err(err.into()),
        };
        file.lock_shared()?;
        let mut bytes = Vec::new();
        let read = file.read_to_end(&mut bytes);
        let unlocked = file.unlock();
        read?;
        unlocked?;
        Ok(Some(Self::from_bytes(page_size, &bytes)))
    }

    /// Writes the index to the `-shm` file next to `database`.
    ///
    /// An exclusive whole-file lock serializes writers across processes.
    /// The operating system drops it if the process dies, so a crash cannot
    /// leave the index permanently locked.
    pub fn write(&self, database: &Path) -> Result<()> {
        let mut file = OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(shm_path(database))?;
        file.lock()?;
        // The index is volatile shared state: it is recovered from the WAL
        // after a crash, so there is no need to fsync it.
        let written = file
            .seek(SeekFrom::Start(0))
            .and_then(|_| file.write_all(&self.data))
            .and_then(|()| file.set_len(self.data.len() as u64));
        let unlocked = file.unlock();
        written?;
        unlocked?;
        Ok(())
    }

    /// The ownership marker in the header (`0` for a plain SQLite index).
    #[must_use]
    pub fn owner(&self) -> u32 {
        self.owner
    }

    /// Marks the index as rusty-sqlite's own.
    ///
    /// The two header copies are rewritten with the ownership marker and the
    /// checksum that goes with it. A header that is not yet initialized just
    /// records the marker for the next [`Self::set_from_wal`].
    pub fn claim(&mut self) {
        self.owner = WALINDEX_OWNER_MAGIC;
        if self.data.len() < WALINDEX_HEADER_SIZE {
            return;
        }
        let mut header = WalIndexHeader::decode(&self.data[0..48]);
        header.owner = WALINDEX_OWNER_MAGIC;
        let bytes = header.encode();
        self.data[0..48].copy_from_slice(&bytes);
        self.data[48..96].copy_from_slice(&bytes);
        self.cached_header = decode_index_header(&self.data);
    }

    /// The raw bytes of the index.
    #[must_use]
    pub fn as_bytes(&self) -> &[u8] {
        &self.data
    }

    /// The page size this index was built for.
    #[must_use]
    pub fn page_size(&self) -> u32 {
        self.page_size
    }

    /// The validated header, or `None` when the index is uninitialized,
    /// torn, checksum-broken or written by an unsupported version.
    #[must_use]
    pub fn header(&self) -> Option<WalIndexHeader> {
        self.cached_header
    }

    /// Whether the index carries a usable header.
    #[must_use]
    pub fn is_valid(&self) -> bool {
        self.header().is_some()
    }

    /// Whether the index describes exactly the committed state of `wal`.
    ///
    /// Salts, page size and checksum byte order identify the WAL
    /// generation; `mxFrame`, `nPage` and the frame checksum identify the
    /// commit. Anything else is stale or belongs to another database.
    #[must_use]
    pub fn matches_wal(&self, wal: &Wal) -> bool {
        let Some(header) = self.header() else {
            return false;
        };
        if header.page_size != wal.page_size
            || header.big_end_cksum != wal.big_endian
            || header.salt != native_salt(wal.salt)
            || header.mx_frame != wal.mx_frame
        {
            return false;
        }
        if header.mx_frame == 0 {
            return header.n_page == 0;
        }
        header.n_page == wal.db_size && header.frame_checksum == wal.commit_checksum
    }

    /// Whether this index describes an earlier or equal commit of the same
    /// WAL generation as `wal`, so new frames can be appended incrementally.
    #[must_use]
    pub fn is_prefix_of(&self, wal: &Wal) -> bool {
        let Some(header) = self.header() else {
            return false;
        };
        header.page_size == wal.page_size
            && header.big_end_cksum == wal.big_endian
            && header.salt == native_salt(wal.salt)
            && header.mx_frame <= wal.mx_frame
    }

    /// Number of frames the index covers.
    #[must_use]
    pub fn mx_frame(&self) -> u32 {
        self.header().map_or(0, |header| header.mx_frame)
    }

    /// Database size in pages recorded by the index.
    #[must_use]
    pub fn n_page(&self) -> u32 {
        self.header().map_or(0, |header| header.n_page)
    }

    /// Rebuilds the hash tables and header from the committed frames of
    /// `wal`, discarding any previous contents.
    pub fn recover(&mut self, wal: &Wal) {
        self.page_size = wal.page_size;
        let pages = if wal.mx_frame == 0 {
            1
        } else {
            hash_page(wal.mx_frame) as usize + 1
        };
        self.data = vec![0; pages * WALINDEX_PAGE_SIZE];
        self.cached_header = None;
        // The storage was just zeroed, so each frame only needs its page
        // number and hash slot written; no per-frame allocation or clearing.
        for (index, &pgno) in wal.frame_pages.iter().enumerate() {
            let frame = index as u32 + 1;
            self.insert_frame(frame, pgno, false)
                .expect("frame numbers fit in the hash tables");
        }
        self.set_from_wal(wal);
        self.reset_checkpoint_info(wal.mx_frame);
    }

    /// An index freshly recovered from `wal`.
    #[must_use]
    pub fn recovered(wal: &Wal) -> Self {
        let mut index = Self::new(wal.page_size);
        index.recover(wal);
        index
    }

    /// Rewrites the header from `wal`, keeping the WAL generation identity.
    pub fn set_from_wal(&mut self, wal: &Wal) {
        let change = if self.data.len() >= 12 {
            ne_u32(&self.data, 8)
        } else {
            0
        }
        .wrapping_add(1);
        let header = WalIndexHeader {
            version: WALINDEX_VERSION,
            owner: self.owner,
            change,
            is_init: true,
            big_end_cksum: wal.big_endian,
            page_size: wal.page_size,
            mx_frame: wal.mx_frame,
            n_page: wal.db_size,
            frame_checksum: wal.commit_checksum,
            salt: native_salt(wal.salt),
            checksum: [0, 0],
        };
        let bytes = header.encode();
        self.data[0..48].copy_from_slice(&bytes);
        self.data[48..96].copy_from_slice(&bytes);
        self.cached_header = decode_index_header(&self.data);
    }

    /// Adds one frame to the hash tables.
    pub fn append(&mut self, frame: u32, pgno: u32) -> Result<()> {
        if frame == 0 || pgno == 0 {
            return Err(Error::InvalidDatabase("WAL index frame is zero"));
        }
        let block = hash_page(frame);
        self.ensure_pages(block as usize + 1);
        self.insert_frame(frame, pgno, true)
    }

    /// Inserts one frame into an already allocated hash table.
    ///
    /// When `clear_block` is set and this is the first entry of a block, the
    /// block's page-number and hash-slot arrays are cleared first, including
    /// leftovers from a writer that exited mid-transaction.
    fn insert_frame(&mut self, frame: u32, pgno: u32, clear_block: bool) -> Result<()> {
        let block = hash_page(frame);
        let base = block as usize * WALINDEX_PAGE_SIZE;
        let (pgno_offset, hash_offset, zero) = block_layout(block);
        let index = frame - zero;

        if clear_block && index == 1 {
            let start = base + pgno_offset;
            let end = base + hash_offset + HASHTABLE_NSLOT * 2;
            self.data[start..end].fill(0);
        }

        put_ne_u32(
            &mut self.data,
            base + pgno_offset + (index as usize - 1) * 4,
            pgno,
        );
        let mut slot = hash_slot(pgno);
        for _ in 0..HASHTABLE_NSLOT {
            let at = base + hash_offset + slot * 2;
            if ne_u16(&self.data, at) == 0 {
                put_ne_u16(&mut self.data, at, index as u16);
                return Ok(());
            }
            slot = (slot + 1) & (HASHTABLE_NSLOT - 1);
        }
        Err(Error::InvalidDatabase("WAL index hash table is full"))
    }

    /// The highest frame at or below `mxFrame` holding `pgno`.
    #[must_use]
    pub fn lookup(&self, pgno: u32) -> Option<u32> {
        let header = self.header()?;
        if header.mx_frame == 0 || pgno == 0 {
            return None;
        }
        let mut best = 0;
        let mut block = i64::from(hash_page(header.mx_frame));
        while block >= 0 {
            let block_number = block as u32;
            let base = block_number as usize * WALINDEX_PAGE_SIZE;
            if base + WALINDEX_PAGE_SIZE <= self.data.len() {
                let (pgno_offset, hash_offset, zero) = block_layout(block_number);
                let max_value = if block_number == 0 {
                    HASHTABLE_NPAGE_ONE
                } else {
                    HASHTABLE_NPAGE
                };
                let mut slot = hash_slot(pgno);
                for _ in 0..HASHTABLE_NSLOT {
                    let at = base + hash_offset + slot * 2;
                    let value = u32::from(ne_u16(&self.data, at));
                    if value == 0 {
                        break;
                    }
                    // A corrupted slot can point outside the block's page array.
                    if value > max_value {
                        break;
                    }
                    let Some(frame) = zero.checked_add(value) else {
                        break;
                    };
                    let stored = ne_u32(&self.data, base + pgno_offset + (value as usize - 1) * 4);
                    if frame <= header.mx_frame && frame > best && stored == pgno {
                        best = frame;
                    }
                    slot = (slot + 1) & (HASHTABLE_NSLOT - 1);
                }
            }
            block -= 1;
        }
        (best != 0).then_some(best)
    }

    /// The page number stored for `frame`, read straight from the mapping.
    #[must_use]
    pub fn frame_page(&self, frame: u32) -> Option<u32> {
        if frame == 0 {
            return None;
        }
        let block = hash_page(frame);
        let (pgno_offset, _, zero) = block_layout(block);
        if frame <= zero {
            return None;
        }
        let index = frame - zero;
        let max = if block == 0 {
            HASHTABLE_NPAGE_ONE
        } else {
            HASHTABLE_NPAGE
        };
        if index > max {
            return None;
        }
        let at = block as usize * WALINDEX_PAGE_SIZE + pgno_offset + (index as usize - 1) * 4;
        if at + 4 > self.data.len() {
            return None;
        }
        Some(ne_u32(&self.data, at))
    }

    fn ensure_pages(&mut self, pages: usize) {
        if self.data.len() < pages * WALINDEX_PAGE_SIZE {
            self.data.resize(pages * WALINDEX_PAGE_SIZE, 0);
        }
    }

    /// Number of frames already copied into the database.
    #[must_use]
    pub fn n_backfill(&self) -> u32 {
        ne_u32(&self.data, WALINDEX_CKPT_OFFSET)
    }

    /// Records how many frames were copied into the database.
    pub fn set_n_backfill(&mut self, value: u32) {
        put_ne_u32(&mut self.data, WALINDEX_CKPT_OFFSET, value);
    }

    /// Largest backfill a checkpoint has attempted.
    #[must_use]
    pub fn n_backfill_attempted(&self) -> u32 {
        ne_u32(&self.data, WALINDEX_CKPT_OFFSET + 32)
    }

    /// Records the largest attempted backfill.
    pub fn set_n_backfill_attempted(&mut self, value: u32) {
        put_ne_u32(&mut self.data, WALINDEX_CKPT_OFFSET + 32, value);
    }

    /// One reader mark.
    #[must_use]
    pub fn read_mark(&self, slot: usize) -> u32 {
        assert!(slot < WAL_NREADER);
        ne_u32(&self.data, WALINDEX_CKPT_OFFSET + 4 + slot * 4)
    }

    /// Sets one reader mark.
    pub fn set_read_mark(&mut self, slot: usize, value: u32) {
        assert!(slot < WAL_NREADER);
        put_ne_u32(&mut self.data, WALINDEX_CKPT_OFFSET + 4 + slot * 4, value);
    }

    /// Resets the checkpoint info as SQLite does after recovery.
    pub fn reset_checkpoint_info(&mut self, mx_frame: u32) {
        self.set_n_backfill(0);
        self.set_n_backfill_attempted(mx_frame);
        self.set_read_mark(0, 0);
        for slot in 1..WAL_NREADER {
            let value = if slot == 1 && mx_frame > 0 {
                mx_frame
            } else {
                READMARK_NOT_USED
            };
            self.set_read_mark(slot, value);
        }
    }
}

/// The WAL-index page holding the hash table for `frame`.
fn hash_page(frame: u32) -> u32 {
    (frame + HASHTABLE_NPAGE - HASHTABLE_NPAGE_ONE - 1) / HASHTABLE_NPAGE
}

/// Offsets within one hash-table block: page numbers, hash slots and the
/// frame number of the first entry.
fn block_layout(block: u32) -> (usize, usize, u32) {
    if block == 0 {
        (WALINDEX_HEADER_SIZE, HASHTABLE_NPAGE as usize * 4, 0)
    } else {
        (
            0,
            HASHTABLE_NPAGE as usize * 4,
            HASHTABLE_NPAGE_ONE + (block - 1) * HASHTABLE_NPAGE,
        )
    }
}

/// SQLite's page-number hash.
fn hash_slot(pgno: u32) -> usize {
    (pgno.wrapping_mul(HASHTABLE_HASH_1) & (HASHTABLE_NSLOT as u32 - 1)) as usize
}

/// Path of the write-ahead log for a database.
#[must_use]
pub fn wal_path(database: &Path) -> PathBuf {
    let mut name = database.as_os_str().to_owned();
    name.push("-wal");
    PathBuf::from(name)
}

/// Path of the shared-memory index for a WAL database.
#[must_use]
pub fn shm_path(database: &Path) -> PathBuf {
    let mut name = database.as_os_str().to_owned();
    name.push("-shm");
    PathBuf::from(name)
}

/// Makes directory entry changes (WAL create/delete) durable.
fn sync_parent_directory(path: &Path) {
    #[cfg(unix)]
    {
        if let Some(parent) = path.parent()
            && let Ok(directory) = File::open(parent)
        {
            let _ = directory.sync_all();
        }
    }
    #[cfg(not(unix))]
    {
        let _ = path;
    }
}

fn be_u32(bytes: &[u8], offset: usize) -> u32 {
    let slice = &bytes[offset..offset + 4];
    u32::from_be_bytes([slice[0], slice[1], slice[2], slice[3]])
}

fn put_u32(bytes: &mut [u8], offset: usize, value: u32) {
    bytes[offset..offset + 4].copy_from_slice(&value.to_be_bytes());
}

/// SQLite's cumulative WAL checksum over 32-bit words.
pub fn checksum(big_endian: bool, state: [u32; 2], data: &[u8]) -> [u32; 2] {
    let mut s0 = state[0];
    let mut s1 = state[1];
    let chunks = data.as_chunks::<8>().0;
    let (pairs, remainder) = chunks.as_chunks::<2>();
    if big_endian {
        for pair in pairs {
            let a = u32::from_be_bytes([pair[0][0], pair[0][1], pair[0][2], pair[0][3]]);
            let b = u32::from_be_bytes([pair[0][4], pair[0][5], pair[0][6], pair[0][7]]);
            let c = u32::from_be_bytes([pair[1][0], pair[1][1], pair[1][2], pair[1][3]]);
            let d = u32::from_be_bytes([pair[1][4], pair[1][5], pair[1][6], pair[1][7]]);
            s0 = s0.wrapping_add(a).wrapping_add(s1);
            s1 = s1.wrapping_add(b).wrapping_add(s0);
            s0 = s0.wrapping_add(c).wrapping_add(s1);
            s1 = s1.wrapping_add(d).wrapping_add(s0);
        }
    } else {
        for pair in pairs {
            let a = u32::from_le_bytes([pair[0][0], pair[0][1], pair[0][2], pair[0][3]]);
            let b = u32::from_le_bytes([pair[0][4], pair[0][5], pair[0][6], pair[0][7]]);
            let c = u32::from_le_bytes([pair[1][0], pair[1][1], pair[1][2], pair[1][3]]);
            let d = u32::from_le_bytes([pair[1][4], pair[1][5], pair[1][6], pair[1][7]]);
            s0 = s0.wrapping_add(a).wrapping_add(s1);
            s1 = s1.wrapping_add(b).wrapping_add(s0);
            s0 = s0.wrapping_add(c).wrapping_add(s1);
            s1 = s1.wrapping_add(d).wrapping_add(s0);
        }
    }
    if let Some(pair) = remainder.first() {
        let (a, b) = if big_endian {
            (
                u32::from_be_bytes([pair[0], pair[1], pair[2], pair[3]]),
                u32::from_be_bytes([pair[4], pair[5], pair[6], pair[7]]),
            )
        } else {
            (
                u32::from_le_bytes([pair[0], pair[1], pair[2], pair[3]]),
                u32::from_le_bytes([pair[4], pair[5], pair[6], pair[7]]),
            )
        };
        s0 = s0.wrapping_add(a).wrapping_add(s1);
        s1 = s1.wrapping_add(b).wrapping_add(s0);
    }
    [s0, s1]
}

/// A pseudo-random salt for a fresh WAL header. Sameness is harmless; the
/// salt only distinguishes WAL generations.
fn random_salt() -> u32 {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_nanos() as u32);
    nanos ^ std::process::id().rotate_left(16)
}

/// A view of a WAL file that can also append frames.
pub struct Wal {
    page_size: u32,
    db_size: u32,
    mx_frame: u32,
    image: Vec<u8>,
    /// Page number to the offset of its data in `image`.
    pages: HashMap<u32, usize>,
    /// Page number of every committed frame, in frame order.
    frame_pages: Vec<u32>,
    /// Whether frame checksums treat words as big-endian.
    big_endian: bool,
    /// The two salts in the current WAL header.
    salt: [u32; 2],
    /// Checkpoint sequence number from the WAL header.
    checkpoint_seq: u32,
    /// Checksum of the WAL header (also the start of the frame chain).
    header_checksum: [u32; 2],
    /// Checksum after the last committed frame.
    commit_checksum: [u32; 2],
    /// A validated `-shm` index snapshot, when one was present at read.
    index: Option<WalIndex>,
}

impl Wal {
    /// Reads the committed frames of the WAL next to `database`.
    ///
    /// Returns `None` when there is no usable WAL. Uncommitted frames are
    /// ignored, and the whole file is snapshotted so a concurrent writer
    /// cannot change it under us.
    pub fn read(database: &Path, page_size_hint: Option<u32>) -> Result<Option<Self>> {
        Ok(Self::read_inner(database, page_size_hint)?.filter(|wal| wal.mx_frame > 0))
    }

    /// Reads an existing WAL for appending, even when it has no committed
    /// frames yet. Returns `None` when the header is missing or invalid.
    pub fn open_for_write(database: &Path, page_size_hint: Option<u32>) -> Result<Option<Self>> {
        Self::read_inner(database, page_size_hint)
    }

    /// An empty WAL state, used when the log file is empty or unusable.
    pub fn empty(page_size: u32) -> Self {
        Self {
            page_size,
            db_size: 0,
            mx_frame: 0,
            image: Vec::new(),
            pages: HashMap::new(),
            frame_pages: Vec::new(),
            big_endian: false,
            salt: [random_salt(), random_salt()],
            checkpoint_seq: 0,
            header_checksum: [0, 0],
            commit_checksum: [0, 0],
            index: None,
        }
    }

    /// Scans valid frames in the WAL image, returning the committed page
    /// map, ordered frame pages, database size, last commit frame, and the
    /// commit checksum.
    fn scan_frames(
        image: &[u8],
        page_size: u32,
        big_endian: bool,
        salt: [u32; 2],
        header_checksum: [u32; 2],
    ) -> (HashMap<u32, usize>, Vec<u32>, u32, u32, [u32; 2]) {
    let frame_size = FRAME_HEADER_SIZE + page_size as usize;
    let mut state = header_checksum;
    let mut commit_checksum = header_checksum;
    let mut pending: Vec<(u32, usize)> = Vec::new();
    let mut pending_frames: Vec<u32> = Vec::new();
    let mut frame_pages: Vec<u32> = Vec::new();
    let mut pages: HashMap<u32, usize> = HashMap::new();
    let mut db_size = 0;
    let mut mx_frame = 0;
    let mut frame = 0;
    let mut offset = WAL_HEADER_SIZE;

    while offset + frame_size <= image.len() {
        let frame_header = &image[offset..offset + FRAME_HEADER_SIZE];
        let pgno = be_u32(frame_header, 0);
        let truncate = be_u32(frame_header, 4);
        if pgno == 0
            || be_u32(frame_header, 8) != salt[0]
            || be_u32(frame_header, 12) != salt[1]
        {
            break;
        }
        state = checksum(big_endian, state, &frame_header[0..8]);
        state = checksum(
            big_endian,
            state,
            &image[offset + FRAME_HEADER_SIZE..offset + frame_size],
        );
        if state != [be_u32(frame_header, 16), be_u32(frame_header, 20)] {
            break;
        }

        frame += 1;
        pending.push((pgno, offset + FRAME_HEADER_SIZE));
        pending_frames.push(pgno);
        if truncate != 0 {
            mx_frame = frame;
            db_size = truncate;
            commit_checksum = state;
            for (page, data) in pending.drain(..) {
                pages.insert(page, data);
            }
            frame_pages.append(&mut pending_frames);
        }
        offset += frame_size;
    }
        (pages, frame_pages, db_size, mx_frame, commit_checksum)
    }

    fn read_inner(database: &Path, page_size_hint: Option<u32>) -> Result<Option<Self>> {
        let Ok(image) = std::fs::read(wal_path(database)) else {
            return Ok(None);
        };
        if image.len() < WAL_HEADER_SIZE {
            return Ok(None);
        }

        let magic = be_u32(&image, 0);
        if magic & !1 != WAL_MAGIC & !1 {
            return Ok(None);
        }
        let big_endian = magic & 1 == 1;
        let page_size = be_u32(&image, 8);
        if !(512..=65536).contains(&page_size) || !page_size.is_power_of_two() {
            return Ok(None);
        }
        if let Some(hint) = page_size_hint
            && hint != page_size
        {
            return Err(Error::InvalidDatabase(
                "WAL page size does not match the database",
            ));
        }

        let checkpoint_seq = be_u32(&image, 12);
        let salt = [be_u32(&image, 16), be_u32(&image, 20)];
        let header_checksum = [be_u32(&image, 24), be_u32(&image, 28)];
        if checksum(big_endian, [0, 0], &image[0..24]) != header_checksum {
            return Ok(None);
        }
        // Only after the header is known to be intact is a version number
        // meaningful: a torn or garbage header must not be mistaken for a
        // future format.
        if be_u32(&image, 4) != WAL_VERSION {
            return Err(Error::Unsupported("WAL file format version"));
        }

        let (mut pages, mut frame_pages, db_size, mx_frame, commit_checksum) =
            Self::scan_frames(
            &image,
            page_size,
            big_endian,
            salt,
            header_checksum,
        );

        pages.retain(|&page, _| page <= db_size);
        frame_pages.truncate(mx_frame as usize);
        let mut wal = Self {
            page_size,
            db_size,
            mx_frame,
            image,
            pages,
            frame_pages,
            big_endian,
            salt,
            checkpoint_seq,
            header_checksum,
            commit_checksum,
            index: None,
        };
        // A `-shm` index is only trusted when it describes exactly this
        // committed state; a stale or foreign one is ignored and the WAL
        // scan above remains authoritative. A valid foreign (non-rusty-sqlite)
        // index is never trusted or mutated: rebuild a process-local index from
        // the WAL frames so read-only access works without touching -shm.
        if let Ok(Some(index)) = WalIndex::read(database, page_size)
            && index.matches_wal(&wal)
        {
            if index.owner() == WALINDEX_OWNER_MAGIC {
                wal.index = Some(index);
            } else {
                wal.index = Some(WalIndex::recovered(&wal));
            }
        }
        Ok(Some(wal))
    }

    /// Database size in pages according to the last commit.
    #[must_use]
    pub fn db_size(&self) -> u32 {
        self.db_size
    }

    /// Number of frames in the last commit.
    #[must_use]
    pub fn mx_frame(&self) -> u32 {
        self.mx_frame
    }

    /// Page size recorded in the WAL header.
    #[must_use]
    pub fn page_size(&self) -> u32 {
        self.page_size
    }

    /// The two salts identifying the current WAL generation.
    #[must_use]
    pub fn salt(&self) -> [u32; 2] {
        self.salt
    }

    /// Whether frame checksums treat words as big-endian.
    #[must_use]
    pub fn big_endian(&self) -> bool {
        self.big_endian
    }

    /// Checksum after the last committed frame.
    #[must_use]
    pub fn commit_checksum(&self) -> [u32; 2] {
        self.commit_checksum
    }

    /// Checksum of the WAL header, where the frame chain starts.
    #[must_use]
    pub fn header_checksum(&self) -> [u32; 2] {
        self.header_checksum
    }

    /// Checkpoint sequence number from the WAL header.
    #[must_use]
    pub fn checkpoint_sequence(&self) -> u32 {
        self.checkpoint_seq
    }

    /// Page number of every committed frame, in frame order.
    #[must_use]
    pub fn frame_pages(&self) -> &[u32] {
        &self.frame_pages
    }

    /// The validated `-shm` index snapshot, when one matched this WAL.
    #[must_use]
    pub fn index(&self) -> Option<&WalIndex> {
        self.index.as_ref()
    }

    /// Replaces the attached `-shm` index snapshot.
    pub fn set_index(&mut self, index: Option<WalIndex>) {
        self.index = index;
    }

    /// The committed image of a page, if the WAL holds it.
    #[must_use]
    pub fn page(&self, pgno: u32) -> Option<&[u8]> {
        self.pages
            .get(&pgno)
            .map(|&offset| &self.image[offset..offset + self.page_size as usize])
    }

    /// Every committed page, in ascending page order.
    #[must_use]
    pub fn committed_pages(&self) -> Vec<(u32, Vec<u8>)> {
        let mut numbers: Vec<u32> = self
            .pages
            .keys()
            .copied()
            .filter(|&page| page <= self.db_size)
            .collect();
        numbers.sort_unstable();
        numbers
            .into_iter()
            .filter_map(|page| self.page(page).map(|data| (page, data.to_vec())))
            .collect()
    }

    /// Appends frames for one transaction and commits them.
    ///
    /// `frames` must be ordered by ascending page number; the last frame
    /// carries `db_size`. Frames after the last commit (from a crashed or
    /// rolled-back writer) are overwritten and the file is truncated to the
    /// new end.
    ///
    /// Nothing is written unless every frame is well formed. If the write
    /// itself fails, the partial tail is discarded again, so the log always
    /// ends at a commit boundary.
    pub fn append(
        &mut self,
        database: &Path,
        frames: &[(u32, Vec<u8>)],
        db_size: u32,
    ) -> Result<()> {
        self.append_impl(database, frames, db_size)
    }

    pub(crate) fn append_borrowed(
        &mut self,
        database: &Path,
        frames: &[(u32, &[u8])],
        db_size: u32,
    ) -> Result<()> {
        self.append_impl(database, frames, db_size)
    }

    fn append_impl<P: AsRef<[u8]>>(
        &mut self,
        database: &Path,
        frames: &[(u32, P)],
        db_size: u32,
    ) -> Result<()> {
        if frames.is_empty() {
            return Ok(());
        }
        if db_size == 0 {
            return Err(Error::InvalidDatabase("WAL commit has no database size"));
        }
        if self.image.len() < WAL_HEADER_SIZE {
            self.write_header(database)?;
        }

        let page_size = self.page_size as usize;
        let frame_size = FRAME_HEADER_SIZE + page_size;
        let start_frame = self.mx_frame;
        let start_offset = WAL_HEADER_SIZE + start_frame as usize * frame_size;

        // Validate before mutating the in-memory image so a malformed batch
        // leaves the WAL state unchanged.
        for (pgno, data) in frames {
            // A zero page number ends the readable chain, so it would hide
            // this very commit from every reader.
            if *pgno == 0 {
                return Err(Error::InvalidDatabase("WAL frame has page number zero"));
            }
            if data.as_ref().len() != page_size {
                return Err(Error::InvalidDatabase("WAL frame has the wrong size"));
            }
        }

        let original_len = self.image.len();
        if self.image.len() > start_offset {
            self.image.truncate(start_offset);
        } else if self.image.len() < start_offset {
            self.image.resize(start_offset, 0);
        }

        let total = frames.len() * frame_size;
        let padded_end = (start_offset + total).div_ceil(WAL_SECTOR_SIZE) * WAL_SECTOR_SIZE;
        self.image
            .reserve(padded_end.saturating_sub(self.image.len()));

        let mut state = self.commit_checksum;
        for (index, (pgno, data)) in frames.iter().enumerate() {
            let data = data.as_ref();
            let commit_size = if index + 1 == frames.len() {
                db_size
            } else {
                0
            };

            let mut frame_header = [0u8; FRAME_HEADER_SIZE];
            put_u32(&mut frame_header, 0, *pgno);
            put_u32(&mut frame_header, 4, commit_size);
            put_u32(&mut frame_header, 8, self.salt[0]);
            put_u32(&mut frame_header, 12, self.salt[1]);
            state = checksum(self.big_endian, state, &frame_header[0..8]);
            state = checksum(self.big_endian, state, data);
            put_u32(&mut frame_header, 16, state[0]);
            put_u32(&mut frame_header, 20, state[1]);

            self.image.extend_from_slice(&frame_header);
            self.image.extend_from_slice(data);
        }

        // Pad the tail to a sector boundary, as SQLite does for a durable
        // commit: readers ignore bytes past the commit frame, and the
        // padding is shorter than a frame, so it is never mistaken for one
        // and the checksum chain is unaffected.
        if padded_end > self.image.len() {
            self.image.resize(padded_end, 0);
        }
        let end_offset = padded_end;
        let mut file = OpenOptions::new()
            .read(true)
            .write(true)
            .open(wal_path(database))?;
        file.seek(SeekFrom::Start(start_offset as u64))?;
        let written = file
            .write_all(&self.image[start_offset..end_offset])
            .and_then(|()| file.set_len(end_offset as u64))
            .and_then(|()| file.sync_all());
        if let Err(err) = written {
            // Never leave a (possibly committed) frame tail behind.
            let _ = file.set_len(start_offset as u64);
            let _ = file.sync_all();
            // Mirror the truncation in the in-memory snapshot, so a retry
            // starts from the same commit boundary as the file.
            if original_len < start_offset {
                self.image.truncate(original_len);
            } else {
                self.image.truncate(start_offset);
            }
            return Err(err.into());
        }

        self.pages.reserve(frames.len());
        self.frame_pages.reserve(frames.len());
        let mut frame_number = start_frame;
        let mut data_offset = start_offset + FRAME_HEADER_SIZE;
        for (pgno, _) in frames {
            frame_number += 1;
            self.pages.insert(*pgno, data_offset);
            self.frame_pages.push(*pgno);
            data_offset += frame_size;
        }
        self.mx_frame = frame_number;
        self.db_size = db_size;
        self.commit_checksum = state;
        self.pages.retain(|&page, _| page <= db_size);
        // The index snapshot is now behind the log.
        self.index = None;
        Ok(())
    }

    /// Writes a fresh WAL header, discarding any frames. Salts and the
    /// checkpoint sequence advance when a checkpoint restarted the log.
    fn write_header(&mut self, database: &Path) -> Result<()> {
        let mut header = [0u8; WAL_HEADER_SIZE];
        let magic = if self.big_endian {
            WAL_MAGIC | 1
        } else {
            WAL_MAGIC
        };
        put_u32(&mut header, 0, magic);
        put_u32(&mut header, 4, WAL_VERSION);
        put_u32(&mut header, 8, self.page_size);
        put_u32(&mut header, 12, self.checkpoint_seq);
        put_u32(&mut header, 16, self.salt[0]);
        put_u32(&mut header, 20, self.salt[1]);
        let header_checksum = checksum(self.big_endian, [0, 0], &header[0..24]);
        put_u32(&mut header, 24, header_checksum[0]);
        put_u32(&mut header, 28, header_checksum[1]);

        let path = wal_path(database);
        let mut file = OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(&path)?;
        let written = file
            .seek(SeekFrom::Start(0))
            .and_then(|_| file.write_all(&header))
            .and_then(|()| file.set_len(WAL_HEADER_SIZE as u64))
            .and_then(|()| file.sync_all());
        if let Err(err) = written {
            // A half-written header must not be left in front of frames from
            // the previous generation.
            let _ = file.set_len(0);
            let _ = file.sync_all();
            return Err(err.into());
        }
        // The new WAL's directory entry must be durable before any frame
        // that relies on it.
        sync_parent_directory(&path);

        self.header_checksum = header_checksum;
        self.commit_checksum = header_checksum;
        self.image = header.to_vec();
        self.pages.clear();
        self.frame_pages.clear();
        self.index = None;
        self.mx_frame = 0;
        self.db_size = 0;
        Ok(())
    }

    /// Prepares the next write to start at frame one of a fresh WAL.
    ///
    /// The next commit writes a new header with an incremented checkpoint
    /// sequence, `salt1 + 1` and a fresh `salt2`, matching SQLite's log
    /// restart protocol.
    pub fn reset_after_checkpoint(&mut self) {
        self.checkpoint_seq = self.checkpoint_seq.wrapping_add(1);
        self.salt[0] = self.salt[0].wrapping_add(1);
        self.salt[1] = random_salt();
        self.image.clear();
        self.pages.clear();
        self.frame_pages.clear();
        self.index = None;
        self.mx_frame = 0;
        self.db_size = 0;
        self.header_checksum = [0, 0];
        self.commit_checksum = [0, 0];
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn header(page_size: u32, salt: [u32; 2]) -> Vec<u8> {
        header_endian(page_size, salt, false)
    }

    fn header_endian(page_size: u32, salt: [u32; 2], big_endian: bool) -> Vec<u8> {
        let mut header = vec![0u8; WAL_HEADER_SIZE];
        let magic = if big_endian { WAL_MAGIC | 1 } else { WAL_MAGIC };
        put_u32(&mut header, 0, magic);
        put_u32(&mut header, 4, WAL_VERSION);
        put_u32(&mut header, 8, page_size);
        put_u32(&mut header, 16, salt[0]);
        put_u32(&mut header, 20, salt[1]);
        let checksum = checksum(big_endian, [0, 0], &header[0..24]);
        put_u32(&mut header, 24, checksum[0]);
        put_u32(&mut header, 28, checksum[1]);
        header
    }

    fn frame(
        previous: [u32; 2],
        pgno: u32,
        db_size: u32,
        salt: [u32; 2],
        page: &[u8],
    ) -> (Vec<u8>, [u32; 2]) {
        frame_endian(previous, pgno, db_size, salt, page, false)
    }

    fn frame_endian(
        previous: [u32; 2],
        pgno: u32,
        db_size: u32,
        salt: [u32; 2],
        page: &[u8],
        big_endian: bool,
    ) -> (Vec<u8>, [u32; 2]) {
        let mut data = vec![0u8; FRAME_HEADER_SIZE + page.len()];
        put_u32(&mut data, 0, pgno);
        put_u32(&mut data, 4, db_size);
        put_u32(&mut data, 8, salt[0]);
        put_u32(&mut data, 12, salt[1]);
        data[FRAME_HEADER_SIZE..].copy_from_slice(page);
        let state = checksum(big_endian, previous, &data[0..8]);
        let state = checksum(big_endian, state, page);
        put_u32(&mut data, 16, state[0]);
        put_u32(&mut data, 20, state[1]);
        (data, state)
    }

    /// A WAL image with one frame per entry. Each entry is
    /// `(page number, database size, page fill byte)`; a non-zero database
    /// size marks the frame as a commit.
    fn wal_image(page_size: u32, salt: [u32; 2], frames: &[(u32, u32, u8)]) -> Vec<u8> {
        wal_image_endian(page_size, salt, frames, false)
    }

    fn wal_image_endian(
        page_size: u32,
        salt: [u32; 2],
        frames: &[(u32, u32, u8)],
        big_endian: bool,
    ) -> Vec<u8> {
        let header = header_endian(page_size, salt, big_endian);
        let mut state = [be_u32(&header, 24), be_u32(&header, 28)];
        let mut image = header;
        for &(pgno, db_size, fill) in frames {
            let page = vec![fill; page_size as usize];
            let (data, next) = frame_endian(state, pgno, db_size, salt, &page, big_endian);
            image.extend_from_slice(&data);
            state = next;
        }
        image
    }

    /// Offset of frame `index` (1-based) in a WAL image.
    fn frame_start(index: u32, page_size: usize) -> usize {
        WAL_HEADER_SIZE + (index as usize - 1) * (FRAME_HEADER_SIZE + page_size)
    }

    /// A fresh temporary directory holding an empty `wal.db`.
    fn temp_database(name: &str) -> (PathBuf, PathBuf) {
        let dir =
            std::env::temp_dir().join(format!("rusty-wal-unit-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let database = dir.join("wal.db");
        std::fs::write(&database, [0u8; 100]).unwrap();
        (dir, database)
    }

    #[test]
    fn reads_only_committed_frames() {
        let dir = std::env::temp_dir().join(format!("rusty-wal-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let database = dir.join("wal.db");
        std::fs::write(&database, [0u8; 100]).unwrap();

        let page_size = 512u32;
        let salt = [7, 9];
        let header = header(page_size, salt);
        let mut state = [be_u32(&header, 24), be_u32(&header, 28)];
        let mut image = header;

        // Committed transaction: page 2 then commit.
        let page2 = vec![2u8; 512];
        let (data, next) = frame(state, 2, 0, salt, &page2);
        image.extend_from_slice(&data);
        state = next;
        let page1 = vec![1u8; 512];
        let (data, next) = frame(state, 1, 3, salt, &page1);
        image.extend_from_slice(&data);
        state = next;
        // Uncommitted frame after the commit: page 2 overwritten.
        let (data, _) = frame(state, 2, 0, salt, &[9u8; 512]);
        image.extend_from_slice(&data);

        std::fs::write(wal_path(&database), &image).unwrap();

        let wal = Wal::read(&database, Some(page_size)).unwrap().unwrap();
        assert_eq!(wal.db_size(), 3);
        assert_eq!(wal.mx_frame(), 2);
        assert_eq!(wal.page(1), Some(&page1[..]));
        assert_eq!(wal.page(2), Some(&page2[..]));
        assert_eq!(wal.page(3), None);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn appends_after_the_last_commit_and_overwrites_uncommitted_frames() {
        let dir = std::env::temp_dir().join(format!("rusty-wal-append-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let database = dir.join("wal.db");
        std::fs::write(&database, [0u8; 100]).unwrap();

        let page_size = 512u32;
        let salt = [3, 5];
        let header = header(page_size, salt);
        let mut state = [be_u32(&header, 24), be_u32(&header, 28)];
        let mut image = header;
        let (data, next) = frame(state, 1, 2, salt, &[1u8; 512]);
        image.extend_from_slice(&data);
        state = next;
        let (data, _) = frame(state, 2, 0, salt, &[7u8; 512]);
        image.extend_from_slice(&data);
        std::fs::write(wal_path(&database), &image).unwrap();

        let mut wal = Wal::open_for_write(&database, Some(page_size))
            .unwrap()
            .unwrap();
        assert_eq!(wal.mx_frame(), 1);
        wal.append(&database, &[(2, vec![2u8; 512])], 2).unwrap();
        assert_eq!(wal.mx_frame(), 2);
        assert_eq!(wal.page(2), Some(&[2u8; 512][..]));

        let reread = Wal::read(&database, Some(page_size)).unwrap().unwrap();
        assert_eq!(reread.db_size(), 2);
        assert_eq!(reread.mx_frame(), 2);
        assert_eq!(reread.page(1), Some(&[1u8; 512][..]));
        assert_eq!(reread.page(2), Some(&[2u8; 512][..]));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn checksum_matches_sqlite_algorithm() {
        // The WAL header checksum of a known header round-trips.
        let header = header(4096, [1, 2]);
        let expected = [be_u32(&header, 24), be_u32(&header, 28)];
        assert_eq!(checksum(false, [0, 0], &header[0..24]), expected);
    }

    #[test]
    fn unusable_headers_are_ignored() {
        let (dir, database) = temp_database("headers");
        let page_size = 512;
        let good = header(page_size, [5, 6]);
        let mut bad_page_size = good.clone();
        put_u32(&mut bad_page_size, 8, 1000);
        let mut bad_magic = good.clone();
        bad_magic[0] ^= 0xff;
        let mut bad_checksum = good.clone();
        bad_checksum[24] ^= 0xff;

        let cases = [
            Vec::new(),
            good[..16].to_vec(),
            good[..WAL_HEADER_SIZE - 1].to_vec(),
            bad_magic,
            bad_page_size,
            bad_checksum,
        ];
        for image in cases {
            std::fs::write(wal_path(&database), &image).unwrap();
            assert!(Wal::read(&database, Some(page_size)).unwrap().is_none());
            assert!(
                Wal::open_for_write(&database, Some(page_size))
                    .unwrap()
                    .is_none()
            );
        }

        // A header on its own has no committed frames but is usable for
        // writing.
        std::fs::write(wal_path(&database), &good).unwrap();
        assert!(Wal::read(&database, Some(page_size)).unwrap().is_none());
        let wal = Wal::open_for_write(&database, Some(page_size))
            .unwrap()
            .unwrap();
        assert_eq!(wal.mx_frame(), 0);
        assert_eq!(wal.db_size(), 0);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_unknown_version_is_refused_but_garbage_is_not() {
        let (dir, database) = temp_database("version");
        let page_size = 512;
        let mut future = header(page_size, [1, 2]);
        put_u32(&mut future, 4, WAL_VERSION + 1);
        let state = checksum(false, [0, 0], &future[0..24]);
        put_u32(&mut future, 24, state[0]);
        put_u32(&mut future, 28, state[1]);
        std::fs::write(wal_path(&database), &future).unwrap();
        assert!(matches!(
            Wal::read(&database, Some(page_size)),
            Err(Error::Unsupported(_))
        ));

        // Garbage that happens to carry a magic number is ignored instead of
        // being reported as a future format.
        let mut garbage = future.clone();
        garbage[24] ^= 0xff;
        std::fs::write(wal_path(&database), &garbage).unwrap();
        assert!(Wal::read(&database, Some(page_size)).unwrap().is_none());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_torn_tail_is_ignored_from_its_first_partial_frame() {
        let (dir, database) = temp_database("torn");
        let page_size = 512;
        let salt = [7, 9];
        let full = wal_image(page_size, salt, &[(2, 0, 2), (1, 3, 1), (2, 0, 9)]);
        let frame_size = FRAME_HEADER_SIZE + page_size as usize;

        for cut in [
            full.len() - 1,
            full.len() - page_size as usize,
            WAL_HEADER_SIZE + 2 * frame_size + FRAME_HEADER_SIZE,
        ] {
            std::fs::write(wal_path(&database), &full[..cut]).unwrap();
            let wal = Wal::read(&database, Some(page_size)).unwrap().unwrap();
            assert_eq!(wal.mx_frame(), 2, "cut at {cut}");
            assert_eq!(wal.db_size(), 3);
            assert_eq!(wal.page(1), Some(&[1u8; 512][..]));
            assert_eq!(wal.page(2), Some(&[2u8; 512][..]));
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_broken_checksum_hides_every_later_commit() {
        let (dir, database) = temp_database("checksum");
        let page_size = 512;
        let salt = [3, 4];
        let mut image = wal_image(
            page_size,
            salt,
            &[(2, 0, 2), (1, 3, 1), (2, 0, 5), (2, 5, 6)],
        );
        image[frame_start(3, page_size as usize) + FRAME_HEADER_SIZE] ^= 0xff;
        std::fs::write(wal_path(&database), &image).unwrap();

        let wal = Wal::read(&database, Some(page_size)).unwrap().unwrap();
        assert_eq!(wal.mx_frame(), 2);
        assert_eq!(wal.db_size(), 3);
        assert_eq!(wal.page(2), Some(&[2u8; 512][..]));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_salt_mismatch_stops_the_chain() {
        let (dir, database) = temp_database("salt");
        let page_size = 512;
        let salt = [3, 4];
        let mut image = wal_image(
            page_size,
            salt,
            &[(2, 0, 2), (1, 3, 1), (2, 0, 5), (2, 5, 6)],
        );
        let offset = frame_start(3, page_size as usize);
        put_u32(&mut image, offset + 8, salt[0] ^ u32::MAX);
        std::fs::write(wal_path(&database), &image).unwrap();

        let wal = Wal::read(&database, Some(page_size)).unwrap().unwrap();
        assert_eq!(wal.mx_frame(), 2);
        assert_eq!(wal.db_size(), 3);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_zero_page_number_stops_the_chain() {
        let (dir, database) = temp_database("page-zero");
        let page_size = 512;
        let salt = [3, 4];
        let mut image = wal_image(
            page_size,
            salt,
            &[(2, 0, 2), (1, 3, 1), (2, 0, 5), (2, 5, 6)],
        );
        put_u32(&mut image, frame_start(3, page_size as usize), 0);
        std::fs::write(wal_path(&database), &image).unwrap();

        let wal = Wal::read(&database, Some(page_size)).unwrap().unwrap();
        assert_eq!(wal.mx_frame(), 2);
        assert_eq!(wal.db_size(), 3);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn garbage_after_the_last_commit_is_ignored() {
        let (dir, database) = temp_database("garbage");
        let page_size = 512;
        let salt = [3, 4];
        let mut image = wal_image(page_size, salt, &[(2, 0, 2), (1, 3, 1)]);
        let frame_size = FRAME_HEADER_SIZE + page_size as usize;
        image.extend_from_slice(&vec![0xEE; frame_size]);
        image.extend_from_slice(&[0x42; 17]);
        std::fs::write(wal_path(&database), &image).unwrap();

        let wal = Wal::read(&database, Some(page_size)).unwrap().unwrap();
        assert_eq!(wal.mx_frame(), 2);
        assert_eq!(wal.db_size(), 3);
        assert_eq!(wal.committed_pages().len(), 2);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn big_endian_wal_is_read() {
        let (dir, database) = temp_database("big-endian");
        let image = wal_image_endian(512, [8, 9], &[(1, 0, 1), (2, 2, 2)], true);
        std::fs::write(wal_path(&database), &image).unwrap();

        let wal = Wal::read(&database, Some(512)).unwrap().unwrap();
        assert_eq!(wal.mx_frame(), 2);
        assert_eq!(wal.db_size(), 2);
        assert_eq!(wal.page(1), Some(&[1u8; 512][..]));
        assert_eq!(wal.page(2), Some(&[2u8; 512][..]));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn append_overwrites_a_torn_tail() {
        let (dir, database) = temp_database("append-torn");
        let page_size = 512;
        let salt = [11, 12];
        let committed = wal_image(page_size, salt, &[(2, 0, 2), (1, 3, 1)]);
        let full = wal_image(
            page_size,
            salt,
            &[(2, 0, 2), (1, 3, 1), (2, 0, 9), (2, 9, 9)],
        );
        let mut image = committed.clone();
        image.extend_from_slice(&full[committed.len()..full.len() - 50]);
        std::fs::write(wal_path(&database), &image).unwrap();

        let mut wal = Wal::open_for_write(&database, Some(page_size))
            .unwrap()
            .unwrap();
        assert_eq!(wal.mx_frame(), 2);
        wal.append(&database, &[(2, vec![8u8; 512])], 3).unwrap();
        assert_eq!(wal.mx_frame(), 3);

        let reread = Wal::read(&database, Some(page_size)).unwrap().unwrap();
        assert_eq!(reread.mx_frame(), 3);
        assert_eq!(reread.db_size(), 3);
        assert_eq!(reread.page(1), Some(&[1u8; 512][..]));
        assert_eq!(reread.page(2), Some(&[8u8; 512][..]));

        // The torn tail is gone: the file ends at the padded commit.
        let length = std::fs::metadata(wal_path(&database)).unwrap().len();
        assert_eq!(length % WAL_SECTOR_SIZE as u64, 0);
        assert!(length < 32 + 3 * (FRAME_HEADER_SIZE + 512) as u64 + WAL_SECTOR_SIZE as u64);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn append_rejects_malformed_frames_without_writing() {
        let (dir, database) = temp_database("append-invalid");
        let page_size = 512;
        std::fs::write(wal_path(&database), header(page_size, [1, 2])).unwrap();
        let before = std::fs::read(wal_path(&database)).unwrap();
        let mut wal = Wal::open_for_write(&database, Some(page_size))
            .unwrap()
            .unwrap();

        let zero_page = [(0u32, vec![1u8; 512])];
        let short_page = [(1u32, vec![1u8; 511])];
        let good_page = [(1u32, vec![1u8; 512])];
        assert!(matches!(
            wal.append(&database, &zero_page, 1),
            Err(Error::InvalidDatabase(_))
        ));
        assert!(matches!(
            wal.append(&database, &short_page, 1),
            Err(Error::InvalidDatabase(_))
        ));
        assert!(matches!(
            wal.append(&database, &good_page, 0),
            Err(Error::InvalidDatabase(_))
        ));
        assert_eq!(std::fs::read(wal_path(&database)).unwrap(), before);
        assert_eq!(wal.mx_frame(), 0);
        assert_eq!(wal.db_size(), 0);

        // The same log still accepts a well formed commit.
        wal.append(&database, &good_page, 1).unwrap();
        let reread = Wal::read(&database, Some(page_size)).unwrap().unwrap();
        assert_eq!(reread.mx_frame(), 1);
        assert_eq!(reread.db_size(), 1);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn a_failed_append_keeps_the_committed_prefix() {
        use std::os::unix::fs::symlink;

        if !Path::new("/dev/full").exists() {
            return;
        }
        let (dir, database) = temp_database("append-failed");
        let page_size = 512;
        let image = wal_image(page_size, [13, 14], &[(2, 0, 2), (1, 3, 1), (2, 0, 9)]);
        std::fs::write(wal_path(&database), &image).unwrap();
        let mut wal = Wal::open_for_write(&database, Some(page_size))
            .unwrap()
            .unwrap();
        let boundary = WAL_HEADER_SIZE + 2 * (FRAME_HEADER_SIZE + page_size as usize);
        assert!(wal.image.len() > boundary);

        // Writes to /dev/full fail with "no space left", after the open and
        // seek have succeeded.
        let backup = dir.join("wal-backup");
        std::fs::rename(wal_path(&database), &backup).unwrap();
        symlink("/dev/full", wal_path(&database)).unwrap();
        let failed = wal.append(&database, &[(2, vec![7u8; 512])], 3);
        assert!(failed.is_err());
        assert_eq!(wal.mx_frame(), 2);
        assert_eq!(wal.db_size(), 3);
        assert_eq!(wal.page(2), Some(&[2u8; 512][..]));
        // The in-memory tail is discarded too.
        assert_eq!(wal.image.len(), boundary);

        std::fs::remove_file(wal_path(&database)).unwrap();
        std::fs::rename(&backup, wal_path(&database)).unwrap();
        // The log on disk is unchanged and a retry commits normally.
        assert_eq!(
            Wal::read(&database, Some(page_size))
                .unwrap()
                .unwrap()
                .mx_frame(),
            2
        );
        let mut wal = Wal::open_for_write(&database, Some(page_size))
            .unwrap()
            .unwrap();
        wal.append(&database, &[(2, vec![7u8; 512])], 3).unwrap();
        let reread = Wal::read(&database, Some(page_size)).unwrap().unwrap();
        assert_eq!(reread.mx_frame(), 3);
        assert_eq!(reread.page(2), Some(&[7u8; 512][..]));

        let _ = std::fs::remove_dir_all(&dir);
    }

    fn index_wal(database: &Path, page_size: u32, batches: &[(&[(u32, u32)], u32)]) -> Wal {
        let mut wal = Wal::empty(page_size);
        for &(batch, db_size) in batches {
            let frames: Vec<(u32, Vec<u8>)> = batch
                .iter()
                .map(|&(pgno, _)| (pgno, vec![pgno as u8; page_size as usize]))
                .collect();
            wal.append(database, &frames, db_size).unwrap();
        }
        wal
    }

    #[test]
    fn index_header_round_trips_and_rejects_tears() {
        let database =
            std::env::temp_dir().join(format!("rusty-wal-index-hdr-{}.db", std::process::id()));
        let wal = index_wal(&database, 512, &[(&[(1, 0), (2, 0)], 2)]);
        let index = WalIndex::recovered(&wal);
        let header = index.header().unwrap();
        assert_eq!(header.page_size, 512);
        assert_eq!(header.mx_frame, 2);
        assert_eq!(header.n_page, 2);
        assert_eq!(header.salt, native_salt(wal.salt()));
        assert!(header.is_init);

        // A torn second copy is rejected.
        let mut bytes = index.as_bytes().to_vec();
        bytes[48] ^= 0xff;
        assert!(WalIndex::from_bytes(512, &bytes).header().is_none());
        bytes[48] ^= 0xff;
        // A broken checksum is rejected.
        bytes[16] ^= 0xff;
        assert!(WalIndex::from_bytes(512, &bytes).header().is_none());
        bytes[16] ^= 0xff;
        assert!(WalIndex::from_bytes(512, &bytes).header().is_some());

        let _ = std::fs::remove_file(wal_path(&database));
        let _ = std::fs::remove_file(&database);
    }

    #[test]
    fn index_lookup_crosses_hash_table_blocks() {
        let database =
            std::env::temp_dir().join(format!("rusty-wal-index-cross-{}.db", std::process::id()));
        let first: Vec<(u32, u32)> = (1..=HASHTABLE_NPAGE_ONE + 40).map(|p| (p, p)).collect();
        // A later commit reuses page 1, landing in the second hash block.
        let wal = index_wal(
            &database,
            512,
            &[
                (&first, HASHTABLE_NPAGE_ONE + 40),
                (&[(1, 0)], HASHTABLE_NPAGE_ONE + 40),
            ],
        );
        assert_eq!(wal.frame_pages().len(), first.len() + 1);
        let index = WalIndex::recovered(&wal);

        let frames = [
            1,
            2,
            HASHTABLE_NPAGE_ONE - 1,
            HASHTABLE_NPAGE_ONE,
            HASHTABLE_NPAGE_ONE + 1,
            HASHTABLE_NPAGE_ONE + 40,
        ];
        for frame in frames {
            assert_eq!(index.frame_page(frame), Some(frame));
            // Page 1 was reused by the last commit, so only the other
            // pages map to their own frame.
            if frame != 1 {
                assert_eq!(index.lookup(frame), Some(frame), "frame {frame}");
            }
        }
        assert_eq!(index.lookup(HASHTABLE_NPAGE_ONE + 41), None);
        // The later frame for page 1 wins over the first block.
        assert_eq!(index.lookup(1), Some(HASHTABLE_NPAGE_ONE + 41));
        assert_eq!(index.frame_page(HASHTABLE_NPAGE_ONE + 41), Some(1));

        let _ = std::fs::remove_file(wal_path(&database));
        let _ = std::fs::remove_file(&database);
    }

    #[test]
    fn index_checkpoint_info_round_trips() {
        let wal = {
            let database = std::env::temp_dir()
                .join(format!("rusty-wal-index-ckpt-{}.db", std::process::id()));
            let wal = index_wal(&database, 1024, &[(&[(1, 0), (2, 0)], 2)]);
            let _ = std::fs::remove_file(wal_path(&database));
            let _ = std::fs::remove_file(&database);
            wal
        };
        let mut index = WalIndex::recovered(&wal);
        assert_eq!(index.n_backfill(), 0);
        assert_eq!(index.n_backfill_attempted(), 2);
        assert_eq!(index.read_mark(0), 0);
        assert_eq!(index.read_mark(1), 2);
        assert_eq!(index.read_mark(2), READMARK_NOT_USED);

        index.set_n_backfill(2);
        index.set_n_backfill_attempted(2);
        index.set_read_mark(2, 2);
        let reread = WalIndex::from_bytes(1024, index.as_bytes());
        assert_eq!(reread.n_backfill(), 2);
        assert_eq!(reread.n_backfill_attempted(), 2);
        assert_eq!(reread.read_mark(2), 2);

        index.reset_checkpoint_info(0);
        assert_eq!(index.n_backfill(), 0);
        assert_eq!(index.read_mark(1), READMARK_NOT_USED);
    }

    #[test]
    fn ownership_marker_is_valid_for_us_but_not_for_sqlite() {
        let database =
            std::env::temp_dir().join(format!("rusty-wal-index-owner-{}.db", std::process::id()));
        let wal = index_wal(&database, 1024, &[(&[(1, 0)], 1)]);
        let mut index = WalIndex::recovered(&wal);

        // A plain index carries SQLite's checksum verbatim.
        let header = index.header().unwrap();
        assert_eq!(header.owner, 0);
        assert_eq!(native_checksum(&index.data[0..40]), header.checksum);

        index.claim();
        let header = index.header().unwrap();
        assert_eq!(header.owner, WALINDEX_OWNER_MAGIC);
        // SQLite computes the checksum over the marker as stored; we compute
        // it with the marker zeroed, so SQLite rejects our header.
        assert_ne!(native_checksum(&index.data[0..40]), header.checksum);

        let _ = std::fs::remove_file(wal_path(&database));
        let _ = std::fs::remove_file(&database);
    }
}
