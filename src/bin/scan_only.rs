//! Minimal CLI that runs the disk-cleaner scanner and exits.
//! Used for benchmarking scan speed against tools like `dust`.

use disk_cleaner::scanner::{self, ScanProgress};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Instant;

#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;

fn main() {
    let path = std::env::args()
        .nth(1)
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            eprintln!("Usage: scan_only <PATH>");
            std::process::exit(1);
        });

    if !path.is_dir() {
        eprintln!("Error: not a directory: {}", path.display());
        std::process::exit(1);
    }

    let progress = Arc::new(ScanProgress::default());

    let scan_start = Instant::now();
    let tree = scanner::scan_directory(&path, progress.clone());
    let scan_ms = scan_start.elapsed().as_secs_f64() * 1000.0;

    let files = progress.file_count.load(Ordering::Relaxed);
    let size = progress.total_size.load(Ordering::Relaxed);
    let fallbacks = progress.fallback_count.load(Ordering::Relaxed);
    let access_denied = progress
        .access_denied_fallback_count
        .load(Ordering::Relaxed);
    let bulk_scan = progress.bulk_scan_fallback_count.load(Ordering::Relaxed);
    if let Some(fallback_summary) =
        scanner::format_fallback_summary(fallbacks, access_denied, bulk_scan)
    {
        println!(
            "{} files, {} bytes ({}) [{}]",
            files,
            size,
            bytesize::ByteSize::b(size),
            fallback_summary,
        );
    } else {
        println!(
            "{} files, {} bytes ({})",
            files,
            size,
            bytesize::ByteSize::b(size)
        );
    }

    let tree = std::hint::black_box(tree);
    let drop_start = Instant::now();
    drop(tree);
    let drop_ms = drop_start.elapsed().as_secs_f64() * 1000.0;

    let scanner = if progress.mft_used.load(Ordering::Relaxed) {
        "mft"
    } else {
        "walker"
    };
    // Parsed by benches/ab_pairs.ps1.
    println!(
        "BENCH scan_ms={scan_ms:.3} drop_ms={drop_ms:.3} files={files} bytes={size} scanner={scanner}"
    );
}
