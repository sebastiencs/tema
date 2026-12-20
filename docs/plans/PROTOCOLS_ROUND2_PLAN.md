# Eight more protocols — index and shared Phase 0

## Goal

Implement in tema:

| Protocol | XML | Interfaces | Plan |
|---|---|---|---|
| single-pixel-buffer | `wayland-protocols/staging/single-pixel-buffer/single-pixel-buffer-v1.xml` (already generated) | `wp_single_pixel_buffer_manager_v1` | `SINGLE_PIXEL_BUFFER_PLAN.md` |
| content-type | `wayland-protocols/staging/content-type/content-type-v1.xml` (already generated) | `wp_content_type_manager_v1`, `wp_content_type_v1` | `CONTENT_TYPE_PLAN.md` |
| pointer-warp | `wayland-protocols/staging/pointer-warp/pointer-warp-v1.xml` | `wp_pointer_warp_v1` | `POINTER_WARP_PLAN.md` |
| wlr-virtual-pointer | `wlr-protocols/unstable/wlr-virtual-pointer-unstable-v1.xml` | `zwlr_virtual_pointer_manager_v1` (v2), `zwlr_virtual_pointer_v1` | `VIRTUAL_POINTER_PLAN.md` |
| xdg-foreign v1 + v2 | `wayland-protocols/unstable/xdg-foreign/xdg-foreign-unstable-v1.xml`, `…-v2.xml` | `zxdg_exporter_v{1,2}`, `zxdg_importer_v{1,2}`, `zxdg_exported_v{1,2}`, `zxdg_imported_v{1,2}` | `XDG_FOREIGN_PLAN.md` |
| color-management ICC | `wayland-protocols/staging/color-management/color-management-v1.xml` (already generated) | `wp_image_description_creator_icc_v1` | `COLOR_ICC_PLAN.md` |
| wlr-output-power-management | `wlr-protocols/unstable/wlr-output-power-management-unstable-v1.xml` | `zwlr_output_power_manager_v1`, `zwlr_output_power_v1` | `OUTPUT_POWER_PLAN.md` |
| wlr-output-management | `wlr-protocols/unstable/wlr-output-management-unstable-v1.xml` | `zwlr_output_manager_v1` (v4), `zwlr_output_head_v1`, `zwlr_output_mode_v1`, `zwlr_output_configuration_v1`, `zwlr_output_configuration_head_v1` | `OUTPUT_MANAGEMENT_PLAN.md` |

XML paths are relative to `/usr/share/`.

## Order

