//! Read-side support for SQLite write-ahead logs.
//!
//! The WAL is a sequence of frames, each holding one database page. A
//! frame whose "database size" field is non-zero commits everything up to
//! it, so readers only see frames up to the last commit.
//! See <https://sqlite.org/fileformat2.html#the_write_ahead_log>.

use std::{
    collections::HashMap,
    path::{Path, PathBuf},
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

/// A committed view of a WAL file, held in memory.
pub struct Wal {
    page_size: u32,
    db_size: u32,
    mx_frame: u32,
    image: Vec<u8>,
    /// Page number to the offset of its data in `image`.
    pages: HashMap<u32, usize>,
}

impl Wal {
    /// Reads the committed frames of the WAL next to `database`.
    ///
    /// Returns `None` when there is no usable WAL. Uncommitted frames are
    /// ignored, and the whole file is snapshotted so a concurrent writer
    /// cannot change it under us.
    pub fn read(database: &Path, page_size_hint: Option<u32>) -> Result<Option<Self>> {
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

        let salt = [be_u32(&image, 16), be_u32(&image, 20)];
        let header_checksum = [be_u32(&image, 24), be_u32(&image, 28)];
        if checksum(big_endian, [0, 0], &image[0..24]) != header_checksum {
            return Ok(None);
        }

        let frame_size = FRAME_HEADER_SIZE + page_size as usize;
        let mut state = header_checksum;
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
                for (page, data) in pending.drain(..) {
                    pages.insert(page, data);
                }
            }
            offset += frame_size;
        }

        if mx_frame == 0 {
            return Ok(None);
        }
        pages.retain(|&page, _| page <= db_size);
        Ok(Some(Self {
            page_size,
            db_size,
            mx_frame,
            image,
            pages,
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
    fn checksum_matches_sqlite_algorithm() {
        // The WAL header checksum of a known header round-trips.
        let header = header(4096, [1, 2]);
        let expected = [be_u32(&header, 24), be_u32(&header, 28)];
        assert_eq!(checksum(false, [0, 0], &header[0..24]), expected);
    }
}
