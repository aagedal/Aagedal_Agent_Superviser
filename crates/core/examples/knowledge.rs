//! Smoke-test CLI for offline Kiwix ZIM knowledge libraries.
//!
//! Usage:
//!   cargo run -p superviser-core --example knowledge -- curated
//!   cargo run -p superviser-core --example knowledge -- search <query>
//!   cargo run -p superviser-core --example knowledge -- serve <path/to/file.zim> <query>

use std::path::PathBuf;
use std::time::Duration;

use superviser_core::knowledge::{
    CURATED_LIBRARIES, KiwixCatalogClient, KiwixServer, KiwixServerConfig, resolve_kiwix_serve,
};
use superviser_core::runtime;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        Some("curated") | None => {
            println!("kiwix-serve: {:?}", resolve_kiwix_serve());
            println!("\nCurated offline libraries:");
            for lib in CURATED_LIBRARIES {
                let rec = if lib.recommended { " [recommended]" } else { "" };
                println!(
                    "  - {:<34} ~{:>5} MB  {}{}",
                    lib.key(),
                    lib.approx_size_mb,
                    lib.title,
                    rec
                );
            }
        }
        Some("search") => {
            let query = args.get(1).map(String::as_str).unwrap_or("wikipedia");
            let client = KiwixCatalogClient::new();
            let hits = client.search(Some(query), Some("eng"), None, 10).await?;
            for entry in hits {
                println!(
                    "{:<34} {:>7.1} MB  {}  {}",
                    entry.key(),
                    entry.size_bytes as f64 / 1_000_000.0,
                    entry.release_tag(),
                    entry.title
                );
            }
        }
        Some("serve") => {
            let zim = PathBuf::from(args.get(1).expect("pass a .zim path"));
            let query = args.get(2).map(String::as_str).unwrap_or("main");
            let binary = resolve_kiwix_serve()
                .expect("kiwix-serve not found (set SUPERVISER_KIWIX_SERVE or run scripts/fetch-kiwix-tools.sh)")
                .path;
            let port = runtime::free_port()?;
            let mut server = KiwixServer::spawn(KiwixServerConfig {
                binary,
                zim_files: vec![zim],
                port,
                log_file: std::env::temp_dir().join("superviser-kiwix-example.log"),
                pid_file: None,
                threads: 2,
            })?;
            let books = server.wait_ready(Duration::from_secs(10)).await?;
            println!("Serving {} book(s) on {}:", books.len(), server.base_url());
            for b in &books {
                println!("  - {} ({:?})", b.title, b.local_book_id());
            }
            let client = server.client();
            let res = client.search(query, None, 5).await?;
            println!("\nSearch {:?}: {} total hit(s)", query, res.total_results);
            for hit in &res.hits {
                println!("  * [{}] {} ({}) — {}", hit.book_title, hit.title, hit.path, hit.snippet);
            }
            if let Some(first) = res.hits.first() {
                let article = client
                    .read_article(&first.book, &first.path, None, Some(1_200))
                    .await?;
                println!(
                    "\n--- First hit: {} (headings: {}, truncated: {}) ---\n{}",
                    article.title,
                    article.headings.len(),
                    article.truncated,
                    article.content
                );
            }
            server.stop().await;
        }
        Some(other) => {
            eprintln!("Unknown subcommand: {other}. Expected: curated | search <q> | serve <zim> <q>");
            std::process::exit(2);
        }
    }
    Ok(())
}
