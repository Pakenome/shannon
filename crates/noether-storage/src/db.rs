use std::cell::Cell;
use std::ops::Bound;
use std::path::Path;
use std::sync::atomic::AtomicU64;
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use noether_wal::{Dir, Discarded, LogFile, Lsn, StdDir, Wal};

use crate::alloc::{self, Allocator};
use crate::control::{self, State};
use crate::error::{Error, Result, corrupt};
use crate::page::{Kind, PAGE_SIZE, Page, PageId};
use crate::pager::{self, DATA, Pager, lock};
use crate::record::{self, Change};
use crate::space::{self, Expected};
use crate::tree::{Identities, Scan, Tree};
use crate::{MAX_KEY, MAX_NAME, MAX_SCAN, MAX_VALUE};

const CONTROL: &str = "control";
/// Root of the tree with the namespaces. Page 0 is the first bitmap.
const CATALOG: PageId = 1;
/// An operation can need dozens of pages in the cache at once.
const MIN_CACHE_PAGES: usize = 256;
const MIN_LOG_SIZE: u64 = 1 << 20;
/// A quarter of it has to fit the batches of the log already on their way.
const MIN_RESERVE: u64 = 64 << 20;
/// Most bytes that a write adds to the log, give or take.
const WRITE_COST: u64 = 128 << 10;
/// Pages that a checkpoint writes between pauses, so that it does not take the
/// whole disk.
const CHECKPOINT_BURST: usize = 32;

/// Settings of the database.
#[derive(Clone, Copy, Debug)]
#[non_exhaustive]
pub struct Options {
    /// Pages of 4 KiB kept in memory.
    pub cache_pages: usize,
    /// Size of the log at which writes wait for a checkpoint. A checkpoint starts
    /// at half of it. The log can pass it by a few batches.
    pub max_log_size: u64,
    /// Free space to keep on the disks of the data and the log. Below it, the data
    /// file stops growing. Writes that need no new page go on until half of it, and
    /// removals until a quarter.
    pub reserve: u64,
}

impl Default for Options {
    fn default() -> Self {
        Options {
            cache_pages: 64 << 10,
            max_log_size: 1 << 30,
            reserve: 256 << 20,
        }
    }
}

/// Result of [`Db::verify`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct Report {
    /// Keys in all namespaces.
    pub keys: u64,
    /// Pages in use.
    pub pages: u64,
    /// Pages marked as in use that nothing refers to. They only waste space.
    pub leaked: u64,
}

/// An open database.
///
/// Can be shared between threads. Operations block until their result is durable.
/// Dropping it is safe, but [`Db::close`] makes the next opening faster.
pub struct Db<D: Dir = StdDir> {
    core: Arc<Core<D>>,
    threads: Vec<JoinHandle<()>>,
}

struct Core<D: Dir> {
    pager: Pager<D>,
    allocator: Allocator,
    identities: Identities,
    control: Mutex<(D::File, State)>,
    /// Held while a namespace is created.
    creation: Mutex<()>,
    signal: Mutex<Signal>,
    changed: Condvar,
    max_log_size: u64,
    reserve: u64,
}

#[derive(Default)]
struct Signal {
    requested: bool,
    closing: bool,
    /// Checkpoints made in the background so far.
    finished: u64,
}

/// Keys and values of one application, apart from all others.
pub struct Namespace<'a, D: Dir = StdDir> {
    core: &'a Core<D>,
    root: PageId,
}

impl Db {
    /// Opens the database in a directory, or creates it. The log goes in `wal`,
    /// inside it.
    pub fn open(path: impl AsRef<Path>, options: Options) -> Result<Self> {
        let data = StdDir::open(&path)?;
        let log = StdDir::open(path.as_ref().join("wal"))?;
        Db::open_in(data, log, options)
    }
}

