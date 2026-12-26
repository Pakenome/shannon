//! Page cache over the data file.
//!
//! Rules that keep it free of deadlocks and lost writes:
//!
//! - No page latch is held during a disk read, a sync, or a wait for the log. An
//!   operation that needs one of these returns a [`Stop`], which releases its
//!   latches, and starts again after [`Pager::resolve`].
//! - A page being waited for keeps its frame. Otherwise the wait could end up being
//!   for another page, out of the order of the tree.
//! - The lock of a shard is never held while waiting for a page latch.
//! - A page is used only after the file has room for it, so writing a page never
//!   makes the file grow, and a full disk does not get in the way of checkpoints.
//! - A page enters the cache only while half of the frames are clean. With only one left,
//!   the pages of an operation would push each other out, and it would never finish.
//! - Only one write of each page is in progress at a time, and a page leaves the
//!   cache only when it is clean. So the file never goes back to an older version.

use std::collections::{HashMap, HashSet};
use std::io;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{
    Condvar, Mutex, MutexGuard, PoisonError, RwLock, RwLockReadGuard, RwLockWriteGuard,
    TryLockError,
};
use std::time::Duration;

use noether_wal::{Dir, LogFile, Lsn, Wal};

use crate::error::{Error, Result, corrupt};
use crate::page::{Kind, PAGE_SIZE, Page, PageId};
use crate::record;
use crate::space::Space;

const SHARDS: usize = 64;
/// Name of the data file.
pub(crate) const DATA: &str = "data";
/// Pages the file grows by.
const GROWTH: u64 = 64;
const NO_PAGE: PageId = PageId::MAX;

/// Why an attempt has to release its latches.
#[derive(Debug)]
pub(crate) enum Stop {
    /// The page is not in the cache.
    Load(PageId),
    /// Too many pages in the cache are in use or not written yet.
    NoCleanFrame,
    /// The next batch of the log has no room for a record of this size.
    LogFull(usize),
    /// The file has no room for this page.
    Grow(PageId),
    /// The attempt needs more latches than it took.
    Restart,
    Fail(Error),
}

impl<E: Into<Error>> From<E> for Stop {
    fn from(e: E) -> Self {
        Stop::Fail(e.into())
    }
}

pub(crate) type Attempt<T> = std::result::Result<T, Stop>;

pub(crate) struct Slot {
    id: PageId,
    pub page: Page,
    dirty: bool,
    /// While dirty: no change before this LSN is missing from the file.
    first_change: u64,
    writing: bool,
}

pub(crate) type Read<'a> = RwLockReadGuard<'a, Slot>;
pub(crate) type Write<'a> = RwLockWriteGuard<'a, Slot>;

struct Frame {
    slot: RwLock<Slot>,
    /// Used since the clock hand last passed.
    used: AtomicBool,
    /// Threads waiting for the latch. Only grows with the lock of the shard.
    waiting: AtomicUsize,
}

#[derive(Default)]
struct Shard {
    pages: HashMap<PageId, usize>,
    /// Being read from disk. Nobody else can load or create them meanwhile, or an
    /// old version could replace a newer one.
    loading: HashSet<PageId>,
}

/// New contents for a page that is latched.
pub(crate) struct Change<'a> {
    pub slot: Write<'a>,
    pub page: Page,
}

pub(crate) struct Pager<D: Dir> {
    frames: Vec<Frame>,
    shards: Vec<(Mutex<Shard>, Condvar)>,
    hand: AtomicUsize,
    /// Frames with changes that are not in the file.
    dirty: AtomicUsize,
    file: D::File,
    /// The same file, opened again only to sync it. Windows runs one operation at a
    /// time on each open file, so a sync on `file` would hold back every page read.
    sync_file: D::File,
    /// Pages the file has room for.
    size: AtomicU64,
    growth: Mutex<()>,
    pub space: Space<D>,
    /// Free space below which the file does not grow.
    reserve: AtomicU64,
    pub wal: Wal<D>,
    /// Where the current checkpoint starts. The first change to a page from there
    /// on logs the whole page. Held for reading from this decision until the page
    /// is marked as dirty, so that a checkpoint sees all of it or nothing.
    redo: RwLock<u64>,
    failed: Mutex<Option<io::ErrorKind>>,
    has_failed: AtomicBool,
}

