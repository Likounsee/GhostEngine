//! Prints the Auto-mode decision with per-scene CPU/GPU timings.
//!
//! Run: `cargo run --release --features gpu-native-window --example gpu_acceleration_probe`
//!
//! The second run demonstrates the application-owned cache: the decision is
//! stored in `ghostengine_probe_cache.txt` (current directory, this example
//! only; GhostEngine itself never writes files) and reused while the adapter,
//! driver and benchmark version are unchanged. Pass `--fresh` to ignore it.

use ghostengine::{GpuAccelerationCache, GpuRequestOptions};

fn main() {
    let options = GpuRequestOptions::default();
    let fresh = std::env::args().any(|argument| argument == "--fresh");
    let cache_path = "ghostengine_probe_cache.txt";
    let cache = if fresh {
        None
    } else {
        std::fs::read_to_string(cache_path)
            .ok()
            .and_then(|text| GpuAccelerationCache::parse(&text))
    };

    let started = std::time::Instant::now();
    let report = ghostengine::probe_gpu_acceleration_cached(options, cache.as_ref());
    let elapsed = started.elapsed();

    match &report.adapter {
        Some(adapter) => println!(
            "adapter: {} | backend: {} | type: {} | driver: {} {}",
            adapter.name, adapter.backend, adapter.device_type, adapter.driver, adapter.driver_info
        ),
        None => println!("adapter: none"),
    }
    println!(
        "selected: {:?} (from cache: {})",
        report.backend, report.from_cache
    );
    println!("reason: {}", report.reason);
    println!("decision time: {:.1} ms", elapsed.as_secs_f64() * 1000.0);
    if !report.scenes.is_empty() {
        println!(
            "{:<12} {:>12} {:>12} {:>8}",
            "scene", "cpu us", "gpu us", "gpu/cpu"
        );
        for scene in &report.scenes {
            println!(
                "{:<12} {:>10.1} {:>10.1} {:>8.2} | {:>10.1} {:>10.1} {:>10}",
                scene.name,
                scene.cpu_median_ns as f64 / 1000.0,
                scene.gpu_median_ns as f64 / 1000.0,
                scene.gpu_median_ns as f64 / scene.cpu_median_ns.max(1) as f64,
                scene.gpu_translation_median_ns as f64 / 1000.0,
                scene.gpu_submit_median_ns as f64 / 1000.0,
                scene.gpu_execution_median_ns.map_or_else(
                    || "n/a".to_owned(),
                    |ns| format!("{:.1}", ns as f64 / 1000.0)
                ),
            );
        }
    }
    if let Some(entry) = GpuAccelerationCache::from_report(&report) {
        match std::fs::write(cache_path, entry.serialize()) {
            Ok(()) => println!("cache written to {cache_path}"),
            Err(error) => println!("cache not written: {error}"),
        }
    }
}
