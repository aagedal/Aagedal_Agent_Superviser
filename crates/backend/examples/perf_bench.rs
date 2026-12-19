//! Repeatable micro-benchmark suite for Agent Superviser backend & guard hot paths.
//!
//! Run with:
//! `cargo run --release -p superviser-backend --example perf_bench`

use std::hint::black_box;
use std::time::{Duration, Instant};

use entropy::{Chat, ChatStore};
use serde_json::json;
use superviser_backend::explain;
use superviser_guard::repetition::RepetitionDetector;
use superviser_guard::rewrite::SseRewriter;
use superviser_guard::{Config, Guard};

fn bench<F: FnMut()>(name: &str, iters: u32, mut f: F) {
    // Warmup
    f();
    let mut samples = Vec::with_capacity(iters as usize);
    for _ in 0..iters {
        let t0 = Instant::now();
        f();
        samples.push(t0.elapsed());
    }
    samples.sort();
    let total: Duration = samples.iter().sum();
    let mean = total / iters;
    let p50 = samples[samples.len() / 2];
    let p99 = samples[(samples.len() * 99) / 100];
    println!(
        "{name:<42} iters={iters:<4} mean={mean:>9.2?}  p50={p50:>9.2?}  p99={p99:>9.2?}"
    );
}

#[tokio::main(flavor = "current_thread")]
async fn main() {
    println!("Agent Superviser performance benchmark suite\n");

    // 1. Shell command explainer parsing (used in every tool-call card)
    let sample_cmd =
        "git diff --stat main..HEAD && cargo test --workspace --offline -- -Z unstable-options | rg -n \"FAILED|ok\" | head -n 50";
    bench("explain::parse_command (pipeline)", 500, || {
        black_box(explain::parse_command(sample_cmd));
    });

    // 2. Guard streaming repetition detector (100 KB streamed in 24-byte tokens)
    let stream_text: String = (0..1800)
        .map(|i| format!("Step {i}: analyzing module layout and verifying cache boundaries.\n"))
        .collect();
    let chunks: Vec<&str> = stream_text
        .as_bytes()
        .chunks(24)
        .map(|b| std::str::from_utf8(b).unwrap_or(" "))
        .collect();
    bench("guard::RepetitionDetector (~115 KB)", 40, || {
        let mut det = RepetitionDetector::new();
        for c in &chunks {
            black_box(det.feed(c));
        }
    });

    // 3. Guard SSE streaming rewriter (500 OpenAI delta frames through TextHealer + RepetitionDetector)
    let request = json!({
        "model": "qwen4-35b-a3b",
        "messages": [{"role": "user", "content": "Summarize the workspace architecture."}],
        "tools": [{"type": "function", "function": {"name": "read", "parameters": {"type": "object", "properties": {"path": {"type": "string"}}}}}]
    });
    let sse_frames: Vec<Vec<u8>> = (0..500)
        .map(|i| {
            format!(
                "data: {{\"id\":\"chatcmpl-1\",\"choices\":[{{\"index\":0,\"delta\":{{\"content\":\"token_{i} with clean prose text \"}},\"finish_reason\":null}}]}}\n\n"
            )
            .into_bytes()
        })
        .collect();
    let sse_done = b"data: {\"id\":\"chatcmpl-1\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n";
    let mut sse_samples = Vec::with_capacity(20);
    let guard_cfg = std::sync::Arc::new(Config::default());
    for _ in 0..20 {
        let guard = Guard::new(request.clone(), guard_cfg.clone());
        let mut rewriter = SseRewriter::new(guard);
        let t0 = Instant::now();
        for frame in &sse_frames {
            black_box(rewriter.feed(frame).await);
        }
        black_box(rewriter.feed(sse_done).await);
        black_box(rewriter.finish().await);
        sse_samples.push(t0.elapsed());
    }
    sse_samples.sort();
    let sse_mean = sse_samples.iter().sum::<Duration>() / sse_samples.len() as u32;
    println!(
        "{:<42} iters={:<4} mean={:>9.2?}  p50={:>9.2?}  p99={:>9.2?}",
        "guard::SseRewriter (500 SSE deltas)",
        sse_samples.len(),
        sse_mean,
        sse_samples[sse_samples.len() / 2],
        sse_samples[(sse_samples.len() * 99) / 100],
    );

    // 4. Persisted Chat::list_in (200 threads) and ChatStore::load (150-turn thread)
    let tmp = std::env::temp_dir().join(format!("superviser-perf-bench-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    let store = ChatStore::in_data_dir(&tmp);
    for i in 0..200 {
        let mut chat = Chat::new("benchproj");
        chat.title = format!("Thread #{i}: refactor renderer");
        chat.messages.push(json!({"role": "user", "content": format!("Work on item {i}")}));
        chat.messages.push(json!({"role": "assistant", "content": "Completed the requested change."}));
        store.save(&mut chat).expect("save synthetic chat");
    }
    let mut long_chat = Chat::new("benchproj");
    long_chat.title = "Long 150-turn thread".into();
    for turn in 0..150 {
        long_chat.messages.push(json!({
            "role": "user",
            "content": format!("Turn {turn}: inspect `crates/backend/src/agent.rs` and optimize streaming.")
        }));
        long_chat.messages.push(json!({
            "role": "assistant",
            "content": format!("Checked turn {turn} — verified caching invariants and updated tests.\n```rust\nlet x = {turn};\n```")
        }));
    }
    store.save(&mut long_chat).expect("save long chat");
    let long_id = long_chat.id.clone();

    bench("entropy::Chat::list_in (201 chats)", 25, || {
        black_box(Chat::list_in(&tmp, "benchproj"));
    });
    bench("entropy::ChatStore::load (150 turns)", 50, || {
        black_box(store.load("benchproj", &long_id).expect("load long chat"));
    });

    // 5. Workspace file indexing & fuzzy matching
    let ws = tmp.join("workspace");
    for dir_i in 0..25 {
        let dir = ws.join(format!("crates/mod_{dir_i}/src"));
        std::fs::create_dir_all(&dir).unwrap();
        for file_i in 0..20 {
            std::fs::write(dir.join(format!("file_{file_i}.rs")), "pub fn f() {}\n").unwrap();
        }
    }
    let indexed = entropy::files::index_workspace_files(&ws);
    bench("entropy::files::index_workspace (500f)", 25, || {
        black_box(entropy::files::index_workspace_files(&ws));
    });
    bench("entropy::files::match_files (500f)", 500, || {
        black_box(entropy::files::match_files(&indexed, "mod_14/f12", 7));
    });

    let _ = std::fs::remove_dir_all(&tmp);
}