impl<D: Dir> Pager<D> {
    /// There is no reserve at first, since recovery has to finish if it can.
    pub fn new(data: D, file: D::File, wal: Wal<D>, redo: Lsn, frames: usize) -> Result<Self> {
        let frame = || Frame {
            slot: RwLock::new(Slot {
                id: NO_PAGE,
                page: Page::zeroed(),
                dirty: false,
                first_change: 0,
                writing: false,
            }),
            used: AtomicBool::new(false),
            waiting: AtomicUsize::new(0),
        };
        // Before any write of a page, so that Linux reports the errors of all of them.
        let sync_file = data.open(DATA)?;
        Ok(Pager {
            size: AtomicU64::new(file.size()? / PAGE_SIZE as u64),
            growth: Mutex::new(()),
            space: Space::new(data),
            reserve: AtomicU64::new(0),
            frames: (0..frames).map(|_| frame()).collect(),
            shards: (0..SHARDS).map(|_| Default::default()).collect(),
            hand: AtomicUsize::new(0),
            dirty: AtomicUsize::new(0),
            file,
            sync_file,
            wal,
            redo: RwLock::new(redo.0),
            failed: Mutex::new(None),
            has_failed: AtomicBool::new(false),
        })
    }

    pub fn set_reserve(&self, bytes: u64) {
        self.reserve.store(bytes, Ordering::Relaxed);
    }

    /// Makes room in the file up to a page, with real zeros: an empty region might
    /// not have space of its own.
    fn grow(&self, id: PageId) -> Result<()> {
        let _growth = lock(&self.growth);
        let reserve = self.reserve.load(Ordering::Relaxed);
        let zeros = vec![0; GROWTH as usize * PAGE_SIZE];
        loop {
            let size = self.size.load(Ordering::Acquire);
            if id < size {
                return Ok(());
            }
            let _expected = self.space.expect(zeros.len() as u64);
            if self.space.left(reserve, &self.wal)? < reserve {
                return Err(Error::DiskFull);
            }
            match self.file.write_all_at(&zeros, size * PAGE_SIZE as u64) {
                // Nothing uses this part of the file yet, so nothing is lost.
                Err(e) if is_full(e.kind()) => return Err(Error::DiskFull),
                result => result.map_err(|e| self.fail(e.kind()))?,
            }
            self.space.grew(zeros.len() as u64);
            self.size.store(size + GROWTH, Ordering::Release);
        }
    }

    /// Stops the database after a failed write or sync.
    pub fn fail(&self, kind: io::ErrorKind) -> Error {
        let first = *lock(&self.failed).get_or_insert(kind);
        self.has_failed.store(true, Ordering::Release);
        Error::Failed(first)
    }

    pub fn check_health(&self) -> Result<()> {
        if self.has_failed.load(Ordering::Acquire) {
            return Err(self.fail(io::ErrorKind::Other));
        }
        Ok(())
    }

    /// Repeats `attempt` until it finishes, doing in between what it needed.
    pub fn run<T>(&self, mut attempt: impl FnMut() -> Attempt<T>) -> Result<T> {
        loop {
            self.check_health()?;
            match attempt() {
                Ok(value) => return Ok(value),
                Err(stop) => self.resolve(stop).map_err(|e| self.note(e))?,
            }
        }
    }

    /// Makes a failure of the log stop the whole database, reads included.
    pub fn note(&self, e: Error) -> Error {
        match e {
            Error::Failed(kind) => self.fail(kind),
            e => e,
        }
    }

