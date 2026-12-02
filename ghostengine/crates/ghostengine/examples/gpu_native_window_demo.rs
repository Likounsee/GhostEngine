//! Minimal native 2D GPU rendering example.
//!
//! Run with:
//! cargo run -p ghostengine --features gpu-native-window --example gpu_native_window_demo

use ghostengine::prelude::{
    Color, DesktopHost, DisplayList, GpuRequestOptions, HostEvent, HostRunControl, Rect,
};
use std::error::Error;

fn main() -> Result<(), Box<dyn Error>> {
    let mut display_list = DisplayList::new();
    display_list.clear_color(Color::rgb(18, 22, 32));
    display_list.fill_rect(
        Rect::new(80, 72, 480, 280),
        Color::rgb(48, 132, 224),
    );
    display_list.fill_rect(
        Rect::new(112, 104, 180, 96),
        Color::rgb(232, 176, 72),
    );

    DesktopHost::run_gpu_with_host_events_control(
        "GhostEngine — native GPU renderer",
        960,
        600,
        GpuRequestOptions::default(),
        move |target, events, _clipboard| {
            if events
                .iter()
                .any(|event| matches!(event, HostEvent::CloseRequested))
            {
                return Ok(HostRunControl::Exit);
            }

            target.render_display_list(&display_list)?;
            Ok(HostRunControl::Wait)
        },
    )?;

    Ok(())
}
