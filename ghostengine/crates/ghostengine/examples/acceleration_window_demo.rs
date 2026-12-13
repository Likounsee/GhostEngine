//! Native window that runs on the CPU, the GPU or the automatic choice.
//!
//! Run with one of:
//!   cargo run --release --features gpu-native-window --example acceleration_window_demo -- cpu
//!   cargo run --release --features gpu-native-window --example acceleration_window_demo -- gpu
//!   cargo run --release --features gpu-native-window --example acceleration_window_demo -- auto
//!
//! The same drawing callback is used in every mode. The window shows an
//! animated scene; close it to print which backend was actually used and why.

use ghostengine::prelude::{
    run_with_acceleration_control, Color, DisplayList, GpuAccelerationConfig, GpuAccelerationMode,
    HostEvent, HostRunControl, HostWindowConfig, Rect,
};
use std::{error::Error, time::Duration, time::Instant};

fn main() -> Result<(), Box<dyn Error>> {
    let mode = match std::env::args().nth(1).as_deref() {
        Some("gpu") => GpuAccelerationMode::Gpu,
        Some("auto") => GpuAccelerationMode::Auto,
        _ => GpuAccelerationMode::Cpu,
    };
    println!("requested mode: {mode:?}");

    let started = Instant::now();
    let window = HostWindowConfig::new(format!("GhostEngine - {mode:?}"), 960, 600);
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
            let t = started.elapsed().as_secs_f32();
            list.clear_color(Color::rgb(18, 22, 32));
            for index in 0..24u32 {
                let phase = t * 1.5 + index as f32 * 0.4;
                let x = 60 + index * 34;
                let height = 80 + ((phase.sin() * 0.5 + 0.5) * 360.0) as u32;
                list.fill_rect(
                    Rect::new(x, 520 - height, 26, height),
                    Color::rgba(48 + (index * 8) as u8, 132, 224, 220),
                );
            }
            HostRunControl::RedrawAfter(Duration::from_millis(16))
        },
    )?;

    println!("backend used: {:?}", report.backend);
    if let Some(adapter) = &report.adapter {
        println!("adapter: {} ({})", adapter.name, adapter.backend);
    }
    println!("reason: {}", report.reason);
    Ok(())
}
