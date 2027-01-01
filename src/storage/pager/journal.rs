//! The rollback journal: the original content of modified pages, saved
//! before the database is written so a crash can be rolled back.

use std::{
    collections::HashSet,
    fs::{File, OpenOptions},
    io::{Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};

use crate::error::{Error, Result};

use super::{
    Pager,
    header::{be_u32, read_header},
};

const JOURNAL_MAGIC: [u8; 8] = [0xd9, 0xd5, 0x05, 0xf9, 0x20, 0xa1, 0x63, 0xd7];
const JOURNAL_HEADER_SIZE: usize = 28;
pub(super) const JOURNAL_SECTOR_SIZE: u32 = super::SECTOR_SIZE;
/// Largest page or sector size SQLite accepts in a journal header.
const MAX_JOURNAL_CHUNK: u32 = 65_536;
/// Offset of SQLite's pending-byte lock page, the one page number that is
/// never valid in a journal record.
const PENDING_BYTE: u32 = 0x4000_0000;

/// SQLite's journal checksum: the nonce plus selected page bytes.
fn checksum(nonce: u32, page: &[u8]) -> u32 {
    let mut sum = nonce;
    let mut offset = page.len();
    while offset > 200 {
        offset -= 200;
        sum = sum.wrapping_add(u32::from(page[offset]));
    }
    sum
}

pub(super) fn journal_path(path: &Path) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push("-journal");
    PathBuf::from(name)
}

/// Whether a rollback journal is hot and must be rolled back before the
/// database may be read.
///
/// Like SQLite's `hasHotJournal()`, a journal is only hot when its first byte
/// exists and is non-zero. An all-zero (or empty) header means the writer
/// crashed before the journal header was synced, so the database was never
/// modified and the journal can be ignored.
pub(super) fn journal_is_hot(path: &Path) -> bool {
    let mut file = match File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return false,
        // If the journal cannot be opened, assume it is hot, as SQLite does.
        Err(_) => return true,
    };
    let mut first = [0u8; 1];
    match file.read(&mut first) {
        Ok(0) => false,
        Ok(_) => first[0] != 0,
        Err(_) => true,
    }
}

