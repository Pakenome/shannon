//! Questions about the free space that are slow, fail or panic.

#[path = "../../noether-wal/tests/common/mod.rs"]
mod common;

use std::io;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering::Relaxed};
use std::sync::{Arc, Mutex, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use common::{Disk, SimFile};
use noether_storage::{Db, Error, Options};
use noether_wal::{Dir, LogFile};

const KIB: u64 = 1 << 10;
const MIB: u64 = 1 << 20;
const RESERVE: u64 = 64 * MIB;
/// Longer than an answer about the free space is reused.
const NOTICE: Duration = Duration::from_millis(600);

#[derive(Clone, Copy, Default, PartialEq)]
enum Answer {
    #[default]
    Right,
    Fail,
    Panic,
}

/// How to answer in the thread of the database that asks, and in all others.
#[derive(Default)]
struct Plan {
    background: Mutex<Answer>,
    others: Mutex<Answer>,
    /// Milliseconds between looking at the disk and answering.
    delay: AtomicU64,
    /// The same, only for the second question of each pair in the background.
    late: AtomicU64,
    questions: AtomicUsize,
    background_questions: AtomicUsize,
    /// Least free space seen after any write.
    lowest: AtomicU64,
    /// The same, only after the data file grew.
    lowest_growth: AtomicU64,
    /// Bytes of the next growth that are written before it finds the disk full.
    short_growth: Mutex<Option<usize>>,
}

#[derive(Clone, Default)]
struct Slow {
    disk: Disk,
    plan: Arc<Plan>,
}

struct SlowFile {
    owner: Slow,
    file: SimFile,
    is_data: bool,
}

impl Slow {
    fn wrap(&self, name: &str, file: SimFile) -> SlowFile {
        SlowFile {
            owner: self.clone(),
            file,
            is_data: name == "data",
        }
    }

    fn set(&self, background: Answer, others: Answer) {
        *self.plan.background.lock().unwrap() = background;
        *self.plan.others.lock().unwrap() = others;
    }

    /// Whether nothing of a database that used it is left, threads included.
    fn is_unused(&self) -> bool {
        Arc::strong_count(&self.plan) == 1
    }

    fn leave(&self, free: u64) {
        self.disk.set_free_space(Some(free));
        thread::sleep(NOTICE);
    }
}

impl Dir for Slow {
    type File = SlowFile;

    fn list(&self) -> io::Result<Vec<String>> {
        self.disk.list()
    }

    fn create(&self, name: &str) -> io::Result<SlowFile> {
        Ok(self.wrap(name, self.disk.create(name)?))
    }

    fn open(&self, name: &str) -> io::Result<SlowFile> {
        Ok(self.wrap(name, self.disk.open(name)?))
    }

    fn remove(&self, name: &str) -> io::Result<()> {
        self.disk.remove(name)
    }

    fn sync(&self) -> io::Result<()> {
        self.disk.sync()
    }

    fn free_space(&self) -> io::Result<u64> {
        let answer = self.disk.free_space();
        let plan = &self.plan;
        plan.questions.fetch_add(1, Relaxed);
        let how = if thread::current().name() == Some("noether-space") {
            if plan.background_questions.fetch_add(1, Relaxed) % 2 == 1 {
                thread::sleep(Duration::from_millis(plan.late.load(Relaxed)));
            }
            *plan.background.lock().unwrap()
        } else {
            *plan.others.lock().unwrap()
        };
        thread::sleep(Duration::from_millis(plan.delay.load(Relaxed)));
        match how {
            Answer::Right => answer,
            Answer::Fail => Err(io::Error::other("injected failure")),
            Answer::Panic => panic!("injected panic"),
        }
    }
}

impl LogFile for SlowFile {
    fn read_exact_at(&self, buf: &mut [u8], offset: u64) -> io::Result<()> {
        self.file.read_exact_at(buf, offset)
    }

    fn write_all_at(&self, buf: &[u8], offset: u64) -> io::Result<()> {
        let plan = &self.owner.plan;
        let grows = self.is_data && offset + buf.len() as u64 > self.file.size()?;
        if grows && let Some(len) = plan.short_growth.lock().unwrap().take() {
            self.file.write_all_at(&buf[..len], offset)?;
            return Err(io::ErrorKind::StorageFull.into());
        }
        self.file.write_all_at(buf, offset)?;
        let free = self.owner.disk.free_space()?;
        plan.lowest.fetch_min(free, Relaxed);
        if grows {
            plan.lowest_growth.fetch_min(free, Relaxed);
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
        self.file.sync()
    }
}

fn open(dir: &Slow) -> Result<Db<Slow>, Error> {
    let mut options = Options::default();
    options.cache_pages = 8192;
    options.max_log_size = 256 * MIB;
    options.reserve = RESERVE;
    Db::open_in(dir.clone(), dir.clone(), options)
}

/// Fails a whole test instead of blocking forever.
fn within(seconds: u64, test: impl FnOnce() + Send + 'static) {
    let (sender, finished) = mpsc::channel();
    let thread = thread::spawn(move || {
        test();
        let _ = sender.send(());
    });
    match finished.recv_timeout(Duration::from_secs(seconds)) {
        Err(mpsc::RecvTimeoutError::Timeout) => panic!("still running after {seconds} s"),
        _ => thread.join().unwrap(),
    }
}

fn is_full(result: Result<(), Error>) -> bool {
    match result {
        Ok(()) => false,
        Err(Error::DiskFull) => true,
        Err(e) => panic!("{e}"),
    }
}

/// Writes end while the question is on its way, and the answer does not know them.
/// If one was forgotten, the log would use the half of the reserve that is not for
/// it.
#[test]
fn writes_that_end_during_a_question_are_counted() {
    within(60, || {
        for delay in [0, 5, 20] {
            let dir = Slow::default();
            let db = open(&dir).unwrap();
            let space = db.create_namespace(b"a").unwrap();
            // Free pages, so that only the log grows from here on.
            for t in 0..40u8 {
                space.put(&[t], &[1; 60_000]).unwrap();
            }
            for t in 0..20u8 {
                space.delete(&[t]).unwrap();
            }
            db.checkpoint().unwrap();
            dir.plan.delay.store(delay, Relaxed);
            let refused = AtomicUsize::new(0);
            for extra in [3, 12, 30] {
                dir.leave(RESERVE / 2 + extra * MIB);
                dir.plan.lowest.store(u64::MAX, Relaxed);
                thread::scope(|scope| {
                    for t in 20..36u8 {
                        let (space, refused) = (&space, &refused);
                        scope.spawn(move || {
                            for i in 0..40 {
                                let full = is_full(space.put(&[t], &[i; 60_000]));
                                refused.fetch_add(usize::from(full), Relaxed);
                            }
                        });
                    }
                });
                let lowest = dir.plan.lowest.load(Relaxed);
                println!(
                    "delay {delay}, extra {extra}: lowest {} KiB from the limit, refused {}",
                    (lowest as i64 - (RESERVE / 2) as i64) / 1024,
                    refused.load(Relaxed)
                );
                assert!(lowest >= RESERVE / 2, "delay {delay}, extra {extra}");
            }
        }
    });
}

/// Each answer comes from before a group of writes that already ended when it
/// arrives. Forgetting them would allow as many again, several times in a row.
#[test]
fn an_answer_older_than_the_writes_does_not_bring_space_back() {
    let dir = Slow::default();
    let db = open(&dir).unwrap();
    let space = db.create_namespace(b"a").unwrap();
    for _ in 0..3 {
        space.put(b"k", &[1; 60_000]).unwrap();
    }
    db.checkpoint().unwrap();
    dir.leave(RESERVE / 2 + 6 * MIB);
    dir.plan.lowest.store(u64::MAX, Relaxed);
    dir.plan.late.store(200, Relaxed);
    let mut accepted = 0;
    for _ in 0..6 {
        // Until the system looked at both disks, but did not answer yet.
        let before = dir.plan.background_questions.load(Relaxed) / 2;
        while dir.plan.background_questions.load(Relaxed) / 2 == before {
            thread::sleep(Duration::from_millis(1));
        }
        for i in 0..30 {
            accepted += usize::from(!is_full(space.put(b"k", &[i; 60_000])));
        }
    }
    let lowest = dir.plan.lowest.load(Relaxed);
    let spare = (lowest as i64 - (RESERVE / 2) as i64) / KIB as i64;
    println!("accepted {accepted}, {spare} KiB above the limit");
    assert!(accepted > 40);
    assert!(spare >= 0, "{} KiB below the limit", -spare);
}

/// With space to spare, only the first write can wait for an answer.
#[test]
fn writes_do_not_wait_for_a_slow_answer() {
    within(60, || {
        let dir = Slow::default();
        let db = open(&dir).unwrap();
        let space = db.create_namespace(b"a").unwrap();
        dir.disk.set_free_space(Some(1024 * MIB));
        for delay in [50, 90, 150, 300] {
            dir.plan.delay.store(delay, Relaxed);
            thread::sleep(NOTICE);
            space.put(b"k", b"v").unwrap();
            let (slow, total) = (AtomicUsize::new(0), AtomicUsize::new(0));
            thread::scope(|scope| {
                for t in 0..4u8 {
                    let (space, slow, total) = (&space, &slow, &total);
                    scope.spawn(move || {
                        let start = Instant::now();
                        while start.elapsed() < Duration::from_secs(2) {
                            let write = Instant::now();
                            // Some of them make the file grow.
                            space.put(&[t, 1], &[1; 20_000]).unwrap();
                            space.delete(&[t, 1]).unwrap();
                            let waited = write.elapsed() > Duration::from_millis(45);
                            slow.fetch_add(usize::from(waited), Relaxed);
                            total.fetch_add(1, Relaxed);
                            thread::sleep(Duration::from_millis(1));
                        }
                    });
                }
            });
            let (slow, total) = (slow.into_inner(), total.into_inner());
            println!("delay {delay}: {slow} of {total} waited");
            if delay == 50 {
                assert!(slow <= 4, "{slow} of {total} waited");
            }
        }
    });
}

/// Whatever happens to the thread that asks, writes notice a full disk, report
/// errors, and work again when the disk does. Closing works too.
#[test]
fn failures_to_ask_neither_block_nor_hide() {
    within(60, || {
        for background in [Answer::Right, Answer::Fail, Answer::Panic] {
            let dir = Slow::default();
            let db = open(&dir).unwrap();
            let space = db.create_namespace(b"a").unwrap();
            dir.set(background, Answer::Right);
            thread::sleep(Duration::from_millis(250));
            space.put(b"k", b"1").unwrap();
            dir.leave(0);
            for _ in 0..20 {
                assert!(is_full(space.put(b"k", b"2")));
            }
            dir.leave(1024 * MIB);
            space.put(b"k", b"3").unwrap();

            for others in [Answer::Fail, Answer::Panic] {
                dir.set(background, others);
                if background == Answer::Right {
                    // The thread still answers, so nobody else has to.
                    space.put(b"k", b"4").unwrap();
                    dir.set(others, others);
                }
                thread::sleep(NOTICE);
                let result = catch_unwind(AssertUnwindSafe(|| space.put(b"k", b"5")));
                match others {
                    Answer::Fail => assert!(matches!(result, Ok(Err(Error::Io(_))))),
                    _ => assert!(result.is_err()),
                }
                assert!(space.get(b"k").unwrap().is_some());
                dir.set(background, Answer::Right);
                space.put(b"k", b"6").unwrap();
            }
            db.checkpoint().unwrap();
            db.verify().unwrap();
            db.close().unwrap();
            assert!(dir.is_unused());
        }
    });
}

#[test]
fn no_thread_outlives_the_database() {
    within(60, || {
        let dir = Slow::default();
        // Closing must not wait for the next question.
        let start = Instant::now();
        for i in 0..200 {
            let db = open(&dir).unwrap();
            if i % 2 == 0 {
                db.close().unwrap();
            } else {
                drop(db);
            }
            assert!(dir.is_unused(), "round {i}");
        }
        let took = start.elapsed();
        assert!(took < Duration::from_secs(8), "took {took:?}");

        // During a question, and with a dead thread.
        for answer in [Answer::Right, Answer::Fail, Answer::Panic] {
            let db = open(&dir).unwrap();
            let name = [answer as u8 + 1];
            db.create_namespace(&name).unwrap();
            // Before the answers change: a thread that panics asks only once more.
            let before = dir.plan.background_questions.load(Relaxed);
            dir.set(answer, Answer::Right);
            dir.plan.delay.store(200, Relaxed);
            while dir.plan.background_questions.load(Relaxed) == before {
                thread::sleep(Duration::from_millis(1));
            }
            drop(db);
            dir.plan.delay.store(0, Relaxed);
            dir.set(Answer::Right, Answer::Right);
            assert!(dir.is_unused());
        }

        // Openings that fail at each write and each sync.
        let db = open(&dir).unwrap();
        let space = db.namespace(&[1]).unwrap().unwrap();
        for i in 0..30u8 {
            space.put(&[i], &[i; 3000]).unwrap();
        }
        drop(db);
        let mut failures = 0;
        for syncs in [false, true] {
            for at in 0..20 {
                let copy = Slow {
                    disk: dir.disk.snapshot(),
                    ..Slow::default()
                };
                match syncs {
                    true => copy.disk.fail_sync_after(at),
                    false => copy.disk.fail_write_after(at),
                }
                failures += usize::from(open(&copy).map(drop).is_err());
                assert!(copy.is_unused(), "at {at}");
            }
        }
        assert!(failures >= 4, "only {failures} openings failed");
    });
}

/// Nobody asks while there are no writes. The first one after that must not trust
/// an old answer.
#[test]
fn a_disk_that_filled_up_during_a_pause_is_noticed() {
    let dir = Slow::default();
    let db = open(&dir).unwrap();
    let space = db.create_namespace(b"a").unwrap();
    space.put(b"k", b"1").unwrap();
    thread::sleep(Duration::from_millis(10_300));
    let before = dir.plan.questions.load(Relaxed);
    dir.disk.set_free_space(Some(0));
    thread::sleep(Duration::from_millis(700));
    assert_eq!(dir.plan.questions.load(Relaxed), before, "asked for nobody");
    thread::scope(|scope| {
        for _ in 0..8 {
            scope.spawn(|| {
                assert!(is_full(space.put(b"k", b"2")));
                assert!(is_full(space.delete(b"k")));
            });
        }
    });
    assert_eq!(space.get(b"k").unwrap().unwrap(), b"1");
    dir.disk.set_free_space(None);
    space.put(b"k", b"3").unwrap();
    // The thread asks again.
    thread::sleep(Duration::from_millis(300));
    assert!(dir.plan.background_questions.load(Relaxed) > 0);
}

/// One write needs new pages, and there is room for them. Small writes that end
/// while it asks must not get it refused.
#[test]
fn small_writes_do_not_get_a_growth_refused() {
    within(60, || {
        let mut all = Vec::new();
        for (delay, extra) in [(3, 4), (3, 16), (30, 16)] {
            let dir = Slow::default();
            let db = open(&dir).unwrap();
            let space = db.create_namespace(b"a").unwrap();
            for t in 0..8u8 {
                space.put(&[t], b"x").unwrap();
            }
            dir.plan.delay.store(delay, Relaxed);
            // `extra` MiB more than the reserve.
            dir.leave(RESERVE + extra * MIB);
            let stop = AtomicBool::new(false);
            let mut refused = 0;
            let mut least = u64::MAX;
            thread::scope(|scope| {
                for t in 0..8u8 {
                    let (space, stop) = (&space, &stop);
                    scope.spawn(move || {
                        while !stop.load(Relaxed) {
                            space.put(&[t], b"y").unwrap();
                        }
                    });
                }
                for i in 0..20u8 {
                    // Other programs give back what this test used.
                    dir.disk.set_free_space(Some(RESERVE + extra * MIB));
                    thread::sleep(Duration::from_millis(20));
                    if is_full(space.put(&[100, i], &[i; 60_000])) {
                        refused += 1;
                        least = least.min(dir.disk.free_space().unwrap());
                    }
                }
                stop.store(true, Relaxed);
            });
            let spare = least.saturating_sub(RESERVE) / KIB;
            println!("delay {delay}, extra {extra}: {refused} of 20 refused, {spare} KiB spare");
            all.push(refused);
        }
        assert_eq!(all, [0; 3], "refused with space to spare");
    });
}

/// Times of 64 threads with little space, in microseconds, and how many were refused.
fn waits(free: u64, delay: u64, len: usize) -> (Vec<u128>, usize) {
    let dir = Slow::default();
    let db = open(&dir).unwrap();
    let space = db.create_namespace(b"a").unwrap();
    for t in 0..64u8 {
        space.put(&[t], b"x").unwrap();
    }
    dir.plan.delay.store(delay, Relaxed);
    dir.leave(free);
    let refused = AtomicUsize::new(0);
    let times = Mutex::new(Vec::new());
    thread::scope(|scope| {
        for t in 0..64u8 {
            let (space, refused, times) = (&space, &refused, &times);
            scope.spawn(move || {
                let start = Instant::now();
                let mut mine = Vec::new();
                while start.elapsed() < Duration::from_millis(1500) {
                    let write = Instant::now();
                    refused.fetch_add(
                        usize::from(is_full(space.put(&[t], &vec![1; len]))),
                        Relaxed,
                    );
                    mine.push(write.elapsed().as_micros());
                }
                times.lock().unwrap().extend(mine);
            });
        }
    });
    let mut times = times.into_inner().unwrap();
    times.sort_unstable();
    (times, refused.into_inner())
}

/// Each refused write asks for itself, one at a time, but no longer than that.
#[test]
fn the_line_to_ask_is_as_long_as_the_threads() {
    within(60, || {
        const HALF: u64 = RESERVE / 2;
        for (what, free, len) in [
            ("no space", HALF - MIB, 10),
            ("half + 2 MiB", HALF + 2 * MIB, 10),
            ("half + 10 MiB", HALF + 10 * MIB, 10),
            ("half + 40 MiB", HALF + 40 * MIB, 10),
            ("1 GiB", 1024 * MIB, 10),
            ("growth refused", RESERVE - 4 * MIB, 20_000),
        ] {
            let (times, refused) = waits(free, 5, len);
            let at = |part: f64| times[((times.len() - 1) as f64 * part) as usize] as f64 / 1000.0;
            println!(
                "{what}: {} writes, {refused} refused, p50 {:.1} ms, p99 {:.1}, max {:.1}",
                times.len(),
                at(0.5),
                at(0.99),
                at(1.0)
            );
            assert!(at(1.0) < 3000.0, "{what}");
        }
    });
}

/// The log moves to new segments and loses the old ones while questions are on their
/// way, and never uses the half of the reserve that is not for it.
#[test]
fn segment_changes_are_counted() {
    within(60, || {
        for seed in 0..6u64 {
            let dir = Slow::default();
            let db = open(&dir).unwrap();
            let space = db.create_namespace(b"a").unwrap();
            for t in 0..12u8 {
                space.put(&[t], &[1; 60_000]).unwrap();
            }
            for t in 12..48u8 {
                space.put(&[t], &[1; 60_000]).unwrap();
                space.delete(&[t]).unwrap();
            }
            db.checkpoint().unwrap();
            dir.plan.late.store(20 + 30 * (seed % 3), Relaxed);
            // More than two segments of 4 MiB.
            dir.leave(RESERVE / 2 + (9 + seed) * MIB);
            dir.plan.lowest.store(u64::MAX, Relaxed);
            let (accepted, refused) = (AtomicUsize::new(0), AtomicUsize::new(0));
            thread::scope(|scope| {
                for t in 0..12u8 {
                    let (space, accepted, refused) = (&space, &accepted, &refused);
                    scope.spawn(move || {
                        for i in 0..60 {
                            let full = is_full(space.put(&[t], &[i; 60_000]));
                            let count = if full { refused } else { accepted };
                            count.fetch_add(1, Relaxed);
                        }
                    });
                }
            });
            let spare = dir.plan.lowest.load(Relaxed) as i64 - (RESERVE / 2) as i64;
            let (accepted, refused) = (accepted.into_inner(), refused.into_inner());
            println!(
                "seed {seed}: accepted {accepted}, refused {refused}, {} KiB",
                spare / 1024
            );
            assert!(accepted > 100);
            assert!(spare >= 0, "{} bytes below the limit", -spare);
            db.verify().unwrap();
        }
    });
}

/// Like [`an_answer_older_than_the_writes_does_not_bring_space_back`], for the data
/// file, also when a growth stops halfway.
#[test]
fn an_answer_older_than_a_growth_does_not_bring_space_back() {
    for short in [None, Some(200_000)] {
        let dir = Slow::default();
        let db = open(&dir).unwrap();
        let space = db.create_namespace(b"a").unwrap();
        space.put(b"k", b"1").unwrap();
        dir.leave(RESERVE + 6 * MIB);
        dir.plan.lowest_growth.store(u64::MAX, Relaxed);
        dir.plan.late.store(200, Relaxed);
        let (mut accepted, mut refused) = (0, 0);
        for cycle in 0..6u8 {
            let before = dir.plan.background_questions.load(Relaxed) / 2;
            while dir.plan.background_questions.load(Relaxed) / 2 == before {
                thread::sleep(Duration::from_millis(1));
            }
            *dir.plan.short_growth.lock().unwrap() = short;
            let armed = short.is_some() && cycle == 0;
            for i in 0..23u8 {
                match is_full(space.put(&[cycle, i], &[i; 60_000])) {
                    true => refused += 1,
                    false => accepted += 1,
                }
            }
            assert!(!armed || dir.plan.short_growth.lock().unwrap().is_none());
        }
        let lowest = dir.plan.lowest_growth.load(Relaxed);
        let spare = (lowest as i64 - RESERVE as i64) / KIB as i64;
        println!("{short:?}: accepted {accepted}, refused {refused}, {spare} KiB above");
        assert!(accepted > 30 && refused > 0);
        assert!(spare >= 0, "{} KiB below the limit", -spare);
        db.verify().unwrap();
    }
}