    pub fn resolve(&self, stop: Stop) -> Result<()> {
        match stop {
            Stop::Load(id) => self.load(id),
            Stop::NoCleanFrame => self.write_one(),
            Stop::LogFull(len) => Ok(self.wal.wait_for_room(len)?),
            Stop::Grow(id) => self.grow(id),
            Stop::Restart => Ok(()),
            Stop::Fail(e) => Err(e),
        }
    }

    fn shard(&self, id: PageId) -> &(Mutex<Shard>, Condvar) {
        &self.shards[(id % SHARDS as u64) as usize]
    }

    /// Frame of a page, which it keeps until the result is dropped.
    fn frame_of(&self, id: PageId) -> Option<Waiting<'_>> {
        let shard = lock(&self.shard(id).0);
        let frame = &self.frames[*shard.pages.get(&id)?];
        frame.waiting.fetch_add(1, Ordering::Relaxed);
        frame.used.store(true, Ordering::Relaxed);
        Some(Waiting(frame))
    }

    pub fn read(&self, id: PageId) -> Attempt<Read<'_>> {
        let waiting = self.frame_of(id).ok_or(Stop::Load(id))?;
        let slot = waiting.0.slot.read();
        Ok(slot.unwrap_or_else(PoisonError::into_inner))
    }

    fn cached(&self, id: PageId) -> Option<Write<'_>> {
        let waiting = self.frame_of(id)?;
        let slot = waiting.0.slot.write();
        Some(slot.unwrap_or_else(PoisonError::into_inner))
    }

    pub fn write(&self, id: PageId) -> Attempt<Write<'_>> {
        self.cached(id).ok_or(Stop::Load(id))
    }

    /// Latches a page that is about to get new contents, without reading it.
    ///
    /// The caller must hold the allocator, so that nobody else starts using it.
    pub fn fresh(&self, id: PageId) -> Attempt<Write<'_>> {
        if id >= self.size.load(Ordering::Acquire) {
            return Err(Stop::Grow(id));
        }
        loop {
            if let Some(slot) = self.cached(id) {
                return Ok(slot);
            }
            {
                let mut shard = lock(&self.shard(id).0);
                if shard.loading.contains(&id) {
                    // Someone is still following an old reference to it.
                    return Err(Stop::Load(id));
                }
                if shard.pages.contains_key(&id) {
                    continue;
                }
                if self.is_crowded() {
                    // Whoever fills the cache cleans it, instead of the next reader.
                    return Err(Stop::NoCleanFrame);
                }
                shard.loading.insert(id);
            }
            let loading = Loading { pager: self, id };
            let (index, slot) = self.clean_frame().ok_or(Stop::NoCleanFrame)?;
            return Ok(loading.finish(index, slot, Page::new(Kind::Free, id, 0)));
        }
    }

    /// Reads a page into the cache, if it is not there.
    fn load(&self, id: PageId) -> Result<()> {
        let (mutex, loaded) = self.shard(id);
        let mut shard = lock(mutex);
        while shard.loading.contains(&id) {
            shard = loaded.wait(shard).unwrap_or_else(PoisonError::into_inner);
        }
        if shard.pages.contains_key(&id) {
            return Ok(());
        }
        shard.loading.insert(id);
        drop(shard);
        let loading = Loading { pager: self, id };
        let page = self.read_from_disk(id)?;
        loop {
            self.check_health()?;
            if !self.is_crowded()
                && let Some((index, slot)) = self.clean_frame()
            {
                drop(loading.finish(index, slot, page));
                return Ok(());
            }
            self.write_one()?;
        }
    }

    fn read_from_disk(&self, id: PageId) -> Result<Page> {
        let mut page = Page::zeroed();
        let offset = id.checked_mul(PAGE_SIZE as u64);
        let offset = offset.ok_or_else(|| corrupt(id, "impossible page number"))?;
        match self.file.read_exact_at(page.bytes_mut(), offset) {
            Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => {
                return Err(corrupt(id, "past the end of the file"));
            }
            result => result?,
        }
        page.check(id).map_err(|reason| corrupt(id, reason))?;
        Ok(page)
    }

    fn is_crowded(&self) -> bool {
        self.dirty.load(Ordering::Relaxed) > self.frames.len() / 2
    }

    /// Takes a frame whose page does not need to be written. Never waits.
    fn clean_frame(&self) -> Option<(usize, Write<'_>)> {
        for _ in 0..2 * self.frames.len() {
            let index = self.hand.fetch_add(1, Ordering::Relaxed) % self.frames.len();
            let frame = &self.frames[index];
            if frame.used.swap(false, Ordering::Relaxed) {
                continue;
            }
            let Some(mut slot) = try_write(frame) else {
                continue;
            };
            if slot.dirty {
                continue;
            }
            if slot.id != NO_PAGE {
                let mut shard = lock(&self.shard(slot.id).0);
                if frame.waiting.load(Ordering::Acquire) > 0 {
                    continue;
                }
                shard.pages.remove(&slot.id);
                slot.id = NO_PAGE;
            }
            return Some((index, slot));
        }
        None
    }

    /// Writes some page, so that its frame can be reused.
    fn write_one(&self) -> Result<()> {
        for _ in 0..self.frames.len() {
            let index = self.hand.fetch_add(1, Ordering::Relaxed) % self.frames.len();
            let candidate = try_write(&self.frames[index])
                .filter(|slot| slot.dirty && !slot.writing)
                .map(|slot| slot.id);
            if let Some(id) = candidate {
                return self.flush(index, id);
            }
        }
        std::thread::yield_now();
        Ok(())
    }

    /// Writes the page to the file if it is still in this frame and dirty.
    pub fn flush(&self, index: usize, id: PageId) -> Result<()> {
        let frame = &self.frames[index].slot;
        let mut copy = loop {
            let mut slot = frame.write().unwrap_or_else(PoisonError::into_inner);
            if slot.id != id || !slot.dirty {
                return Ok(());
            }
            if !slot.writing {
                slot.writing = true;
                break slot.page.clone();
            }
            drop(slot);
            self.check_health()?;
            std::thread::sleep(Duration::from_micros(200));
        };
        let result = self.write_copy(id, &mut copy);
        let mut slot = frame.write().unwrap_or_else(PoisonError::into_inner);
        slot.writing = false;
        result?;
        slot.first_change = copy.lsn() + 1;
        slot.dirty = slot.page.lsn() != copy.lsn();
        if !slot.dirty {
            self.dirty.fetch_sub(1, Ordering::Relaxed);
        }
        Ok(())
    }

    fn write_copy(&self, id: PageId, copy: &mut Page) -> Result<()> {
        // The log goes first, or a crash could leave a change nobody can explain.
        self.wal.wait_durable(Lsn(copy.lsn()))?;
        copy.seal();
        let written = self.file.write_all_at(copy.bytes(), id * PAGE_SIZE as u64);
        written.map_err(|e| self.fail(e.kind()))
    }

    /// Logs the changes of an operation as one record and applies them.
    pub fn commit(&self, changes: Vec<Change>) -> Attempt<u64> {
        let redo = self.redo.read().unwrap_or_else(PoisonError::into_inner);
        let mut record = record::start();
        for Change { slot, page } in &changes {
            let image = slot.page.lsn() < *redo;
            record::push(&mut record, &slot.page, page, image);
        }
        let Some(lsn) = self.wal.try_append(&record)? else {
            return Err(Stop::LogFull(record.len()));
        };
        for Change { slot, page } in changes {
            self.install(slot, page, lsn.0);
        }
        Ok(lsn.0)
    }

    pub fn install(&self, mut slot: Write<'_>, mut page: Page, lsn: u64) {
        page.set_lsn(lsn);
        slot.page = page;
        if !slot.dirty {
            slot.dirty = true;
            self.dirty.fetch_add(1, Ordering::Relaxed);
            slot.first_change = lsn;
        }
    }

    /// Starts a checkpoint. Returns its redo point and the pages that have to be
    /// written before it can be recorded.
    pub fn start_checkpoint(&self) -> (Lsn, Vec<(usize, PageId)>) {
        let redo = {
            let mut redo = self.redo.write().unwrap_or_else(PoisonError::into_inner);
            *redo = self.wal.next_lsn().0;
            *redo
        };
        let mut pages = Vec::new();
        for (index, frame) in self.frames.iter().enumerate() {
            let slot = frame.slot.read().unwrap_or_else(PoisonError::into_inner);
            if slot.dirty && slot.first_change < redo {
                pages.push((index, slot.id));
            }
        }
        // Neighbors in the file are cheaper to write together.
        pages.sort_unstable_by_key(|&(_, id)| id);
        (Lsn(redo), pages)
    }

    pub fn sync(&self) -> Result<()> {
        self.sync_file.sync().map_err(|e| self.fail(e.kind()))
    }
}

