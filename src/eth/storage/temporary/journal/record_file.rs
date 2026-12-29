//! Append-only file of newline-terminated records, written through a shared memory mapping.

use std::fs::File;
use std::fs::OpenOptions;
use std::io;
use std::io::Read;
use std::path::Path;
use std::sync::Arc;

use memmap2::MmapMut;
use parking_lot::Mutex;

/// Size a file is preallocated to; files double in size when their records outgrow them
pub(super) const INITIAL_CAPACITY: usize = 16 * 1024 * 1024;

#[derive(Debug, Clone)]
pub struct RecordFile {
    inner: Arc<Mutex<RecordFileInner>>,
}

#[derive(Debug)]
struct RecordFileInner {
    file: File,
    map: MmapMut,
    cursor: usize,
}

impl RecordFile {
    /// Creates the file at `path`, replacing an existing file
    pub fn create(path: &Path) -> io::Result<Self> {
        let file = OpenOptions::new().create(true).truncate(true).read(true).write(true).open(path)?;
        file.set_len(INITIAL_CAPACITY as u64)?;
        let map = Self::map(&file)?;
        Ok(Self {
            inner: Arc::new(Mutex::new(RecordFileInner { file, map, cursor: 0 })),
        })
    }

    /// Opens the file at `path` to read its records
    pub fn open(path: &Path) -> io::Result<Self> {
        let file = OpenOptions::new().read(true).write(true).open(path)?;
        let map = Self::map(&file)?;
        Ok(Self {
            inner: Arc::new(Mutex::new(RecordFileInner { file, map, cursor: 0 })),
        })
    }

    /// Appends a record followed by a newline
    pub fn append(&mut self, record: &[u8]) -> io::Result<()> {
        let mut inner = self.inner.lock();
        let cursor = inner.cursor;
        let record_end = cursor + record.len();
        if record_end + 1 > inner.map.len() {
            inner.grow(record_end + 1)?;
        }
        inner.map[cursor..record_end].copy_from_slice(record);
        inner.map[record_end] = b'\n';
        inner.cursor = record_end + 1;
        Ok(())
    }

    /// Flushes the written records and syncs the file to durable storage
    pub fn sync(&self) -> io::Result<()> {
        let inner = self.inner.lock();
        inner.map.flush_range(0, inner.cursor)?;
        inner.file.sync_all()
    }

    fn map(file: &File) -> io::Result<MmapMut> {
        // SAFETY: the file is resized and written only through its `RecordFile`, which holds the mapping
        unsafe { MmapMut::map_mut(file) }
    }
}

impl RecordFileInner {
    fn grow(&mut self, required: usize) -> io::Result<()> {
        self.file.set_len(required.next_power_of_two() as u64)?;
        self.map = RecordFile::map(&self.file)?;
        Ok(())
    }
}

impl Read for RecordFile {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let mut inner = self.inner.lock();
        let cursor = inner.cursor;
        let unread = &inner.map[cursor..];
        let read = unread.iter().take(buf.len()).take_while(|byte| **byte != 0).count();
        buf[..read].copy_from_slice(&unread[..read]);
        inner.cursor = cursor + read;
        Ok(read)
    }
}