impl<D: Dir> Db<D> {
    /// Opens the database, or creates it, with the data and the log in the given
    /// directories, which must be different.
    ///
    /// Refuses to open if acknowledged data is known to be lost.
    pub fn open_in(data: D, log: D, options: Options) -> Result<Self> {
        if options.cache_pages < MIN_CACHE_PAGES {
            return Err(Error::InvalidOption("cache_pages is too small"));
        }
        if options.max_log_size < MIN_LOG_SIZE {
            return Err(Error::InvalidOption("max_log_size is too small"));
        }
        if options.reserve < MIN_RESERVE {
            return Err(Error::InvalidOption("reserve is too small"));
        }
        let mut log_options = noether_wal::Options::default();
        // The segment in use cannot be removed, so it has to be small next to the
        // reserve, or it alone could use up the space.
        log_options.segment_size = (options.max_log_size / 16)
            .min(options.reserve / 16)
            .min(log_options.segment_size);

        let (file, control_file, mut state, wal) = match find(&data)? {
            Some((control_file, state)) => {
                if !has_segments(&log)? {
                    return Err(lost("the log is missing"));
                }
                let file = data.open(DATA).map_err(|_| lost("no data file"))?;
                let wal = Wal::open(log, state.database, Lsn(state.redo), log_options)?;
                (file, control_file, state, wal)
            }
            None => create(&data, log, log_options)?,
        };
        let end = wal.next_lsn();
        if state.clean && end.0 != state.redo {
            return Err(lost("the log does not end where it was closed"));
        }
        check_tag(&file, &state)?;
        let was_clean = state.clean;
        if !was_clean {
            check_log_covers(&file, end)?;
        }
        state.start(&control_file)?;
        let pager = Pager::new(data, file, wal, Lsn(state.redo), options.cache_pages)?;
        if !was_clean {
            recover(&pager, Lsn(state.redo))?;
        }
        pager.set_reserve(options.reserve);

        let core = Arc::new(Core {
            pager,
            allocator: Allocator::default(),
            identities: Identities {
                opening: u64::from_le_bytes(random()?),
                next: AtomicU64::new(0),
            },
            control: Mutex::new((control_file, state)),
            creation: Mutex::new(()),
            signal: Mutex::new(Signal::default()),
            changed: Condvar::new(),
            max_log_size: options.max_log_size,
            reserve: options.reserve,
        });
        // From here on, an error drops it, which stops the threads.
        let mut db = Db {
            core,
            threads: Vec::new(),
        };
        db.spawn("noether-checkpoint", Core::run_checkpoints)?;
        db.spawn("noether-space", Core::watch_space)?;
        Ok(db)
    }

    fn spawn(&mut self, name: &str, run: fn(&Core<D>)) -> Result<()> {
        let core = Arc::clone(&self.core);
        let thread = thread::Builder::new().name(name.into());
        self.threads.push(thread.spawn(move || run(&core))?);
        Ok(())
    }

    /// Incomplete end of the log that was cut when it was opened, if any. It is
    /// normal after a crash, but should be reported to the operator.
    pub fn discarded(&self) -> Option<Discarded> {
        self.core.pager.wal.discarded()
    }

    /// Finds a namespace.
    pub fn namespace(&self, name: &[u8]) -> Result<Option<Namespace<'_, D>>> {
        check_name(name)?;
        let core = &*self.core;
        let Some(value) = core.finish(core.tree(CATALOG).get(name))? else {
            return Ok(None);
        };
        let root = root_from(&value)?;
        Ok(Some(Namespace { core, root }))
    }

    /// Creates an empty namespace.
    pub fn create_namespace(&self, name: &[u8]) -> Result<Namespace<'_, D>> {
        check_name(name)?;
        let core = &*self.core;
        let _creation = lock(&core.creation);
        if self.namespace(name)?.is_some() {
            return Err(Error::NamespaceExists);
        }
        let _expected = core.make_room(core.reserve / 2)?;
        // A crash between the two records only wastes this page.
        let root = Cell::new(0);
        core.pager.run(|| {
            let mut allocation = core.allocator.begin(&core.pager);
            let (id, slot) = allocation.take()?;
            root.set(id);
            let page = Page::new(Kind::Leaf, id, 0);
            allocation.commit(vec![pager::Change { slot, page }])
        })?;
        let root = root.get();
        let added = core.tree(CATALOG).put(name, &root.to_le_bytes());
        if let Err(Error::DiskFull) = added {
            core.pager.run(|| {
                let mut allocation = core.allocator.begin(&core.pager);
                allocation.free(root)?;
                allocation.commit(Vec::new())
            })?;
        }
        let lsn = added?;
        core.finish(Ok(((), lsn)))?;
        Ok(Namespace { core, root })
    }

    /// Writes to the data file every change so far, so that the log before them
    /// can be removed. Also happens on its own as the log grows.
    pub fn checkpoint(&self) -> Result<()> {
        self.core.checkpoint(false)
    }

    /// Checks every page in use. Nobody else can be writing meanwhile.
    pub fn verify(&self) -> Result<Report> {
        let core = &*self.core;
        let mut used = Vec::new();
        core.tree(CATALOG).verify(&mut used)?;
        let mut keys = 0;
        let mut from = Bound::Unbounded;
        loop {
            let from_ref = from.as_ref().map(|key: &Vec<u8>| &key[..]);
            let tree = core.tree(CATALOG);
            let (scan, _) = tree.scan(from_ref, Bound::Unbounded, MAX_SCAN, usize::MAX)?;
            for (_, root) in &scan.items {
                keys += core.tree(root_from(root)?).verify(&mut used)?;
            }
            match scan.items.into_iter().next_back() {
                Some((last, _)) if scan.more => from = Bound::Excluded(last),
                _ => break,
            }
        }
        used.sort_unstable();
        let leaked = alloc::compare(&core.pager, &used)?;
        Ok(Report {
            keys,
            pages: used.len() as u64,
            leaked,
        })
    }

    /// Makes a last checkpoint and closes the database.
    pub fn close(mut self) -> Result<()> {
        self.stop();
        self.core.checkpoint(true)
    }

    fn stop(&mut self) {
        lock(&self.core.signal).closing = true;
        self.core.changed.notify_all();
        for thread in self.threads.drain(..) {
            thread.thread().unpark();
            // A panic in a checkpoint was already recorded as a failure. Without the
            // other thread, writes ask for the free space themselves.
            let _ = thread.join();
        }
    }
}

