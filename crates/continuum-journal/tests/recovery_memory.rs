//! Recovery memory stays bounded however long a damaged tail is. Own test binary:
//! it installs a counting global allocator.

use continuum_journal::{
    Command, CommandKey, EventKind, ExpectedVersion, Journal, NewEvent, StreamId,
};
use std::{
    alloc::{GlobalAlloc, Layout, System},
    fs::{self, OpenOptions},
    sync::atomic::{AtomicUsize, Ordering},
};

struct Counting;

static LIVE: AtomicUsize = AtomicUsize::new(0);
static PEAK: AtomicUsize = AtomicUsize::new(0);

// SAFETY: forwards to the system allocator unchanged; only counts bytes.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let live = LIVE.fetch_add(layout.size(), Ordering::Relaxed) + layout.size();
        PEAK.fetch_max(live, Ordering::Relaxed);
        // SAFETY: same layout contract as the caller's.
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        LIVE.fetch_sub(layout.size(), Ordering::Relaxed);
        // SAFETY: `ptr` came from `alloc` with this layout.
        unsafe { System.dealloc(ptr, layout) }
    }
}

#[global_allocator]
static ALLOC: Counting = Counting;

const TAIL: u64 = 64 * 1024 * 1024;
const BUDGET: usize = 4 * 1024 * 1024;

#[test]
fn large_zero_tail_is_quarantined_in_bounded_memory() {
    let dir =
        std::env::temp_dir().join(format!("continuum-journal-tailmem-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).expect("mkdir");
    let root = dir.join("j");
    let head = {
        let (mut j, _) = Journal::open(&root).expect("open");
        j.append(Command {
            key: CommandKey::new("k").expect("key"),
            stream: StreamId::new("s").expect("stream"),
            expected: ExpectedVersion::NoStream,
            events: vec![NewEvent {
                kind: EventKind::new("e").expect("kind"),
                schema: 1,
                artifacts: vec![],
                payload: b"payload".to_vec(),
            }],
        })
        .expect("append");
        j.head()
    };
    let journal = root.join("journal");
    let len = fs::metadata(&journal).expect("stat").len();
    // A crash that extends the file without writing it: sparse zeros, cheap to make.
    OpenOptions::new()
        .write(true)
        .open(&journal)
        .and_then(|f| f.set_len(len + TAIL))
        .expect("extend");

    PEAK.store(LIVE.load(Ordering::Relaxed), Ordering::Relaxed);
    let before = LIVE.load(Ordering::Relaxed);
    let (j, recovery) = Journal::open(&root).expect("recover");
    let peak = PEAK.load(Ordering::Relaxed) - before;

    assert_eq!(j.head(), head);
    assert_eq!(fs::metadata(&journal).expect("stat").len(), len);
    let q = recovery.quarantined.expect("quarantined");
    assert_eq!(fs::metadata(&q).expect("stat quarantine").len(), TAIL);
    assert!(
        peak < BUDGET,
        "recovery peaked at {peak} bytes for a {TAIL}-byte tail"
    );
    drop(j);
    let _ = fs::remove_dir_all(&dir);
}
