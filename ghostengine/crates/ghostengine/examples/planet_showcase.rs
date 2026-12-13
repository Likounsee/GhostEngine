//! Ringed planet with thousands of orbiting particles and a live FPS counter,
//! rendered through `DisplayList` so it runs on the CPU, the GPU or the
//! automatic choice with exactly the same drawing code.
//!
//! Run from the workspace root (`ghostengine/`):
//!   cargo run --release --features gpu-native-window --example planet_showcase -- cpu
//!   cargo run --release --features gpu-native-window --example planet_showcase -- gpu
//!   cargo run --release --features gpu-native-window --example planet_showcase -- auto
//!
//! Options: `--particles N` (default 20000), `--size WIDTHxHEIGHT` (default 1280x720).
//! The counter in the top-left corner shows the frame rate, the frame time
//! and the backend in use. It is drawn with rectangles (no font needed).
//! On the GPU path the window may be limited to the display refresh rate by
//! presentation vsync, so compare frame time (MS) as well as FPS.

use ghostengine::prelude::{
    run_with_acceleration_control, Color, DisplayList, GpuAccelerationBackend,
    GpuAccelerationConfig, GpuAccelerationMode, GpuRequestOptions, HostEvent, HostRunControl,
    HostWindowConfig, Point, Rect, StrokeStyle, Vector,
};
use ghostengine::{Gradient, GradientStop};
use std::{
    error::Error,
    f32::consts::TAU,
    time::{Duration, Instant},
};

const PARTICLE_COLORS: [Color; 5] = [
    Color::rgb(120, 170, 255),
    Color::rgb(235, 240, 255),
    Color::rgb(255, 205, 120),
    Color::rgb(190, 140, 255),
    Color::rgb(110, 230, 210),
];

struct Particle {
    base_angle: f32,
    speed: f32,
    radius: f32,
    bucket: usize,
    size: u32,
}

fn hash(mut value: u32) -> u32 {
    value ^= value >> 16;
    value = value.wrapping_mul(0x7feb_352d);
    value ^= value >> 15;
    value = value.wrapping_mul(0x846c_a68b);
    value ^ (value >> 16)
}

fn unit(seed: u32) -> f32 {
    (hash(seed) & 0xFFFF) as f32 / 65_535.0
}

/// 5x7 bitmap glyphs for the few characters the counter needs.
fn glyph(character: char) -> [u8; 7] {
    match character {
        '0' => [0x0E, 0x11, 0x13, 0x15, 0x19, 0x11, 0x0E],
        '1' => [0x04, 0x0C, 0x04, 0x04, 0x04, 0x04, 0x0E],
        '2' => [0x0E, 0x11, 0x01, 0x02, 0x04, 0x08, 0x1F],
        '3' => [0x1F, 0x02, 0x04, 0x02, 0x01, 0x11, 0x0E],
        '4' => [0x02, 0x06, 0x0A, 0x12, 0x1F, 0x02, 0x02],
        '5' => [0x1F, 0x10, 0x1E, 0x01, 0x01, 0x11, 0x0E],
        '6' => [0x06, 0x08, 0x10, 0x1E, 0x11, 0x11, 0x0E],
        '7' => [0x1F, 0x01, 0x02, 0x04, 0x08, 0x08, 0x08],
        '8' => [0x0E, 0x11, 0x11, 0x0E, 0x11, 0x11, 0x0E],
        '9' => [0x0E, 0x11, 0x11, 0x0F, 0x01, 0x02, 0x0C],
        'A' => [0x0E, 0x11, 0x11, 0x1F, 0x11, 0x11, 0x11],
        'C' => [0x0E, 0x11, 0x10, 0x10, 0x10, 0x11, 0x0E],
        'D' => [0x1E, 0x11, 0x11, 0x11, 0x11, 0x11, 0x1E],
        'E' => [0x1F, 0x10, 0x10, 0x1E, 0x10, 0x10, 0x1F],
        'F' => [0x1F, 0x10, 0x10, 0x1E, 0x10, 0x10, 0x10],
        'G' => [0x0E, 0x11, 0x10, 0x17, 0x11, 0x11, 0x0F],
        'M' => [0x11, 0x1B, 0x15, 0x15, 0x11, 0x11, 0x11],
        'O' => [0x0E, 0x11, 0x11, 0x11, 0x11, 0x11, 0x0E],
        'P' => [0x1E, 0x11, 0x11, 0x1E, 0x10, 0x10, 0x10],
        'S' => [0x0F, 0x10, 0x10, 0x0E, 0x01, 0x01, 0x1E],
        'T' => [0x1F, 0x04, 0x04, 0x04, 0x04, 0x04, 0x04],
        'U' => [0x11, 0x11, 0x11, 0x11, 0x11, 0x11, 0x0E],
        '.' => [0x00, 0x00, 0x00, 0x00, 0x00, 0x0C, 0x0C],
        '>' => [0x10, 0x08, 0x04, 0x02, 0x04, 0x08, 0x10],
        _ => [0; 7],
    }
}

