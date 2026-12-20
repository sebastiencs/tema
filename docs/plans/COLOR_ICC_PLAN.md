# color-management ICC creator — implementation plan

## Goal

Implement the ICC part of `color-management-v1`
(`/usr/share/wayland-protocols/staging/color-management/color-management-v1.xml`,
already generated in `src/protocol_generated.rs`):

| Interface | Requests (opcode) | Errors |
|---|---|---|
| `wp_color_manager_v1` | `create_icc_creator(obj: new_id<wp_image_description_creator_icc_v1>)` (4) | `unsupported_feature` = 0 (no longer raised for it) |
| `wp_image_description_creator_icc_v1` (v3) | `create(image_description: new_id)` (0, destructor), `set_icc_file(icc_profile: fd, offset: uint, length: uint)` (1) | `incomplete_set` = 0, `already_set` = 1, `bad_fd` = 2, `bad_size` = 3, `out_of_file` = 4 |

and advertise `wp_color_manager_v1.feature.icc_v2_v4` (value 0) at every bind
version. There are no events on the creator.

What tema does with it (user decision, settled): the profile is parsed with the
pure-Rust `moxcms` crate and **fitted onto tema's existing parametric image
description** (`crate::color::ImageDescriptionParams`: transfer function,
primaries + white point, luminances). A profile that does not fit fails with
`wp_image_description_v1.failed(cause = unsupported, msg)`. Nothing changes in
the renderers: an ICC-created description is an ordinary interned
`ImageDescription`, and a profile equivalent to a parametric description gets
the **same identity** (`ready2` id) as that description.

**Prerequisite:** Phase 0 of `PROTOCOLS_ROUND2_PLAN.md` is done. color-management
was generated before that round; its stub
`{ wp_image_description_creator_icc_v1, WpImageDescriptionCreatorIccV1 },` is in
the `fake_obj!` block of `src/wayland_objects/mod.rs` (`:210` today). Phase 2
deletes it.

