# GhostEngine desktop platform backends

## The public contract

Applications target one API:

```rust
use ghostengine::prelude::{DesktopHost, HostEvent, HostRunControl};
```

The prelude intentionally does not expose Winit types or the lower-level
`NativeInputAdapter`. `DesktopHost` already translates native keyboard,
pointer, text/IME and lifecycle input into `HostEvent` values. Applications
that deliberately provide their own Winit window may opt into
`ghostengine::NativeInputAdapter` from the crate root; this advanced path is
not needed for normal integrations.

The `native-window` Cargo feature enables the desktop adapter. The `DesktopHost`
name is the application-facing facade; it deliberately hides native window
handles, event types and presentation objects. Applications render through
GhostEngine's framebuffer, display-list, text, texture and UI APIs.

## What happens behind the facade

```text
Application
    |
GhostEngine public API / prelude
    |
CPU 2D renderer + common host types
    |
DesktopHost facade
    |
Winit (window lifecycle, events, DPI, text input)
    |
Softbuffer (CPU framebuffer presentation)
    |
Target-specific native implementation selected by Winit
    +-- Windows desktop APIs
    +-- Linux X11 or Wayland
    +-- macOS desktop APIs
```

GhostEngine owns the common API and rendering behavior. Winit and Softbuffer
own the operating-system bridge. Their platform-specific implementations are
selected for the Rust compilation target. The GhostEngine renderer never calls
Win32, X11, Wayland or AppKit directly.

This is the intended interpretation of a main GhostEngine API delegating to
Windows, Linux or macOS: **one GhostEngine-facing API, with native OS
implementations behind the adapter**. We do not need three separate public
rendering APIs, nor thin GhostEngine modules that merely rename calls into
Winit. Such wrappers would add maintenance without adding platform capability.
If GhostEngine ever replaces Winit with its own native integration, the
platform-specific code must remain behind the same facade and common host
contract.

## Linux distribution compatibility

Debian, Ubuntu, Fedora, Arch and their derivatives use the same
`x86_64-unknown-linux-gnu` or other matching Linux target build. A distribution
is not a rendering backend. Runtime compatibility depends on the target ABI,
available shared libraries and the active desktop protocol.

The current Winit configuration enables both X11 and Wayland support, with
Wayland dynamic loading enabled. Therefore:

- A Linux package is not compiled separately for Debian, Fedora, Ubuntu or
  Arch merely because those distributions have different package managers.
- The desktop session must provide a supported X11 or Wayland environment.
- Required system runtime libraries must be installed. Dynamic loading reduces
  some hard link-time requirements; it does not make every Linux installation
  dependency-free.
- CI compilation on Ubuntu does not prove that every compositor, display
  server, minimal installation or distribution release works.
- Physical validation should explicitly test at least one X11 session and one
  Wayland session, then record the distro, session, library versions and commit.

Do not advertise unconditional compatibility with every historical Linux
release. The support statement is distribution-agnostic for maintained Linux
systems that satisfy the target ABI and Winit/Softbuffer runtime requirements.

## Lifecycle distinction

`HeadlessHost` and the synchronous `HostBackend` contract support deterministic
polling. `DesktopHost` uses Winit's callback-driven event loop. This is
intentional: applications must not be given a fake synchronous polling API
around an event loop owned by Winit.

Use `HostRunControl::Wait` for static/event-driven interfaces,
`RedrawAfter` for paced animation, `Redraw` for continuous rendering and
`Exit` to close. Both paths use GhostEngine's normalized host event types and
the same platform-independent renderer.

## V1 verification boundary

Automated cross-platform builds prove that the selected target implementations
compile and that the packaged public API can be consumed. They do not prove
interactive behavior on physical hardware. V1 sign-off therefore records
separately:

- Windows native desktop validation;
- Linux X11 validation;
- Linux Wayland validation;
- macOS hosted CI compile/test coverage; physical macOS runtime validation is unverified because no Mac is available and is not a maintainer-side V1 blocker;
- exact-commit CI, package and external-consumer results.

See [PLATFORM_VALIDATION.md](PLATFORM_VALIDATION.md),
[APPLICATION_QUICKSTART.md](APPLICATION_QUICKSTART.md) and
[V1_ACCEPTANCE.md](V1_ACCEPTANCE.md).