/// Draws `text` with the bitmap font as one rectangle batch.
fn draw_bitmap_text(
    list: &mut DisplayList,
    scratch: &mut Vec<Rect>,
    x: u32,
    y: u32,
    scale: u32,
    text: &str,
    color: Color,
) {
    scratch.clear();
    let mut cursor = x;
    for character in text.chars() {
        let rows = glyph(character.to_ascii_uppercase());
        for (row, bits) in rows.iter().enumerate() {
            for column in 0..5u32 {
                if bits & (0x10 >> column) != 0 {
                    scratch.push(Rect::new(
                        cursor + column * scale,
                        y + row as u32 * scale,
                        scale,
                        scale,
                    ));
                }
            }
        }
        cursor += 6 * scale;
    }
    list.fill_rects(scratch, color);
}

fn main() -> Result<(), Box<dyn Error>> {
    let mut requested = GpuAccelerationMode::Cpu;
    let mut particle_count = 20_000usize;
    let (mut width, mut height) = (1280u32, 720u32);
    let mut args = std::env::args().skip(1);
    while let Some(argument) = args.next() {
        match argument.as_str() {
            "cpu" => requested = GpuAccelerationMode::Cpu,
            "gpu" => requested = GpuAccelerationMode::Gpu,
            "auto" => requested = GpuAccelerationMode::Auto,
            "--particles" => {
                particle_count = args
                    .next()
                    .and_then(|v| v.parse().ok())
                    .unwrap_or(particle_count);
            }
            "--size" => {
                if let Some((w, h)) = args.next().as_deref().and_then(|v| v.split_once('x')) {
                    width = w.parse().unwrap_or(width);
                    height = h.parse().unwrap_or(height);
                }
            }
            _ => {}
        }
    }
    if width < 640 || height < 400 {
        return Err("window must be at least 640x400".into());
    }

    // Resolve Auto before opening the window so the counter can say what is
    // really running, and print why.
    let mut decision_reason: Option<String> = None;
    let (mode, label) = match requested {
        GpuAccelerationMode::Cpu => (GpuAccelerationMode::Cpu, "CPU".to_owned()),
        GpuAccelerationMode::Gpu => (GpuAccelerationMode::Gpu, "GPU".to_owned()),
        GpuAccelerationMode::Auto => {
            let report = ghostengine::probe_gpu_acceleration(GpuRequestOptions::default());
            println!("auto: {:?} ({})", report.backend, report.reason);
            decision_reason = Some(report.reason.clone());
            if let Some(adapter) = &report.adapter {
                println!("adapter: {} ({})", adapter.name, adapter.backend);
            }
            match report.backend {
                GpuAccelerationBackend::Gpu => (GpuAccelerationMode::Gpu, "AUTO>GPU".to_owned()),
                GpuAccelerationBackend::Cpu => (GpuAccelerationMode::Cpu, "AUTO>CPU".to_owned()),
            }
        }
    };
    println!("{label} | {width}x{height} | {particle_count} particles");

    let scale = (width.min(height) as f32 / 720.0).clamp(0.6, 3.0);
    let (cx, cy) = (width as f32 * 0.5, height as f32 * 0.5);
    let planet_radius = 92.0 * scale;

    let particles: Vec<Particle> = (0..particle_count as u32)
        .map(|index| Particle {
            base_angle: unit(index * 7 + 1) * TAU,
            speed: (0.12 + unit(index * 7 + 2) * 0.55) * if index % 11 == 0 { -1.0 } else { 1.0 },
            radius: planet_radius * (1.35 + unit(index * 7 + 3).powf(1.6) * 2.4),
            bucket: (hash(index * 7 + 4) % 5) as usize,
            size: if hash(index * 7 + 5).is_multiple_of(9) {
                3
            } else {
                2
            },
        })
        .collect();
    let stars: Vec<Rect> = (0..420u32)
        .map(|index| {
            Rect::new(
                (unit(index * 3 + 900) * width as f32) as u32 % width,
                (unit(index * 3 + 901) * height as f32) as u32 % height,
                1 + hash(index) % 2,
                1 + hash(index) % 2,
            )
        })
        .collect();
    let glow = Gradient::new(vec![
        GradientStop {
            position: 0.0,
            color: Color::rgba(70, 100, 230, 110),
        },
        GradientStop {
            position: 1.0,
            color: Color::rgba(70, 100, 230, 0),
        },
    ])
    .map_err(|error| format!("invalid glow gradient: {error:?}"))?;

    let mut buckets: [Vec<Rect>; 5] = Default::default();
    let mut hud_scratch: Vec<Rect> = Vec::new();
    let mut frame_ms = [16.0_f64; 90];
    let mut frame_cursor = 0usize;
    let mut last_frame = Instant::now();
    let started = Instant::now();
    let center = Point::new(cx as i32, cy as i32);
    let ring_style = |width: f32| StrokeStyle::new(width * scale);

    let window = HostWindowConfig::new(format!("GhostEngine planet - {label}"), width, height)
        .with_resizable(false);
    let report = run_with_acceleration_control(
        window,
        GpuAccelerationConfig::new(mode),
        move |list: &mut DisplayList, events, _clipboard| {
            if events
                .iter()
                .any(|event| matches!(event, HostEvent::CloseRequested))
            {
                return HostRunControl::Exit;
            }
            let now = Instant::now();
            frame_ms[frame_cursor] = now.duration_since(last_frame).as_secs_f64() * 1000.0;
            frame_cursor = (frame_cursor + 1) % frame_ms.len();
            last_frame = now;
            let average_ms = frame_ms.iter().sum::<f64>() / frame_ms.len() as f64;
            let fps = if average_ms > 0.0 {
                1000.0 / average_ms
            } else {
                0.0
            };
            let t = started.elapsed().as_secs_f32();

            list.clear_color(Color::rgb(5, 8, 20));
            list.fill_rects(&stars, Color::rgb(170, 185, 220));
            list.fill_radial_gradient(
                Rect::new(0, 0, width, height),
                Vector::new(cx, cy),
                planet_radius * 4.2,
                glow.clone(),
            );

            // Ring: back half first, planet, then the front half (lower half
            // of the screen) so the ring passes in front of the planet.
            let ring_rx = (planet_radius * 1.95) as u32;
            let ring_ry = (planet_radius * 0.5) as u32;
            let draw_rings = |list: &mut DisplayList| {
                let _ = list.stroke_ellipse_aa(
                    center,
                    ring_rx,
                    ring_ry,
                    ring_style(10.0),
                    Color::rgba(215, 190, 140, 170),
                );
                let _ = list.stroke_ellipse_aa(
                    center,
                    (ring_rx as f32 * 0.84) as u32,
                    (ring_ry as f32 * 0.84) as u32,
                    ring_style(6.0),
                    Color::rgba(170, 140, 100, 140),
                );
            };
            draw_rings(list);

            let radius = planet_radius as u32;
            let _ = list.fill_circle_aa(center, radius, Color::rgb(42, 104, 186));
            let _ = list.fill_circle_aa(
                Point::new(
                    cx as i32 - (radius / 5) as i32,
                    cy as i32 - (radius / 5) as i32,
                ),
                radius * 7 / 10,
                Color::rgba(110, 170, 235, 110),
            );
            let _ = list.fill_circle_aa(
                Point::new(
                    cx as i32 - (radius / 3) as i32,
                    cy as i32 - (radius / 3) as i32,
                ),
                radius * 3 / 10,
                Color::rgba(200, 228, 255, 70),
            );
            let _ = list.stroke_circle_aa(
                center,
                radius + 2,
                ring_style(4.0),
                Color::rgba(120, 190, 255, 90),
            );

            list.push_clip(Rect::new(0, cy as u32, width, height - cy as u32));
            draw_rings(list);
            list.pop_clip();

            // Particles: tilted elliptical orbits, hidden when behind the planet.
            for bucket in &mut buckets {
                bucket.clear();
            }
            let mut bright: Vec<Rect> = Vec::new();
            for particle in &particles {
                let angle = particle.base_angle + particle.speed * t;
                let (sin, cos) = angle.sin_cos();
                let x = cx + cos * particle.radius;
                let y = cy + sin * particle.radius * 0.36;
                if sin < 0.0 {
                    let (dx, dy) = (x - cx, y - cy);
                    if dx * dx + dy * dy < planet_radius * planet_radius {
                        continue;
                    }
                }
                let rect = Rect::new(x as u32, y as u32, particle.size, particle.size);
                if particle.size > 2 {
                    bright.push(rect);
                } else {
                    buckets[particle.bucket].push(rect);
                }
            }
            for (bucket, color) in buckets.iter().zip(PARTICLE_COLORS) {
                list.fill_rects(bucket, Color::rgba(color.r, color.g, color.b, 200));
            }
            list.fill_rects(&bright, Color::rgb(255, 255, 255));

            // Moons with short trails.
            for moon in 0..5u32 {
                let speed = 0.35 + moon as f32 * 0.11;
                let orbit = planet_radius * (1.7 + moon as f32 * 0.42);
                for trail in 0..8u32 {
                    let angle = t * speed + moon as f32 * 1.3 - trail as f32 * 0.05;
                    let x = cx + angle.cos() * orbit;
                    let y = cy + angle.sin() * orbit * 0.36;
                    let alpha = 200u32.saturating_sub(trail * 24) as u8;
                    let size = (7 - trail.min(6)) as f32 * scale * 0.6;
                    let _ = list.fill_circle_aa(
                        Point::new(x as i32, y as i32),
                        size.max(1.0) as u32,
                        Color::rgba(255, 230, 170, alpha),
                    );
                }
            }

            // HUD: panel, FPS, frame time and backend.
            let _ = list.fill_rounded_rect_aa(
                Rect::new(10, 10, 290, 92),
                8,
                Color::rgba(4, 10, 28, 215),
            );
            draw_bitmap_text(
                list,
                &mut hud_scratch,
                22,
                20,
                3,
                &format!("FPS {fps:.0}"),
                Color::rgb(120, 255, 170),
            );
            draw_bitmap_text(
                list,
                &mut hud_scratch,
                22,
                48,
                3,
                &format!("MS {average_ms:.1}"),
                Color::rgb(235, 240, 255),
            );
            draw_bitmap_text(
                list,
                &mut hud_scratch,
                22,
                76,
                2,
                &label,
                Color::rgb(255, 205, 120),
            );

            HostRunControl::RedrawAfter(Duration::from_millis(1))
        },
    )?;

    println!("backend used: {:?}", report.backend);
    if let Some(adapter) = &report.adapter {
        println!("adapter: {} ({})", adapter.name, adapter.backend);
    }
    println!(
        "reason: {}",
        decision_reason.as_deref().unwrap_or(&report.reason)
    );
    Ok(())
}
