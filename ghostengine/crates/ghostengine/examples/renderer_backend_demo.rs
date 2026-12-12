//! Renders one scene with the CPU and the GPU backend and compares the pixels.
//!
//! Run: `cargo run --release --example renderer_backend_demo`
//! Pass `cpu`, `gpu` or `auto` to choose the primary backend (default: gpu).

use ghostengine::prelude::*;
use std::time::Instant;

fn scene() -> DisplayList {
    let mut list = DisplayList::new();
    list.clear_color(Color::rgb(18, 22, 30));
    list.fill_rects(
        &[Rect::new(40, 40, 300, 180), Rect::new(200, 120, 300, 180)],
        Color::rgba(220, 70, 60, 140),
    );
    list.fill_rect(Rect::new(60, 260, 400, 60), Color::rgb(60, 180, 110));
    list
}

fn main() {
    let choice = match std::env::args().nth(1).as_deref() {
        Some("cpu") => RenderBackend::Cpu,
        Some("auto") => RenderBackend::Auto,
        _ => RenderBackend::Gpu,
    };
    let list = scene();

    // CPU reference.
    let mut cpu =
        Renderer::new(640, 360, RendererConfig::new(RenderBackend::Cpu)).expect("CPU renderer");
    let started = Instant::now();
    cpu.render(&list).expect("CPU render");
    println!("cpu render: {:?}", started.elapsed());

    // Chosen backend; with `Gpu` and no adapter this reports why instead of
    // silently falling back, unless fallback is enabled.
    let config = RendererConfig::new(choice).with_cpu_fallback(true);
    let mut other = match Renderer::new(640, 360, config) {
        Ok(renderer) => renderer,
        Err(error) => {
            println!("renderer unavailable: {error}");
            return;
        }
    };
    println!(
        "active backend: {:?} ({})",
        other.active_backend(),
        other.reason()
    );
    let started = Instant::now();
    other.render(&list).expect("render");
    println!("render+submit: {:?}", started.elapsed());

    let comparison = compare_framebuffers(
        cpu.framebuffer().expect("cpu image"),
        other.framebuffer().expect("readback"),
        8,
    )
    .expect("same size");
    println!("{comparison:?}");
}