impl<D: Dir> Drop for Db<D> {
    fn drop(&mut self) {
        self.stop();
    }
}

impl<D: Dir> Namespace<'_, D> {
    /// Value of a key, or `None`.
    pub fn get(&self, key: &[u8]) -> Result<Option<Vec<u8>>> {
        check_key(key)?;
        self.core.finish(self.core.tree(self.root).get(key))
    }

    /// Inserts or replaces a value.
    pub fn put(&self, key: &[u8], value: &[u8]) -> Result<()> {
        check_key(key)?;
        if value.len() > MAX_VALUE {
            return Err(Error::ValueTooLarge);
        }
        let _expected = self.core.make_room(self.core.reserve / 2)?;
        let lsn = self.core.tree(self.root).put(key, value)?;
        self.core.finish(Ok(((), lsn)))
    }

    /// Removes a key. Does not tell whether it existed.
    pub fn delete(&self, key: &[u8]) -> Result<()> {
        check_key(key)?;
        let _expected = self.core.make_room(self.core.reserve / 4)?;
        let lsn = self.core.tree(self.root).delete(key)?;
        self.core.finish(Ok(((), lsn)))
    }

    /// Keys and values in a range, in byte order.
    ///
    /// Returns up to `limit` items, and stops before going over `max_bytes` of
    /// keys and values, but always returns at least one item if there is any. It
    /// is not a snapshot: see D5 in the design.
    pub fn range_scan(
        &self,
        start: Bound<&[u8]>,
        end: Bound<&[u8]>,
        limit: usize,
        max_bytes: usize,
    ) -> Result<Scan> {
        if limit == 0 || limit > MAX_SCAN {
            return Err(Error::InvalidLimit);
        }
        for bound in [start, end] {
            if let Bound::Included(key) | Bound::Excluded(key) = bound
                && key.len() > MAX_KEY
            {
                return Err(Error::InvalidKey);
            }
        }
        let tree = self.core.tree(self.root);
        self.core.finish(tree.scan(start, end, limit, max_bytes))
    }
}