1. **Phase 0 below** (once, before any plan).
2. Then the plans, **one at a time**, in this order (smallest risk first):
   1. `SINGLE_PIXEL_BUFFER_PLAN.md`
   2. `CONTENT_TYPE_PLAN.md`
   3. `POINTER_WARP_PLAN.md`
   4. `VIRTUAL_POINTER_PLAN.md`
   5. `XDG_FOREIGN_PLAN.md`
   6. `COLOR_ICC_PLAN.md`
   7. `OUTPUT_POWER_PLAN.md`
   8. `OUTPUT_MANAGEMENT_PLAN.md` (after `OUTPUT_POWER_PLAN.md`: both change
      whether an output is on, and this plan builds on the power plan's state)

   They are not run in parallel: every plan edits `src/wayland_objects/mod.rs`,
   `src/globals.rs` and the security-context allow-list, and several share
   `src/drm.rs` and the pointer code. Line numbers in later plans are hints
   taken before the earlier plans; search for the named symbol.
3. Inside a plan, do the phases **in order**, tree green (`cargo build` with no
   new warnings, `cargo test`) after each. Commit as soon as a phase's "Done
   when" holds, with the exact message in the **Commit** block that follows it
   (`git commit -F <file>`, so the line breaks survive; no attribution lines).
   Stage only the files the phase changed, by name, never `git add -A`: the
   tree has unrelated untracked files. The pre-commit hook runs
   `cargo fmt -- --check`, so run `cargo fmt` first; never `--no-verify`.

## Rules for the implementer (all plans)

- Every design choice is made in the plans. If a plan is wrong against the code
  (a function moved, a type differs, the described code is not near the hinted
  line), **stop and report** instead of improvising.
- Protocol errors use the spec's enum codes through
  `client.protocol_violation_disconnect(dispatcher, object_id, code as u32, msg)`
  (`src/clients.rs`). Never `-1`, never `IMPLEMENTATION`, unless a plan says so.
- Template for a global + object + tests: `src/wayland_objects/zwp_idle_inhibit_manager_v1.rs`
  and `zwp_idle_inhibitor_v1.rs`.
- Known failing tests in the toolbox, not caused by you: the 10
  `x11::gen::xml::tests` (no `/usr/share/xcb`), and sometimes one
  `xwayland::xwm::selection_tests` test (timing). Any other failure must be
  fixed or reported. If rustc dies with SIGSEGV (a nightly LLVM bug), rerun.

---

## Phase 0 — Codegen for the six new XMLs

**Goal:** the generated types exist and everything compiles with stubs. No
behavior change, no global advertised.

1. `src/protocol.rs` `gen()`: uncomment exactly these six lines (keep the list
   order, do not touch any other line):
   - `"/usr/share/wayland-protocols/staging/pointer-warp/pointer-warp-v1.xml"`
   - `"/usr/share/wayland-protocols/unstable/xdg-foreign/xdg-foreign-unstable-v1.xml"`
   - `"/usr/share/wayland-protocols/unstable/xdg-foreign/xdg-foreign-unstable-v2.xml"`
   - `"/usr/share/wlr-protocols/unstable/wlr-output-management-unstable-v1.xml"`
   - `"/usr/share/wlr-protocols/unstable/wlr-output-power-management-unstable-v1.xml"`
   - `"/usr/share/wlr-protocols/unstable/wlr-virtual-pointer-unstable-v1.xml"`
2. Regenerate `src/protocol_generated.rs`:
   - On the host: `cargo test regenerate_protocol_generated -- --ignored`.
   - Inside a toolbox, `/usr/share/wayland-protocols` does not exist; the XMLs
     are under `/run/host/usr/share/`. Temporarily rewrite every path string
     of the `gen()` list from `"/usr/share/` to `"/run/host/usr/share/`, run the
     command above, then restore the paths so that `git diff src/protocol.rs`
     shows only the six uncommented lines. `grep -c /run/host
     src/protocol_generated.rs` must print 0.
   - Then format the generated file (the generator does not):
     `rustfmt --edition 2021 src/protocol_generated.rs`. Without it the diff is
     ~40k lines and the pre-commit hook fails.
3. `src/wayland_objects/mod.rs`, inside the existing `fake_obj! { … }` block,
   append these stubs after the last entry (`{ zwp_tablet_seat_v2, ZwpTabletSeatV2 },`):
   ```rust
   { wp_pointer_warp_v1, WpPointerWarpV1 },
   { zxdg_exporter_v1, ZxdgExporterV1 },
   { zxdg_importer_v1, ZxdgImporterV1 },
   { zxdg_exported_v1, ZxdgExportedV1 },
   { zxdg_imported_v1, ZxdgImportedV1 },
   { zxdg_exporter_v2, ZxdgExporterV2 },
   { zxdg_importer_v2, ZxdgImporterV2 },
   { zxdg_exported_v2, ZxdgExportedV2 },
   { zxdg_imported_v2, ZxdgImportedV2 },
   { zwlr_output_manager_v1, ZwlrOutputManagerV1 },
   { zwlr_output_head_v1, ZwlrOutputHeadV1 },
   { zwlr_output_mode_v1, ZwlrOutputModeV1 },
   { zwlr_output_configuration_v1, ZwlrOutputConfigurationV1 },
   { zwlr_output_configuration_head_v1, ZwlrOutputConfigurationHeadV1 },
   { zwlr_output_power_manager_v1, ZwlrOutputPowerManagerV1 },
   { zwlr_output_power_v1, ZwlrOutputPowerV1 },
   { zwlr_virtual_pointer_manager_v1, ZwlrVirtualPointerManagerV1 },
   { zwlr_virtual_pointer_v1, ZwlrVirtualPointerV1 },
   ```
   Each plan later deletes its own stub lines when it adds the real module.
4. If the generated file references a type the stubs do not cover (compile error
   `cannot find type … in module wayland_objects::…`), stop and report.

**Done when:** `cargo build` and `cargo test` pass; the diff touches only
`src/protocol.rs`, `src/protocol_generated.rs`, `src/wayland_objects/mod.rs`.

**Commit** (stage only this phase's files by name; message exactly):
```
Generate six more protocols and stub their objects

Uncomment pointer-warp, xdg-foreign v1 and v2, wlr-output-management,
wlr-output-power-management and wlr-virtual-pointer in gen(), regenerate
protocol_generated.rs and format it with rustfmt. Add fake_obj! stubs for
their 18 interfaces. No global is advertised yet, so behavior is unchanged.
```