struct Waiting<'a>(&'a Frame);

impl Drop for Waiting<'_> {
    fn drop(&mut self) {
        // From here on, the latch itself keeps the page in its frame.
        self.0.waiting.fetch_sub(1, Ordering::Release);
    }
}

/// Mark in the shard that a page is being brought to the cache.
struct Loading<'a, D: Dir> {
    pager: &'a Pager<D>,
    id: PageId,
}

impl<'a, D: Dir> Loading<'a, D> {
    fn finish(self, index: usize, mut slot: Write<'a>, page: Page) -> Write<'a> {
        slot.id = self.id;
        slot.page = page;
        slot.dirty = false;
        lock(&self.pager.shard(self.id).0)
            .pages
            .insert(self.id, index);
        self.pager.frames[index].used.store(true, Ordering::Relaxed);
        slot
    }
}

impl<D: Dir> Drop for Loading<'_, D> {
    fn drop(&mut self) {
        let (shard, loaded) = self.pager.shard(self.id);
        lock(shard).loading.remove(&self.id);
        loaded.notify_all();
    }
}

fn is_full(kind: io::ErrorKind) -> bool {
    use io::ErrorKind::{FileTooLarge, QuotaExceeded, StorageFull, WriteZero};
    matches!(kind, StorageFull | QuotaExceeded | FileTooLarge | WriteZero)
}