impl<D: Dir> Core<D> {
    fn tree(&self, root: PageId) -> Tree<'_, D> {
        Tree {
            pager: &self.pager,
            allocator: &self.allocator,
            identities: &self.identities,
            root,
        }
    }

    /// Answers only when everything the result depends on is durable.
    fn finish<T>(&self, result: Result<(T, u64)>) -> Result<T> {
        let (value, lsn) = result?;
        let durable = self.pager.wal.wait_durable(Lsn(lsn));
        durable.map_err(|e| self.pager.note(e.into()))?;
        Ok(value)
    }

    /// Waits until the log can take one more write, leaving `floor` bytes free on
    /// the disk. The result must live until the write is durable.
    fn make_room(&self, floor: u64) -> Result<Expected<'_>> {
        self.wait_for_log_space()?;
        let Pager { space, wal, .. } = &self.pager;
        let expected = space.expect(WRITE_COST);
        let mut last_checkpoint = None;
        loop {
            self.pager.check_health()?;
            let left = space.left(floor, wal)?;
            let has_room = left >= floor;
            // Early enough that writes rarely have to wait, but not all the time.
            let early = left < self.reserve && wal.disk_size() >= self.reserve / 8;
            if has_room && !early {
                return Ok(expected);
            }
            if !wal.has_old_segments() {
                return if has_room {
                    Ok(expected)
                } else {
                    Err(Error::DiskFull)
                };
            }
            let mut signal = lock(&self.signal);
            if !signal.requested {
                signal.requested = true;
                self.changed.notify_all();
            }
            if has_room {
                return Ok(expected);
            }
            // The one in progress may have started too early to help.
            if signal.finished >= *last_checkpoint.get_or_insert(signal.finished + 2) {
                return Err(Error::DiskFull);
            }
            let wait = self.changed.wait_timeout(signal, Duration::from_millis(50));
            drop(wait.unwrap_or_else(PoisonError::into_inner));
        }
    }

    fn wait_for_log_space(&self) -> Result<()> {
        let size = self.pager.wal.disk_size();
        if size < self.max_log_size / 2 {
            return Ok(());
        }
        let mut signal = lock(&self.signal);
        if !signal.requested {
            signal.requested = true;
            self.changed.notify_all();
        }
        while self.pager.wal.disk_size() >= self.max_log_size {
            self.pager.check_health()?;
            signal.requested = true;
            let wait = self.changed.wait_timeout(signal, Duration::from_millis(50));
            signal = wait.unwrap_or_else(PoisonError::into_inner).0;
        }
        Ok(())
    }

    /// Keeps the free space up to date, so that writes do not have to ask.
    fn watch_space(&self) {
        while !lock(&self.signal).closing {
            self.pager.space.refresh(&self.pager.wal);
            thread::park_timeout(space::INTERVAL);
        }
    }

    fn run_checkpoints(&self) {
        let _guard = FailOnPanic(&self.pager);
        loop {
            {
                let mut signal = lock(&self.signal);
                while !signal.requested && !signal.closing {
                    let wait = self.changed.wait(signal);
                    signal = wait.unwrap_or_else(PoisonError::into_inner);
                }
                if signal.closing {
                    return;
                }
                signal.requested = false;
            }
            if let Err(e) = self.checkpoint(false) {
                // Without checkpoints the log would grow until writes stop anyway.
                self.pager.fail(match e {
                    Error::Io(e) => e.kind(),
                    Error::Failed(kind) => kind,
                    _ => std::io::ErrorKind::InvalidData,
                });
                return;
            }
            lock(&self.signal).finished += 1;
            self.changed.notify_all();
        }
    }

    fn checkpoint(&self, closing: bool) -> Result<()> {
        let mut control = lock(&self.control);
        self.pager.check_health()?;
        let (redo, pages) = self.pager.start_checkpoint();
        for burst in pages.chunks(CHECKPOINT_BURST) {
            for &(index, id) in burst {
                self.pager.flush(index, id)?;
            }
            let in_hurry = self.pager.wal.disk_size() > self.max_log_size / 4 * 3;
            if !closing && !in_hurry && !lock(&self.signal).closing {
                thread::sleep(Duration::from_millis(1));
            }
        }
        self.pager.sync()?;
        if let Some(last) = redo.0.checked_sub(1) {
            self.pager.wal.wait_durable(Lsn(last))?;
        }
        let (file, state) = &mut *control;
        let saved = state.save(file, redo.0, closing);
        saved.map_err(|e| self.pager.fail(e.kind()))?;
        self.pager.wal.remove_before(redo)?;
        Ok(())
    }
}

struct FailOnPanic<'a, D: Dir>(&'a Pager<D>);

impl<D: Dir> Drop for FailOnPanic<'_, D> {
    fn drop(&mut self) {
        if thread::panicking() {
            self.0.fail(std::io::ErrorKind::Other);
        }
    }
}

fn lost(reason: &'static str) -> Error {
    Error::Corrupt { page: None, reason }
}

fn random<const N: usize>() -> Result<[u8; N]> {
    let mut bytes = [0; N];
    getrandom::fill(&mut bytes).map_err(std::io::Error::other)?;
    Ok(bytes)
}

