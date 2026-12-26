//! The data file is open twice, and only one of the two syncs it.

#[path = "../../noether-wal/tests/common/mod.rs"]
mod common;

use std::collections::BTreeMap;
use std::io;
use std::sync::{Arc, Mutex};

use common::{Disk, Rng, SimFile};
use noether_storage::{Db, Error, Options};
use noether_wal::{Dir, LogFile, StdDir};

type Values = BTreeMap<Vec<u8>, Vec<u8>>;

#[derive(Default)]
struct Plan {
    /// Failures to write in the background, so far, for the data file.
    errors: usize,
    /// Writes to the data file before the system fails to bring one to the disk.
    writes_left: Option<usize>,
    syncs: Vec<String>,
}

/// Disk that fails in the background, as systems do: the write itself succeeds, its
/// data is lost later, and each open file gets the error once, at its next sync.
/// A file opened after the failure may never hear of it.
#[derive(Clone, Default)]
struct Cached {
    disk: Disk,
    plan: Arc<Mutex<Plan>>,
}

struct CachedFile {
    owner: Cached,
    name: String,
    file: SimFile,
    /// Failures already reported here, or from before it was opened.
    seen: Mutex<usize>,
}

impl Cached {
    fn wrap(&self, name: &str, file: SimFile) -> CachedFile {
        CachedFile {
            owner: self.clone(),
            name: name.into(),
            file,
            seen: Mutex::new(self.plan.lock().unwrap().errors),
        }
    }

    /// Loses everything that is not on the disk yet, in the data file.
    fn fail_in_background(&self) {
        self.disk.fail_sync_after(0);
        assert!(self.disk.open("data").unwrap().sync().is_err());
        self.disk.heal();
        self.plan.lock().unwrap().errors += 1;
    }

    fn segments(&self) -> Vec<String> {
        let names = self.disk.names().into_iter();
        names.filter(|name| name.ends_with(".wal")).collect()
    }
}

impl Dir for Cached {
    type File = CachedFile;

    fn list(&self) -> io::Result<Vec<String>> {
        self.disk.list()
    }

    fn create(&self, name: &str) -> io::Result<CachedFile> {
        Ok(self.wrap(name, self.disk.create(name)?))
    }

    fn open(&self, name: &str) -> io::Result<CachedFile> {
        Ok(self.wrap(name, self.disk.open(name)?))
    }

    fn remove(&self, name: &str) -> io::Result<()> {
        self.disk.remove(name)
    }

    fn sync(&self) -> io::Result<()> {
        self.disk.sync()
    }

    fn free_space(&self) -> io::Result<u64> {
        self.disk.free_space()
    }
}

impl LogFile for CachedFile {
    fn read_exact_at(&self, buf: &mut [u8], offset: u64) -> io::Result<()> {
        self.file.read_exact_at(buf, offset)
    }

    fn write_all_at(&self, buf: &[u8], offset: u64) -> io::Result<()> {
        self.file.write_all_at(buf, offset)?;
        if self.name == "data" {
            let mut plan = self.owner.plan.lock().unwrap();
            let left = plan.writes_left.as_mut();
            let fails = left.is_some_and(|left| {
                *left = left.wrapping_sub(1);
                *left == 0
            });
            drop(plan);
            if fails {
                self.owner.fail_in_background();
            }
        }
        Ok(())
    }

    fn size(&self) -> io::Result<u64> {
        self.file.size()
    }

    fn set_size(&self, size: u64) -> io::Result<()> {
        self.file.set_size(size)
    }

    fn sync(&self) -> io::Result<()> {
        let errors = {
            let mut plan = self.owner.plan.lock().unwrap();
            plan.syncs.push(self.name.clone());
            plan.errors
        };
        let result = self.file.sync();
        let seen = std::mem::replace(&mut *self.seen.lock().unwrap(), errors);
        if self.name == "data" && seen < errors {
            return Err(io::Error::other("lost in the background"));
        }
        result
    }
}

fn open<D: Dir + Clone>(dir: &D) -> Result<Db<D>, Error> {
    let mut options = Options::default();
    // Small, so that pages are also written outside of checkpoints.
    options.cache_pages = 256;
    options.max_log_size = 16 << 20;
    Db::open_in(dir.clone(), dir.clone(), options)
}

/// Enough to make the file grow several times.
fn fill<D: Dir>(db: &Db<D>, byte: u8) -> Result<Values, Error> {
    let space = match db.namespace(b"a")? {
        Some(space) => space,
        None => db.create_namespace(b"a")?,
    };
    let mut values = Values::new();
    for i in 0..60u8 {
        let value = vec![byte ^ i; 20_000];
        space.put(&[i], &value)?;
        values.insert(vec![i], value);
    }
    Ok(values)
}

