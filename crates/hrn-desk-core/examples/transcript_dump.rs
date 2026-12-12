//! Prints a structural summary of a session log: `cargo run --example transcript_dump -- <path>`.

use hrn_desk_core::Item;
use hrn_desk_core::transcript::TranscriptTail;

fn main() {
    let path = std::env::args().nth(1).expect("path to a session JSONL");
    let started = std::time::Instant::now();
    let mut tail = TranscriptTail::new(path);
    tail.poll().expect("readable log");
    let turns = tail.builder().snapshot(false);
    let (mut thinking, mut messages, mut tools, mut diffs, mut errors, mut other) =
        (0, 0, 0, 0, 0, 0);
    for turn in &turns {
        for step in &turn.steps {
            for item in &step.items {
                match item {
                    Item::Thinking { .. } => thinking += 1,
                    Item::Message { .. } => messages += 1,
                    Item::Tool(t) => {
                        tools += 1;
                        errors += usize::from(t.is_error);
                    }
                    Item::Diff { .. } => diffs += 1,
                    _ => other += 1,
                }
            }
        }
    }
    println!(
        "format {:?} turns {} thinking {thinking} messages {messages} tools {tools} (errors {errors}) diffs {diffs} other {other} in {:?}",
        tail.builder().format(),
        turns.len(),
        started.elapsed()
    );
}