/// Makes directory entry changes (journal create/delete) durable.
pub(super) fn sync_parent_directory(path: &Path) {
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

/// Removes a journal that cannot (or need not) be replayed, making the
/// deletion durable.
fn discard_journal(path: &Path) {
    let _ = std::fs::remove_file(path);
    sync_parent_directory(path);
}

/// The fields of one journal header sector.
struct JournalHeader {
    n_rec: u32,
    nonce: u32,
    original_pages: u32,
    sector_size: u32,
    page_size: u32,
}

/// Reads and validates the journal header at `offset`.
///
/// Returns `None` when the header is missing, torn or corrupt, which means
/// a writer crashed before the header was synced and nothing after it can
/// be trusted. Only the first header carries usable page and sector sizes;
/// later headers reuse `page_size_hint` and the first header's sector size.
fn read_journal_header(
    journal: &mut File,
    offset: u64,
    journal_len: u64,
    page_size_hint: u32,
) -> Result<Option<JournalHeader>> {
    if offset + JOURNAL_HEADER_SIZE as u64 > journal_len {
        return Ok(None);
    }
    journal.seek(SeekFrom::Start(offset))?;
    let mut bytes = [0u8; JOURNAL_HEADER_SIZE];
    if journal.read_exact(&mut bytes).is_err() || bytes[0..8] != JOURNAL_MAGIC {
        return Ok(None);
    }
    let n_rec = be_u32(&bytes, 8);
    let nonce = be_u32(&bytes, 12);
    let original_pages = be_u32(&bytes, 16);
    let sector_size = be_u32(&bytes, 20);
    let mut page_size = be_u32(&bytes, 24);
    if page_size == 0 {
        // Journals written by SQLite before 3.5.8 leave this field unset.
        page_size = page_size_hint;
    }
    if !page_size.is_power_of_two()
        || !(512..=MAX_JOURNAL_CHUNK).contains(&page_size)
        || !sector_size.is_power_of_two()
        || !(32..=MAX_JOURNAL_CHUNK).contains(&sector_size)
    {
        return Ok(None);
    }
    Ok(Some(JournalHeader {
        n_rec,
        nonce,
        original_pages,
        sector_size,
        page_size,
    }))
}

/// How many bytes a journal must hold before its header can be trusted.
///
/// SQLite writes the journal header padded to a sector (512 bytes on the
/// reference build), while this engine pads to its own sector size. The
/// declared sector size is therefore what decides whether the header reached
/// the disk in full; a journal whose header cannot be read at all is held to
/// the larger default, as before.
fn durable_header_bytes(journal: &mut File, journal_len: u64, page_size_hint: u32) -> u64 {
    match read_journal_header(journal, 0, journal_len, page_size_hint) {
        Ok(Some(header)) => u64::from(header.sector_size),
        _ => u64::from(JOURNAL_SECTOR_SIZE),
    }
}

/// Reads the super-journal name stored at the end of a rollback journal.
///
/// The record written by a multi-database commit is:
///
/// ```text
/// + 4 bytes: PAGER_SJ_PGNO (the lock page number)
/// + N bytes: super-journal filename (utf-8)
/// + 4 bytes: N
/// + 4 bytes: checksum of the name
/// + 8 bytes: journal magic
/// ```
///
/// A journal without this record, or with a torn or corrupt one, returns
/// `None`: it then rolls back on its own.
fn read_super_journal_name(
    journal: &mut File,
    journal_len: u64,
    page_size_hint: u32,
) -> Result<Option<String>> {
    if journal_len < 20 {
        return Ok(None);
    }
    journal.seek(SeekFrom::Start(journal_len - 16))?;
    let mut trailer = [0u8; 16];
    if journal.read_exact(&mut trailer).is_err() {
        return Ok(None);
    }
    let name_len = u64::from(be_u32(&trailer, 0));
    let checksum = be_u32(&trailer, 4);
    if trailer[8..16] != JOURNAL_MAGIC || name_len == 0 || name_len > journal_len - 20 {
        return Ok(None);
    }
    // The record starts with the lock-page number; a wrong marker is not a
    // super-journal record (it may be the tail of a normal page record).
    journal.seek(SeekFrom::Start(journal_len - 20 - name_len))?;
    let mut pgno_bytes = [0u8; 4];
    if journal.read_exact(&mut pgno_bytes).is_err() {
        return Ok(None);
    }
    let page_size = if page_size_hint.is_power_of_two()
        && (512..=MAX_JOURNAL_CHUNK).contains(&page_size_hint)
    {
        page_size_hint
    } else {
        journal.seek(SeekFrom::Start(24))?;
        let mut page_size_bytes = [0u8; 4];
        if journal.read_exact(&mut page_size_bytes).is_err() {
            return Ok(None);
        }
        u32::from_be_bytes(page_size_bytes)
    };
    if page_size.is_power_of_two() && (512..=MAX_JOURNAL_CHUNK).contains(&page_size) {
        let lock_page = PENDING_BYTE / page_size + 1;
        if u32::from_be_bytes(pgno_bytes) != lock_page {
            return Ok(None);
        }
    } else {
        let marker = u32::from_be_bytes(pgno_bytes);
        let valid = [512u32, 1024, 2048, 4096, 8192, 16_384, 32_768, 65_536]
            .iter()
            .any(|&size| PENDING_BYTE / size + 1 == marker);
        if !valid {
            return Ok(None);
        }
    }

    journal.seek(SeekFrom::Start(journal_len - 16 - name_len))?;
    let Ok(name_len_usize) = usize::try_from(name_len) else {
        return Ok(None);
    };
    let mut name = vec![0u8; name_len_usize];
    if journal.read_exact(&mut name).is_err() {
        return Ok(None);
    }
    // SQLite accepts checksums computed with either unsigned or signed chars.
    let mut unsigned = checksum;
    let mut signed_sum = 0i32;
    for &byte in &name {
        unsigned = unsigned.wrapping_sub(u32::from(byte));
        signed_sum = signed_sum.wrapping_add(i32::from(byte.cast_signed()));
    }
    if unsigned != 0 && (checksum as i32).wrapping_sub(signed_sum) != 0 {
        return Ok(None);
    }
    Ok(String::from_utf8(name).ok())
}

/// Reads the journal names listed in a super-journal file.
fn read_super_journal_file(path: &Path) -> Result<Vec<PathBuf>> {
    let bytes = std::fs::read(path)?;
    Ok(bytes
        .split(|byte| *byte == 0)
        .filter(|entry| !entry.is_empty())
        .map(|entry| PathBuf::from(String::from_utf8_lossy(entry).into_owned()))
        .collect())
}

/// The database file a `-journal` path belongs to.
fn database_path_for_journal(journal: &Path) -> Option<PathBuf> {
    let name = journal.to_string_lossy();
    name.strip_suffix("-journal").map(PathBuf::from)
}

/// Rolls back a journal left behind by a crashed writer, on open.
///
/// The database may have been half written when the writer died, so the
/// original pages saved in the journal are copied back and the file is
/// truncated to the size it had before the transaction. A journal whose
/// header never made it to disk is discarded: the commit protocol writes
/// and syncs the journal before touching the database, so no database write
/// can have happened yet.
///
/// When the journal names a super-journal, the transaction spanned several
/// databases. The super-journal is the commit point: while it exists every
/// database is rolled back; once it is gone the transaction committed and the
/// leftover journals are merely stale.
pub(super) fn recover_hot_journal(file: &mut File, path: &Path) -> Result<()> {
    let journal_path = journal_path(path);
    let Ok(metadata) = std::fs::metadata(&journal_path) else {
        return Ok(());
    };
    let journal_len = metadata.len();
    let page_size_hint = read_header(file).map_or(0, |header| header.page_size);
    let mut journal = File::open(&journal_path)?;
    // A journal whose header sector never reached the disk in full has no
    // durable header. The sector size is the one the writer declared.
    if journal_len <= durable_header_bytes(&mut journal, journal_len, page_size_hint) {
        drop(journal);
        discard_journal(&journal_path);
        return Ok(());
    }
    let super_name = read_super_journal_name(&mut journal, journal_len, page_size_hint)?;
    drop(journal);
    if let Some(super_name) = super_name {
        let super_path = PathBuf::from(&super_name);
        if !super_path.exists() {
            // The super-journal was deleted: the multi-database transaction
            // committed, so this journal must not be played back.
            discard_journal(&journal_path);
            return Ok(());
        }
        let journals = read_super_journal_file(&super_path)?;
        let current = std::path::absolute(path).ok();
        let mut played_current = false;
        for entry in journals {
            if !entry.exists() {
                continue;
            }
            let is_current = database_path_for_journal(&entry)
                .and_then(|database| std::path::absolute(database).ok())
                .is_some_and(|database| Some(&database) == current.as_ref());
            if is_current {
                played_current = true;
                let hint = read_header(file).map_or(0, |header| header.page_size);
                playback_journal(file, &entry, hint)?;
            } else if let Some(database) = database_path_for_journal(&entry)
                && let Ok(mut other) = OpenOptions::new().read(true).write(true).open(&database)
            {
                let hint = read_header(&mut other).map_or(0, |header| header.page_size);
                playback_journal(&mut other, &entry, hint)?;
            }
        }
        // The journal that triggered recovery is rolled back even when the
        // super-journal does not list it (it may be a leftover).
        if !played_current && journal_path.exists() {
            let hint = read_header(file).map_or(0, |header| header.page_size);
            playback_journal(file, &journal_path, hint)?;
        }
        let _ = std::fs::remove_file(&super_path);
        sync_parent_directory(&super_path);
        return Ok(());
    }

    playback_journal(file, &journal_path, page_size_hint)
}

/// Copies the original pages of one journal back into its database.
fn playback_journal(file: &mut File, journal_path: &Path, page_size_hint: u32) -> Result<()> {
    let journal_len = std::fs::metadata(journal_path)?.len();
    let mut journal = File::open(journal_path)?;
    let database_header = read_header(file).ok();

    // The magic string, and every field that follows it, must be intact: a
    // torn header means the writer crashed before the journal was durable.
    let Some(mut header) = read_journal_header(&mut journal, 0, journal_len, page_size_hint)?
    else {
        discard_journal(journal_path);
        return Ok(());
    };
    // A header whose sector never reached the file in full was torn before it
    // was durable, so the database was never written.
    if header.original_pages == 0 || u64::from(header.sector_size) >= journal_len {
        discard_journal(journal_path);
        return Ok(());
    }
    // A journal only applies to a database with the same page size.
    if let Some(database_header) = &database_header
        && database_header.page_size != header.page_size
    {
        discard_journal(journal_path);
        return Ok(());
    }

    // Never trust the journal to grow the database beyond what is on disk.
    let page_size = u64::from(header.page_size);
    let file_pages = file.metadata()?.len() / page_size;
    let original_pages = header
        .original_pages
        .min(u32::try_from(file_pages).unwrap_or(u32::MAX));
    // SQLite reserves this page number for its lock byte.
    let lock_page = PENDING_BYTE / header.page_size + 1;

    let Some(record_size) = page_size.checked_add(8) else {
        discard_journal(journal_path);
        return Ok(());
    };
    let mut offset = u64::from(header.sector_size);
    let mut records_left = if header.n_rec == u32::MAX {
        // No-sync journal: every remaining byte is a page record.
        let available = journal_len.saturating_sub(offset);
        available / record_size
    } else {
        u64::from(header.n_rec)
    };

    'chunks: loop {
        for _ in 0..records_left {
            // A torn record ends the journal: abandon the rest.
            let Some(record_end) = offset.checked_add(record_size) else {
                break 'chunks;
            };
            if record_end > journal_len {
                break 'chunks;
            }
            journal.seek(SeekFrom::Start(offset))?;
            let mut record = [0u8; 4];
            journal.read_exact(&mut record)?;
            let page_number = u32::from_be_bytes(record);
            let mut page = vec![0u8; page_size as usize];
            journal.read_exact(&mut page)?;
            let mut record = [0u8; 4];
            journal.read_exact(&mut record)?;
            offset = record_end;

            // A page number of 0 or the lock page means the journal is
            // corrupt from here on.
            if page_number == 0 || page_number == lock_page {
                break 'chunks;
            }
            // Pages past the original size are recreated by truncation.
            if page_number > original_pages {
                continue;
            }
            if u32::from_be_bytes(record) != checksum(header.nonce, &page) {
                break 'chunks;
            }
            file.seek(SeekFrom::Start(u64::from(page_number - 1) * page_size))?;
            file.write_all(&page)?;
        }

        // A spill writes another header at the next sector boundary.
        let sector_size = u64::from(header.sector_size);
        let Some(next_header) = offset
            .checked_add(sector_size.saturating_sub(1))
            .and_then(|v| v.checked_div(sector_size))
            .and_then(|v| v.checked_mul(sector_size))
        else {
            break;
        };
        let Some(next_end) = next_header.checked_add(sector_size) else {
            break;
        };
        if next_end > journal_len {
            break;
        }
        let Some(next) =
            read_journal_header(&mut journal, next_header, journal_len, header.page_size)?
        else {
            break;
        };
        if next.page_size != header.page_size || next.sector_size != header.sector_size {
            break;
        }
        header = next;
        records_left = u64::from(header.n_rec);
        offset = next_end;
    }

    file.set_len(u64::from(original_pages) * page_size)?;
    file.sync_all()?;
    discard_journal(journal_path);
    Ok(())
}

