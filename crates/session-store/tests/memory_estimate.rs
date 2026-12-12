//! `memory_bytes` against the heap really used, counted by the allocator. In
//! a binary of its own, with one test, so that nothing else allocates.

use std::{
    alloc::{GlobalAlloc, Layout, System},
    sync::{
        Arc,
        atomic::{AtomicIsize, Ordering},
    },
};

use rand::{Rng, SeedableRng, rngs::StdRng};
use serde_json::{Value, json};
use session_store::{
    adapters::in_memory::records::InMemoryRecordStore, ports::RecordStore, services::ingest::Ingest,
};
use uuid::Uuid;

struct Counting;

static LIVE: AtomicIsize = AtomicIsize::new(0);

unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        LIVE.fetch_add(layout.size() as isize, Ordering::Relaxed);
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        LIVE.fetch_sub(layout.size() as isize, Ordering::Relaxed);
        unsafe { System.dealloc(ptr, layout) }
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        LIVE.fetch_add(layout.size() as isize, Ordering::Relaxed);
        unsafe { System.alloc_zeroed(layout) }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        LIVE.fetch_add(
            new_size as isize - layout.size() as isize,
            Ordering::Relaxed,
        );
        unsafe { System.realloc(ptr, layout, new_size) }
    }
}

#[global_allocator]
static ALLOCATOR: Counting = Counting;

const ORG: Uuid = Uuid::from_u128(0xA);
const README: &str = include_str!("../../../README.md");

fn session(rng: &mut StdRng, texts: &mut dyn FnMut(&mut StdRng) -> String) -> Vec<Value> {
    let id = Uuid::from_u128(rng.random());
    let at = "2026-12-09T10:00:00Z";
    let mut events = vec![json!({
        "kind": "session_upserted", "session_id": id, "project_id": null, "name": "a session",
        "executor": "CLAUDE_CODE", "created_at": at, "updated_at": at,
    })];
    for _ in 0..rng.random_range(1..8) {
        let turn = Uuid::from_u128(rng.random());
        let (prompt, summary) = (texts(rng), texts(rng));
        events.push(json!({
            "kind": "turn_upserted", "session_id": id, "turn_id": turn,
            "content_hash": turn.to_string(), "prompt": prompt, "summary": summary,
            "created_at": at, "updated_at": at,
        }));
    }
    for (seq, status) in [(1, "pending"), (2, "running"), (3, "idle"), (4, "done")] {
        events.push(json!({
            "kind": "status_changed", "session_id": id, "stream_epoch": id, "seq": seq,
            "status": status, "active_subagent": null, "at": at,
        }));
    }
    events
}

/// The heap used by a store holding `sessions` sessions with `texts`, and
/// what it estimates.
fn measure(sessions: usize, mut texts: impl FnMut(&mut StdRng) -> String) -> (f64, f64) {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap();
    let mut rng = StdRng::seed_from_u64(9);
    let records = Arc::new(InMemoryRecordStore::default());
    let ingest = Ingest::new(records.clone());
    let before = LIVE.load(Ordering::Relaxed);
    runtime.block_on(async {
        for _ in 0..sessions / 10 {
            let events = (0..10).flat_map(|_| session(&mut rng, &mut texts));
            let events = events.map(|e| Ok(serde_json::from_value(e).unwrap()));
            ingest.ingest(ORG, events.collect(), false).await.unwrap();
        }
    });
    let heap = LIVE.load(Ordering::Relaxed) - before;
    let estimate = runtime.block_on(records.memory_bytes()).unwrap().unwrap();
    (heap as f64, estimate as f64)
}

fn words(rng: &mut StdRng, count: usize) -> String {
    let word = |_| {
        let n = 60_000f64.powf(rng.random::<f64>()) as u32;
        if n.is_multiple_of(2) {
            format!("word{n}x")
        } else {
            format!("từ{n}")
        }
    };
    (0..count).map(word).collect::<Vec<_>>().join(" ")
}

/// Makes the text of one prompt or summary.
type Texts<'a> = Box<dyn FnMut(&mut StdRng) -> String + 'a>;

#[test]
fn the_estimate_is_close_to_the_heap() {
    let lines: Vec<&str> = README.lines().filter(|l| !l.trim().is_empty()).collect();
    let short = [
        "fix it",
        "run the tests",
        "ok",
        "why does this fail?",
        "done, all green",
    ];
    let cases: [(&str, usize, Texts); 3] = [
        ("generated", 200, Box::new(|rng| words(rng, 120))),
        (
            "short",
            5000,
            Box::new(move |rng| short[rng.random_range(0..short.len())].into()),
        ),
        (
            "natural",
            1000,
            Box::new(move |rng| {
                let start = rng.random_range(0..lines.len());
                let end = (start + rng.random_range(1..6)).min(lines.len());
                lines[start..end].join("\n")
            }),
        ),
    ];
    for (name, sessions, texts) in cases {
        let (heap, estimate) = measure(sessions, texts);
        let ratio = heap / estimate;
        println!("{name}: heap {heap} B, estimate {estimate} B, ratio {ratio:.2}");
        assert!((0.75..=1.25).contains(&ratio), "{name}: {ratio:.2}");
    }
}