fn check<D: Dir>(db: &Db<D>, expected: &Values, context: &str) {
    let space = db.namespace(b"a").unwrap().expect(context);
    for (key, value) in expected {
        assert!(space.get(key).unwrap().as_ref() == Some(value), "{context}");
    }
    let report = db.verify().unwrap();
    assert_eq!(report.keys, expected.len() as u64, "{context}");
}

/// Pages and growth written before a checkpoint are on the disk after it, which is
/// what allows the log to lose its old segments.
#[test]
fn a_checkpoint_makes_pages_and_growth_durable() {
    let dir = Cached::default();
    let db = open(&dir).unwrap();
    let mut expected = Values::new();
    for round in 1..5u8 {
        let before = dir.segments();
        expected = fill(&db, round).unwrap();
        dir.plan.lock().unwrap().syncs.clear();
        db.checkpoint().unwrap();
        let after = dir.segments();
        assert!(before != after, "no segment was removed");
        let syncs = dir.plan.lock().unwrap().syncs.clone();
        let data = syncs.iter().position(|name| name == "data");
        let control = syncs.iter().position(|name| name == "control");
        assert!(data.is_some() && data < control, "{syncs:?}");
        for seed in 0..12 {
            let context = format!("round {round}, seed {seed}");
            let crashed = dir.disk.crash(&mut Rng(seed));
            let db = open(&crashed).unwrap_or_else(|e| panic!("{context}: {e}"));
            check(&db, &expected, &context);
        }
    }
    db.close().unwrap();
    // Everything has to be there, since a clean opening does not read the log.
    for seed in 0..12 {
        let crashed = dir.disk.crash(&mut Rng(seed));
        check(&open(&crashed).unwrap(), &expected, "closed");
    }
}

/// The system loses a page some time after it was written, during the recovery or
/// later. The next checkpoint must fail and keep the log, which still has the page.
#[test]
fn an_error_in_the_background_stops_the_next_checkpoint() {
    let start = Cached::default();
    let db = open(&start).unwrap();
    let old = fill(&db, 7).unwrap();
    let running = start.disk.snapshot();
    drop(db);

    let mut during_recovery = 0;
    for at in [1, 2, 3, 10, 40, 100, 200] {
        for closes in [false, true] {
            let context = format!("write {at}, closes: {closes}");
            let dir = Cached {
                disk: running.snapshot(),
                ..Cached::default()
            };
            dir.plan.lock().unwrap().writes_left = Some(at);
            let db = open(&dir).unwrap();
            during_recovery += dir.plan.lock().unwrap().errors;
            // Fewer changes than what starts a checkpoint.
            let space = db.namespace(b"a").unwrap().unwrap();
            let mut expected = old.clone();
            for i in 0..5u8 {
                space.put(&[i], b"new").unwrap();
                expected.insert(vec![i], b"new".to_vec());
            }
            let segments = dir.segments();
            let control = dir.disk.contents("control");
            let result = if closes {
                db.close()
            } else {
                let result = db.checkpoint();
                assert!(matches!(space.get(b"k"), Err(Error::Failed(_))));
                assert!(matches!(space.put(b"k", b""), Err(Error::Failed(_))));
                assert!(matches!(db.checkpoint(), Err(Error::Failed(_))));
                drop(db);
                result
            };
            assert_eq!(dir.plan.lock().unwrap().errors, 1, "{context}: not reached");
            assert!(matches!(result, Err(Error::Failed(_))), "{context}");
            assert_eq!(dir.segments(), segments, "{context}: the log was cut");
            assert_eq!(dir.disk.contents("control"), control, "{context}");
            for seed in 0..3 {
                let crashed = dir.disk.crash(&mut Rng(seed));
                let db = open(&crashed).unwrap_or_else(|e| panic!("{context}: {e}"));
                check(&db, &expected, &context);
            }
        }
    }
    assert!(during_recovery > 0, "never during the recovery");
}

/// In the real file system, nothing keeps the files from being used and removed.
#[test]
fn a_real_directory_can_be_reopened_and_removed() {
    let path = std::env::temp_dir().join(format!("noether-sync-{}", std::process::id()));
    let mut expected = Values::new();
    for round in 1..5u8 {
        let mut options = Options::default();
        options.cache_pages = 256;
        options.max_log_size = 1 << 20;
        let db = Db::open(&path, options).unwrap();
        if round > 1 {
            check(&db, &expected, "reopened");
        }
        expected = fill(&db, round).unwrap();
        db.checkpoint().unwrap();
        check(&db, &expected, "running");
        match round % 2 {
            0 => db.close().unwrap(),
            _ => drop(db),
        }
        // Nobody else has it open.
        drop(StdDir::open(&path).unwrap());
        let data = path.join("data");
        std::fs::rename(&data, path.join("moved")).unwrap();
        std::fs::rename(path.join("moved"), &data).unwrap();
    }
    std::fs::remove_dir_all(&path).unwrap();
}
