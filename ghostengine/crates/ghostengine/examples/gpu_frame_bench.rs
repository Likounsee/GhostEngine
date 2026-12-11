//! Repeatable GPU display-list frame benchmark.
//!
//! Renders UI-like scenes on an off-screen GPU target and prints measured
//! per-frame CPU preparation time, GPU execution time (timestamp queries, when
//! the device supports them), draw calls, batches and upload volume, next to a
//! CPU-framebuffer reference. Nothing is estimated: unsupported metrics are
//! reported as `n/a`.
//!
//! Run: `cargo run --release --example gpu_frame_bench -- [frames] [width] [height]`

use ghostengine::gpu::{GpuAntialiasingMode, GpuContext, GpuOffscreenTarget, GpuRequestOptions};
use ghostengine::{Color, DisplayList, DisplayListRenderer, Framebuffer, Point, Rect};
use std::time::Instant;

fn scene(width: u32, height: u32, rectangles: u32, with_outlines: bool) -> DisplayList {
    let mut list = DisplayList::new();
    list.clear_color(Color::rgb(16, 18, 26));
    let columns = 40_u32;
    let cell_w = (width / columns).max(2);
    let cell_h = 8_u32;
    for index in 0..rectangles {
        let x = (index % columns) * cell_w;
        let y = (index / columns) * cell_h % height.saturating_sub(cell_h).max(1);
        let shade = (index.wrapping_mul(37) % 200) as u8 + 40;
        list.fill_rect(
            Rect::new(x, y, cell_w.saturating_sub(1), cell_h - 1),
            Color::rgb(shade, 255 - shade, (shade / 2).saturating_add(60)),
        );
        if with_outlines && index % 8 == 0 {
            list.stroke_rect(
                Rect::new(x, y, cell_w, cell_h),
                Color::rgba(255, 255, 255, 140),
            );
        }
    }
    for index in 0..(rectangles / 64).max(1) {
        let base = (index * 29 % width.saturating_sub(40).max(1)) as i32;
        let _ = list.fill_triangle(
            Point::new(base, 4),
            Point::new(base + 36, 12),
            Point::new(base + 8, 36),
            Color::rgb(240, 180, 40),
        );
    }
    list
}

fn percentile(sorted: &[f64], fraction: f64) -> f64 {
    if sorted.is_empty() {
        return 0.0;
    }
    let index = ((sorted.len() - 1) as f64 * fraction).round() as usize;
    sorted[index]
}

