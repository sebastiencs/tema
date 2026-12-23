# `tema-shell` Design Document

A native Rust, GPU-accelerated desktop shell suite for `tema` providing full functional parity with Quickshell — bar, wallpaper, live workspace thumbnail previews, Bento system monitor, media pill, system tray (`StatusNotifierItem` + `DBusMenu`), notifications daemon, Control Center (Wi-Fi, Bluetooth, PipeWire audio, brightness, night light), Polkit authentication agent, session lock screen, and `greetd` graphical greeter — with minimal idle RAM/CPU and zero Qt6/C++ runtime dependencies.

---

## 1. Goals and Non-Goals

### Goals
- **Native Rust, GPU-first rendering:** All UI primitives (rounded pills, borders, shadows, gradients, text, charts, animations) rendered on GPU via EGL/GLES3 at full output refresh rate (60–240 Hz) driven by Wayland frame callbacks, working identically on AMD desktop and Apple Silicon (`macbook-m4-aurora`) regardless of `tema`'s compositor renderer (`amdgpu`, `opengl`, or `vulkan`).
- **Crisp HiDPI & fractional scaling:** Native support for `wp_fractional_scale_v1` and `wp_viewporter` so text, pills, and icons stay sharp on Retina and fractionally scaled monitors.
- **Zero-copy live workspace previews:** Stream live window thumbnails (including windows on inactive workspaces) via standard Wayland `ext-foreign-toplevel-list-v1` + `ext-foreign-toplevel-image-capture-source-manager-v1` + `ext-image-copy-capture-v1`, backed by client-allocated GBM DMA-BUF buffers imported directly as GPU textures (with `wl_shm` fallback if the compositor offers SHM-only capture).
- **Minimal resource footprint:** No Qt6/QML engine, no shell/awk subprocess polling for telemetry, and zero idle capture sessions or permanently mapped full-screen transparent overlays.
- **Full Quickshell feature parity:** Wallpaper, top/bottom bar, live workspace previews, Bento System Monitor, PipeWire audio, UPower battery, MPRIS media, System Tray (`StatusNotifierItem` + `DBusMenu`), Notifications daemon, Control Center (NetworkManager + BlueZ + PipeWire + `tema` night light + brightness + power), Polkit agent, lock screen (`ext-session-lock-v1` + PAM), and `greetd` greeter.
- **Declarative KDL configuration with live hot-reload:** Human-friendly KDL config (`~/.config/tema-shell/config.kdl`) supporting nested bar layout blocks, theme presets/color overrides, per-output overrides, and live `inotify` reload.
- **Clean multi-binary packaging:** Cargo workspace inside `/home/sebastien/travaux/tema` with a tiny shared IPC crate (`tema-ipc`) and a `tema-shell` crate producing three focused binaries (`tema-shell`, `tema-lock`, `tema-greeter`) backed by one shared internal library.

### Non-Goals
- Being a general-purpose scripting/QML runtime for arbitrary third-party widgets or shells.
- Supporting X11 or non-Wayland display servers.
- Supporting Hyprland-proprietary Wayland protocols (uses standard `wlr-layer-shell`, `ext-session-lock`, `ext-foreign-toplevel-list`, `ext-image-copy-capture`, and `tema` IPC).
- Migrating `tema`'s own `config.toml` to KDL (stays untouched).
- Building an application launcher or file manager in this scope (can be added as a later milestone if wanted).

---

## 2. Architecture

### Workspace & Binaries
The `/home/sebastien/travaux/tema` repository becomes a Cargo workspace with three members:
- **`tema` (existing root package):** The compositor and `temactl`, depending on `tema-ipc` instead of duplicating protocol types. Its build dependencies and test suite remain completely isolated from `tema-shell`.
- **`tema-ipc` (tiny shared library crate):** Contains `tema`'s JSON IPC protocol types (`Request`, `Topic`, `Reply`, `Response`, `Event`, `Window`, `Workspace`, `Output`, `NightLightInfo`, socket path helpers), depending only on `serde` and `serde_json`. Used by `tema`, `temactl`, and `tema-shell`.
- **`tema-shell` (library + 3 binaries):**
  - **`tema-shell`:** Long-running session daemon owning wallpaper surfaces, per-output bar surfaces, on-demand overlay popups (workspace previews, Bento System Monitor, media drawer, tray menus, Control Center, Polkit auth modal), the local control socket, the D-Bus Notifications daemon, the `StatusNotifierWatcher` tray host, and the Polkit agent.
  - **`tema-lock`:** Standalone session lock screen binary acquiring `ext-session-lock-v1`, rendering the lock UI on every enabled output, and authenticating via PAM. Invoked directly by `tema`'s `[idle]` hooks (`before_sleep`, `on_lock`) or keybindings.
  - **`tema-greeter`:** Standalone graphical login greeter binary launched by `greetd` inside a minimal `tema` session (`zwlr-layer-shell-v1`), speaking the `greetd` JSON IPC protocol over `$GREETD_SOCK`.

