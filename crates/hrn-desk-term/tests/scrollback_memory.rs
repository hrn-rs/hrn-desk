//! A terminal's heap stops growing once its scrollback is full, so the desk's cap on kept
//! terminals bounds their memory.
#![allow(unsafe_code)]

use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicUsize, Ordering};

use hrn_desk_term::model::{SCROLLBACK_LINES, TermModel};

struct Counting;

static LIVE: AtomicUsize = AtomicUsize::new(0);

// SAFETY: forwards every call to the system allocator unchanged and only counts bytes.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        LIVE.fetch_add(layout.size(), Ordering::Relaxed);
        // SAFETY: same layout contract as the caller's.
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        LIVE.fetch_sub(layout.size(), Ordering::Relaxed);
        // SAFETY: `ptr` came from `alloc` above with this layout.
        unsafe { System.dealloc(ptr, layout) }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        LIVE.fetch_add(new_size, Ordering::Relaxed);
        LIVE.fetch_sub(layout.size(), Ordering::Relaxed);
        // SAFETY: `ptr` came from this allocator with `layout`.
        unsafe { System.realloc(ptr, layout, new_size) }
    }
}

#[global_allocator]
static ALLOC: Counting = Counting;

fn feed_lines(model: &mut TermModel, from: usize, n: usize) {
    let mut chunk = Vec::with_capacity(64 * 1024);
    for i in from..from + n {
        chunk.extend_from_slice(
            format!(
                "\x1b[3{}m{i:>8}\x1b[0m compiling crate-{} (synthetic output line)\r\n",
                i % 7,
                i % 97
            )
            .as_bytes(),
        );
        if chunk.len() > 60 * 1024 {
            model.feed(&chunk);
            chunk.clear();
        }
    }
    model.feed(&chunk);
}

#[test]
fn a_full_scrollback_stops_growing() {
    let before = LIVE.load(Ordering::Relaxed);
    let mut model = TermModel::new(160, 48);
    feed_lines(&mut model, 0, SCROLLBACK_LINES + 1_000);
    let full = LIVE.load(Ordering::Relaxed).saturating_sub(before);
    feed_lines(&mut model, SCROLLBACK_LINES + 1_000, 2 * SCROLLBACK_LINES);
    let later = LIVE.load(Ordering::Relaxed).saturating_sub(before);

    let per_cell = full as f64 / ((SCROLLBACK_LINES + 48) * 160) as f64;
    assert!(
        per_cell < 40.0,
        "{full} bytes for a full grid, {per_cell:.1} per cell"
    );
    assert!(
        later <= full + full / 20,
        "grew from {full} to {later} bytes after the scrollback was full"
    );
    drop(model);
}