pub(super) struct Journal {
    pub(super) file: File,
    path: PathBuf,
    nonce: u32,
    pub(super) count: u32,
    pages: HashSet<u32>,
    record_buf: Vec<u8>,
}

impl Pager {
    /// Records the original content of a page in the rollback journal.
    pub(super) fn journal_page(&mut self, page_number: u32) -> Result<()> {
        // In WAL mode the uncommitted frames of the log are the rollback
        // record; the main database is never written outside a checkpoint.
        if self.wal.is_some() {
            return Ok(());
        }
        // The memory and off modes keep no rollback journal on disk. Our
        // writes only reach the file at commit, so a rollback before that
        // point is still exact: it discards the page cache.
        if matches!(self.journal_mode.as_deref(), Some("memory" | "off")) {
            return Ok(());
        }
        if page_number == 0 {
            return Err(Error::InvalidDatabase("journal page number is zero"));
        }
        // Pages past the original end of file are recreated by truncation
        // during recovery, so they do not need a journal record.
        if page_number > self.original_pages {
            return Ok(());
        }
        if self
            .journal
            .as_ref()
            .is_some_and(|journal| journal.pages.contains(&page_number))
        {
            return Ok(());
        }

        let page_size = self.header.page_size as usize;
        let mut record = self
            .journal
            .as_mut()
            .map(|j| std::mem::take(&mut j.record_buf))
            .unwrap_or_default();
        let needed = 4 + page_size + 4;
        if record.len() != needed {
            record.resize(needed, 0);
        }
        record[0..4].copy_from_slice(&page_number.to_be_bytes());
        let offset = u64::from(page_number - 1) * u64::from(self.header.page_size);
        match self.read_page_at(offset, &mut record[4..4 + page_size]) {
            Ok(()) => {}
            // The page is not present on disk (e.g. the file is shorter than
            // the header implies): there is no original content to preserve.
            Err(err) if err.kind() == std::io::ErrorKind::UnexpectedEof => {
                if let Some(journal) = self.journal.as_mut() {
                    journal.record_buf = record;
                }
                return Ok(());
            }
            Err(err) => {
                if let Some(journal) = self.journal.as_mut() {
                    journal.record_buf = record;
                }
                return Err(err.into());
            }
        }

        let journal = self.ensure_journal()?;
        if !journal.pages.insert(page_number) {
            journal.record_buf = record;
            return Ok(());
        }
        let csum = checksum(journal.nonce, &record[4..4 + page_size]);
        record[4 + page_size..].copy_from_slice(&csum.to_be_bytes());
        journal.file.write_all(&record)?;
        journal.count += 1;
        journal.record_buf = record;
        Ok(())
    }