Note on workspace profiles: Cargo workspace profiles live at the root `Cargo.toml` (`panic = "abort"` applies to all workspace members). Because an abort in `tema-lock` triggers `tema`'s `SessionLockPhase::Abandoned` red-screen fallback, `tema-lock` must treat all I/O, PAM, and rendering errors as recoverable (never panicking on runtime input or transient errors).

### Core Subsystems & Data Flow

```
                    ~/.config/tema-shell/config.kdl (inotify)
                                      │
                                      ▼
┌────────────────────────────────────────────────────────────────────────────┐
│                           Event Loop (poll / epoll)                        │
│  ┌──────────────┐  ┌─────────────┐  ┌──────────────┐  ┌─────────────────┐  │
│  │ Wayland Wire │  │  tema IPC   │  │ D-Bus (zbus) │  │ PipeWire / /proc│  │
│  │ (unix sock)  │  │ (2 sockets) │  │ (async task) │  │ (worker threads)│  │
│  └──────┬───────┘  └──────┬──────┘  └──────┬───────┘  └────────┬────────┘  │
│         └─────────────────┴────────────────┴───────────────────┘           │
│                                     │                                      │
│                                     ▼                                      │
│                    Application State & Animation Clock                     │
│                                     │                                      │
│                                     ▼                                      │
│                Layout Tree (taffy) + Text Shaping (cosmic-text)            │
│                                     │                                      │
│                                     ▼                                      │
│          GBM + EGL/GLES3 GPU Renderer (SDF, gradients, charts, DMA-BUF)    │
│                                     │                                      │
│                                     ▼                                      │
│      zwp_linux_dmabuf_v1 Surfaces (Background / Top / Overlay / Lock)      │
└────────────────────────────────────────────────────────────────────────────┘
```

### Contracts Between Parts

1. **Wayland Client Layer (Custom Wire Client):**
   - Owns the Wayland Unix socket, object ID table, message framing (`SCM_RIGHTS` fd passing), and protocol codecs derived from `tema`'s existing `protocols/` XMLs.
   - Core protocols: `wl_display`, `wl_registry`, `wl_compositor`, `wl_surface`, `wl_region`, `wl_shm` (for M1 smoke tests and SHM fallback), `wl_output` (v4 `name` for per-output config matching), `wl_seat` + `wl_pointer` + `wl_keyboard` (decoded via `xkbcommon` with key repeat), `wp_cursor_shape_v1` (pointer/hand cursors), `wp_fractional_scale_v1` + `wp_viewporter` (crisp HiDPI rendering), `zwlr_layer_shell_v1` (wallpaper, bar, overlay popups), `zwp_linux_dmabuf_v1` (v4+ feedback for GBM swapchains), and `ext-session-lock-v1` (lock surfaces).
   - Drives animations strictly from `wl_surface.frame` callbacks (zero busy-looping; when no animation is active and no data changed, the process sleeps at 0% CPU).
   - **Multi-output & Popup Dismissal:**
     - Bars and wallpapers are created per output, matched by `wl_output` v4 `name` against KDL `output "<name>"` overrides.
     - Transient popups (workspace previews, Bento dashboard, Control Center, DBusMenu, Polkit modal) map on the output where the pointer/trigger occurred (or the active output for CLI/Polkit triggers).
     - Click-outside dismissal uses a transient full-output transparent backdrop layer surface mapped **only while a pinned/modal popup is open** (and unmapped immediately on close), paired with Escape-to-dismiss via `ON_DEMAND` / `EXCLUSIVE` keyboard interactivity.
   - **Toplevel Capture Client (`ext-foreign-toplevel-list-v1` + `ext-foreign-toplevel-image-capture-source-manager-v1` + `ext-image-copy-capture-v1`):**
     - The client allocates capture buffers itself using GBM on the `dmabuf_device` render node advertised by `ext_image_copy_capture_session_v1` with an advertised `(fourcc, modifier)` and `buffer_size`, wraps them as `wl_buffer` via `zwp_linux_dmabuf_v1`, attaches them to capture frames, and imports ready buffers into GLES as zero-copy external textures. If the compositor advertises SHM-only capture (no `dmabuf_format`), falls back cleanly to `wl_shm` + RGBA texture upload.
     - Transient `ext_image_capture_source_v1` objects are destroyed immediately after session creation; capture sessions and buffers are torn down as soon as the preview closes.