fn try_write(frame: &Frame) -> Option<Write<'_>> {
    match frame.slot.try_write() {
        Ok(slot) => Some(slot),
        Err(TryLockError::Poisoned(e)) => Some(e.into_inner()),
        Err(TryLockError::WouldBlock) => None,
    }
}

/// The data under these locks is consistent at every point where a panic can
/// happen, so a poisoned lock is still usable.
pub(crate) fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::common::Disk;

    /// If the frame changed pages, the waiting thread would latch a page out of
    /// order, and two of them could wait for each other forever.
    #[test]
    fn a_page_being_waited_for_keeps_its_frame() {
        let disk = Disk::default();
        let file = disk.create("data").unwrap();
        for id in 0..10 {
            let mut page = Page::new(Kind::Leaf, id, 0);
            page.seal();
            file.write_all_at(page.bytes(), id * PAGE_SIZE as u64)
                .unwrap();
        }
        let wal = Wal::open(disk.clone(), [1; 16], Lsn::FIRST, Default::default()).unwrap();
        let pager = Pager::new(disk, file, wal, Lsn::FIRST, 4).unwrap();
        pager.load(0).unwrap();
        let waiting = pager.frame_of(0).unwrap();
        (1..10).for_each(|id| pager.load(id).unwrap());
        assert_eq!(pager.read(0).unwrap().id, 0);
        drop(waiting);
        (1..10).for_each(|id| pager.load(id).unwrap());
        assert!(matches!(pager.read(0), Err(Stop::Load(0))));
    }
}
