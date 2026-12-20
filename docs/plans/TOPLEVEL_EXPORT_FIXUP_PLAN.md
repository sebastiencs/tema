# toplevel-export review fix-up (one phase)

Runs on branch `plan/r4-capture` after `TOPLEVEL_EXPORT_PLAN.md` (HEAD
`c36469f`). From the implementation review of Phases 1–3. Start state:
`git status --short | grep -v '^??'` prints nothing and
`git log --oneline -1` shows `c36469f Document hyprland-toplevel-export in ARCHITECTURE.md`.

## Phase 1: test a frame destroyed after its copy finished; fix a doc comment

1. `src/capture_dmabuf.rs` (~line 322). Replace exactly these two lines:
   ```rust
   /// Check a destination against `constraints`. `check_modifier` is off for wlr-screencopy,
   /// which never advertises modifiers.
   ```
   with:
   ```rust
   /// Check a destination against `constraints`. `check_modifier` is off for wlr-screencopy
   /// and hyprland-toplevel-export, which never advertise modifiers.
   ```
2. `src/capture.rs`, test module `hyprland_export` (~line 8643). Find the two
   lines (8-space indentation):
   ```rust
           #[test]
           fn destroying_a_frame_with_a_queued_copy_frees_its_job() {
   ```
   Insert the following block directly ABOVE that `#[test]` line, followed by
   one empty line (so the two tests are separated by one blank line):
   ```rust
           #[test]
           fn destroying_a_frame_with_a_written_job_before_delivery_frees_it() {
               let (mut client, mut dispatcher, mut state) = client_state();
               let (_surface, key) = mapped_window(&mut client, &mut state, &mut dispatcher);
               export_manager(&mut client, &mut state, 2);
               let handle = handle_of(&state, key);
               capture_by_handle(&mut client, &mut state, &mut dispatcher, FRAME, 0, handle);
               shm_38x40(&mut client, &mut state, SHM);
               copy(&mut client, &mut state, &mut dispatcher, FRAME, SHM, 0);
               let job = queued_job(&state);
               render_shm(&mut state, key, job);
               publish_hyprland_export(&mut state, &mut dispatcher);
               destroy_frame(&mut client, &mut state, &mut dispatcher, FRAME);
               test_deliver(&mut client, &mut state, &mut dispatcher);
               assert!(state.capture.jobs.is_empty());
               assert!(state.capture.samples.is_empty());
               assert!(state.capture.hyprland_export.is_empty());
           }
   ```
   Every helper it calls (`client_state`, `mapped_window`, `export_manager`,
   `handle_of`, `capture_by_handle`, `shm_38x40`, `copy`, `queued_job`,
   `render_shm`, `publish_hyprland_export`, `destroy_frame`, `test_deliver`)
   and the constants `FRAME`, `SHM` are already used by the neighbouring tests
   in this module. If the build says one is missing, STOP and report.

**Done when:** `cargo fmt -- --check` passes; `cargo build` and
`cargo test --no-run` have no warnings; `cargo test hyprland_export` shows
23 passed; full `cargo test` shows only the known failures;
`git status --short | grep -v '^??'` lists exactly `src/capture.rs` and
`src/capture_dmabuf.rs`.

**Commit** (stage exactly `src/capture.rs src/capture_dmabuf.rs`; message exactly):
```
Test destroying a finished Hyprland export frame

Cover the Written/Failed arm of forget_hyprland_export, and say in
validate_capture_dmabuf's doc that hyprland-toplevel-export also skips
the modifier check.
```