2. **GBM + EGL/GLES3 GPU Renderer, Layout & Animation Engine:**
   - **Offscreen GBM + `zwp_linux_dmabuf_v1` swapchain (no `libwayland-client` / `wl_egl_window`):**
     - Opens the DRM render node advertised by `zwp_linux_dmabuf_feedback_v1` (`main_device` / sampling tranche target device), creates a `gbm_device` and a shared `EGL_PLATFORM_GBM_KHR` GLES3 context.
     - Each mapped surface owns a small ring of GBM buffer objects (allocated with compositor-supported format/modifiers), rendered into via EGLImage + FBO, exported as DMA-BUF fds, attached via `zwp_linux_dmabuf_v1::create_immed`, and recycled on `wl_buffer.release`. Swapchain buffers are allocated lazily on map and freed immediately on unmap.
   - **GPU Primitives:**
     - Anti-aliased SDF rounded rectangles (fill, crisp border, optional drop shadow, rounded clip masks).
     - Linear and radial gradients (wallpaper, progress bars, chart fills).
     - Text rendering via `cosmic-text` shaping into a dynamic GPU glyph atlas (Nerd Font + symbol fallback).
     - GPU area/line charts via triangle-strip vertex buffers with vertical alpha gradient fill and anti-aliased stroke.
     - Zero-copy external DMA-BUF textures for live workspace thumbnails, plus RGBA texture upload for album art, tray icons, and notification icons.
   - **Shared Icon Theme Resolver:** Resolves freedesktop icon names (PNG/SVG from standard icon theme directories) as well as raw PNG bytes and ARGB pixmaps, shared by System Tray and Notifications (and optionally workspace-preview app badges once M6 lands).
   - **Layout & Animations:** Declarative UI tree laid out each dirty frame by `taffy` (Flexbox + CSS Grid), producing positioned hit-test rectangles for pointer hover, click, right-click, and scroll dispatch. Per-property Bezier and spring interpolators request `wl_surface.frame` callbacks only while animations are active.