fn check_key(key: &[u8]) -> Result<()> {
    if key.is_empty() || key.len() > MAX_KEY {
        return Err(Error::InvalidKey);
    }
    Ok(())
}

fn check_name(name: &[u8]) -> Result<()> {
    if name.is_empty() || name.len() > MAX_NAME {
        return Err(Error::InvalidName);
    }
    Ok(())
}

fn root_from(value: &[u8]) -> Result<PageId> {
    let bytes = value
        .try_into()
        .map_err(|_| corrupt(CATALOG, "bad namespace"))?;
    Ok(u64::from_le_bytes(bytes))
}

fn has_segments<D: Dir>(log: &D) -> Result<bool> {
    Ok(log.list()?.iter().any(|name| name.ends_with(".wal")))
}

/// Control file of an existing database, or `None` if it was never created.
fn find<D: Dir>(data: &D) -> Result<Option<(D::File, State)>> {
    if !data.list()?.iter().any(|name| name == CONTROL) {
        return Ok(None);
    }
    let file = data.open(CONTROL)?;
    Ok(control::load(&file)?.map(|state| (file, state)))
}

/// Data file, control file, its state, and the log.
type Files<D> = (<D as Dir>::File, <D as Dir>::File, State, Wal<D>);

/// Creates the files. The control file is the last, and only a valid one makes
/// the database exist, so an interrupted creation simply starts over.
fn create<D: Dir>(data: &D, log: D, log_options: noether_wal::Options) -> Result<Files<D>> {
    let mut state = State::new(random()?);
    let pages = alloc::initial_pages(CATALOG, state.tag());
    let initial_size = (pages.len() * PAGE_SIZE) as u64;
    let open = |name: &str| match data.create(name) {
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => data.open(name),
        result => result,
    };
    let file = open(DATA)?;
    let mut has_data = file.size()? > initial_size;
    for name in log.list()? {
        has_data |= name.ends_with(".wal") && log.open(&name)?.size()? > 0;
    }
    if has_data {
        return Err(lost("the control file is missing or damaged"));
    }
    for mut page in pages {
        page.seal();
        file.write_all_at(page.bytes(), page.id() * PAGE_SIZE as u64)?;
    }
    file.sync()?;
    let wal = Wal::open(log, state.database, Lsn::FIRST, log_options)?;
    let control_file = open(CONTROL)?;
    data.sync()?;
    state.save(&control_file, Lsn::FIRST.0, false)?;
    Ok((file, control_file, state, wal))
}

/// Refuses the data file of another database.
fn check_tag(file: &impl LogFile, state: &State) -> Result<()> {
    let mut page = Page::zeroed();
    file.read_exact_at(page.bytes_mut(), 0)
        .map_err(|_| lost("the data file is incomplete"))?;
    // If it is torn, the log has it whole.
    if page.is_intact() && page.tag() != state.tag() {
        return Err(lost("the data file belongs to another database"));
    }
    Ok(())
}

/// Refuses a data file with changes after the end of the log: that end was
/// acknowledged and then lost.
fn check_log_covers(file: &impl LogFile, end: Lsn) -> Result<()> {
    const CHUNK: u64 = 256;
    let count = file.size()? / PAGE_SIZE as u64;
    let mut page = Page::zeroed();
    let mut buffer = vec![0; CHUNK as usize * PAGE_SIZE];
    for first in (0..count).step_by(CHUNK as usize) {
        let len = CHUNK.min(count - first) as usize * PAGE_SIZE;
        file.read_exact_at(&mut buffer[..len], first * PAGE_SIZE as u64)?;
        for bytes in buffer[..len].as_chunks().0 {
            *page.bytes_mut() = *bytes;
            // Torn pages are normal here, and the log has them whole.
            if page.lsn() >= end.0 && page.is_intact() {
                return Err(corrupt(page.id(), "changed after the end of the log"));
            }
        }
    }
    Ok(())
}

