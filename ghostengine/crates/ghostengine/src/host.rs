//! Platform-neutral host API contract for GhostEngine applications.
//!
//! Applications target this module rather than depending on Winit, Softbuffer,
//! or an operating-system window handle. The maintained desktop adapter
//! translates native events and framebuffer presentation into this contract.
//! The CPU renderer remains independent of every host backend.