    fn ensure_journal(&mut self) -> Result<&mut Journal> {
        if self.journal.is_none() {
            let path = journal_path(
                self.path
                    .as_ref()
                    .ok_or(Error::Unsupported("journal for an unnamed database"))?,
            );
            let mut file = OpenOptions::new()
                .create(true)
                .read(true)
                .write(true)
                .truncate(true)
                .open(&path)?;

            let nonce = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |elapsed| {
                    elapsed.subsec_nanos() ^ (elapsed.as_secs() as u32)
                });

            let mut header = Vec::with_capacity(JOURNAL_SECTOR_SIZE as usize);
            header.extend_from_slice(&JOURNAL_MAGIC);
            header.extend_from_slice(&u32::MAX.to_be_bytes()); // nRec unknown
            header.extend_from_slice(&nonce.to_be_bytes());
            header.extend_from_slice(&self.original_pages.to_be_bytes());
            header.extend_from_slice(&JOURNAL_SECTOR_SIZE.to_be_bytes());
            header.extend_from_slice(&self.header.page_size.to_be_bytes());
            header.resize(JOURNAL_SECTOR_SIZE as usize, 0);
            file.write_all(&header)?;

            self.journal = Some(Journal {
                file,
                path,
                nonce,
                count: 0,
                pages: HashSet::new(),
                record_buf: Vec::new(),
            });
        }
        self.journal
            .as_mut()
            .ok_or(Error::Unsupported("journal unavailable"))
    }

    pub(super) fn delete_journal(&mut self) -> Result<()> {
        if let Some(journal) = self.journal.take() {
            drop(journal.file);
            std::fs::remove_file(&journal.path)?;
        }
        Ok(())
    }

    /// Cleans up the journal after a successful commit, following the
    /// connection's journal mode: DELETE removes it, TRUNCATE empties it and
    /// PERSIST invalidates its header but keeps the file.
    pub(super) fn finish_journal(&mut self) -> Result<()> {
        let Some(journal) = self.journal.take() else {
            return Ok(());
        };
        match self.journal_mode.as_deref().unwrap_or("delete") {
            "truncate" => {
                journal.file.set_len(0)?;
                journal.file.sync_all()?;
            }
            "persist" => {
                let mut file = journal.file;
                file.seek(SeekFrom::Start(0))?;
                // A zero magic string tells recovery the journal is stale.
                file.write_all(&[0u8; JOURNAL_HEADER_SIZE])?;
                // A non-negative size limit caps the file left behind.
                if self.settings.journal_size_limit >= 0 {
                    let limit = u64::try_from(self.settings.journal_size_limit).unwrap_or(0);
                    file.set_len(limit)?;
                }
                file.sync_all()?;
            }
            _ => {
                drop(journal.file);
                std::fs::remove_file(&journal.path)?;
            }
        }
        Ok(())
    }

    /// The path of this database's rollback journal, when one is open.
    pub(super) fn journal_path_of(&self) -> Option<PathBuf> {
        self.journal.as_ref().map(|journal| journal.path.clone())
    }

    /// Makes every page record durable: the record count goes into the
    /// header and the journal is synced before any database page is written.
    pub(super) fn sync_journal_count(&mut self) -> Result<()> {
        if let Some(journal) = &mut self.journal {
            journal.file.seek(SeekFrom::Start(8))?;
            journal.file.write_all(&journal.count.to_be_bytes())?;
            // Restore the cursor so subsequent journal appends do not need
            // an extra seek-to-end syscall.
            journal.file.seek(SeekFrom::End(0))?;
            journal.file.sync_all()?;
        }
        Ok(())
    }

    /// Appends the super-journal name to this database's journal and syncs
    /// it. This is what makes recovery of a multi-database transaction
    /// consult the super-journal before rolling this database back.
    pub(super) fn append_super_journal(&mut self, name: &str) -> Result<()> {
        let page_size = self.header.page_size;
        let Some(journal) = &mut self.journal else {
            return Ok(());
        };
        let offset = journal.file.seek(SeekFrom::End(0))?;
        let mut checksum = 0u32;
        for byte in name.bytes() {
            checksum = checksum.wrapping_add(u32::from(byte));
        }
        // The lock page number is never a valid page record, marking the
        // start of the super-journal record.
        let lock_page = PENDING_BYTE / page_size + 1;
        journal.file.write_all(&lock_page.to_be_bytes())?;
        journal.file.write_all(name.as_bytes())?;
        journal
            .file
            .write_all(&u32::try_from(name.len()).unwrap_or(u32::MAX).to_be_bytes())?;
        journal.file.write_all(&checksum.to_be_bytes())?;
        journal.file.write_all(&JOURNAL_MAGIC)?;
        let end = offset + 4 + name.len() as u64 + 4 + 4 + 8;
        journal.file.set_len(end)?;
        journal.file.sync_all()?;
        Ok(())
    }
}
