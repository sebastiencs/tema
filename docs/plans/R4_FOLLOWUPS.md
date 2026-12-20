# Round 4: deferred items

Minor findings from the implementation reviews, not applied. Each needs a
small written plan (exact code + test) before an executor can do it.

## Session lock (`plan/r4-input`, 40ec2e1)
1. After a replacement locker that already mapped its lock surface sends
   `destroy` (client still alive), seats' keyboard focus is not re-normalised:
   key releases and modifier events can reach the inert surface until the next
   key press. Suggested fix: in `release_lock`'s else-branch, after
   `cancel_pending()`, when the phase is `Abandoned`, call
   `crate::input::focus::set_keyboard_focus(state, dispatcher, seat, None)`
   for every seat; test with a mapped replacement surface.
2. Pre-existing: a first lock cancelled before `locked` returns to Unlocked
   but leaves seat focus empty (only the unlock branch restores the pre-lock
   focus).

## KDE server-decoration (`plan/r4-surface`)
3. No test covers a reconfigure while an xdg-decoration v2 revert is pending
   (the window stays ServerSide, as intended).

## hyprland-surface (`plan/r4-surface`)
4. `committed_visible_region()` doc says "rounded outward", but the edge snap
   can pull an edge in by up to 1/64 px. Doc or rounding tweak.

## toplevel-export (`plan/r4-capture`)
6. ext-image-copy and Hyprland captures by the same client of the same
   toplevel share one `toplevel_damage` entry but accumulate damage in
   different pixel spaces (rendered bounds vs window box). Rare; key the
   entry by capture kind too.
7. No unit test for a non-zero window-geometry origin (CSD offset) or for
   cursor placement on a WindowBox job. The GPU render path itself needs the
   manual check in TOPLEVEL_EXPORT_PLAN.md.

## global-shortcuts (`plan/r4-input`)
8. `hyprland_global_shortcut_v1::timestamp()` duplicates
   `InputTime::timestamp_parts()`; call it instead.
9. Test `only_the_same_seat_releases_the_shortcut` never holds Super on the
   second seat, so it does not prove per-seat entries; add a seat1 chord.

## toplevel-mapping (`plan/r4-capture`)
5. The manager's local `window_for_toplevel_key` goes key → root → window;
   could use a single capture.rs helper once toplevel-export has landed.
