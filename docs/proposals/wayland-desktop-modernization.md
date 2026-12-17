# Native Wayland, Security and Desktop Modernization

## Scope

This proposal outlines work for review. No implementation or benchmark results are included in this change.

## Proposed work

- **Wayland:** Build a native Smithay compositor with XWayland support, fractional scaling, VRR, explicit synchronization and direct scanout where supported. Retain the existing X11 session during migration.
- **Security:** Harden lockscreen unlock authorization and error handling. Enforce required sandbox features, improve seccomp and peer identity checks, review privileged helpers and handle IPC failures reliably.
- **Performance:** Improve rendering, animation timing, frame pacing, memory use, idle wakeups and power consumption. Measure gaming performance on physical hardware.
- **UI modernization:** Establish a coherent visual system with typography, spacing, icon sizes, colors and component states. Refresh Settings, Explorer, Start Menu and shell panels with clearer hierarchy and consistent controls. Improve keyboard navigation, screen reader support and mixed DPI scaling.
- **Visual cleanup:** Remove redundant badges, decorative gradients, excessive glow, unnecessary borders and competing accents where they obscure content. Simplify crowded layouts, use subtle transitions with reduced-motion support, and preserve NFUA's distinct identity. Review before and after screenshots in light and dark themes.
- **Taskbar:** Add adjustable transparency, optional blur, smooth transitions, configurable placement and automatic contrast.
- **System Apps Manager:** Support safe disabling, uninstalling, reinstalling and restoring individual NFUA apps. Account for shared multicall binaries, dependencies and essential services.
- **Reliability:** Improve crash recovery, frozen process recovery, configuration handling and rollback.
- **Distribution compatibility:** Target broad Linux distribution support through modular package manager, init and service management backends, with capability detection and clear fallbacks.
- **Maintainability:** Split oversized modules, isolate privileged operations and reduce unsafe code where practical.

## Verification

- Add lockscreen, sandbox, IPC and recovery regression tests.
- Test native Wayland and XWayland apps across GPU vendors and mixed DPI displays.
- Verify app removal and restoration without breaking essential services.
- Review taskbar contrast, transparency, accessibility and animation smoothness.
- Benchmark FPS, 1% lows, input latency, RAM and power on physical hardware.

Implementation can be split into smaller changes for review and testing.