Do the phases **in order**, one commit per phase. After each: `cargo fmt`,
`cargo build` and `cargo test` pass, with **no new compiler warnings**. Every
design choice is made below. Decisions marked **DEFAULT** are judgement calls
the user may revisit later: **implement the DEFAULT; do not wait for an
answer.** If the code differs from what this plan says (a function is gone, a
signature differs, a hunk's context does not match), **stop and report**
instead of improvising. Line numbers are hints; search for the named symbol.

**This plan's code was compiled and its tests were run** against a copy of the
tree at `69d73c8` with moxcms 0.9.2: no warnings, all 113 `color`/`icc` tests
pass, and the whole suite passes except the 10 known `x11::gen::xml` failures.
The code below is taken from that copy, already `rustfmt`-formatted. Edits to
files other plans also change are given as prose plus code, not as diffs;
unified diffs are used only for files no other plan of this round touches.

Reference implementations (behavior only):
- **mutter** `~/github/mutter/src/wayland/meta-wayland-color-management.c`
  (`creator_icc_set_icc_file`, `creator_icc_create`): checks `already_set`,
  then readable (`fcntl F_GETFL` not `O_WRONLY`) + seekable (`lseek`) →
  `bad_fd`, then `length == 0 || length > 32 MiB` → `bad_size`, then `fstat`
  size → `out_of_file`. Reads asynchronously at `create`, parses with lcms
  (`clutter_color_state_icc_new`) and keeps a real ICC color state.
- **weston** `~/github/weston/libweston/color-management.c:969-1130`: checks
  `already_set`, `bad_size`, `bad_fd` (tema uses this order); reads
  synchronously with a `pread` loop at `create` (its own comment flags the
  DoS risk); a read that hits EOF is the `out_of_file` protocol error;
  `pread` errors → `failed(operating_system)`; a profile its color manager
  rejects → `failed(unsupported)`.
- **Hyprland** `~/github/Hyprland/src/protocols/ColorManagement.cpp:136-152, 484-531`:
  the ICC creator exists only with the debug option; it never reads or parses
  the fd and checks no size or fd property. `src/helpers/cm/ICC.cpp` parses
  **output** ICC profiles from the config with lcms2 (3D LUT plus primaries
  from transforming RGB unit vectors to XYZ). There is no Hyprland ICC size
  limit to follow; tema uses the spec's 32 MiB, like mutter and weston.
- **jay** `~/github/jay/src/ifs/color_management/wp_color_manager_v1.rs:237-242`:
  does not support ICC (`create_icc_creator` is an error, the feature is not
  advertised).

tema differs from mutter/weston in that it has no ICC transform pipeline; the
fit is what lets an ICC profile reach the existing parametric renderers.

---

## Decisions (settled, do not revisit)

**Protocol**
- `icc_v2_v4` is advertised first in the feature list, at every bind version
  (it exists since v1). `create_icc_creator` inserts a
  `WpImageDescriptionCreatorIccV1` with the manager's bind version.
  `WpColorManagerV1::unsupported` is deleted (its only caller was
  `create_icc_creator`).
- All creator protocol errors use
  `client.protocol_violation_disconnect(dispatcher, self.id.into(), code as u32, msg)`
  with `wp_image_description_creator_icc_v1::Error::*`. (The existing
  color-management objects use the non-disconnecting `send_protocol_error`;
  this plan does not change them.)
- `set_icc_file` checks, in **weston order** (first failure wins):
  1. a file is already set → `already_set`;
  2. `length == 0 || length > 32 MiB` (`MAX_ICC_SIZE = 32 * 1024 * 1024`) → `bad_size`;
  3. `fcntl(F_GETFL)` fails or the access mode is `O_WRONLY` → `bad_fd`;
  4. `lseek(fd, 0, SEEK_CUR)` fails (pipes, sockets, `O_PATH`) → `bad_fd`;
  5. `fstat` fails or the fd is **not a regular file** → `bad_fd`.
     **DEFAULT:** regular files only (memfds and FUSE files are regular
     files). Reason: `out_of_file` needs `st_size`, which is meaningless (0)
     for block and char devices.
  6. `offset + length > st_size` (computed in `u64`, no overflow) → `out_of_file`.
  On success the `Rc<OwnedFd>`, offset and length are stored; nothing is read yet.
- `create` with no file set → `incomplete_set`. Otherwise `create` always
  creates the `wp_image_description_v1` object and destroys the creator
  (`client.delete_id`) in the same request; the object completes later.

**Reading: asynchronous, through io_uring** (the event loop never blocks on
the client's file; a FUSE file — Flatpak's document portal is FUSE — or an
NFS file can take arbitrarily long)
- `length > MAX_FITTED_ICC_SIZE` (4 MiB, see Fitting) → the description is
  created **failed** right away with `unsupported`, `ICC profile is larger
  than 4 MiB`, and nothing is read.
- Otherwise `create` makes a one-shot `CLOCK_MONOTONIC` timerfd (non-blocking,
  cloexec) armed for **`ICC_READ_TIMEOUT` = 2 s** (**DEFAULT**: a memfd read
  takes microseconds; 2 s only cuts off stuck files). If the timerfd cannot be
  created the description is created failed with `operating_system`.
- It inserts `WpImageDescriptionV1::pending_icc(id, version)` (not ready, no
  description, no failure, `information_allowed = false`) and dispatches two
  `IoUringAction::Read`s (`src/io_uring/model.rs`; `Read` already takes an
  `offset`, loops over short reads, and reports a file that ends early as
  `UnexpectedEof`): the ICC data (`offset`, `length`) and 8 bytes of the
  timerfd. Both complete to the client model through
  `Redispatcher::to_instance(client_id, …)` as the new
  `ClientAction::IccFileRead { image, op, result }` and
  `ClientAction::IccFileTimeout { image, op }` (`image` is the
  `Resolved<WpImageDescriptionV1Id>`, `op` the data read's `RingId`). The
  object stores `IccRead { data_op, timer_op }`.
- **fd lifetime:** each completion closure owns its fd (`Rc<OwnedFd>`,
  `Rc<TimerFd>`), so a fd is closed only when io_uring drops that operation
  (after its completion, including a cancelled or ignored one). The fd number
  can therefore never be reused while the kernel may still read it, whatever
  happens to the protocol object.
- **Completion** (`WpImageDescriptionV1::finish_icc_read`): ignored unless
  the object still exists (`Resolved::try_grab`) and `op` is its current
  `data_op`. Then the pending read is cleared and:
  - data → cancel the timer read; `fit_icc` (Fitting); success interns the
    params and sends `ready2`/`ready`; failure sends `failed(unsupported, reason)`;
  - `UnexpectedEof` (the file shrank after `set_icc_file`) → **DEFAULT:**
    `failed(unsupported, "the ICC file ended before offset + length")`. The
    creator no longer exists, so `out_of_file` cannot be raised on it, and
    the client changed data the spec told it to keep; it is not an OS error.
  - another read error → cancel the timer read;
    `failed(operating_system, "reading the ICC file failed: <error>")` (spec);
  - timeout → cancel the data read;
    `failed(operating_system, "reading the ICC file timed out")`.
- **Destroy while pending** (`wp_image_description_v1.destroy`) and **client
  disconnect** (`Object::on_client_disconnect`): both reads are cancelled
  (`IoUringAction::Cancel`); their completions are then ignored by io_uring
  and their closures (and fds, and the data buffer) are dropped. A completion
  that still reaches the client finds no object and is ignored.
- While pending the object is "not ready": `get_information` raises
  `not_ready`, and `set_image_description` refuses it like any other
  not-ready description (existing code; `ready_description()` is `None`).
- **Parsing runs on the event loop**, synchronously, when the data
  completion arrives. **DEFAULT:** accepted, with the input capped at
  `MAX_FITTED_ICC_SIZE` = 4 MiB (`fit_icc` refuses anything larger before
  parsing, and `create` refuses it before reading). Reason: moxcms parses a
  matrix/TRC profile in time linear in its size, and a matrix/TRC profile,
  even with three 40000-entry curves (moxcms's cap) and text tags, is far
  below 4 MiB; only LUT profiles, which tema rejects anyway, get large. The
  protocol limit for `bad_size` stays 32 MiB.
- An ICC-created description is published with `information_allowed = false`:
  the spec says "The resulting image description object does not allow
  get_information request", so `get_information` raises `no_information`.
  Consequently tema **never sends `wp_image_description_info_v1.icc_file`**:
  output and surface-feedback descriptions stay parametric (they never
  contain an ICC profile), and ICC-created descriptions refuse
  `get_information`. No change to `wp_image_description_info_v1.rs`,
  `wp_color_management_output_v1.rs` or the surface feedback.
- Equal fitted parameters intern to the same `ImageDescription`
  (`state.color_manager.intern`), so the ICC description shares the `ready2`
  identity of an equal parametric one. That is allowed: identity names the
  record, and `information_allowed` is per protocol object.

**Fitting** (`src/color/icc.rs`, `fit_icc(bytes) -> Result<ImageDescriptionParams, String>`)
- `bytes.len() > MAX_FITTED_ICC_SIZE` → error. Parse with
  `moxcms::ColorProfile::new_from_slice_with_options(bytes, ParsingOptions { max_profile_size: MAX_FITTED_ICC_SIZE as usize + 1, ..Default::default() })`
  (moxcms rejects `len >= max_profile_size`). Any parse error → unsupported.
- Header: major version byte `bytes[8]` must be 2 or 4 (moxcms itself maps
  v3 onto 2.4, so it cannot be trusted for this); `color_space == Rgb` (the
  spec's "3 channel"; the other 3-channel spaces cannot fit); `profile_class`
  is `DisplayDevice` or `ColorSpace` (spec); `pcs == Xyz` (matrix/TRC requires
  an XYZ PCS).
- **Matrix/TRC only.** Any `A2B0/1/2` or `B2A0/1/2` tag → unsupported.
  **DEFAULT** (Q2): when such a LUT is present the ICC spec gives it
  precedence over matrix/TRC, so ignoring it would render differently from
  what the profile says. This rejects LUT-based display profiles (some
  DisplayCAL profiles).
- `rTRC`, `gTRC`, `bTRC` must all exist. The **red** curve is fitted
  (below); green and blue must each be within `CURVE_TOLERANCE` of the red
  fit (for raised-black BT.1886: of `black_red + (1 − black_red)·decode(x)`).
  Otherwise `ICC tone curves differ between channels`. Calibrated profiles
  have slightly different curves per channel; tema has one transfer
  function per description.
- **Chromatic adaptation back to the real white** (the colorants in a profile
  are adapted to D50):
  1. if `chad` exists, colorants are multiplied by `chad⁻¹` (it is the
     adaptation the profile maker used). moxcms returns `None` rather than
     an error for a `chad` tag of the wrong size (`reader.rs:815`), so a
     malformed `chad` falls through to the next rules;
  2. else, for a **version 2** profile (any class) with a `wtpt`, the
     colorants were Bradford-adapted from `wtpt` to D50 (the LittleCMS reading
     of v2 display profiles, extended to the color-space class), so they are
     multiplied by `bradford(D50 → wtpt)` (tema's `color::primaries::bradford`);
  3. else the colorants are used as is (the white is D50).
  The primaries are the xy of the adapted `rXYZ`, `gXYZ`, `bXYZ`; **the
  white point is the xy of their sum** (the white the matrix actually
  produces for RGB = 1,1,1). Zero or missing colorants → unsupported.
- **Rounding / snapping:** if every coordinate of the 4 fitted xy pairs is
  within **0.002** of a `NamedPrimaries` set, the result is that set's exact
  constants and `named_primaries = Some(named)`. Named sets differ by ≥ 0.01
  somewhere, so at most one matches. Otherwise each coordinate is rounded to
  the protocol's 1e-6 unit and validated with `Primaries::from_chromaticities`
  (failure → unsupported). Real profiles land within 2e-4 of their nominal
  values (colord `sRGB.icc` 0.64000/0.33001…, ghostscript v2 `srgb.icc`
  0.64002/0.32999…, checked while writing this plan).
- **TRC identification:** a curve is evaluated at 1025 evenly spaced inputs
  on `[0, 1]` (`curv` table: linear interpolation, `/65535`; `curv` with 1
  entry: u8Fixed8 gamma; empty `curv`: identity; `para` types 0–4 by the
  ICC.1:2022 formulas). The first candidate whose **maximum absolute error
  ≤ 0.002** wins, in this order:
  `ExtLinear`, `Gamma22`, `Gamma28`, `CompoundPower24` (sRGB), `St2084Pq`
  (PQ; user decision), then a pure
  power `Power(e)` where `e = ln(y(0.5)) / ln(0.5)` rounded to 1e-4 and
  1.0 ≤ e ≤ 10.0 (bit-identical to what `set_tf_power(e * 10000)` produces),
  then BT.1886 with raised black (below). Nothing fits → unsupported.
  Tolerance reasoning: sRGB vs gamma 2.2 differ by 0.0085; Adobe RGB's
  563/256 = 2.1992 vs 2.2 by 0.00013; 16-bit tables add ≤ 1.2e-5.
  Gamma 2.4 (= BT.1886 with zero black) becomes `Power(2.4)`, exactly what a
  parametric client gets with `set_tf_power(24000)`.
  PQ placement: its max distance to linear/2.2/2.8/sRGB is 0.65/0.46/0.39/0.45,
  so it cannot shadow or be shadowed by them; its best pure-power fit
  (e ≈ 6.76) is 0.10 away, so PQ goes before the power fit. PQ as an ICC
  curve is `curv` table output normalized so 1.0 = 10000 cd/m² (moxcms
  `new_bt2020_pq` writes exactly that), which is tema's `St2084Pq.decode`
  scale; 1024- and 4096-entry tables stay within 9e-6.
- **BT.1886 with raised black** (`black = y(0)`, `0 < black ≤ 0.1`): the curve
  must match `black + (1 − black) · Bt1886{black}.decode(x)` within 0.002
  (an ICC `para` type 1 `(aX+b)^2.4`). It becomes
  `TransferFunction::Bt1886 { lb_over_lw }` with luminances
  `{ min: black · 100, max: 100, white: 100 }` and
  `lb_over_lw = (min / max) as f32`, the same ratio
  `wp_image_description_creator_params_v1.create` computes.
- **BT.709 camera curve and HLG are skipped** (user asked for them only if
  tema's parametric model has them): `crate::color::TransferFunction` has
  `Gamma22, Gamma28, CompoundPower24, Bt1886, St240, ExtLinear, Log100,
  Log316, St428, St2084Pq, Power` — no BT.709 inverse OETF (`St240` is a
  different curve: 4.0/0.0913/1.1115 vs 4.5/0.081/1.099) and no HLG. Profiles
  with those curves, and raised black of another shape, → unsupported.
- **Luminances:** `Luminances::for_transfer_function(tf)` (SDR: 0.2/80/80;
  PQ: `Luminances::ST2084_PQ` 0/10000/203, and `intern` keeps max = min +
  10000), except the raised-black BT.1886 case above. The `lumi` tag is ignored
  (**DEFAULT** Q4: using it would change brightness relative to other SDR
  content and break identity sharing with parametric sRGB).
  `target_primaries = primaries`, `target_luminances = (min, max)`,
  `max_cll = max_fall = None` — the parametric creator's defaults.

**Crate:** `moxcms = { version = "0.9.2", default-features = false }`
(BSD-3-Clause OR Apache-2.0, pure Rust, MSRV 1.89; pulls `pxfm` and
`num-traits`). Default features are only SIMD transform paths and LUT
transforms; parsing needs none of them (verified: the plan's tests pass with
`default-features = false`). **API used** (verified in the 0.9.2 source, stop
if it differs): `ColorProfile::new_from_slice_with_options(&[u8], ParsingOptions) -> Result<ColorProfile, CmsError>`;
`ParsingOptions { max_profile_size: usize, .. }` (pub fields, `Default`);
`ColorProfile` pub fields `color_space: DataColorSpace`, `pcs: DataColorSpace`,
`profile_class: ProfileClass`, `red_colorant/green_colorant/blue_colorant: Xyzd`
(zero when the tag is missing), `media_white_point: Option<Xyzd>` (`wtpt`),
`chromatic_adaptation: Option<Matrix3d>` (`chad`, `.v: [[f64; 3]; 3]`,
row-major, applied as `M · XYZ`), `red_trc/green_trc/blue_trc: Option<ToneReprCurve>`,
`lut_a_to_b_perceptual/_colorimetric/_saturation` and
`lut_b_to_a_perceptual/_colorimetric/_saturation: Option<LutWarehouse>`;
`ToneReprCurve::{Lut(Vec<u16>), Parametric(Vec<f32>)}` (parametric params are
`g, a, b, c, d, e, f` in order, 1/3/4/5/7 of them for types 0–4);
`Xyzd { x, y, z: f64 }`; `CmsError: Display`.

**Test fixtures:** **DEFAULT:** no binary profile in the repo. A test-only
`IccBuilder` (`src/color/icc.rs`, `#[cfg(test)] pub(crate) mod test_profiles`)
writes a minimal valid ICC file (128-byte header, tag table, `XYZ `, `curv`,
`para`, `sf32` tags). Its sRGB numbers are the sRGB primaries Bradford-adapted
to D50 (computed, not copied), so there is no license question. moxcms is
checked to parse every shape the builder writes. One extra test reads the
system's colord `sRGB.icc` when it is installed and returns early otherwise.
Protocol tests drive the async read by hand: they find the queued
`IoUringAction::Read`, `pread` its fd themselves, and feed the result to
`Client::process` as `ClientAction::IccFileRead`.

**Sandbox allow-list:** nothing to do. `wp_color_manager_v1` is already in
`SANDBOX_ALLOWED_INTERFACES` (`src/security_context.rs`, "buffers,
presentation, color") and the ICC creator is not a global. A sandboxed client
can only hand over fds it already holds, and the async read means such an fd
cannot stall the compositor.

---

## What already exists (reuse, do not rebuild)

- `src/wayland_objects/color_management/mod.rs`: `publish_failed_description(client, state, dispatcher, id, version, cause, message)` (`pub(super)`, usable from a child module).
- `WpImageDescriptionV1::publish` (sends `ready`/`ready2`/`failed` from the
  object's `description`/`failure`), `WpImageDescriptionV1::ready_description`.
- `WpImageDescriptionCreatorParamsV1` (`wp_image_description_creator_params_v1.rs`):
  template for a creator; it destroys itself with
  `client.delete_id(&WlDisplay::default(), state, dispatcher, self.id.into())`.
- `state.color_manager.intern(ImageDescriptionParams) -> Rc<ImageDescription>` (`src/color/manager.rs`).
- `crate::color::{Luminances, NamedPrimaries, Primaries, TransferFunction, ImageDescriptionParams}`,
  `Primaries::from_chromaticities`, `NamedPrimaries::chromaticities`,
  `Luminances::for_transfer_function`, `TransferFunction::decode`.
- `color::primaries::bradford(src_xy, dst_xy) -> Option<Matrix3x4>` (pub),
  `mul3`, `invert3` (private today; phase 1 makes them `pub(super)`).
- io_uring: `crate::io_uring::model::IoUringAction::{Read { id, fd, offset, length, dispatch_to }, Cancel { target }}`,
  `crate::io_uring::ring::{RingId (Copy), RingId::fresh(), ReadWriteCompleted { fd, offset, buffer: Box<[u8]> }}`,
  `crate::runner::Redispatcher::to_instance(id, Fn(R) -> Action)` (holds an
  `Rc<dyn Fn>`, so captured `Rc`s are fine). `ClientId` is the client
  model's instance id (`impl ModelInstanceId for ClientId`, `Model = Client`,
  `Action = ClientAction`); `ClientDispatcher` derefs to `Dispatcher`, so
  `dispatcher.dispatch(IoUringAction::…)` works inside a request handler.
  Patterns: the timerfd read in `src/session_store/model.rs` (`SessionStoreAction::Arm`),
  the per-instance read in `src/sync.rs` (`AcquireReadyWaiterAction::Start`).
- `Resolved<K>` (`Copy`) and `Resolved::try_grab(state)`; `client.insert_object`
  returns `(Resolved<Id>, &mut O)`.
- `nix` 0.31 features `fs`, `time`, `uio` (already enabled):
  `nix::fcntl::{fcntl, FcntlArg, OFlag}`, `nix::unistd::{lseek, Whence}`,
  `nix::sys::stat::fstat`, `nix::sys::timerfd::{ClockId, Expiration, TimerFd, TimerFlags, TimerSetTimeFlags}`.
- Tests: `src/wayland_objects/color_management/tests.rs` `Session`
  (`bind`, `dispatch`, `events`, `errors`, `identity`, `opcodes`, `closed`,
  `description`), `parametric()`, constants `COMPOUND_TF = 14`,
  `SRGB_PRIMARIES = 1`; `crate::clients::Arguments::from_words` (cfg(test))
  and `RawRequest { object_id, request_id, arguments, fds }` for a request
  that carries an fd (pattern: `wp_security_context_manager_v1.rs` tests,
  `create_listener`); `Dispatcher::test_for_each_queued_action::<IoUringAction>`;
  `Client::process(&mut state, ClientAction, &mut dispatcher)` through
  `crate::runner::Model` (pattern: `zwp_relative_pointer_v1.rs` tests).
- `src/main.rs` has `#![allow(dead_code)]`, so phase 1's not-yet-called
  `fit_icc` adds no warning.

## Generated names (already in `src/protocol_generated.rs`; stop if they differ)

- `wp_color_manager_v1::Request::CreateIccCreator { obj: WpImageDescriptionCreatorIccV1Id }` (opcode 4)
- `wp_color_manager_v1::Feature::IccV2V4 = 0`
- `wp_image_description_creator_icc_v1::Request::{Create { image_description: WpImageDescriptionV1Id }, SetIccFile { icc_profile: Rc<OwnedFd>, offset: u32, length: u32 }}` (opcodes 0, 1)
- `wp_image_description_creator_icc_v1::Error::{IncompleteSet = 0, AlreadySet = 1, BadFd = 2, BadSize = 3, OutOfFile = 4}`
- `wp_image_description_v1::Cause::{LowVersion = 0, Unsupported = 1, OperatingSystem = 2, NoOutput = 3}`,
  `wp_image_description_v1::Error::{NotReady = 0, NoInformation = 1}`;
  `wp_image_description_v1` requests `destroy` (0), `get_information` (1);
  events `failed` (0), `ready` (1), `ready2` (2).
- The generated code refers to
  `crate::wayland_objects::wp_image_description_creator_icc_v1::WpImageDescriptionCreatorIccV1`;
  phase 2 provides it through a re-export module, like the other
  color-management interfaces.

---

## Phase 1 — Fit ICC matrix/TRC profiles onto parametric descriptions

**Goal:** `crate::color::fit_icc` exists and is unit-tested. No protocol
change, no behavior change.

1. `Cargo.toml`, `[dependencies]`, after the `gpu-alloc-ash = "0.7"` line, add:
   ```toml
   # ICC profile parsing for wp_image_description_creator_icc_v1. Parsing only,
   # so the SIMD transform paths are off.
   moxcms = { version = "0.9.2", default-features = false }
   ```
   `cargo build` updates `Cargo.lock` (adds `moxcms 0.9.2`, `pxfm`,
   `num-traits`, and possibly `autocfg`); this needs network access once.
2. Create `src/color/icc.rs` with exactly this content:

```rust
//! Fits an ICC matrix/TRC profile onto a parametric image description.
//!
//! tema renders only parametric descriptions, so an ICC profile is accepted
//! when its colorants, white point, and tone curves are equivalent to one.
//! Every other profile is rejected with a message for
//! `wp_image_description_v1.failed`.

use moxcms::{ColorProfile, DataColorSpace, ParsingOptions, ProfileClass, ToneReprCurve, Xyzd};

use super::{
    description::ImageDescriptionParams,
    luminance::Luminances,
    primaries::{bradford, invert3, mul3, NamedPrimaries, Primaries},
    tf::TransferFunction,
};

/// Largest ICC profile `set_icc_file` accepts, in bytes (the protocol limit).
pub const MAX_ICC_SIZE: u32 = 32 * 1024 * 1024;

/// Largest ICC profile `fit_icc` parses. Parsing runs on the event loop, and a
/// matrix/TRC profile, even with three 40000-entry curves, is far below this.
pub const MAX_FITTED_ICC_SIZE: u32 = 4 * 1024 * 1024;

/// The ICC profile connection space illuminant (D50), `XYZ` with `Y = 1`.
const PCS_D50: [f64; 3] = [0.9642, 1.0, 0.8249];

/// Fitted primaries within this distance of a named set, on every coordinate,
/// become that named set. Named sets differ by at least 0.01 somewhere.
const NAMED_PRIMARIES_TOLERANCE: f64 = 0.002;

/// Largest difference, in linear light on `[0, 1]`, between a profile tone
/// curve and the transfer function it is matched to. sRGB and gamma 2.2
/// differ by 0.0085.
const CURVE_TOLERANCE: f64 = 0.002;

/// The tone curve is sampled at `CURVE_INTERVALS + 1` evenly spaced inputs.
const CURVE_INTERVALS: usize = 1024;

/// Largest BT.1886 black level, relative to white, that is accepted.
const MAX_BT1886_BLACK: f64 = 0.1;

/// BT.1886 reference white, in cd/m², used as the luminance scale when a
/// curve has a raised black.
const BT1886_WHITE: f64 = 100.0;

const NAMED: [NamedPrimaries; 10] = [
    NamedPrimaries::Srgb,
    NamedPrimaries::PalM,
    NamedPrimaries::Pal,
    NamedPrimaries::Ntsc,
    NamedPrimaries::GenericFilm,
    NamedPrimaries::Bt2020,
    NamedPrimaries::Cie1931Xyz,
    NamedPrimaries::DciP3,
    NamedPrimaries::DisplayP3,
    NamedPrimaries::AdobeRgb,
];

const IDENTITY: [[f64; 3]; 3] = [[1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 1.0]];

/// Parameters for the image description equivalent to `bytes`, or why there is none.
pub fn fit_icc(bytes: &[u8]) -> Result<ImageDescriptionParams, String> {
    if bytes.len() > MAX_FITTED_ICC_SIZE as usize {
        return Err("ICC profile is larger than 4 MiB".to_string());
    }
    let options = ParsingOptions {
        max_profile_size: MAX_FITTED_ICC_SIZE as usize + 1,
        ..ParsingOptions::default()
    };
    let profile = ColorProfile::new_from_slice_with_options(bytes, options)
        .map_err(|error| format!("invalid ICC profile: {error}"))?;
    // moxcms reads version 3 as 2.4, so check the major version byte itself.
    // A parsed profile is at least 132 bytes long.
    let major = bytes[8];
    if major != 2 && major != 4 {
        return Err(format!("ICC profile version {major} is not 2 or 4"));
    }
    if profile.color_space != DataColorSpace::Rgb {
        return Err("ICC profile is not an RGB profile".to_string());
    }
    if !matches!(profile.profile_class, ProfileClass::DisplayDevice | ProfileClass::ColorSpace) {
        return Err("ICC profile class is not display or color space".to_string());
    }
    if profile.pcs != DataColorSpace::Xyz {
        return Err("ICC profile connection space is not XYZ".to_string());
    }
    if has_lut(&profile) {
        return Err("ICC profiles with A2B or B2A lookup tables are not supported".to_string());
    }
    let (Some(red), Some(green), Some(blue)) =
        (&profile.red_trc, &profile.green_trc, &profile.blue_trc)
    else {
        return Err("ICC profile has no rTRC, gTRC, and bTRC tone curves".to_string());
    };
    let unsupported_curve = || "ICC tone curve is not a supported transfer function".to_string();
    let curve = fit_curve(red).ok_or_else(unsupported_curve)?;
    if !curve_matches(green, curve) || !curve_matches(blue, curve) {
        return Err("ICC tone curves differ between channels".to_string());
    }
    let (primaries, named_primaries) = fit_primaries(&profile, major)?;
    let (tf, luminances) = match curve {
        FittedCurve::Function(tf) => (tf, Luminances::for_transfer_function(tf)),
        FittedCurve::Bt1886 { black } => {
            let luminances = Luminances {
                min: black * BT1886_WHITE,
                max: BT1886_WHITE,
                white: BT1886_WHITE,
            };
            // Same ratio as wp_image_description_creator_params_v1.create.
            let lb_over_lw = (luminances.min / luminances.max) as f32;
            (TransferFunction::Bt1886 { lb_over_lw }, luminances)
        }
    };
    Ok(ImageDescriptionParams {
        tf,
        primaries,
        named_primaries,
        luminances,
        target_primaries: primaries,
        target_luminances: (luminances.min, luminances.max),
        max_cll: None,
        max_fall: None,
    })
}

fn has_lut(profile: &ColorProfile) -> bool {
    profile.lut_a_to_b_perceptual.is_some()
        || profile.lut_a_to_b_colorimetric.is_some()
        || profile.lut_a_to_b_saturation.is_some()
        || profile.lut_b_to_a_perceptual.is_some()
        || profile.lut_b_to_a_colorimetric.is_some()
        || profile.lut_b_to_a_saturation.is_some()
}

fn fit_primaries(
    profile: &ColorProfile,
    major: u8,
) -> Result<(Primaries, Option<NamedPrimaries>), String> {
    let to_native = native_adaptation(profile, major)?;
    let red = mul3(to_native, xyz(profile.red_colorant));
    let green = mul3(to_native, xyz(profile.green_colorant));
    let blue = mul3(to_native, xyz(profile.blue_colorant));
    let white =
        [red[0] + green[0] + blue[0], red[1] + green[1] + blue[1], red[2] + green[2] + blue[2]];
    let unusable = || "ICC colorants are missing or unusable".to_string();
    let fitted = Primaries {
        r: xyz_to_xy(red).ok_or_else(unusable)?,
        g: xyz_to_xy(green).ok_or_else(unusable)?,
        b: xyz_to_xy(blue).ok_or_else(unusable)?,
        w: xyz_to_xy(white).ok_or_else(unusable)?,
    };
    if let Some(named) = NAMED
        .into_iter()
        .find(|named| close(named.chromaticities(), fitted))
    {
        return Ok((named.chromaticities(), Some(named)));
    }
    let rounded = Primaries {
        r: round_xy(fitted.r),
        g: round_xy(fitted.g),
        b: round_xy(fitted.b),
        w: round_xy(fitted.w),
    };
    Primaries::from_chromaticities(rounded.r, rounded.g, rounded.b, rounded.w)
        .map(|primaries| (primaries, None))
        .ok_or_else(|| "ICC primaries are unusable".to_string())
}

/// Matrix from the profile's D50-adapted colorants back to the device's own white.
///
/// `chad` is the adaptation the profile maker used, so its inverse undoes it.
/// A version 2 profile without `chad` keeps the real white in `wtpt` and its
/// colorants were Bradford-adapted from it (the LittleCMS reading of display
/// profiles, applied to every version 2 class here). Otherwise the colorants
/// are used as they are. moxcms returns no `chad` for a malformed one.
fn native_adaptation(profile: &ColorProfile, major: u8) -> Result<[[f64; 3]; 3], String> {
    if let Some(chad) = profile.chromatic_adaptation {
        return invert3(chad.v)
            .ok_or_else(|| "ICC chromatic adaptation matrix is singular".to_string());
    }
    if major == 2 {
        if let Some(media) = profile.media_white_point {
            let unusable = || "ICC media white point is unusable".to_string();
            let pcs = xyz_to_xy(PCS_D50).ok_or_else(unusable)?;
            let media = xyz_to_xy(xyz(media)).ok_or_else(unusable)?;
            let matrix = bradford(pcs, media).ok_or_else(unusable)?;
            return Ok([
                [matrix[0][0], matrix[0][1], matrix[0][2]],
                [matrix[1][0], matrix[1][1], matrix[1][2]],
                [matrix[2][0], matrix[2][1], matrix[2][2]],
            ]);
        }
    }
    Ok(IDENTITY)
}

fn xyz(value: Xyzd) -> [f64; 3] {
    [value.x, value.y, value.z]
}

/// CIE 1931 xy of an XYZ value. `None` when `X + Y + Z` is not positive.
fn xyz_to_xy(xyz: [f64; 3]) -> Option<(f64, f64)> {
    let sum = xyz[0] + xyz[1] + xyz[2];
    if !sum.is_finite() || sum <= 1e-9 {
        return None;
    }
    Some((xyz[0] / sum, xyz[1] / sum))
}

/// Rounds to the protocol's 1e-6 chromaticity unit.
fn round_xy((x, y): (f64, f64)) -> (f64, f64) {
    ((x * 1_000_000.0).round() / 1_000_000.0, (y * 1_000_000.0).round() / 1_000_000.0)
}

fn close(named: Primaries, fitted: Primaries) -> bool {
    [(named.r, fitted.r), (named.g, fitted.g), (named.b, fitted.b), (named.w, fitted.w)]
        .into_iter()
        .all(|(left, right)| {
            (left.0 - right.0).abs() <= NAMED_PRIMARIES_TOLERANCE
                && (left.1 - right.1).abs() <= NAMED_PRIMARIES_TOLERANCE
        })
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum FittedCurve {
    Function(TransferFunction),
    /// BT.1886 whose curve starts at `black` (`Lb / Lw`) instead of 0.
    Bt1886 {
        black: f64,
    },
}

/// The first match wins: linear, gamma 2.2, gamma 2.8, sRGB, PQ, a pure
/// power curve (exponent rounded to 1e-4, as `set_tf_power` would give it),
/// then BT.1886 with a raised black. PQ is at least 0.39 away from the
/// others and 0.10 from its best pure power fit, so the order only matters
/// against the power fit, which PQ precedes.
fn fit_curve(curve: &ToneReprCurve) -> Option<FittedCurve> {
    let samples = sample_curve(curve)?;
    let fits_curve =
        |fitted: FittedCurve| max_error(&samples, |x| expected(fitted, x)) <= CURVE_TOLERANCE;
    let fits = |tf: TransferFunction| fits_curve(FittedCurve::Function(tf));
    for tf in [
        TransferFunction::ExtLinear,
        TransferFunction::Gamma22,
        TransferFunction::Gamma28,
        TransferFunction::CompoundPower24,
        TransferFunction::St2084Pq,
    ] {
        if fits(tf) {
            return Some(FittedCurve::Function(tf));
        }
    }
    let middle = samples[CURVE_INTERVALS / 2];
    if middle > 0.0 && middle < 1.0 {
        let eexp = (middle.ln() / 0.5_f64.ln() * 10_000.0).round();
        if (10_000.0..=100_000.0).contains(&eexp) {
            // Same value as transfer_function_from_power(eexp).
            let tf = TransferFunction::Power(eexp as u32 as f32 / 10_000.0);
            if fits(tf) {
                return Some(FittedCurve::Function(tf));
            }
        }
    }
    let black = samples[0];
    if black > 0.0 && black <= MAX_BT1886_BLACK && fits_curve(FittedCurve::Bt1886 { black }) {
        return Some(FittedCurve::Bt1886 { black });
    }
    None
}

/// Whether `curve` is within `CURVE_TOLERANCE` of an already fitted curve.
/// Calibrated profiles have slightly different curves per channel.
fn curve_matches(curve: &ToneReprCurve, fitted: FittedCurve) -> bool {
    sample_curve(curve)
        .is_some_and(|samples| max_error(&samples, |x| expected(fitted, x)) <= CURVE_TOLERANCE)
}

/// The linear value a fitted curve gives for `x`.
fn expected(fitted: FittedCurve, x: f64) -> f64 {
    match fitted {
        FittedCurve::Function(tf) => tf.decode(x),
        FittedCurve::Bt1886 { black } => {
            let tf = TransferFunction::Bt1886 { lb_over_lw: black as f32 };
            black + (1.0 - black) * tf.decode(x)
        }
    }
}

fn sample_curve(curve: &ToneReprCurve) -> Option<Vec<f64>> {
    (0..=CURVE_INTERVALS)
        .map(|index| {
            let x = index as f64 / CURVE_INTERVALS as f64;
            evaluate(curve, x).filter(|y| y.is_finite())
        })
        .collect()
}

fn max_error(samples: &[f64], expected: impl Fn(f64) -> f64) -> f64 {
    samples
        .iter()
        .enumerate()
        .map(|(index, y)| (y - expected(index as f64 / CURVE_INTERVALS as f64)).abs())
        .fold(0.0, f64::max)
}

/// One tone curve value. `curveType` and `parametricCurveType` of ICC.1:2022.
/// moxcms keeps a parametric curve's parameters `g, a, b, c, d, e, f` in that
/// order; the count (1, 3, 4, 5, or 7) gives the function type.
fn evaluate(curve: &ToneReprCurve, x: f64) -> Option<f64> {
    match curve {
        ToneReprCurve::Lut(table) => match table.len() {
            0 => Some(x),
            1 => Some(x.powf(f64::from(table[0]) / 256.0)),
            len => {
                let position = x * (len - 1) as f64;
                let index = (position.floor() as usize).min(len - 2);
                let fraction = position - index as f64;
                let low = f64::from(table[index]);
                let high = f64::from(table[index + 1]);
                Some((low + (high - low) * fraction) / 65535.0)
            }
        },
        ToneReprCurve::Parametric(params) => {
            let p: Vec<f64> = params.iter().map(|&value| f64::from(value)).collect();
            let power = |g: f64, a: f64, b: f64| (a * x + b).max(0.0).powf(g);
            match p.len() {
                1 => Some(x.powf(p[0])),
                3 => {
                    let (g, a, b) = (p[0], p[1], p[2]);
                    if a == 0.0 {
                        return None;
                    }
                    Some(if x >= -b / a { power(g, a, b) } else { 0.0 })
                }
                4 => {
                    let (g, a, b, c) = (p[0], p[1], p[2], p[3]);
                    if a == 0.0 {
                        return None;
                    }
                    Some(if x >= -b / a { power(g, a, b) + c } else { c })
                }
                5 => {
                    let (g, a, b, c, d) = (p[0], p[1], p[2], p[3], p[4]);
                    Some(if x >= d { power(g, a, b) } else { c * x })
                }
                7 => {
                    let (g, a, b, c, d, e, f) = (p[0], p[1], p[2], p[3], p[4], p[5], p[6]);
                    Some(if x >= d { power(g, a, b) + e } else { c * x + f })
                }
                _ => None,
            }
        }
    }
}

/// Small ICC profiles built in memory, for tests.
#[cfg(test)]
pub(crate) mod test_profiles {
    /// One tone curve tag.
    #[derive(Clone)]
    pub(crate) enum Curve {
        /// `curv` with no entries.
        Identity,
        /// `curv` with one u8Fixed8 gamma entry.
        Gamma(f64),
        /// `curv` with a table of u16 entries.
        Table(Vec<u16>),
        /// `para` with a function type and its parameters.
        Parametric(u16, Vec<f64>),
    }

    pub(crate) struct IccBuilder {
        /// Header version field, for example `0x0430_0000`.
        pub(crate) version: u32,
        pub(crate) class: [u8; 4],
        pub(crate) color_space: [u8; 4],
        pub(crate) red: [f64; 3],
        pub(crate) green: [f64; 3],
        pub(crate) blue: [f64; 3],
        pub(crate) white: Option<[f64; 3]>,
        pub(crate) chad: Option<[[f64; 3]; 3]>,
        pub(crate) curve: Curve,
        /// Replaces `curve` for the blue channel only.
        pub(crate) blue_curve: Option<Curve>,
        /// One more raw tag: signature and body.
        pub(crate) extra_tag: Option<([u8; 4], Vec<u8>)>,
    }

    fn s15(value: f64) -> [u8; 4] {
        ((value * 65536.0).round() as i32).to_be_bytes()
    }

    fn xyz_tag(value: [f64; 3]) -> Vec<u8> {
        let mut tag = b"XYZ \0\0\0\0".to_vec();
        for component in value {
            tag.extend_from_slice(&s15(component));
        }
        tag
    }

    fn curve_tag(curve: &Curve) -> Vec<u8> {
        let mut tag = Vec::new();
        match curve {
            Curve::Identity => {
                tag.extend_from_slice(b"curv\0\0\0\0");
                tag.extend_from_slice(&0u32.to_be_bytes());
            }
            Curve::Gamma(gamma) => {
                tag.extend_from_slice(b"curv\0\0\0\0");
                tag.extend_from_slice(&1u32.to_be_bytes());
                tag.extend_from_slice(&((gamma * 256.0).round() as u16).to_be_bytes());
            }
            Curve::Table(values) => {
                tag.extend_from_slice(b"curv\0\0\0\0");
                tag.extend_from_slice(&(values.len() as u32).to_be_bytes());
                for value in values {
                    tag.extend_from_slice(&value.to_be_bytes());
                }
            }
            Curve::Parametric(kind, params) => {
                tag.extend_from_slice(b"para\0\0\0\0");
                tag.extend_from_slice(&kind.to_be_bytes());
                tag.extend_from_slice(&[0, 0]);
                for param in params {
                    tag.extend_from_slice(&s15(*param));
                }
            }
        }
        while tag.len() % 4 != 0 {
            tag.push(0);
        }
        tag
    }

    impl IccBuilder {
        /// ICC v4.3 sRGB display profile: D50-adapted colorants, `chad`, the
        /// IEC 61966-2-1 curve as `para` type 3. Colorants and `chad` are
        /// the sRGB primaries Bradford-adapted from D65 to D50.
        pub(crate) fn srgb_v4() -> Self {
            Self {
                version: 0x0430_0000,
                class: *b"mntr",
                color_space: *b"RGB ",
                red: [0.436041, 0.222485, 0.013920],
                green: [0.385113, 0.716905, 0.097067],
                blue: [0.143046, 0.060610, 0.713913],
                white: Some([0.9642, 1.0, 0.8249]),
                chad: Some([
                    [1.047886, 0.022919, -0.050216],
                    [0.029582, 0.990484, -0.017079],
                    [-0.009252, 0.015073, 0.751678],
                ]),
                curve: Curve::Parametric(
                    3,
                    vec![2.4, 1.0 / 1.055, 0.055 / 1.055, 1.0 / 12.92, 0.04045],
                ),
                blue_curve: None,
                extra_tag: None,
            }
        }

        /// ICC v2.1 sRGB display profile: same colorants, no `chad`, the real
        /// (D65) white in `wtpt`, the curve as a 1024-entry table.
        pub(crate) fn srgb_v2() -> Self {
            let table = (0..1024)
                .map(|index| {
                    let x = index as f64 / 1023.0;
                    let y = if x <= 0.04045 { x / 12.92 } else { ((x + 0.055) / 1.055).powf(2.4) };
                    (y * 65535.0).round() as u16
                })
                .collect();
            Self {
                version: 0x0210_0000,
                white: Some([0.9505, 1.0, 1.089]),
                chad: None,
                curve: Curve::Table(table),
                ..Self::srgb_v4()
            }
        }

        pub(crate) fn build(&self) -> Vec<u8> {
            let blue_curve = self.blue_curve.as_ref().unwrap_or(&self.curve);
            let mut tags: Vec<([u8; 4], Vec<u8>)> = vec![
                (*b"rXYZ", xyz_tag(self.red)),
                (*b"gXYZ", xyz_tag(self.green)),
                (*b"bXYZ", xyz_tag(self.blue)),
                (*b"rTRC", curve_tag(&self.curve)),
                (*b"gTRC", curve_tag(&self.curve)),
                (*b"bTRC", curve_tag(blue_curve)),
            ];
            if let Some(white) = self.white {
                tags.push((*b"wtpt", xyz_tag(white)));
            }
            if let Some(chad) = self.chad {
                let mut tag = b"sf32\0\0\0\0".to_vec();
                for value in chad.into_iter().flatten() {
                    tag.extend_from_slice(&s15(value));
                }
                tags.push((*b"chad", tag));
            }
            if let Some(extra) = &self.extra_tag {
                tags.push(extra.clone());
            }
            let mut out = vec![0u8; 128];
            out[8..12].copy_from_slice(&self.version.to_be_bytes());
            out[12..16].copy_from_slice(&self.class);
            out[16..20].copy_from_slice(&self.color_space);
            out[20..24].copy_from_slice(b"XYZ ");
            out[36..40].copy_from_slice(b"acsp");
            out[68..72].copy_from_slice(&s15(0.9642));
            out[72..76].copy_from_slice(&s15(1.0));
            out[76..80].copy_from_slice(&s15(0.8249));
            out.extend_from_slice(&(tags.len() as u32).to_be_bytes());
            let mut offset = 128 + 4 + 12 * tags.len();
            let mut data: Vec<u8> = Vec::new();
            for (signature, body) in &tags {
                out.extend_from_slice(signature);
                out.extend_from_slice(&(offset as u32).to_be_bytes());
                out.extend_from_slice(&(body.len() as u32).to_be_bytes());
                offset += body.len();
                data.extend_from_slice(body);
            }
            out.extend_from_slice(&data);
            let size = out.len() as u32;
            out[0..4].copy_from_slice(&size.to_be_bytes());
            out
        }
    }
}

#[cfg(test)]
mod tests {
    use {
        super::{
            fit_icc,
            test_profiles::{Curve, IccBuilder},
        },
        crate::color::{Luminances, NamedPrimaries, Primaries, TransferFunction},
    };

    fn with_curve(curve: Curve) -> IccBuilder {
        IccBuilder { curve, ..IccBuilder::srgb_v4() }
    }

    fn tf_of(builder: IccBuilder) -> TransferFunction {
        fit_icc(&builder.build()).unwrap().tf
    }

    #[test]
    fn srgb_v4_profile_is_named_srgb_with_the_srgb_curve() {
        let params = fit_icc(&IccBuilder::srgb_v4().build()).unwrap();
        assert_eq!(params.named_primaries, Some(NamedPrimaries::Srgb));
        assert_eq!(params.primaries, Primaries::SRGB);
        assert_eq!(params.target_primaries, Primaries::SRGB);
        assert_eq!(params.tf, TransferFunction::CompoundPower24);
        assert_eq!(params.luminances, Luminances::SRGB);
        assert_eq!(params.target_luminances, (Luminances::SRGB.min, Luminances::SRGB.max));
        assert_eq!(params.max_cll, None);
        assert_eq!(params.max_fall, None);
    }

    #[test]
    fn srgb_v2_profile_adapts_back_from_its_media_white() {
        let params = fit_icc(&IccBuilder::srgb_v2().build()).unwrap();
        assert_eq!(params.named_primaries, Some(NamedPrimaries::Srgb));
        assert_eq!(params.tf, TransferFunction::CompoundPower24);
    }

    #[test]
    fn a_profile_without_adaptation_keeps_its_d50_white() {
        let builder = IccBuilder { chad: None, ..IccBuilder::srgb_v4() };
        let params = fit_icc(&builder.build()).unwrap();
        assert_eq!(params.named_primaries, None);
        assert!((params.primaries.w.0 - 0.3457).abs() < 0.0005, "{:?}", params.primaries.w);
        assert!((params.primaries.w.1 - 0.3585).abs() < 0.0005, "{:?}", params.primaries.w);
        // Chromaticities are rounded to the protocol unit.
        let micro = params.primaries.r.0 * 1_000_000.0;
        assert!((micro - micro.round()).abs() < 1e-6);
    }

    #[test]
    fn display_p3_colorants_snap_to_display_p3() {
        // Display P3 colorants adapted to D50 with Bradford.
        let builder = IccBuilder {
            red: [0.515119, 0.241189, -0.001050],
            green: [0.291978, 0.692244, 0.041879],
            blue: [0.157103, 0.066567, 0.784071],
            ..IccBuilder::srgb_v4()
        };
        let params = fit_icc(&builder.build()).unwrap();
        assert_eq!(params.named_primaries, Some(NamedPrimaries::DisplayP3));
        assert_eq!(params.primaries, Primaries::DISPLAY_P3);
    }

    #[test]
    fn power_curves_map_to_named_or_power_functions() {
        assert_eq!(tf_of(with_curve(Curve::Identity)), TransferFunction::ExtLinear);
        assert_eq!(tf_of(with_curve(Curve::Gamma(1.0))), TransferFunction::ExtLinear);
        // u8Fixed8 2.2 is 563/256 = 2.19921875, the Adobe RGB exponent.
        assert_eq!(tf_of(with_curve(Curve::Gamma(2.2))), TransferFunction::Gamma22);
        assert_eq!(tf_of(with_curve(Curve::Parametric(0, vec![2.8]))), TransferFunction::Gamma28);
        assert_eq!(
            tf_of(with_curve(Curve::Parametric(0, vec![2.4]))),
            TransferFunction::Power(2.4)
        );
        assert_eq!(
            tf_of(with_curve(Curve::Parametric(0, vec![1.8]))),
            TransferFunction::Power(1.8)
        );
        // u8Fixed8 1.8 is 461/256 = 1.80078125, rounded to the 1e-4 protocol unit.
        assert_eq!(tf_of(with_curve(Curve::Gamma(1.8))), TransferFunction::Power(1.8008));
        let table = (0..256).map(|i| ((i as f64 / 255.0).powf(2.8) * 65535.0).round() as u16);
        assert_eq!(tf_of(with_curve(Curve::Table(table.collect()))), TransferFunction::Gamma28);
    }

    #[test]
    fn a_pq_table_is_st2084_with_pq_luminances() {
        let table = (0..1024)
            .map(|i| {
                let y = TransferFunction::St2084Pq.decode(i as f64 / 1023.0);
                (y * 65535.0).round() as u16
            })
            .collect();
        let params = fit_icc(&with_curve(Curve::Table(table)).build()).unwrap();
        assert_eq!(params.tf, TransferFunction::St2084Pq);
        assert_eq!(params.luminances, Luminances::ST2084_PQ);
        assert_eq!(params.target_luminances, (0.0, 10_000.0));
    }

    #[test]
    fn the_moxcms_bt2020_pq_profile_is_bt2020_pq() {
        let bytes = moxcms::ColorProfile::new_bt2020_pq().encode().unwrap();
        let params = fit_icc(&bytes).unwrap();
        assert_eq!(params.named_primaries, Some(NamedPrimaries::Bt2020));
        assert_eq!(params.tf, TransferFunction::St2084Pq);
    }

    #[test]
    fn a_type_one_curve_with_raised_black_is_bt1886() {
        let black: f64 = 0.001;
        let b = black.powf(1.0 / 2.4);
        let params =
            fit_icc(&with_curve(Curve::Parametric(1, vec![2.4, 1.0 - b, b])).build()).unwrap();
        let TransferFunction::Bt1886 { lb_over_lw } = params.tf else {
            panic!("expected BT.1886, got {:?}", params.tf);
        };
        assert!((f64::from(lb_over_lw) - black).abs() < 1e-4);
        assert!((params.luminances.min - black * 100.0).abs() < 0.01);
        assert_eq!(params.luminances.max, 100.0);
        assert_eq!(params.luminances.white, 100.0);
    }

    #[test]
    fn unsupported_curves_fail() {
        // BT.709 camera curve (para type 3).
        let bt709 =
            Curve::Parametric(3, vec![1.0 / 0.45, 1.0 / 1.099, 0.099 / 1.099, 1.0 / 4.5, 0.081]);
        assert!(fit_icc(&with_curve(bt709).build()).is_err());
        // HLG has no tema transfer function (BT.2100 inverse OETF, scene light).
        let hlg = (0..1024)
            .map(|i| {
                let e = i as f64 / 1023.0;
                let (a, b, c) = (0.17883277, 1.0 - 4.0 * 0.17883277, 0.5599107295);
                let y = if e <= 0.5 { e * e / 3.0 } else { (((e - c) / a).exp() + b) / 12.0 };
                (y * 65535.0).round() as u16
            })
            .collect();
        assert!(fit_icc(&with_curve(Curve::Table(hlg)).build()).is_err());
        // A curve that is not monotonic.
        let table = vec![0, 65535, 0, 65535];
        assert!(fit_icc(&with_curve(Curve::Table(table)).build()).is_err());
    }

    #[test]
    fn a_version_2_color_space_profile_adapts_back_from_its_media_white() {
        let builder = IccBuilder { class: *b"spac", ..IccBuilder::srgb_v2() };
        let params = fit_icc(&builder.build()).unwrap();
        assert_eq!(params.named_primaries, Some(NamedPrimaries::Srgb));
    }

    #[test]
    fn slightly_different_channel_curves_share_the_red_fit() {
        // Blue is gamma 2.21: within the tolerance of red's gamma 2.2.
        let builder = IccBuilder {
            curve: Curve::Parametric(0, vec![2.2]),
            blue_curve: Some(Curve::Parametric(0, vec![2.21])),
            ..IccBuilder::srgb_v4()
        };
        assert_eq!(fit_icc(&builder.build()).unwrap().tf, TransferFunction::Gamma22);
    }

    #[test]
    fn colord_srgb_profile_fits_when_installed() {
        let Ok(bytes) = std::fs::read("/usr/share/color/icc/colord/sRGB.icc") else {
            return;
        };
        let params = fit_icc(&bytes).unwrap();
        assert_eq!(params.named_primaries, Some(NamedPrimaries::Srgb));
        assert_eq!(params.tf, TransferFunction::CompoundPower24);
    }

    #[test]
    fn profiles_above_4_mib_are_not_parsed() {
        let mut bytes = IccBuilder::srgb_v4().build();
        bytes.resize(4 * 1024 * 1024 + 1, 0);
        assert!(fit_icc(&bytes).unwrap_err().contains("4 MiB"));
    }

    #[test]
    fn different_channel_curves_fail() {
        let builder = IccBuilder { blue_curve: Some(Curve::Identity), ..IccBuilder::srgb_v4() };
        assert!(fit_icc(&builder.build()).unwrap_err().contains("differ"));
    }

    #[test]
    fn header_checks_fail_with_unsupported() {
        for version in [0x0300_0000, 0x0500_0000] {
            let builder = IccBuilder { version, ..IccBuilder::srgb_v4() };
            assert!(fit_icc(&builder.build()).is_err(), "version {version:#x}");
        }
        let printer = IccBuilder { class: *b"prtr", ..IccBuilder::srgb_v4() };
        assert!(fit_icc(&printer.build()).unwrap_err().contains("class"));
        let color_space = IccBuilder { class: *b"spac", ..IccBuilder::srgb_v4() };
        assert!(fit_icc(&color_space.build()).is_ok());
        let cmy = IccBuilder { color_space: *b"CMY ", ..IccBuilder::srgb_v4() };
        assert!(fit_icc(&cmy.build()).is_err());
        assert!(fit_icc(b"not an icc profile").is_err());
        assert!(fit_icc(&[0u8; 200]).is_err());
    }

    #[test]
    fn missing_colorants_or_curves_fail() {
        let no_red = IccBuilder { red: [0.0; 3], ..IccBuilder::srgb_v4() };
        assert!(fit_icc(&no_red.build()).is_err());
        let mut bytes = IccBuilder::srgb_v4().build();
        // Rename the rTRC tag so the profile has no red curve.
        let position = bytes
            .windows(4)
            .position(|window| window == b"rTRC")
            .unwrap();
        bytes[position..position + 4].copy_from_slice(b"zzzz");
        assert!(fit_icc(&bytes).unwrap_err().contains("tone curves"));
    }

    #[test]
    fn a_lookup_table_profile_fails() {
        let lut = [&b"mft2\0\0\0\0"[..], &[3, 3, 2, 0], &[0u8; 36], &[0, 2, 0, 2]].concat();
        let mut table = Vec::new();
        // 3 input curves of 2 entries, a 2x2x2 grid of 3 outputs, 3 output curves.
        for _ in 0..3 {
            table.extend_from_slice(&[0u8, 0, 255, 255]);
        }
        table.extend_from_slice(&[0u8; 2 * 3 * 8]);
        for _ in 0..3 {
            table.extend_from_slice(&[0u8, 0, 255, 255]);
        }
        let builder = IccBuilder {
            extra_tag: Some((*b"A2B0", [lut, table].concat())),
            ..IccBuilder::srgb_v4()
        };
        assert!(fit_icc(&builder.build()).unwrap_err().contains("lookup"));
    }
}
```
3. Apply these hunks to `src/color/mod.rs` and `src/color/primaries.rs`
   (`icc` is `pub(crate)` so phase 2's tests can reach `test_profiles`; no
   other plan of this round touches these files):

```diff
--- a/src/color/mod.rs
+++ b/src/color/mod.rs
@@ -2,6 +2,7 @@
 
 mod description;
 pub(crate) mod hdr;
+pub(crate) mod icc;
 mod intent;
 mod luminance;
 mod manager;
@@ -14,6 +15,7 @@
 #[allow(unused_imports)]
 pub use {
     description::{ImageDescription, ImageDescriptionParams},
+    icc::{fit_icc, MAX_FITTED_ICC_SIZE, MAX_ICC_SIZE},
     intent::RenderIntent,
     luminance::Luminances,
     manager::ColorManager,
--- a/src/color/primaries.rs
+++ b/src/color/primaries.rs
@@ -271,7 +271,7 @@
     ]
 }
 
-fn mul3(matrix: [[f64; 3]; 3], vector: [f64; 3]) -> [f64; 3] {
+pub(super) fn mul3(matrix: [[f64; 3]; 3], vector: [f64; 3]) -> [f64; 3] {
     [
         matrix[0][0] * vector[0] + matrix[0][1] * vector[1] + matrix[0][2] * vector[2],
         matrix[1][0] * vector[0] + matrix[1][1] * vector[1] + matrix[1][2] * vector[2],
@@ -281,7 +281,7 @@
 
 /// `None` when a pivot is ~0 or the inverse is non-finite. Dividing by that
 /// pivot would be infinity, which must not enter a color transform.
-fn invert3(matrix: [[f64; 3]; 3]) -> Option<[[f64; 3]; 3]> {
+pub(super) fn invert3(matrix: [[f64; 3]; 3]) -> Option<[[f64; 3]; 3]> {
     let mut rows = [
         [matrix[0][0], matrix[0][1], matrix[0][2], 1.0, 0.0, 0.0],
         [matrix[1][0], matrix[1][1], matrix[1][2], 0.0, 1.0, 0.0],
```

### Tests (in `src/color/icc.rs`, given above)

- `srgb_v4_profile_is_named_srgb_with_the_srgb_curve`: v4 + `chad` sRGB →
  `NamedPrimaries::Srgb`, exact `Primaries::SRGB`, `CompoundPower24`,
  `Luminances::SRGB`, target = primary volume, no cll/fall.
- `srgb_v2_profile_adapts_back_from_its_media_white`: v2 display, D65
  `wtpt`, no `chad`, 1024-entry table → named sRGB, `CompoundPower24`.
- `a_version_2_color_space_profile_adapts_back_from_its_media_white`: same
  with class `spac` → named sRGB.
- `a_profile_without_adaptation_keeps_its_d50_white`: no `chad` on v4 → white
  ≈ (0.3457, 0.3585), not named, coordinates rounded to 1e-6.
- `display_p3_colorants_snap_to_display_p3`.
- `power_curves_map_to_named_or_power_functions`: empty `curv` and gamma 1.0
  → `ExtLinear`; u8Fixed8 2.2 → `Gamma22`; `para` 2.8 → `Gamma28`; `para`
  2.4 → `Power(2.4)`; `para` 1.8 → `Power(1.8)`; u8Fixed8 1.8 → `Power(1.8008)`;
  a 256-entry 2.8 table → `Gamma28`.
- `a_pq_table_is_st2084_with_pq_luminances`: 1024-entry PQ table →
  `St2084Pq`, `Luminances::ST2084_PQ`, target (0, 10000).
- `the_moxcms_bt2020_pq_profile_is_bt2020_pq`: `moxcms::ColorProfile::new_bt2020_pq().encode()`
  → named BT.2020, `St2084Pq`.
- `a_type_one_curve_with_raised_black_is_bt1886`.
- `slightly_different_channel_curves_share_the_red_fit`: red 2.2, blue 2.21
  → `Gamma22`.
- `different_channel_curves_fail`: identity blue curve → error containing "differ".
- `colord_srgb_profile_fits_when_installed`: `/usr/share/color/icc/colord/sRGB.icc`
  (returns early when absent) → named sRGB, `CompoundPower24`.
- `profiles_above_4_mib_are_not_parsed`.
- `unsupported_curves_fail` (BT.709 OETF, HLG table, non-monotonic table).
- `header_checks_fail_with_unsupported` (v3, v5, printer class, CMY, garbage,
  zeros; color-space class accepted).
- `missing_colorants_or_curves_fail`.
- `a_lookup_table_profile_fails` (a minimal `mft2` `A2B0`).

**Done when:** `cargo fmt`, `cargo build` (no new warnings) and `cargo test`
pass; `cargo test color::icc` runs the 17 tests above.

**Commit** (stage only this phase's files by name; message exactly):
```
Fit ICC matrix/TRC profiles onto parametric image descriptions

Add color::fit_icc, which parses a profile with moxcms and maps its
colorants, white point and tone curves onto ImageDescriptionParams, with
named primaries and transfer functions snapped within a tolerance. Profiles
that do not fit return an error message. Nothing calls it yet.
```
Files: `Cargo.toml`, `Cargo.lock`, `src/color/icc.rs`, `src/color/mod.rs`,
`src/color/primaries.rs`.

---

## Phase 2 — `wp_image_description_creator_icc_v1`, async read, `icc_v2_v4`

**Goal:** clients can create image descriptions from ICC files; the file is
read through io_uring and the description completes when the read ends; the
feature is advertised. Behavior change: `create_icc_creator` no longer raises
`unsupported_feature`.

1. Create `src/wayland_objects/color_management/wp_image_description_creator_icc_v1.rs`
   with exactly this content:

```rust
use std::{
    os::fd::{AsFd, AsRawFd, OwnedFd},
    rc::Rc,
    time::Duration,
};

use nix::{
    fcntl::{fcntl, FcntlArg, OFlag},
    sys::{
        stat::fstat,
        timerfd::{ClockId, Expiration, TimerFd, TimerFlags, TimerSetTimeFlags},
    },
    unistd::{lseek, Whence},
};

use crate::{
    clients::{Client, ClientAction, ClientDispatcher, ClientId, RawRequest, Resolved},
    color::{MAX_FITTED_ICC_SIZE, MAX_ICC_SIZE},
    io_uring::{
        model::IoUringAction,
        ring::{ReadWriteCompleted, RingId},
    },
    object::{Object, RequestResult},
    protocol_generated::{
        wp_image_description_creator_icc_v1, wp_image_description_v1, WaylandId,
        WpImageDescriptionCreatorIccV1Id, WpImageDescriptionV1Id,
    },
    runner::Redispatcher,
    state::{GrabbedObject, State},
    wayland_objects::{
        color_management::{
            publish_failed_description,
            wp_image_description_v1::{IccRead, WpImageDescriptionV1},
        },
        wl_display::WlDisplay,
    },
};

/// How long the image description waits for the ICC file read before it fails.
const ICC_READ_TIMEOUT: Duration = Duration::from_secs(2);

/// Collects one ICC file. `create` starts reading it and destroys this object.
#[derive(Debug)]
pub struct WpImageDescriptionCreatorIccV1 {
    id: WpImageDescriptionCreatorIccV1Id,
    version: u32,
    file: Option<IccFile>,
}

/// The validated `set_icc_file` arguments. The fd is read only at `create`.
#[derive(Debug)]
struct IccFile {
    fd: Rc<OwnedFd>,
    offset: u32,
    length: u32,
}

/// Why `set_icc_file` refuses its arguments. Each is one protocol error.
#[derive(Debug, PartialEq, Eq)]
enum FileError {
    BadFd(&'static str),
    BadSize,
    OutOfFile,
}

impl WpImageDescriptionCreatorIccV1 {
    pub(crate) fn new(id: WpImageDescriptionCreatorIccV1Id, version: u32) -> Self {
        Self { id, version, file: None }
    }

    fn violation(
        &self,
        client: &mut Client,
        dispatcher: &mut ClientDispatcher,
        code: wp_image_description_creator_icc_v1::Error,
        message: &str,
    ) {
        client.protocol_violation_disconnect(dispatcher, self.id.into(), code as u32, message);
    }
}

/// `set_icc_file` checks, in this order: size, readable, seekable, regular
/// file, `offset + length` inside the file.
fn check_icc_file(fd: &OwnedFd, offset: u32, length: u32) -> Result<(), FileError> {
    if length == 0 || length > MAX_ICC_SIZE {
        return Err(FileError::BadSize);
    }
    let flags = fcntl(fd.as_fd(), FcntlArg::F_GETFL)
        .map_err(|_| FileError::BadFd("the ICC fd flags cannot be read"))?;
    if OFlag::from_bits_truncate(flags) & OFlag::O_ACCMODE == OFlag::O_WRONLY {
        return Err(FileError::BadFd("the ICC fd is not readable"));
    }
    if lseek(fd.as_fd(), 0, Whence::SeekCur).is_err() {
        return Err(FileError::BadFd("the ICC fd is not seekable"));
    }
    let stat = fstat(fd.as_fd()).map_err(|_| FileError::BadFd("the ICC fd cannot be stat'ed"))?;
    if stat.st_mode & libc::S_IFMT != libc::S_IFREG {
        return Err(FileError::BadFd("the ICC fd is not a regular file"));
    }
    if u64::from(offset) + u64::from(length) > stat.st_size.max(0) as u64 {
        return Err(FileError::OutOfFile);
    }
    Ok(())
}

/// A one-shot timerfd that expires after [`ICC_READ_TIMEOUT`].
fn icc_read_timer() -> nix::Result<TimerFd> {
    let timer =
        TimerFd::new(ClockId::CLOCK_MONOTONIC, TimerFlags::TFD_CLOEXEC | TimerFlags::TFD_NONBLOCK)?;
    timer.set(Expiration::OneShot(ICC_READ_TIMEOUT.into()), TimerSetTimeFlags::empty())?;
    Ok(timer)
}

/// Starts the io_uring read of `file` and of its timeout timer. Each completion
/// closure owns its fd, so neither fd is closed (and its number reused) while
/// the kernel may still use it.
fn start_icc_read(
    dispatcher: &mut ClientDispatcher,
    client_id: ClientId,
    image: Resolved<WpImageDescriptionV1Id>,
    file: IccFile,
    timer: TimerFd,
) -> IccRead {
    let read = IccRead { data_op: RingId::fresh(), timer_op: RingId::fresh() };
    let data_op = read.data_op;
    let fd = file.fd;
    let raw_fd = fd.as_raw_fd();
    dispatcher.dispatch(IoUringAction::Read {
        id: Some(read.data_op),
        fd: raw_fd,
        offset: file.offset as usize,
        length: file.length as usize,
        dispatch_to: Redispatcher::to_instance(
            client_id,
            move |result: std::io::Result<ReadWriteCompleted>| {
                let _keep_open: &Rc<OwnedFd> = &fd;
                ClientAction::IccFileRead {
                    image,
                    op: data_op,
                    result: result.map(|completed| completed.buffer),
                }
            },
        ),
    });
    let timer = Rc::new(timer);
    let raw_timer = timer.as_fd().as_raw_fd();
    dispatcher.dispatch(IoUringAction::Read {
        id: Some(read.timer_op),
        fd: raw_timer,
        offset: 0,
        length: std::mem::size_of::<u64>(),
        dispatch_to: Redispatcher::to_instance(client_id, move |_result| {
            let _keep_open: &Rc<TimerFd> = &timer;
            ClientAction::IccFileTimeout { image, op: data_op }
        }),
    });
    read
}

impl Object for WpImageDescriptionCreatorIccV1 {
    fn id(&self) -> WaylandId {
        self.id.into()
    }

    fn on(
        mut self: GrabbedObject<Self>,
        client: &mut Client,
        state: &mut State,
        req: RawRequest,
        dispatcher: &mut ClientDispatcher,
    ) -> RequestResult {
        use wp_image_description_creator_icc_v1::{Error, Request::*};
        match client.parse::<Self>(req, dispatcher)? {
            SetIccFile { icc_profile, offset, length } => {
                if self.file.is_some() {
                    self.violation(
                        client,
                        dispatcher,
                        Error::AlreadySet,
                        "the ICC file is already set",
                    );
                    return Ok(());
                }
                match check_icc_file(&icc_profile, offset, length) {
                    Ok(()) => self.file = Some(IccFile { fd: icc_profile, offset, length }),
                    Err(FileError::BadFd(message)) => {
                        self.violation(client, dispatcher, Error::BadFd, message);
                    }
                    Err(FileError::BadSize) => self.violation(
                        client,
                        dispatcher,
                        Error::BadSize,
                        "the ICC length is 0 or larger than 32 MiB",
                    ),
                    Err(FileError::OutOfFile) => self.violation(
                        client,
                        dispatcher,
                        Error::OutOfFile,
                        "offset + length exceeds the ICC file size",
                    ),
                }
            }
            Create { image_description } => {
                let Some(file) = self.file.take() else {
                    self.violation(
                        client,
                        dispatcher,
                        Error::IncompleteSet,
                        "the ICC file is not set",
                    );
                    return Ok(());
                };
                if file.length > MAX_FITTED_ICC_SIZE {
                    publish_failed_description(
                        client,
                        state,
                        dispatcher,
                        image_description,
                        self.version,
                        wp_image_description_v1::Cause::Unsupported as u32,
                        "ICC profile is larger than 4 MiB",
                    );
                } else {
                    match icc_read_timer() {
                        Err(errno) => publish_failed_description(
                            client,
                            state,
                            dispatcher,
                            image_description,
                            self.version,
                            wp_image_description_v1::Cause::OperatingSystem as u32,
                            &format!("cannot create the ICC read timer: {errno}"),
                        ),
                        Ok(timer) => {
                            let client_id = client.client_id();
                            let (image, object) = client.insert_object(
                                state,
                                WpImageDescriptionV1::pending_icc(image_description, self.version),
                            );
                            let read = start_icc_read(dispatcher, client_id, image, file, timer);
                            object.set_icc_read(read);
                        }
                    }
                }
                client.delete_id(&WlDisplay::default(), state, dispatcher, self.id.into());
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::{
        fs::OpenOptions,
        os::fd::{AsRawFd, OwnedFd},
    };

    use {
        super::{check_icc_file, FileError},
        crate::test_support::memfd_with_bytes as memfd_with,
    };

    #[test]
    fn a_memfd_inside_its_size_is_accepted() {
        let fd = memfd_with(&[7u8; 100]);
        assert_eq!(check_icc_file(&fd, 0, 100), Ok(()));
        assert_eq!(check_icc_file(&fd, 40, 60), Ok(()));
    }

    #[test]
    fn length_zero_or_above_32_mib_is_bad_size() {
        let fd = memfd_with(&[7u8; 100]);
        assert_eq!(check_icc_file(&fd, 0, 0), Err(FileError::BadSize));
        assert_eq!(check_icc_file(&fd, 0, 32 * 1024 * 1024 + 1), Err(FileError::BadSize));
    }

    #[test]
    fn past_the_end_is_out_of_file_without_overflow() {
        let fd = memfd_with(&[7u8; 100]);
        assert_eq!(check_icc_file(&fd, 41, 60), Err(FileError::OutOfFile));
        assert_eq!(check_icc_file(&fd, u32::MAX, 100), Err(FileError::OutOfFile));
    }

    #[test]
    fn pipes_and_write_only_fds_are_bad_fd() {
        let (reader, _writer) = std::io::pipe().unwrap();
        assert!(matches!(check_icc_file(&OwnedFd::from(reader), 0, 1), Err(FileError::BadFd(_))));
        let fd = memfd_with(&[7u8; 100]);
        let path = format!("/proc/self/fd/{}", fd.as_raw_fd());
        let write_only = OwnedFd::from(OpenOptions::new().write(true).open(path).unwrap());
        assert!(matches!(check_icc_file(&write_only, 0, 1), Err(FileError::BadFd(_))));
    }
}
```
2. Replace the whole content of
   `src/wayland_objects/color_management/wp_image_description_v1.rs` with
   exactly this (it adds `icc_read`, `IccRead`, `IccReadOutcome`,
   `pending_icc`, `set_icc_read`, `finish_icc_read`, `cancel_icc_read`,
   `on_client_disconnect`, and the cancel in `Destroy`; everything else is
   unchanged — if the current file differs from the original this plan read
   in anything else, stop and report):

```rust
use std::rc::Rc;

use crate::{
    clients::{Client, ClientDispatcher, EventWriter, RawRequest},
    color::{fit_icc, ImageDescription},
    io_uring::{model::IoUringAction, ring::RingId},
    object::{Object, RequestResult},
    protocol_generated::{wp_image_description_v1, WaylandId, WpImageDescriptionV1Id},
    state::{GrabbedObject, State},
    wayland_objects::{
        color_management::wp_image_description_info_v1::WpImageDescriptionInfoV1,
        wl_display::WlDisplay,
    },
};

/// One image description. `description == None` means creation failed.
#[derive(Debug)]
pub struct WpImageDescriptionV1 {
    id: WpImageDescriptionV1Id,
    version: u32,
    description: Option<Rc<ImageDescription>>,
    information_allowed: bool,
    ready: bool,
    failure: Option<(u32, String)>,
    /// The ICC file read this description waits for (`create` of an ICC creator).
    icc_read: Option<IccRead>,
}

/// The two io_uring operations of an ICC file read: the data read and the
/// read of its timeout timerfd. Each operation's completion closure owns its fd.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct IccRead {
    pub(crate) data_op: RingId,
    pub(crate) timer_op: RingId,
}

/// How an ICC file read ended.
#[derive(Debug)]
pub(crate) enum IccReadOutcome {
    Data(Box<[u8]>),
    Error(std::io::Error),
    TimedOut,
}

impl WpImageDescriptionV1 {
    pub(crate) fn ready(
        id: WpImageDescriptionV1Id,
        version: u32,
        description: Rc<ImageDescription>,
        information_allowed: bool,
    ) -> Self {
        Self {
            id,
            version,
            description: Some(description),
            information_allowed,
            ready: false,
            failure: None,
            icc_read: None,
        }
    }

    /// An ICC description whose file read is about to start ([`Self::set_icc_read`]).
    /// It is not ready and sends nothing until [`Self::finish_icc_read`].
    pub(crate) fn pending_icc(id: WpImageDescriptionV1Id, version: u32) -> Self {
        Self {
            id,
            version,
            description: None,
            information_allowed: false,
            ready: false,
            failure: None,
            icc_read: None,
        }
    }

    pub(crate) fn set_icc_read(&mut self, read: IccRead) {
        self.icc_read = Some(read);
    }

    /// Ends the ICC read `op`: fits the data and sends `ready2`/`ready` or
    /// `failed`. A completion for another or an already finished read is ignored.
    pub(crate) fn finish_icc_read(
        &mut self,
        state: &mut State,
        dispatcher: &mut ClientDispatcher,
        op: RingId,
        outcome: IccReadOutcome,
    ) {
        let Some(read) = self.icc_read.filter(|read| read.data_op == op) else {
            return;
        };
        self.icc_read = None;
        use wp_image_description_v1::Cause;
        let result = match outcome {
            IccReadOutcome::Data(bytes) => {
                dispatcher.dispatch(IoUringAction::Cancel { target: read.timer_op });
                fit_icc(&bytes)
                    .map(|params| state.color_manager.intern(params))
                    .map_err(|message| (Cause::Unsupported, message))
            }
            IccReadOutcome::Error(error) => {
                dispatcher.dispatch(IoUringAction::Cancel { target: read.timer_op });
                if error.kind() == std::io::ErrorKind::UnexpectedEof {
                    Err((Cause::Unsupported, "the ICC file ended before offset + length".into()))
                } else {
                    Err((Cause::OperatingSystem, format!("reading the ICC file failed: {error}")))
                }
            }
            IccReadOutcome::TimedOut => {
                dispatcher.dispatch(IoUringAction::Cancel { target: read.data_op });
                Err((Cause::OperatingSystem, "reading the ICC file timed out".to_string()))
            }
        };
        match result {
            Ok(description) => self.description = Some(description),
            Err((cause, message)) => {
                log::debug!("ICC image description failed: {message}");
                self.failure = Some((cause as u32, message));
            }
        }
        self.publish(dispatcher);
    }

    /// Cancels a pending ICC read. Its completions are then ignored, and the
    /// closures that own the fds are dropped with them.
    fn cancel_icc_read(&mut self, dispatcher: &mut ClientDispatcher) {
        if let Some(read) = self.icc_read.take() {
            dispatcher.dispatch(IoUringAction::Cancel { target: read.data_op });
            dispatcher.dispatch(IoUringAction::Cancel { target: read.timer_op });
        }
    }

    pub(crate) fn failed(
        id: WpImageDescriptionV1Id,
        version: u32,
        cause: u32,
        message: &str,
    ) -> Self {
        Self {
            id,
            version,
            description: None,
            information_allowed: false,
            ready: false,
            failure: Some((cause, message.to_string())),
            icc_read: None,
        }
    }

    pub(crate) fn description(&self) -> Option<&Rc<ImageDescription>> {
        self.description.as_ref()
    }

    /// A description a surface may copy. Failed and not-yet-ready objects are `None`.
    pub(crate) fn ready_description(&self) -> Option<Rc<ImageDescription>> {
        self.ready.then(|| self.description.clone()).flatten()
    }

    pub(crate) fn information_allowed(&self) -> bool {
        self.information_allowed
    }

    /// Send `ready`, `ready2`, or `failed`. A v1 id that does not fit in 32 bits fails.
    pub(crate) fn publish(&mut self, dispatcher: &mut ClientDispatcher) {
        let Some(description) = self.description.clone() else {
            let (cause, message) = self.failure.clone().unwrap_or((
                wp_image_description_v1::Cause::Unsupported as u32,
                "failed".to_string(),
            ));
            self.send_event(
                wp_image_description_v1::Event::Failed { cause, msg: message },
                dispatcher,
            );
            return;
        };
        match ready_wire(self.version, description.id()) {
            ReadyWire::LowVersion => {
                self.description = None;
                self.ready = false;
                self.send_event(
                    wp_image_description_v1::Event::Failed {
                        cause: wp_image_description_v1::Cause::LowVersion as u32,
                        msg: "image description id does not fit in 32 bits".to_string(),
                    },
                    dispatcher,
                );
            }
            ReadyWire::Ready(identity) => {
                self.ready = true;
                self.send_event(wp_image_description_v1::Event::Ready { identity }, dispatcher);
            }
            ReadyWire::Ready2 { hi, lo } => {
                self.ready = true;
                self.send_event(
                    wp_image_description_v1::Event::Ready2 { identity_hi: hi, identity_lo: lo },
                    dispatcher,
                );
            }
        }
    }
}

enum ReadyWire {
    Ready(u32),
    Ready2 { hi: u32, lo: u32 },
    LowVersion,
}

/// v1 sends `ready`. An id that does not fit in 32 bits fails with `low_version`.
/// v2 and later send `ready2`.
fn ready_wire(version: u32, identity: u64) -> ReadyWire {
    if version < wp_image_description_v1::READY2_SINCE {
        if identity > u64::from(u32::MAX) {
            ReadyWire::LowVersion
        } else {
            ReadyWire::Ready(identity as u32)
        }
    } else {
        ReadyWire::Ready2 { hi: (identity >> 32) as u32, lo: identity as u32 }
    }
}

impl Object for WpImageDescriptionV1 {
    fn id(&self) -> WaylandId {
        self.id.into()
    }

    fn on_client_disconnect(
        &mut self,
        _client: &mut Client,
        _state: &mut State,
        dispatcher: &mut ClientDispatcher,
    ) {
        self.cancel_icc_read(dispatcher);
    }

    fn on(
        mut self: GrabbedObject<Self>,
        client: &mut Client,
        state: &mut State,
        req: RawRequest,
        dispatcher: &mut ClientDispatcher,
    ) -> RequestResult {
        use wp_image_description_v1::Request::*;
        match client.parse::<Self>(req, dispatcher)? {
            Destroy => {
                self.cancel_icc_read(dispatcher);
                client.delete_id(&WlDisplay::default(), state, dispatcher, self.id.into());
            }
            GetInformation { information } => {
                if !self.ready || self.description.is_none() {
                    client.send_protocol_error(
                        dispatcher,
                        self.id.into(),
                        wp_image_description_v1::Error::NotReady as u32,
                        "wp_image_description_v1 is not ready",
                    );
                    return Ok(());
                }
                if !self.information_allowed {
                    client.send_protocol_error(
                        dispatcher,
                        self.id.into(),
                        wp_image_description_v1::Error::NoInformation as u32,
                        "get_information is not allowed for this image description",
                    );
                    return Ok(());
                }
                let description = self.description.clone().expect("ready descriptions exist");
                let info = WpImageDescriptionInfoV1::new(information, self.version);
                info.send_description(&description, dispatcher);
                client.insert_object(state, info);
                client.delete_id(&WlDisplay::default(), state, dispatcher, information.into());
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::{ready_wire, ReadyWire};

    #[test]
    fn ready_event_shape_follows_the_bind_version() {
        assert!(matches!(ready_wire(1, 7), ReadyWire::Ready(7)));
        assert!(matches!(ready_wire(1, u64::from(u32::MAX)), ReadyWire::Ready(u32::MAX)));
        assert!(matches!(ready_wire(1, u64::from(u32::MAX) + 1), ReadyWire::LowVersion));
        assert!(matches!(ready_wire(2, (1u64 << 32) | 9), ReadyWire::Ready2 { hi: 1, lo: 9 }));
        assert!(matches!(ready_wire(3, 4), ReadyWire::Ready2 { hi: 0, lo: 4 }));
    }
}
```
3. `src/wayland_objects/color_management/mod.rs`: after the line
   `pub mod wp_color_manager_v1;` add the line
   `pub mod wp_image_description_creator_icc_v1;`.
4. `src/wayland_objects/mod.rs`:
   - delete the single line
     `    { wp_image_description_creator_icc_v1, WpImageDescriptionCreatorIccV1 },`
     inside the `fake_obj! { … }` block (leave every other line of the block);
   - insert this block right before the line
     `pub mod wp_image_description_creator_params_v1 {`:
     ```rust
     pub mod wp_image_description_creator_icc_v1 {
         pub use super::color_management::wp_image_description_creator_icc_v1::*;
     }
     ```
5. `src/clients.rs`:
   - in `pub enum ClientAction`, insert right before the doc comment
     `/// The acquire wait of a queue head of one of this client's surfaces ended.`
     (which precedes `AcquireWaitDone {`):
     ```rust
     /// The io_uring read of an ICC file for `image` ended (`op` is the read).
     IccFileRead {
         image: Resolved<crate::protocol_generated::WpImageDescriptionV1Id>,
         op: crate::io_uring::ring::RingId,
         result: std::io::Result<Box<[u8]>>,
     },
     /// The timeout of the ICC file read `op` for `image` fired.
     IccFileTimeout {
         image: Resolved<crate::protocol_generated::WpImageDescriptionV1Id>,
         op: crate::io_uring::ring::RingId,
     },
     ```
   - in `impl Model for Client`, `fn process`, in the `match action`, insert
     right before the arm `AcquireWaitDone { surface, waiter_id, failed } => {`:
     ```rust
     IccFileRead { image, op, result } => {
         if let Some(mut image) = image.try_grab(state) {
             let outcome = match result {
                 Ok(bytes) => {
                     crate::wayland_objects::wp_image_description_v1::IccReadOutcome::Data(
                         bytes,
                     )
                 }
                 Err(error) => {
                     crate::wayland_objects::wp_image_description_v1::IccReadOutcome::Error(
                         error,
                     )
                 }
             };
             image.finish_icc_read(state, &mut dispatcher, op, outcome);
         }
     }
     IccFileTimeout { image, op } => {
         if let Some(mut image) = image.try_grab(state) {
             image.finish_icc_read(
                 state,
                 &mut dispatcher,
                 op,
                 crate::wayland_objects::wp_image_description_v1::IccReadOutcome::TimedOut,
             );
         }
     }
     ```
6. `src/test_support.rs`: append at the end of the file:
   ```rust

   /// A memfd holding `bytes`, for requests that take a file fd.
   pub fn memfd_with_bytes(bytes: &[u8]) -> std::os::fd::OwnedFd {
       use std::{
           io::Write,
           os::fd::{FromRawFd, OwnedFd},
       };
       let raw = unsafe { libc::memfd_create(c"tema-test".as_ptr(), libc::MFD_CLOEXEC) };
       assert!(raw >= 0, "memfd_create failed: {}", std::io::Error::last_os_error());
       let mut file = std::fs::File::from(unsafe { OwnedFd::from_raw_fd(raw) });
       file.write_all(bytes).unwrap();
       OwnedFd::from(file)
   }
   ```
7. Apply these hunks to `wp_color_manager_v1.rs` (advertise `IccV2V4`,
   replace the `CreateIccCreator` arm, delete `WpColorManagerV1::unsupported`)
   and to `color_management/tests.rs` (update the two capability tests,
   replace `icc_creator_is_unsupported_and_creates_nothing` with the new
   helpers and tests). No other plan of this round touches these two files:

```diff
--- a/src/wayland_objects/color_management/wp_color_manager_v1.rs
+++ b/src/wayland_objects/color_management/wp_color_manager_v1.rs
@@ -14,6 +14,7 @@
             wp_color_management_output_v1::WpColorManagementOutputV1,
             wp_color_management_surface_feedback_v1::WpColorManagementSurfaceFeedbackV1,
             wp_color_management_surface_v1::WpColorManagementSurfaceV1,
+            wp_image_description_creator_icc_v1::WpImageDescriptionCreatorIccV1,
             wp_image_description_creator_params_v1::WpImageDescriptionCreatorParamsV1,
         },
         wl_display::WlDisplay,
@@ -71,6 +72,7 @@
             );
         }
         for feature in [
+            IccV2V4,
             Parametric,
             SetPrimaries,
             SetTfPower,
@@ -124,15 +126,6 @@
         self.send_event(Done, dispatcher);
     }
 
-    fn unsupported(&self, client: &Client, dispatcher: &mut ClientDispatcher, message: &str) {
-        client.send_protocol_error(
-            dispatcher,
-            self.id.into(),
-            wp_color_manager_v1::Error::UnsupportedFeature as u32,
-            message,
-        );
-    }
-
     fn publish_prebuilt(
         &self,
         client: &mut Client,
@@ -202,8 +195,8 @@
                 let object = client.resolve(id, state).unwrap();
                 surface.grab(state).add_color_feedback(object, preferred);
             }
-            CreateIccCreator { .. } => {
-                self.unsupported(client, dispatcher, "ICC image descriptions are not supported");
+            CreateIccCreator { obj } => {
+                client.insert_object(state, WpImageDescriptionCreatorIccV1::new(obj, self.version));
             }
             CreateParametricCreator { obj } => {
                 client.insert_object(
--- a/src/wayland_objects/color_management/tests.rs
+++ b/src/wayland_objects/color_management/tests.rs
@@ -1,24 +1,35 @@
-use std::rc::Rc;
+use std::{
+    collections::VecDeque,
+    os::fd::{AsRawFd, OwnedFd, RawFd},
+    rc::Rc,
+};
 
 use crate::{
-    clients::{Client, ClientManagerAction, RawEvent},
-    color::{ImageDescription, RenderIntent, TransferFunction},
+    clients::{
+        Arguments, Client, ClientAction, ClientManagerAction, RawEvent, RawRequest, Resolved,
+    },
+    color::{
+        icc::test_profiles::{Curve, IccBuilder},
+        ImageDescription, RenderIntent, TransferFunction,
+    },
     drm::ARGB8888,
     globals::{Global, Globals},
-    io_uring::model::IoUringAction,
+    io_uring::{model::IoUringAction, ring::RingId},
     object::{IdToObject, Object, RequestResult},
     protocol_generated::{
         wp_color_management_surface_feedback_v1, wp_color_management_surface_v1,
-        wp_color_manager_v1, wp_image_description_creator_params_v1, wp_image_description_v1,
-        Constants, NewId, WaylandId, WlBufferId, WlOutputId, WlSubsurfaceId, WlSurfaceId,
+        wp_color_manager_v1, wp_image_description_creator_icc_v1,
+        wp_image_description_creator_params_v1, wp_image_description_v1, Constants, NewId,
+        WaylandId, WlBufferId, WlOutputId, WlSubsurfaceId, WlSurfaceId,
         WpColorManagementOutputV1Id, WpColorManagementSurfaceFeedbackV1Id,
         WpColorManagementSurfaceV1Id, WpColorManagerV1Id, WpImageDescriptionCreatorIccV1Id,
         WpImageDescriptionCreatorParamsV1Id, WpImageDescriptionInfoV1Id,
         WpImageDescriptionReferenceV1Id, WpImageDescriptionV1Id,
     },
-    runner::Dispatcher,
+    runner::{Dispatcher, Model},
     test_support::{
-        state_for_tests, test_client_and_dispatcher, test_output_drm1, test_output_drm1_crtc,
+        memfd_with_bytes, state_for_tests, test_client_and_dispatcher, test_output_drm1,
+        test_output_drm1_crtc,
     },
     wayland_objects::{
         color_management::{
@@ -83,6 +94,32 @@
         )
     }
 
+    /// Like `dispatch`, with one fd in the request's fd queue.
+    fn dispatch_with_fd<K>(
+        &mut self,
+        id: K,
+        opcode: u16,
+        args: &[u32],
+        fd: OwnedFd,
+    ) -> RequestResult
+    where
+        K: IdToObject + Copy + Into<WaylandId>,
+        K::Object: Object,
+    {
+        let wire: WaylandId = id.into();
+        let mut fds = VecDeque::from([fd]);
+        let mut client_dispatcher = self.client.test_dispatcher(&mut self.dispatcher);
+        client_dispatcher.set_requester_object_id_for_tests(wire);
+        let object = self.client.grab_object(id, &mut self.state);
+        let request = RawRequest {
+            object_id: u32::from(wire),
+            request_id: opcode,
+            arguments: Arguments::from_words(args.iter().copied().collect()),
+            fds: Some(&mut fds),
+        };
+        object.on(&mut self.client, &mut self.state, request, &mut client_dispatcher)
+    }
+
     fn events(&self) -> Vec<Wire> {
         let mut events = Vec::new();
         self.dispatcher
@@ -218,7 +255,7 @@
     session.bind(8, 3);
     let manager = 8;
     assert_eq!(codes(&session, manager, 0), vec![0, 1, 4, 5]);
-    assert_eq!(codes(&session, manager, 1), vec![1, 2, 3, 4, 5, 6, 7, 8]);
+    assert_eq!(codes(&session, manager, 1), vec![0, 1, 2, 3, 4, 5, 6, 7, 8]);
     assert_eq!(codes(&session, manager, 2), vec![1, 2, 3, 4, 5, 6, 7, 11, 12, 14]);
     assert_eq!(codes(&session, manager, 3), (1..=10).collect::<Vec<_>>());
     assert_eq!(*session.opcodes(manager).last().unwrap(), 4);
@@ -231,30 +268,377 @@
     let mut session = Session::new();
     session.bind(8, 1);
     assert_eq!(codes(&session, 8, 0), vec![0, 1, 4]);
-    assert_eq!(codes(&session, 8, 1), vec![1, 2, 3, 4, 5, 6, 7]);
+    assert_eq!(codes(&session, 8, 1), vec![0, 1, 2, 3, 4, 5, 6, 7]);
     assert_eq!(codes(&session, 8, 2), vec![1, 2, 3, 4, 5, 6, 7, 9, 10, 11, 12]);
     assert_eq!(*session.opcodes(8).last().unwrap(), 4);
 }
 
+/// Creates ICC creator `creator` on manager 8 and sends `set_icc_file`.
+fn icc_creator_with_file(
+    session: &mut Session,
+    creator: u32,
+    fd: OwnedFd,
+    offset: u32,
+    length: u32,
+) -> WpImageDescriptionCreatorIccV1Id {
+    let manager = WpColorManagerV1Id::from(8);
+    session.dispatch(manager, 4, &[creator]).unwrap();
+    let creator = WpImageDescriptionCreatorIccV1Id::from(creator);
+    session
+        .dispatch_with_fd(creator, 1, &[offset, length], fd)
+        .unwrap();
+    creator
+}
+
+/// A fresh v3 session whose ICC creator 30 got `set_icc_file(fd, offset, length)`.
+fn icc_error(fd: OwnedFd, offset: u32, length: u32) -> Session {
+    let mut session = Session::new();
+    session.bind(8, 3);
+    icc_creator_with_file(&mut session, 30, fd, offset, length);
+    session
+}
+
+/// One queued `IoUringAction::Read`.
+#[derive(Clone, Copy)]
+struct QueuedRead {
+    op: RingId,
+    fd: RawFd,
+    offset: usize,
+    length: usize,
+}
+
+fn queued_reads(session: &Session) -> Vec<QueuedRead> {
+    let mut reads = Vec::new();
+    session
+        .dispatcher
+        .test_for_each_queued_action::<IoUringAction>(|action| {
+            if let IoUringAction::Read { id: Some(op), fd, offset, length, .. } = action {
+                reads.push(QueuedRead { op: *op, fd: *fd, offset: *offset, length: *length });
+            }
+        });
+    reads
+}
+
+fn queued_cancels(session: &Session) -> Vec<RingId> {
+    let mut cancels = Vec::new();
+    session
+        .dispatcher
+        .test_for_each_queued_action::<IoUringAction>(|action| {
+            if let IoUringAction::Cancel { target } = action {
+                cancels.push(*target);
+            }
+        });
+    cancels
+}
+
+/// The data read and the timer read the last `create` queued, in that order.
+fn last_icc_read(session: &Session) -> (QueuedRead, QueuedRead) {
+    let reads = queued_reads(session);
+    let [.., data, timer] = reads[..] else {
+        panic!("no ICC read was queued");
+    };
+    assert_eq!(timer.length, 8);
+    (data, timer)
+}
+
+/// What the io_uring read of `read` returns: `UnexpectedEof` when the file is short.
+fn perform_read(read: QueuedRead) -> std::io::Result<Box<[u8]>> {
+    let mut bytes = vec![0u8; read.length];
+    let done = unsafe {
+        libc::pread(read.fd, bytes.as_mut_ptr().cast(), read.length, read.offset as libc::off_t)
+    };
+    if done < 0 {
+        return Err(std::io::Error::last_os_error());
+    }
+    if done as usize != read.length {
+        return Err(std::io::ErrorKind::UnexpectedEof.into());
+    }
+    Ok(bytes.into_boxed_slice())
+}
+
+fn image_resolved(session: &Session, image: u32) -> Resolved<WpImageDescriptionV1Id> {
+    session
+        .client
+        .resolve(WpImageDescriptionV1Id::from(image), &session.state)
+        .unwrap()
+}
+
+fn process(session: &mut Session, action: ClientAction) {
+    session
+        .client
+        .process(&mut session.state, action, &mut session.dispatcher)
+        .unwrap();
+}
+
+/// Performs the last queued ICC data read and delivers its completion for `image`.
+fn finish_icc_read(session: &mut Session, image: u32) {
+    let (data, _) = last_icc_read(session);
+    let image = image_resolved(session, image);
+    let result = perform_read(data);
+    process(session, ClientAction::IccFileRead { image, op: data.op, result });
+}
+
+/// Sends a whole profile through a new ICC creator, `create`s image `image`
+/// and completes the read.
+fn icc_description(session: &mut Session, creator: u32, image: u32, profile: &[u8]) {
+    let length = profile.len() as u32;
+    let creator = icc_creator_with_file(session, creator, memfd_with_bytes(profile), 0, length);
+    session.dispatch(creator, 0, &[image]).unwrap();
+    assert!(session.opcodes(image).is_empty(), "nothing is sent before the read ends");
+    finish_icc_read(session, image);
+}
+
+fn failure_cause(session: &Session, image: u32) -> Vec<u32> {
+    session
+        .events()
+        .into_iter()
+        .filter(|event| event.object == image && event.opcode == 0)
+        .map(|event| event.args[0])
+        .collect()
+}
+
 #[test]
-fn icc_creator_is_unsupported_and_creates_nothing() {
+fn icc_srgb_profile_is_ready_and_shares_the_parametric_identity() {
     let mut session = Session::new();
     session.bind(8, 3);
     let manager = WpColorManagerV1Id::from(8);
-    let before = session.errors().len();
-    session.dispatch(manager, 4, &[23]).unwrap();
-    assert_eq!(session.errors().len(), before + 1);
+    parametric(
+        &mut session,
+        manager,
+        WpImageDescriptionV1Id::from(20),
+        COMPOUND_TF,
+        SRGB_PRIMARIES,
+    );
+    icc_description(&mut session, 30, 31, &IccBuilder::srgb_v4().build());
+    assert_eq!(session.opcodes(31), vec![2]);
+    assert_eq!(session.identity(31), session.identity(20));
+    assert!(!session
+        .client
+        .contains_object(WpImageDescriptionCreatorIccV1Id::from(30), &session.state));
+    assert!(session.errors().is_empty());
+    // The data read finished, so only its timer is cancelled.
+    let (data, timer) = last_icc_read(&session);
+    assert_eq!(queued_cancels(&session), vec![timer.op]);
+    assert_eq!((data.offset, data.length), (0, IccBuilder::srgb_v4().build().len()));
+
+    // A v2 profile with a sampled curve fits the same description.
+    icc_description(&mut session, 40, 41, &IccBuilder::srgb_v2().build());
+    assert_eq!(session.identity(41), session.identity(20));
+
+    // ICC descriptions do not allow get_information.
+    session
+        .dispatch(WpImageDescriptionV1Id::from(31), 1, &[50])
+        .unwrap();
+    assert_eq!(
+        session.errors().last().copied(),
+        Some((31, wp_image_description_v1::Error::NoInformation as u32))
+    );
+}
+
+#[test]
+fn a_pending_icc_description_is_not_ready() {
+    let mut session = Session::new();
+    session.bind(8, 3);
+    let profile = IccBuilder::srgb_v4().build();
+    let creator = icc_creator_with_file(
+        &mut session,
+        30,
+        memfd_with_bytes(&profile),
+        0,
+        profile.len() as u32,
+    );
+    session.dispatch(creator, 0, &[31]).unwrap();
+    assert!(!session
+        .client
+        .contains_object(WpImageDescriptionCreatorIccV1Id::from(30), &session.state));
+    session
+        .dispatch(WpImageDescriptionV1Id::from(31), 1, &[50])
+        .unwrap();
     assert_eq!(
         session.errors().last().copied(),
-        Some((8, wp_color_manager_v1::Error::UnsupportedFeature as u32))
+        Some((31, wp_image_description_v1::Error::NotReady as u32))
+    );
+}
+
+#[test]
+fn icc_data_is_read_at_the_offset() {
+    let mut session = Session::new();
+    session.bind(8, 3);
+    let profile = IccBuilder { curve: Curve::Gamma(2.2), ..IccBuilder::srgb_v4() }.build();
+    let mut file = vec![0xAA; 16];
+    file.extend_from_slice(&profile);
+    file.extend_from_slice(&[0xBB; 8]);
+    let creator =
+        icc_creator_with_file(&mut session, 30, memfd_with_bytes(&file), 16, profile.len() as u32);
+    session.dispatch(creator, 0, &[31]).unwrap();
+    let (data, _) = last_icc_read(&session);
+    assert_eq!((data.offset, data.length), (16, profile.len()));
+    finish_icc_read(&mut session, 31);
+    assert_eq!(session.opcodes(31), vec![2]);
+    let description = session.description(WpImageDescriptionV1Id::from(31));
+    assert_eq!(description.transfer_function(), TransferFunction::Gamma22);
+    assert_eq!(description.id(), session.state.color_manager.srgb_gamma22().id());
+}
+
+#[test]
+fn an_unfitting_icc_profile_fails_with_unsupported() {
+    let mut session = Session::new();
+    session.bind(8, 3);
+    let printer = IccBuilder { class: *b"prtr", ..IccBuilder::srgb_v4() }.build();
+    icc_description(&mut session, 30, 31, &printer);
+    assert_eq!(session.opcodes(31), vec![0]);
+    assert_eq!(
+        failure_cause(&session, 31),
+        vec![wp_image_description_v1::Cause::Unsupported as u32]
     );
+    assert!(!session.closed());
+    // The failed object can only be destroyed.
+    session
+        .dispatch(WpImageDescriptionV1Id::from(31), 0, &[])
+        .unwrap();
     assert!(!session
         .client
-        .contains_object(WpImageDescriptionCreatorIccV1Id::from(23), &session.state));
+        .contains_object(WpImageDescriptionV1Id::from(31), &session.state));
+}
+
+#[test]
+fn an_icc_profile_above_4_mib_fails_without_a_read() {
+    let mut session = Session::new();
+    session.bind(8, 3);
+    let length = 4 * 1024 * 1024 + 1;
+    let creator = icc_creator_with_file(
+        &mut session,
+        30,
+        memfd_with_bytes(&vec![0; length]),
+        0,
+        length as u32,
+    );
+    session.dispatch(creator, 0, &[31]).unwrap();
+    assert!(queued_reads(&session).is_empty());
+    assert_eq!(
+        failure_cause(&session, 31),
+        vec![wp_image_description_v1::Cause::Unsupported as u32]
+    );
+    assert!(!session.closed());
+}
+
+#[test]
+fn icc_creator_protocol_errors_disconnect() {
+    use wp_image_description_creator_icc_v1::Error;
+    let profile = IccBuilder::srgb_v4().build();
+    let length = profile.len() as u32;
+
+    let mut session = Session::new();
+    session.bind(8, 3);
+    session
+        .dispatch(WpColorManagerV1Id::from(8), 4, &[30])
+        .unwrap();
+    session
+        .dispatch(WpImageDescriptionCreatorIccV1Id::from(30), 0, &[31])
+        .unwrap();
+    assert_eq!(session.errors(), vec![(30, Error::IncompleteSet as u32)]);
+    assert!(session.closed());
+
+    let mut session = icc_error(memfd_with_bytes(&profile), 0, length);
+    session
+        .dispatch_with_fd(
+            WpImageDescriptionCreatorIccV1Id::from(30),
+            1,
+            &[0, length],
+            memfd_with_bytes(&profile),
+        )
+        .unwrap();
+    assert_eq!(session.errors(), vec![(30, Error::AlreadySet as u32)]);
+    assert!(session.closed());
+
+    let session = icc_error(memfd_with_bytes(&profile), 0, 0);
+    assert_eq!(session.errors(), vec![(30, Error::BadSize as u32)]);
+    assert!(session.closed());
+
+    let session = icc_error(memfd_with_bytes(&profile), 0, 32 * 1024 * 1024 + 1);
+    assert_eq!(session.errors(), vec![(30, Error::BadSize as u32)]);
+
+    let (reader, _writer) = std::io::pipe().unwrap();
+    let session = icc_error(OwnedFd::from(reader), 0, length);
+    assert_eq!(session.errors(), vec![(30, Error::BadFd as u32)]);
+    assert!(session.closed());
+
+    let session = icc_error(memfd_with_bytes(&profile), 1, length);
+    assert_eq!(session.errors(), vec![(30, Error::OutOfFile as u32)]);
+    assert!(session.closed());
+}
+
+#[test]
+fn an_icc_file_truncated_before_the_read_fails_with_unsupported() {
+    let profile = IccBuilder::srgb_v4().build();
+    let fd = memfd_with_bytes(&profile);
+    let keep = fd.try_clone().unwrap();
+    let mut session = icc_error(fd, 0, profile.len() as u32);
+    session
+        .dispatch(WpImageDescriptionCreatorIccV1Id::from(30), 0, &[31])
+        .unwrap();
+    assert_eq!(unsafe { libc::ftruncate(keep.as_raw_fd(), 10) }, 0);
+    finish_icc_read(&mut session, 31);
+    assert_eq!(
+        failure_cause(&session, 31),
+        vec![wp_image_description_v1::Cause::Unsupported as u32]
+    );
+    assert!(session.errors().is_empty());
     assert!(!session.closed());
 }
 
 #[test]
+fn an_icc_read_timeout_fails_and_cancels_the_read() {
+    let mut session = Session::new();
+    session.bind(8, 3);
+    let profile = IccBuilder::srgb_v4().build();
+    let creator = icc_creator_with_file(
+        &mut session,
+        30,
+        memfd_with_bytes(&profile),
+        0,
+        profile.len() as u32,
+    );
+    session.dispatch(creator, 0, &[31]).unwrap();
+    let (data, _) = last_icc_read(&session);
+    let image = image_resolved(&session, 31);
+    process(&mut session, ClientAction::IccFileTimeout { image, op: data.op });
+    assert_eq!(
+        failure_cause(&session, 31),
+        vec![wp_image_description_v1::Cause::OperatingSystem as u32]
+    );
+    assert_eq!(queued_cancels(&session), vec![data.op]);
+    // A completion that arrives after the timeout is ignored.
+    let result = perform_read(data);
+    process(&mut session, ClientAction::IccFileRead { image, op: data.op, result });
+    assert_eq!(session.opcodes(31), vec![0]);
+}
+
+#[test]
+fn destroying_a_pending_icc_description_cancels_its_reads() {
+    let mut session = Session::new();
+    session.bind(8, 3);
+    let profile = IccBuilder::srgb_v4().build();
+    let creator = icc_creator_with_file(
+        &mut session,
+        30,
+        memfd_with_bytes(&profile),
+        0,
+        profile.len() as u32,
+    );
+    session.dispatch(creator, 0, &[31]).unwrap();
+    let (data, timer) = last_icc_read(&session);
+    let image = image_resolved(&session, 31);
+    session
+        .dispatch(WpImageDescriptionV1Id::from(31), 0, &[])
+        .unwrap();
+    assert_eq!(queued_cancels(&session), vec![data.op, timer.op]);
+    let result = perform_read(data);
+    process(&mut session, ClientAction::IccFileRead { image, op: data.op, result });
+    assert!(session.opcodes(31).is_empty());
+}
+
+#[test]
 fn requests_from_a_lower_bind_version_disconnect() {
     let mut session = Session::new();
     session.bind(8, 1);
```
8. `ARCHITECTURE.md`: append at the end of the file the section below, as
   `## N. ICC image descriptions` where **N is the highest existing
   `## <number>.` heading number plus 1** (29 today; content-type adds 30
   before this plan runs, so expect 31):

```markdown
## N. ICC image descriptions

`wp_color_manager_v1` advertises `icc_v2_v4`. tema has no ICC transform pipeline: `wp_image_description_creator_icc_v1` fits the profile onto the same parametric description the params creator builds (`color::fit_icc`, `src/color/icc.rs`), and the renderers never see an ICC profile.

### Reading the file

`set_icc_file` validates the fd and keeps it: the length must be 1 byte to 32 MiB (`bad_size`), the fd must be readable, seekable and a regular file (`bad_fd`), and `offset + length` must fit in its size (`out_of_file`). `create` destroys the creator at once and leaves the new description pending. It reads the range with an io_uring `Read`, raced against a 2 s timerfd read, so a slow or hostile file (FUSE, NFS) never blocks the event loop. Both completions come back to the client as `ClientAction::IccFileRead` and `ClientAction::IccFileTimeout`, and `WpImageDescriptionV1::finish_icc_read` sends `ready2` or `failed`. Each completion closure owns its fd, so a fd stays open until io_uring has dropped the operation. Destroying the pending description, or disconnecting, cancels both reads. A file that shrank fails with `unsupported`, a read error or the timeout with `operating_system`. Profiles above 4 MiB fail without a read: parsing runs on the event loop, and matrix/TRC profiles are far smaller.

### Fitting

moxcms parses the profile. It must be version 2 or 4, RGB, display or color-space class, XYZ PCS, and matrix/TRC only (any A2B/B2A lookup table fails). The colorants are adapted back from D50 with the inverse of `chad`, or for a version 2 profile without `chad` with Bradford from D50 to `wtpt`. The primaries are their xy and the white point is the xy of their sum. Primaries within 0.002 of a named set become that set; others are rounded to 1e-6. Each tone curve is sampled at 1025 points and matched within 0.002 against linear, gamma 2.2, gamma 2.8, sRGB, PQ, a pure power (exponent rounded to 1e-4), then BT.1886 with a raised black. The red curve is fitted, and green and blue must stay within the same tolerance of that fit. Luminances are the transfer function's defaults. Anything else fails the description with `unsupported` and the reason as the message.

An ICC profile equivalent to a parametric description interns to the same record and gets the same identity. ICC-created descriptions refuse `get_information` (spec), so tema never sends `icc_file`.

### Manual check

Run a client that creates an image description from an sRGB ICC file (for example a test client using `wp_image_description_creator_icc_v1` with `/usr/share/color/icc/colord/sRGB.icc`) and look for `ready2`; `WAYLAND_DEBUG=1` shows the identity, which equals the one for parametric `compound_power_2_4` + `srgb`. A printer profile gets `failed` with cause 1 and the reason.
```

### Tests

In `wp_image_description_creator_icc_v1.rs` (unit, given above):
- `a_memfd_inside_its_size_is_accepted`, `length_zero_or_above_32_mib_is_bad_size`,
  `past_the_end_is_out_of_file_without_overflow` (`offset = u32::MAX`),
  `pipes_and_write_only_fds_are_bad_fd` (a pipe; a memfd reopened write-only
  through `/proc/self/fd`).

In `color_management/tests.rs` (protocol, given in the diff):
- `bind_advertises_version_three_capabilities` / `bind_version_one_advertises_srgb_names_and_not_bt2100`:
  feature codes now start with 0.
- `icc_srgb_profile_is_ready_and_shares_the_parametric_identity`: nothing is
  sent before the read completes; then v4 and v2 sRGB profiles → `ready2`,
  same identity as parametric `compound_power_2_4` + sRGB; the creator is
  gone; only the timer read is cancelled; `get_information` → `no_information`.
- `a_pending_icc_description_is_not_ready`: `get_information` before the
  read completes → `not_ready`.
- `icc_data_is_read_at_the_offset`: the queued read has offset 16 and the
  profile's length → ready, `Gamma22`, identity of `srgb_gamma22()`.
- `an_unfitting_icc_profile_fails_with_unsupported`: printer class → one
  `failed(unsupported)`, client not closed, the failed object can be destroyed.
- `an_icc_profile_above_4_mib_fails_without_a_read`.
- `icc_creator_protocol_errors_disconnect`: `incomplete_set`, `already_set`,
  `bad_size` (0 and 32 MiB + 1), `bad_fd` (pipe), `out_of_file`; each on the
  creator id and each closes the client.
- `an_icc_file_truncated_before_the_read_fails_with_unsupported`.
- `an_icc_read_timeout_fails_and_cancels_the_read`: `IccFileTimeout` →
  `failed(operating_system)`, the data read is cancelled, a late data
  completion is ignored.
- `destroying_a_pending_icc_description_cancels_its_reads`: both reads are
  cancelled and a late completion sends nothing.

**Done when:** `cargo fmt`, `cargo build` (no new warnings) and `cargo test`
pass; `grep -n wp_image_description_creator_icc_v1 src/wayland_objects/mod.rs`
shows only the re-export module, not a `fake_obj!` entry.

**Commit** (stage only this phase's files by name; message exactly):
```
Create image descriptions from ICC files

Implement wp_image_description_creator_icc_v1 and advertise icc_v2_v4. The
fd is validated at set_icc_file and read through io_uring with a 2 s
timeout; the profile is then fitted onto a parametric description, or the
description fails. Clients can now use ICC profiles instead of an error.
```
Files: `src/wayland_objects/color_management/wp_image_description_creator_icc_v1.rs`,
`src/wayland_objects/color_management/wp_image_description_v1.rs`,
`src/wayland_objects/color_management/mod.rs`,
`src/wayland_objects/color_management/wp_color_manager_v1.rs`,
`src/wayland_objects/color_management/tests.rs`, `src/wayland_objects/mod.rs`,
`src/clients.rs`, `src/test_support.rs`, `ARCHITECTURE.md`.

---

## Open questions (implement the DEFAULT; answers may change it later)

- **Q1 — read timeout.** DEFAULT: 2 s, then `failed(operating_system)`.
- **Q2 — LUT profiles.** DEFAULT: any A2B/B2A tag → unsupported. Alternative:
  ignore the LUT and fit the matrix/TRC part when both exist.
- **Q3 — more curves.** Settled by the user: PQ is accepted. BT.709 camera
  curve (colord `Rec709.icc`, moxcms `new_bt2020`) and HLG still fail because
  tema's `TransferFunction` has neither; adding them to the parametric model
  (renderer shaders included) is a separate change.
- **Q4 — `lumi`.** DEFAULT: ignored; SDR luminances from the transfer
  function.
- **Q5 — truncated file.** DEFAULT: `failed(unsupported)` when the read hits
  EOF (the creator is already gone, so `out_of_file` cannot be raised).
- **Q6 — parse size.** DEFAULT: profiles above 4 MiB fail without being read.
- Not verifiable here: the behavior of real clients sending ICC profiles
  (none was run); the io_uring completion closures were not exercised end to
  end (the tests feed `ClientAction`s by hand), only type-checked.
