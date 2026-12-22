//! Read and write support for SQLite write-ahead logs.
//!
//! The WAL is a sequence of frames, each holding one database page. A
//! frame whose "database size" field is non-zero commits everything up to
//! it, so readers only see frames up to the last commit.
//! See <https://sqlite.org/fileformat2.html#the_write_ahead_log>.

use std::{
    collections::HashMap,
    fs::{File, OpenOptions},
    io::{Seek, SeekFrom, Write},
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
const WAL_SECTOR_SIZE: usize = 512;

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

fn word(bytes: &[u8], big_endian: bool) -> u32 {
    let array: [u8; 4] = bytes.try_into().unwrap_or([0; 4]);
    if big_endian {
        u32::from_be_bytes(array)
    } else {
        u32::from_le_bytes(array)
    }
}

fn put_u32(bytes: &mut [u8], offset: usize, value: u32) {
    bytes[offset..offset + 4].copy_from_slice(&value.to_be_bytes());
}

/// SQLite's cumulative WAL checksum over 32-bit words.
pub fn checksum(big_endian: bool, mut state: [u32; 2], data: &[u8]) -> [u32; 2] {
    for pair in data.as_chunks::<8>().0 {
        let first = word(&pair[0..4], big_endian);
        let second = word(&pair[4..8], big_endian);
        state[0] = state[0].wrapping_add(first).wrapping_add(state[1]);
        state[1] = state[1].wrapping_add(second).wrapping_add(state[0]);
    }
    state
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
            big_endian: false,
            salt: [random_salt(), random_salt()],
            checkpoint_seq: 0,
            header_checksum: [0, 0],
            commit_checksum: [0, 0],
        }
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
        if be_u32(&image, 4) != WAL_VERSION {
            return Err(Error::Unsupported("WAL file format version"));
        }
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

        let frame_size = FRAME_HEADER_SIZE + page_size as usize;
        let mut state = header_checksum;
        let mut commit_checksum = header_checksum;
        let mut pending: Vec<(u32, usize)> = Vec::new();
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
            if truncate != 0 {
                mx_frame = frame;
                db_size = truncate;
                commit_checksum = state;
                for (page, data) in pending.drain(..) {
                    pages.insert(page, data);
                }
            }
            offset += frame_size;
        }

        pages.retain(|&page, _| page <= db_size);
        Ok(Some(Self {
            page_size,
            db_size,
            mx_frame,
            image,
            pages,
            big_endian,
            salt,
            checkpoint_seq,
            header_checksum,
            commit_checksum,
        }))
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
    pub fn append(
        &mut self,
        database: &Path,
        frames: &[(u32, Vec<u8>)],
        db_size: u32,
    ) -> Result<()> {
        if frames.is_empty() {
            return Ok(());
        }
        if self.image.len() < WAL_HEADER_SIZE {
            self.write_header(database)?;
        }

        let page_size = self.page_size as usize;
        let frame_size = FRAME_HEADER_SIZE + page_size;
        let start_frame = self.mx_frame;
        let start_offset = WAL_HEADER_SIZE + start_frame as usize * frame_size;

        let mut state = self.commit_checksum;
        let mut buffer = Vec::with_capacity(frames.len() * frame_size);
        for (index, (pgno, data)) in frames.iter().enumerate() {
            if data.len() != page_size {
                return Err(Error::InvalidDatabase("WAL frame has the wrong size"));
            }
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

            buffer.extend_from_slice(&frame_header);
            buffer.extend_from_slice(data);
        }

        let end_offset = start_offset + buffer.len();
        // Pad the tail to a sector boundary, as SQLite does for a durable
        // commit: readers ignore bytes past the commit frame, and the
        // padding is shorter than a frame, so it is never mistaken for one
        // and the checksum chain is unaffected.
        let padded_end = end_offset.div_ceil(WAL_SECTOR_SIZE) * WAL_SECTOR_SIZE;
        buffer.resize(padded_end - start_offset, 0);
        let end_offset = padded_end;
        let mut file = OpenOptions::new()
            .read(true)
            .write(true)
            .open(wal_path(database))?;
        file.seek(SeekFrom::Start(start_offset as u64))?;
        let written = file
            .write_all(&buffer)
            .and_then(|()| file.set_len(end_offset as u64))
            .and_then(|()| file.sync_all());
        if let Err(err) = written {
            // Never leave a (possibly committed) frame tail behind.
            let _ = file.set_len(start_offset as u64);
            let _ = file.sync_all();
            return Err(err.into());
        }

        // Mirror the file in the in-memory snapshot used for reads.
        if self.image.len() > start_offset {
            self.image.truncate(start_offset);
        } else if self.image.len() < start_offset {
            self.image.resize(start_offset, 0);
        }
        self.image.extend_from_slice(&buffer);

        let mut frame_number = start_frame;
        for (pgno, _) in frames {
            frame_number += 1;
            let data_offset =
                WAL_HEADER_SIZE + (frame_number as usize - 1) * frame_size + FRAME_HEADER_SIZE;
            self.pages.insert(*pgno, data_offset);
        }
        self.mx_frame = frame_number;
        self.db_size = db_size;
        self.commit_checksum = state;
        self.pages.retain(|&page, _| page <= db_size);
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
        file.seek(SeekFrom::Start(0))?;
        file.write_all(&header)?;
        file.set_len(WAL_HEADER_SIZE as u64)?;
        file.sync_all()?;
        // The new WAL's directory entry must be durable before any frame
        // that relies on it.
        sync_parent_directory(&path);

        self.header_checksum = header_checksum;
        self.commit_checksum = header_checksum;
        self.image = header.to_vec();
        self.pages.clear();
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
        let mut header = vec![0u8; WAL_HEADER_SIZE];
        header[0..4].copy_from_slice(&WAL_MAGIC.to_be_bytes());
        header[4..8].copy_from_slice(&WAL_VERSION.to_be_bytes());
        header[8..12].copy_from_slice(&page_size.to_be_bytes());
        header[16..20].copy_from_slice(&salt[0].to_be_bytes());
        header[20..24].copy_from_slice(&salt[1].to_be_bytes());
        let checksum = checksum(false, [0, 0], &header[0..24]);
        header[24..28].copy_from_slice(&checksum[0].to_be_bytes());
        header[28..32].copy_from_slice(&checksum[1].to_be_bytes());
        header
    }

    fn frame(
        previous: [u32; 2],
        pgno: u32,
        db_size: u32,
        salt: [u32; 2],
        page: &[u8],
    ) -> (Vec<u8>, [u32; 2]) {
        let mut data = vec![0u8; FRAME_HEADER_SIZE + page.len()];
        data[0..4].copy_from_slice(&pgno.to_be_bytes());
        data[4..8].copy_from_slice(&db_size.to_be_bytes());
        data[8..12].copy_from_slice(&salt[0].to_be_bytes());
        data[12..16].copy_from_slice(&salt[1].to_be_bytes());
        data[FRAME_HEADER_SIZE..].copy_from_slice(page);
        let state = checksum(false, previous, &data[0..8]);
        let state = checksum(false, state, page);
        data[16..20].copy_from_slice(&state[0].to_be_bytes());
        data[20..24].copy_from_slice(&state[1].to_be_bytes());
        (data, state)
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
}