3. **Service Backends & Local Control IPC (Strict Thread Isolation):**
   - Blocking or async I/O **never** runs on the Wayland/GPU render thread.
   - **`tema` IPC (Two-Socket Contract):** Because `tema` rejects requests on a subscribed connection, `tema-shell` maintains two non-blocking connections to `$TEMA_SOCK` (with automatic reconnect):
     1. A persistent subscription connection (`Subscribe { events: [FocusedWindow, Workspaces, Windows, Outputs, NightLight] }`).
     2. A command connection for `SwitchWorkspace`, `FocusWindow`, `GetNightLight`, `SetNightLight`, and `ToggleNightLight`.
   - **Local Control Socket (`$XDG_RUNTIME_DIR/tema-shell.sock`):** Accepts lightweight newline-delimited JSON commands from `tema-shell ctl <command>` (e.g., `reload`, `toggle-control-center`, `toggle-dnd`, `toggle-stats`, `quit`), dispatched directly into the main event loop.
   - **Telemetry Collector:** Direct `/proc` & `/sys` reader (1s interval for bar metrics; detailed per-thread, GPU, disk, mount, and top-process collection runs **only** while the Bento dashboard is open).
   - **PipeWire Audio:** Dedicated `pipewire-rs` main-loop thread publishing immutable audio snapshots (default sink/source, volume, mute, device list, streams) and accepting commands over a wakeup channel.
   - **D-Bus Services (`zbus`):** Dedicated async runtime thread hosting all D-Bus clients (UPower, MPRIS, NetworkManager, BlueZ, `org.freedesktop.login1` for unprivileged `Session.SetBrightness` writes—paired with unprivileged `/sys/class/backlight` reads—and power actions, `StatusNotifierItem`/`DBusMenu`) and D-Bus servers (`org.freedesktop.Notifications`, `org.kde.StatusNotifierWatcher`, `org.freedesktop.PolicyKit1.AuthenticationAgent`), communicating with the UI thread via typed channels + an `eventfd` wakeup.
   - **PAM & Greetd:** `tema-lock` runs PAM authentication (configurable PAM service name, defaulting to `login`) on a dedicated worker thread, handles `ext-session-lock-v1` output hotplug and all-outputs-configured locking semantics, and supports `--daemonize` / `-f` (forking *before* initializing EGL or worker threads, with the parent exiting only after the child signals `ext_session_lock_v1.locked` over a readiness pipe so `tema`'s `idle.before_sleep` inhibitor releases immediately once locked). `tema-greeter` speaks `$GREETD_SOCK` JSON IPC asynchronously.

4. **KDL Configuration & Hot-Reload:**
   - Default path: `~/.config/tema-shell/config.kdl` (overridable via `--config`).
   - Supports nested bar layout blocks (`left`, `center`, `right`, grouped `pill` containers, per-module attributes), per-output overrides (`output "eDP-1" { bar position="top" }`), theme presets (`clear_navy`, `graphite_ice`, `tokyo_night`) with per-color overrides, wallpaper config (`gradient`, `image`, `directory`), notifications, and lock/greeter styling.
   - Watched via `inotify`; invalid edits log a clear diagnostic with line/column and keep the previous valid config active.

---

## 3. Decisions and Trade-Offs

| ID | Decision | Trade-Off / Rejected Alternatives |
|---|---|---|
| D1 | **Cargo workspace in `/home/sebastien/travaux/tema` with shared `tema-ipc` crate** | Keeps `tema`, `temactl`, and `tema-shell` IPC types in lockstep without pulling `tema` compositor dependencies into `tema-shell` (or vice versa). *Rejected:* separate repo (drift/duplication) or depending on `tema` directly (bloats build tree). |
| D2 | **Three binaries (`tema-shell`, `tema-lock`, `tema-greeter`) sharing one library crate** | Clean process isolation: lock screen and greeter stay lean with zero tray/notification/MPRIS daemons, and `greetd` / `tema` `[idle]` invoke dedicated binaries directly. *Rejected:* single monolithic binary with mode flags. |
| D3 | **Custom minimal Wayland wire client + GBM/`zwp_linux_dmabuf_v1` swapchains** | Zero `libwayland-client` / `wl_egl_window` coupling, direct control over `ext-image-copy-capture` DMA-BUF lifecycle, fractional scaling, and `wl_surface.frame` pacing. *Rejected:* `smithay-client-toolkit` (extra abstraction churn) and `wl_egl_window` (requires C `libwayland-client` pointers, incompatible with a pure-Rust wire client). |
| D4 | **Raw EGL/GLES3 + `taffy` + `cosmic-text`** | Works with all three `tema` renderers (`amdgpu`, `opengl`, `vulkan`) on both AMD desktop and Apple M4 Aurora, makes zero-copy DMA-BUF live thumbnails straightforward, and keeps RAM minimal with fast compiles. *Rejected:* `wgpu`/`vello` (heavier builds, unsafe `wgpu-hal` DMA-BUF interop) and `iced` (heavier RAM, less direct layer-shell/DMA-BUF control). |
| D5 | **Two-socket `$TEMA_SOCK` client** | Required by `tema`'s IPC contract (subscribed connections reject commands). Separates event streaming from request/reply cleanly. *Rejected:* single multiplexed socket (unsupported by `tema`). |
| D6 | **Native `pipewire-rs` for audio** | Instant event-driven volume/mute/sink updates and full Control Center device switching with zero subprocesses. *Rejected:* `wpctl` polling wrapper (fragile text parsing, subprocess forks). |
| D7 | **KDL configuration format** | Reads naturally for nested UI trees and per-output overrides. *Rejected:* TOML (verbose nested arrays of tables) and RON (heavier punctuation). |
| D8 | **On-demand popup surfaces, transient backdrop & lazy capture** | Overlay surfaces, click-outside backdrops, GPU buffers, and capture sessions only exist while a popup is open, keeping idle RAM minimal and idle CPU near 0%. *Rejected:* always-mapped full-screen transparent overlays. |
| D9 | **`org.freedesktop.login1` for brightness writes & power actions** | Unprivileged `Session.SetBrightness` (paired with unprivileged `/sys/class/backlight` reads) and power actions work out of the box on Fedora/systemd without custom udev rules or setuid helpers. *Rejected:* direct `/sys/class/backlight` writes (requires udev permissions) or spawning `brightnessctl`. |

---

## 4. Open Questions

None — all product and architectural decisions are settled.

---

## 5. Milestones

Each milestone is sized to **one cohesive, small capability (~one 3–5 phase plan)** so every plan can be cold-reviewed cleanly in 1–2 rounds and verified end-to-end before moving on.

### M1 — Workspace Skeleton, `tema-ipc`, KDL Config & Minimal Wayland Client
- **Delivers:** Cargo workspace (`tema`, `tema-ipc`, `tema-shell`), KDL config schema + `inotify` live reload, and custom Wayland wire client (`wl_display`, `wl_registry`, `wl_compositor`, `wl_surface`, `wl_region`, `wl_shm`, `wl_output` v4, `wl_seat` + `xkbcommon` keyboard + pointer, `wp_cursor_shape_v1`, `wp_fractional_scale_v1`, `wp_viewporter`, `zwlr_layer_shell_v1`). A smoke test maps a `wl_shm` layer surface on `tema` and logs output/scale/pointer/keyboard events.
- **Depends on:** Nothing.
- **Leaves out:** GBM/EGL GPU rendering, layout, bar widgets, D-Bus, capture.

### M2a — GBM Swapchain, EGL/GLES3 Renderer & `cosmic-text` Glyph Atlas
- **Delivers:** `zwp_linux_dmabuf_v1` (v4+ feedback) client, GBM buffer allocation + `wl_buffer.release` swapchain, shared `EGL_PLATFORM_GBM_KHR` GLES3 context, SDF rounded-rect/border/shadow shader, linear/radial gradient shader, RGBA texture upload, and `cosmic-text` GPU glyph atlas.
- **Depends on:** M1.
- **Leaves out:** Layout tree, animations, wallpaper/bar widgets, IPC, D-Bus.

### M2b — `taffy` Layout, Animation Engine, Wallpaper, Bar Shell & Local Control IPC
- **Delivers:** `taffy` Flexbox/Grid layout + pointer hit-testing, vsync Bezier/spring animation engine, transient backdrop popup-dismissal mechanism, local control socket (`tema-shell ctl`), working GPU **Wallpaper** surface (`gradient` / `image` / `directory`), and an empty styled per-output **Bar** surface (top/bottom, `clear_navy` / `graphite_ice` / `tokyo_night` presets, live KDL hot-reload).
- **Depends on:** M2a.
- **Leaves out:** `tema` IPC data, live capture, telemetry, D-Bus services.

### M3a — `tema` IPC Client & Core Bar Pills
- **Delivers:** Two-socket `$TEMA_SOCK` client (with auto-reconnect), Workspaces pill (active indicator, click-to-switch), Active Window Title pill, and Clock pill.
- **Depends on:** M2b.
- **Leaves out:** Live workspace capture, system monitor, audio/battery/media, tray, notifications, Control Center, lock, Polkit, Greetd.

### M3b — Live Workspace Previews (`ext-image-copy-capture-v1`)
- **Delivers:** `ext-foreign-toplevel-list-v1` + `ext-foreign-toplevel-image-capture-source-manager-v1` + `ext-image-copy-capture-v1` client allocating GBM capture buffers (with `wl_shm` fallback), zero-copy EGL external texture sampling, and animated Slide/Scale/Fade/Glide workspace preview popup with click-to-focus.
- **Depends on:** M3a.
- **Leaves out:** System monitor, audio/battery/media, tray, notifications, Control Center, lock, Polkit, Greetd.

### M4 — Native Telemetry Collector & GPU Bento System Monitor
- **Delivers:** Direct Rust `/proc` & `/sys` collector (1s bar metrics; full per-thread, GPU, RAM/swap, NVMe, mount, and top-process collection only while open), GPU triangle-strip area sparkline shader, 32-thread micro-bar heatmap, and morphing `StatsPill` → Bento Telemetry Dashboard (hover + click-to-pin + CPU/RAM sort).
- **Depends on:** M2b (independent of M3).
- **Leaves out:** Audio/battery/media, tray, notifications, Control Center, lock, Polkit, Greetd.

### M5a — Native PipeWire Audio (`pipewire-rs`) & Bar Audio Pill
- **Delivers:** Dedicated `pipewire-rs` main-loop thread publishing real-time sink/source/volume/mute/stream state + commands, and the bar audio pill (scroll volume, click mute).
- **Depends on:** M2b.
- **Leaves out:** D-Bus services, battery, media, Control Center audio panel.

### M5b — Shared `zbus` Runtime, UPower Battery & MPRIS Media Pill
- **Delivers:** Shared `zbus` async runtime thread + `eventfd` wakeup, UPower battery pill, and MPRIS media client + morphing center media pill (album art texture, track metadata, play/pause/prev/next, progress bar).
- **Depends on:** M2b (establishes the shared `zbus` runtime used by M6–M8, M10a).
- **Leaves out:** Tray, notifications, Control Center, lock, Polkit, Greetd.

### M6 — System Tray (`StatusNotifierItem` + `DBusMenu`) & Icon Theme Resolver
- **Delivers:** Shared freedesktop icon-theme lookup/decode component (PNG/SVG/pixmap), `StatusNotifierWatcher` D-Bus service, `StatusNotifierItem` bar icons (hidden when empty), left-click activate, and `com.canonical.dbusmenu` (`DBusMenu`) themed right-click popup menu (lazy `AboutToShow`, checkboxes/radios, separators, submenus, live updates).
- **Depends on:** M5b.
- **Leaves out:** Notifications, Control Center, lock, Polkit, Greetd.

### M7 — Notifications Daemon (`org.freedesktop.Notifications`)
- **Delivers:** Full Desktop Notifications 1.2 D-Bus server, animated overlay toast stack (respecting bar position & margins), urgency styling, app/image icons, action buttons, timeout progress bar, Do-Not-Disturb toggle (including `tema-shell ctl toggle-dnd`), and notification history list.
- **Depends on:** M5b, M6 (shared icon resolver).
- **Leaves out:** Control Center, lock, Polkit, Greetd.

### M8a — Control Center Shell, Audio/Brightness/Night-Light & Power Menu
- **Delivers:** Animated Control Center overlay (`tema-shell ctl toggle-control-center` or bar button) with PipeWire output/input device switcher & volume sliders, `login1` screen brightness slider, `tema` night-light toggle/sliders, DND toggle, and power menu (`tema-lock` + `login1` suspend/reboot/poweroff).
- **Depends on:** M3a (`tema` IPC), M5a (PipeWire), M5b (`zbus`), M7 (DND/history).
- **Leaves out:** Wi-Fi and Bluetooth panels.

### M8b — Control Center Wi-Fi (NetworkManager) & Bluetooth (BlueZ)
- **Delivers:** NetworkManager Wi-Fi panel (enable/disable, scan, connect/disconnect, signal strength) and BlueZ Bluetooth panel (adapter toggle, paired devices, connect/disconnect) inside the Control Center overlay.
- **Depends on:** M8a.
- **Leaves out:** Lock screen, Polkit, Greetd.

### M9 — Session Lock Screen (`tema-lock`: `ext-session-lock-v1` + PAM)
- **Delivers:** Standalone `tema-lock` binary acquiring `ext-session-lock-v1` across all enabled outputs (including output hotplug while locked), `--daemonize` / `-f` pre-init fork + readiness pipe signaled on `locked` (for `tema`'s `idle.before_sleep` hook), rendering a themed lock UI (wallpaper/gradient, clock, reusable XKB password input widget with masked dots and error shake animation), authenticating on a `libpam` worker thread (configurable PAM service), and unlocking cleanly on success.
- **Depends on:** M2b.
- **Leaves out:** Polkit, Greetd.

### M10a — Polkit Authentication Agent
- **Delivers:** `org.freedesktop.PolicyKit1.AuthenticationAgent` D-Bus service inside `tema-shell` driving `polkit-agent-helper-1` with a themed password modal (reusing M9's password input widget).
- **Depends on:** M5b (`zbus`), M9 (password input widget).
- **Leaves out:** Greetd greeter.

### M10b — Greetd Graphical Greeter (`tema-greeter`)
- **Delivers:** Standalone `tema-greeter` binary running on `zwlr-layer-shell-v1` inside a minimal `tema` session, speaking `$GREETD_SOCK` JSON IPC (user & session discovery, PAM challenge/password flow reusing M9's password widget, power actions) to replace `tuigreet`.
- **Depends on:** M2b, M8a (shared `login1` power helper), M9 (password input widget).
- **Leaves out:** Nothing — completes full Quickshell parity.
