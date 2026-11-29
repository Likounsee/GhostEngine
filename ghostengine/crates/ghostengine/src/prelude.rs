//! Convenient, stable imports for applications integrating GhostEngine.
//!
//! The crate root remains the complete public API. This module gathers the
//! common types used by applications so consumers can depend on one concise
//! import surface without learning operating-system-specific APIs.

pub use crate::{
    Color, Framebuffer, FramebufferError, HostCapabilities, HostError, HostEvent,
    HostPlatform, HostRunControl, HostWindowConfig, Point, Rect, SurfaceDescriptor,
    SurfaceError, Vector,
};

pub use crate::{HeadlessHost, HeadlessHostError};

#[cfg(feature = "native-window")]
pub use crate::{DesktopHost, NativeWindowError, NativeWindowSurface};