fn main() {
    let args: Vec<u32> = std::env::args()
        .skip(1)
        .filter_map(|argument| argument.parse().ok())
        .collect();
    let frames = args.first().copied().unwrap_or(200).max(10);
    let width = args.get(1).copied().unwrap_or(1280);
    let height = args.get(2).copied().unwrap_or(720);

    let context = match pollster::block_on(GpuContext::request(GpuRequestOptions::default())) {
        Ok(context) => context,
        Err(error) => {
            eprintln!("no GPU adapter available ({error}); GPU rows skipped");
            return;
        }
    };
    let info = context.adapter_info();
    println!(
        "adapter: {} | backend: {} | type: {} | driver: {} {}",
        info.name, info.backend, info.device_type, info.driver, info.driver_info
    );
    println!(
        "resolution: {width}x{height} | frames: {frames} | gpu timing: {}",
        if context.supports_gpu_timing() {
            "timestamp queries"
        } else {
            "unsupported"
        }
    );
    println!(
        "{:<22} {:>9} {:>9} {:>9} {:>9} {:>7} {:>7} {:>10}",
        "scene",
        "cpu p50µs",
        "cpu p95µs",
        "gpu p50µs",
        "ref cpu µs",
        "draws",
        "batches",
        "vtx bytes"
    );

    for (name, rectangles, outlines) in [
        ("rects-1k", 1_000_u32, false),
        ("rects-10k", 10_000, false),
        ("rects+outlines-10k", 10_000, true),
    ] {
        let list = scene(width, height, rectangles, outlines);
        let mut target = GpuOffscreenTarget::new_with_antialiasing(
            &context,
            width,
            height,
            GpuAntialiasingMode::CpuCoverage,
        )
        .expect("create GPU target");
        let timing = target.set_gpu_timing_enabled(true);

        // Warm-up builds pipelines, buffers and caches before measuring.
        for _ in 0..5 {
            target.render_display_list(&list).expect("warm-up frame");
        }
        let _ = target.wait_gpu_execution_time_ns();

        let mut cpu_us = Vec::with_capacity(frames as usize);
        let mut gpu_us = Vec::new();
        for _ in 0..frames {
            let started = Instant::now();
            target.render_display_list(&list).expect("render frame");
            cpu_us.push(started.elapsed().as_secs_f64() * 1e6);
            if timing {
                if let Some(ns) = target.last_gpu_execution_time_ns() {
                    gpu_us.push(ns as f64 / 1e3);
                }
            }
        }
        let stats = target.last_display_list_stats();
        let _ = target.read_pixels().expect("final readback");

        // Same scene replayed from a prepared frame: no CPU translation.
        let frame = target.prepare_display_list(&list).expect("prepare frame");
        for _ in 0..5 {
            target
                .render_prepared_frame(&frame)
                .expect("prepared warm-up");
        }
        let _ = target.wait_gpu_execution_time_ns();
        let mut prepared_cpu_us = Vec::with_capacity(frames as usize);
        let mut prepared_gpu_us = Vec::new();
        for _ in 0..frames {
            let started = Instant::now();
            target
                .render_prepared_frame(&frame)
                .expect("render prepared frame");
            prepared_cpu_us.push(started.elapsed().as_secs_f64() * 1e6);
            if timing {
                if let Some(ns) = target.last_gpu_execution_time_ns() {
                    prepared_gpu_us.push(ns as f64 / 1e3);
                }
            }
        }
        prepared_cpu_us.sort_by(f64::total_cmp);
        prepared_gpu_us.sort_by(f64::total_cmp);

        let mut reference =
            Framebuffer::new(width, height, Color::rgb(16, 18, 26)).expect("reference framebuffer");
        let mut renderer = DisplayListRenderer::new();
        renderer.replay(&list, &mut reference);
        let mut ref_us = Vec::new();
        for _ in 0..(frames / 4).max(5) {
            let started = Instant::now();
            renderer.replay(&list, &mut reference);
            ref_us.push(started.elapsed().as_secs_f64() * 1e6);
        }

        cpu_us.sort_by(f64::total_cmp);
        gpu_us.sort_by(f64::total_cmp);
        ref_us.sort_by(f64::total_cmp);
        let gpu_p50 = if gpu_us.is_empty() {
            "n/a".to_owned()
        } else {
            format!("{:.0}", percentile(&gpu_us, 0.5))
        };
        println!(
            "{:<22} {:>9.0} {:>9.0} {:>9} {:>9.0} {:>7} {:>7} {:>10}",
            name,
            percentile(&cpu_us, 0.5),
            percentile(&cpu_us, 0.95),
            gpu_p50,
            percentile(&ref_us, 0.5),
            stats.draw_calls,
            stats.hard_edge_batches + stats.cpu_coverage_batches + stats.gpu_multisample_batches,
            stats.vertex_upload_bytes,
        );
        println!(
            "  prepared replay: cpu p50 {:.0} µs | cpu p95 {:.0} µs | gpu p50 {}",
            percentile(&prepared_cpu_us, 0.5),
            percentile(&prepared_cpu_us, 0.95),
            if prepared_gpu_us.is_empty() {
                "n/a".to_owned()
            } else {
                format!("{:.0} µs", percentile(&prepared_gpu_us, 0.5))
            },
        );
        println!(
            "  last-frame phases µs: translate {:.0} | resource-prepare {:.0} | encode+submit {:.0} | buffer reallocs {}",
            stats.cpu_translation_time_ns as f64 / 1e3,
            stats.cpu_resource_prepare_upload_time_ns as f64 / 1e3,
            stats.cpu_encode_submit_time_ns as f64 / 1e3,
            stats.buffer_reallocations,
        );
    }
}