/// Applies the log from `redo` on.
fn recover<D: Dir>(pager: &Pager<D>, redo: Lsn) -> Result<()> {
    let mut failure = None;
    let result = pager.wal.replay(redo, |lsn, bytes| {
        let applied = record::read(bytes, |id, change| {
            pager.run(|| match change {
                Change::Image(image) => {
                    // What is in the file may be torn, so it is not read.
                    let slot = pager.fresh(id)?;
                    let mut page = Page::zeroed();
                    page.bytes_mut().copy_from_slice(image);
                    if page.id() != id {
                        return Err(corrupt(id, "log record for another page").into());
                    }
                    page.check_structure().map_err(|why| corrupt(id, why))?;
                    pager.install(slot, page, lsn.0);
                    Ok(())
                }
                Change::Delta { before, ranges } => {
                    let slot = pager.write(id)?;
                    if slot.page.lsn() != before {
                        return Err(corrupt(id, "does not match the log").into());
                    }
                    let mut page = slot.page.clone();
                    record::apply(&mut page, ranges);
                    page.check_structure().map_err(|why| corrupt(id, why))?;
                    pager.install(slot, page, lsn.0);
                    Ok(())
                }
            })
        });
        match applied {
            Some(Ok(())) => return Ok(()),
            Some(Err(e)) => failure = Some(e),
            None => failure = Some(lost("malformed log record")),
        }
        // Only stops the reading. The real error is in `failure`.
        Err(noether_wal::Error::InvalidRecordSize(bytes.len()))
    });
    match failure {
        Some(e) => Err(e),
        None => Ok(result?),
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::sync::atomic::{AtomicBool, Ordering};

    use super::*;
    use crate::common::Disk;
    use crate::page::{Reference, Value};

    fn new() -> Db<Disk> {
        let options = Options {
            cache_pages: MIN_CACHE_PAGES,
            ..Options::default()
        };
        Db::open_in(Disk::default(), Disk::default(), options).unwrap()
    }

    fn reference(tree: &Tree<'_, Disk>, key: &[u8]) -> Reference {
        let leaf = tree.pager.read(tree.root).unwrap();
        match leaf.page.value(leaf.page.find(key).unwrap()) {
            Value::Overflow(reference) => reference,
            Value::Inline(_) => panic!("the value is in the leaf"),
        }
    }

    /// A reader can have the reference while the value is replaced.
    #[test]
    fn an_old_reference_never_reads_another_value() {
        let db = new();
        let space = db.create_namespace(b"a").unwrap();
        let tree = db.core.tree(space.root);
        space.put(b"k", &[1; 9000]).unwrap();
        let old = reference(&tree, b"k");
        space.delete(b"k").unwrap();
        space.put(b"other", &[2; 9000]).unwrap();
        let new = reference(&tree, b"other");
        assert_eq!(old.page, new.page, "the pages were not reused");
        assert_eq!(tree.overflow(old).unwrap(), None);
        assert_eq!(tree.overflow(new).unwrap(), Some(vec![2; 9000]));
    }

    /// Wherever a checkpoint starts, the log from there on has each page whole
    /// before any partial change to it.
    #[test]
    fn the_first_change_after_a_redo_point_is_always_a_whole_page() {
        let db = new();
        db.create_namespace(b"a").unwrap();
        let stop = AtomicBool::new(false);
        let mut points = Vec::new();
        thread::scope(|scope| {
            for t in 0..4u8 {
                let (db, stop) = (&db, &stop);
                scope.spawn(move || {
                    let space = db.namespace(b"a").unwrap().unwrap();
                    let tree = db.core.tree(space.root);
                    for i in 0..4000u16 {
                        tree.put(&[t, i as u8 % 8], &i.to_le_bytes()).unwrap();
                    }
                    stop.store(true, Ordering::Relaxed);
                });
            }
            while !stop.load(Ordering::Relaxed) {
                points.push(db.core.pager.start_checkpoint().0.0);
            }
        });
        let wal = &db.core.pager.wal;
        wal.wait_durable(Lsn(wal.next_lsn().0 - 1)).unwrap();
        let mut changes: HashMap<PageId, Vec<(u64, bool)>> = HashMap::new();
        wal.replay(Lsn::FIRST, |lsn, bytes| {
            let read = record::read(bytes, |page, change| {
                let whole = matches!(change, Change::Image(_));
                changes.entry(page).or_default().push((lsn.0, whole));
                Ok::<_, ()>(())
            });
            read.unwrap().unwrap();
            Ok(())
        })
        .unwrap();
        for changes in changes.values() {
            for point in &points {
                let first = changes.partition_point(|(lsn, _)| lsn < point);
                assert!(changes.get(first).is_none_or(|&(_, whole)| whole));
            }
        }
    }
}
