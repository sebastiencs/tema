# Session lock: a cancelled replacement locker keeps the session locked

## Goal

Fix a hole in tema's ext-session-lock state machine (`src/session_lock.rs`).
After the confirmed locker dies, the session is `Abandoned` (red cover, input
gated) and a replacement locker may lock. Today, if that replacement is
destroyed (`ext_session_lock_v1.destroy`) or its client disconnects **before**
its own `locked`, `SessionLock::cancel_pending` resets everything to
`Unlocked`: the desktop is uncovered and input is ungated without anyone
entering a password. After this fix the session goes back to `Abandoned`
(still covered, focus to restore kept, ready for another replacement).

One phase, one commit. It lands on `wip` **before** Round 4 Phase 0
(`PROTOCOLS_ROUND4_PLAN.md`); `LOCK_NOTIFY_PLAN.md` is written on top of it.
Read `R3_EXECUTOR_RULES.md` first. Line numbers are hints at `wip` `9796077`;
the quoted anchors are the truth. If an anchor is missing or appears a
different number of times than stated, stop and report.

Prototyped: applied verbatim on `9796077`; `cargo fmt -- --check`, `cargo build`
and `cargo test --no-run` with no warnings; `cargo test` shows only the 10 known
`x11::gen::xml::tests` failures. With step 1 reverted, the 3 new tests fail.

---

## Decisions (settled)

**Reference behaviour.**
- sway (`sway/lock.c`): any `ext_session_lock_v1` destroyed without
  `unlock_and_destroy` is abandoned (`handle_abandon`), the session stays
  locked, and `handle_session_lock` replaces an abandoned lock with any new
  one, any number of times. sway sends `locked` at once, so it has no
  "cancelled before `locked`" case; every lost locker leaves the session locked.
- Hyprland (`protocols/SessionLock.cpp`, `managers/SessionLockManager.cpp`):
  `m_locked` is set on `lock` and only cleared by `unlock_and_destroy` (or
  `forceUnlock`). A lock destroyed at any time, including before `locked`,
  leaves the session locked; with `misc:allow_session_lock_restore` a new
  lock may take over, any number of times.
- Both: once the session has been locked, only a successful
  `unlock_and_destroy` uncovers it.

**tema after the fix.**
- A first lock cancelled before `locked` still returns to `Unlocked`
  (unchanged; the desktop was never confirmed locked, and the spec allows
  `destroy` before `locked`). Existing test
  `destroy_before_locked_returns_to_unlocked` keeps covering it.
- A lock accepted while `Abandoned` (a replacement) and cancelled before its
  own `locked` (destroy or disconnect) returns to `Abandoned`: red cover,
  `owner`/`lock` cleared, lock surfaces dropped, coverage epoch bumped (full
  repaint), pre-lock focus (seat0 `PreLockFocus` and other seats'
  `pre_lock_keyboard_focus`) untouched, logind `LockedHint` stays `true`
  (`publish_locked_hint` reads `input_gated()`, still true).
- **Unlimited replacements**, one at a time: `accepts_new_lock()` is already
  true in `Abandoned`, and `install` from `Abandoned` already keeps the
  focus. This matches sway and Hyprland. A crashing locker (e.g. a hyprlock
  crash loop restarted by hypridle) must never be able to unlock by failing;
  a limit would only leave the user with an unrecoverable red screen.
- The flag `replaces_abandoned` is computed inside `install` from the phase
  it replaces, so the test-only callers of `install` (`capture.rs`,
  `input/gesture.rs`) need no change. It is cleared on entering `Abandoned`
  and by every reset to `Self::default()`.
- `locked_sent` stays `false` in an `Abandoned` reached this way. Only
  `cancel_pending`, `abandon`, `unlock` and `release_unpowered_output` read it,
  and none can act without a new `install` (which resets it). `abandon` is not
  reached from this state (no lock owner).

**Existing tests that pin the old behaviour:** none. Checked: every test
using two lock clients (`a_disconnect_after_locked_accepts_one_replacement`
in `ext_session_lock_manager_v1.rs`) stops before cancelling the
replacement; `src/session_lock.rs` has no test module. The only pin was the
not-yet-landed `LOCK_NOTIFY_PLAN.md` test
`lock_notify_reports_unlocked_when_a_replacement_lock_is_cancelled`, which
that plan now inverts. No test is changed here.

**Docs:** `ARCHITECTURE.md` and `README.md` do not describe abandoned locks;
nothing to update.

---

## Phase 1: return a cancelled replacement to `Abandoned`

### 1. `src/session_lock.rs`
The exact diff (apply each hunk at its anchor):

```diff
@@ -51,6 +51,9 @@ pub struct SessionLock {
     outputs: BTreeMap<OutputId, LockOutput>,
     focus: PreLockFocus,
     locked_sent: bool,
+    /// The lock in `Locking` replaces an abandoned one. Cancelling it returns to
+    /// `Abandoned` instead of uncovering the desktop.
+    replaces_abandoned: bool,
     /// A required output left the barrier because it was powered off. Only then
     /// may a barrier with no required output confirm.
     released_unpowered: bool,
@@ -69,6 +72,7 @@ impl Default for SessionLock {
             outputs: BTreeMap::new(),
             focus: PreLockFocus::default(),
             locked_sent: false,
+            replaces_abandoned: false,
             released_unpowered: false,
             coverage_epoch: 0,
             coverage_applied: BTreeMap::new(),
@@ -120,7 +124,7 @@ impl SessionLock {
         !matches!(self.phase, SessionLockPhase::Unlocked)
     }
 
-    /// Accept the first lock, or the single replacement after the previous locker died.
+    /// Accept the first lock, or a replacement after the previous locker died.
     /// `keep_focus` preserves the desktop focus captured by the original lock.
     pub fn install(
         &mut self,
@@ -133,6 +137,7 @@ impl SessionLock {
         if !keep_focus {
             self.focus = focus;
         }
+        self.replaces_abandoned = self.phase == SessionLockPhase::Abandoned;
         self.phase = SessionLockPhase::Locking;
         self.owner = Some(client_id);
         self.lock = Some(lock);
@@ -162,22 +167,34 @@ impl SessionLock {
             .collect()
     }
 
-    /// `destroy` or a disconnect before `locked` uncovers the desktop.
+    /// `destroy` or a disconnect before `locked` uncovers the desktop, unless this
+    /// lock replaced an abandoned one: then the session goes back to `Abandoned`.
     pub fn cancel_pending(&mut self) {
         if self.phase != SessionLockPhase::Locking || self.locked_sent {
             return;
         }
+        if self.replaces_abandoned {
+            self.enter_abandoned();
+            return;
+        }
         let epoch = self.coverage_epoch.saturating_add(1);
         *self = Self::default();
         self.coverage_epoch = epoch;
     }
 
-    /// The confirmed locker disconnected. The desktop stays covered for one replacement.
+    /// The confirmed locker disconnected. The desktop stays covered until a
+    /// replacement locker unlocks it.
     pub fn abandon(&mut self) {
         if !self.locked_sent {
             return;
         }
+        self.enter_abandoned();
+    }
+
+    /// Covered in red with no locker. Pre-lock focus is kept for the next replacement.
+    fn enter_abandoned(&mut self) {
         self.phase = SessionLockPhase::Abandoned;
+        self.replaces_abandoned = false;
         self.owner = None;
         self.lock = None;
         for output in self.outputs.values_mut() {
```

Step by step, the same edits:
1. In `pub struct SessionLock`, directly after the field line
   `    locked_sent: bool,` (`:53`) insert:
   ```rust
       /// The lock in `Locking` replaces an abandoned one. Cancelling it returns to
       /// `Abandoned` instead of uncovering the desktop.
       replaces_abandoned: bool,
   ```
2. In `impl Default for SessionLock`, directly after `            locked_sent: false,`
   insert `            replaces_abandoned: false,`.
3. Doc comment of `install` (`:123`): replace
   `    /// Accept the first lock, or the single replacement after the previous locker died.`
   with
   `    /// Accept the first lock, or a replacement after the previous locker died.`
4. In `install`, directly before the line `        self.phase = SessionLockPhase::Locking;`
   insert `        self.replaces_abandoned = self.phase == SessionLockPhase::Abandoned;`.
5. Replace the whole `cancel_pending` and `abandon` functions (`:165-189`, from
   `    /// \`destroy\` or a disconnect before \`locked\` uncovers the desktop.` to the
   closing `}` of `abandon`) with:
   ```rust
    /// `destroy` or a disconnect before `locked` uncovers the desktop, unless this
    /// lock replaced an abandoned one: then the session goes back to `Abandoned`.
    pub fn cancel_pending(&mut self) {
        if self.phase != SessionLockPhase::Locking || self.locked_sent {
            return;
        }
        if self.replaces_abandoned {
            self.enter_abandoned();
            return;
        }
        let epoch = self.coverage_epoch.saturating_add(1);
        *self = Self::default();
        self.coverage_epoch = epoch;
    }

    /// The confirmed locker disconnected. The desktop stays covered until a
    /// replacement locker unlocks it.
    pub fn abandon(&mut self) {
        if !self.locked_sent {
            return;
        }
        self.enter_abandoned();
    }

    /// Covered in red with no locker. Pre-lock focus is kept for the next replacement.
    fn enter_abandoned(&mut self) {
        self.phase = SessionLockPhase::Abandoned;
        self.replaces_abandoned = false;
        self.owner = None;
        self.lock = None;
        for output in self.outputs.values_mut() {
            output.surface = None;
            output.mapped = false;
            output.presented = false;
        }
        self.bump_coverage();
    }
   ```

### 2. Tests: `src/wayland_objects/ext_session_lock_manager_v1.rs`
At the end of `mod tests`: after the closing `}` of the last test
`powering_off_after_locked_sends_nothing` and before the `}` that closes
`mod tests` (the last line of the file), insert (one blank line before it):

```rust
    /// A desktop window of client 3 has keyboard focus; client 1 locks, `locked` is
    /// confirmed on the one output, then client 1 dies. Returns that output and focus.
    fn abandon_a_confirmed_lock(
        state: &mut State,
        dispatcher: &mut Dispatcher,
    ) -> (crate::state::OutputId, SurfaceFocus) {
        let output = state.insert_output(test_output_drm1(0, 0, 640, 480));
        let mut desktop = Client::new_for_tests(ClientId::from_raw(3));
        let surface = desktop
            .insert_object(state, WlSurface::new(WlSurfaceId::from(20), desktop.client_id(), 6))
            .0;
        surface
            .ref_mut(state)
            .test_map(ObjectId::from(40usize), 0, 0, 20, 20);
        let focus = SurfaceFocus::new(surface);
        state.seats.seat0.keyboard_focus = Some(focus);

        let mut locker = Client::new_for_tests(ClientId::from_raw(1));
        insert_manager(&mut locker, state);
        lock(&mut locker, state, dispatcher, LOCK_ID);
        on_protected_frame_presented(state, output, dispatcher);
        assert_eq!(state.session_lock.phase(), SessionLockPhase::Locked);
        locker
            .process(state, ClientAction::Close, dispatcher)
            .unwrap();
        assert_eq!(state.session_lock.phase(), SessionLockPhase::Abandoned);
        (output, focus)
    }

    /// What `Abandoned` must look like: red, no locker, open to a replacement,
    /// the original focus kept, and the whole output repainted.
    fn assert_abandoned(state: &mut State, output: crate::state::OutputId, focus: SurfaceFocus) {
        assert_eq!(state.session_lock.phase(), SessionLockPhase::Abandoned);
        assert_eq!(state.session_lock.blank(), Some(LockBlank::Red));
        assert!(state.session_lock.input_gated());
        assert!(state.session_lock.owner().is_none());
        assert!(state.session_lock.lock().is_none());
        assert!(state.session_lock.accepts_new_lock());
        assert_eq!(state.session_lock.pre_lock_focus().keyboard, Some(focus));
        assert!(state.seats.seat0.keyboard_focus().is_none());
        assert!(state.session_lock.consume_full_damage(output));
    }

    #[test]
    fn a_replacement_destroyed_before_locked_returns_to_abandoned() {
        let mut state = state_for_tests();
        let mut dispatcher = Dispatcher::default();
        let (output, focus) = abandon_a_confirmed_lock(&mut state, &mut dispatcher);
        let mut replacement = Client::new_for_tests(ClientId::from_raw(2));
        insert_manager(&mut replacement, &mut state);
        lock(&mut replacement, &mut state, &mut dispatcher, LOCK_ID);
        assert_eq!(state.session_lock.phase(), SessionLockPhase::Locking);
        while state.session_lock.consume_full_damage(output) {}

        dispatch(
            &mut replacement,
            &mut state,
            &mut dispatcher,
            ExtSessionLockV1Id::from(LOCK_ID),
            request(LOCK_ID, 0, 0),
        );
        assert!(!closed(&dispatcher, &replacement));
        assert!(!replacement.contains_object(ExtSessionLockV1Id::from(LOCK_ID), &state));
        assert_abandoned(&mut state, output, focus);
        assert_eq!(locked_hints(&dispatcher, false), 0);
    }

    #[test]
    fn a_replacement_that_disconnects_before_locked_returns_to_abandoned() {
        let mut state = state_for_tests();
        let mut dispatcher = Dispatcher::default();
        let (output, focus) = abandon_a_confirmed_lock(&mut state, &mut dispatcher);
        let mut replacement = Client::new_for_tests(ClientId::from_raw(2));
        insert_manager(&mut replacement, &mut state);
        lock(&mut replacement, &mut state, &mut dispatcher, LOCK_ID);
        while state.session_lock.consume_full_damage(output) {}

        replacement
            .process(&mut state, ClientAction::Close, &mut dispatcher)
            .unwrap();
        assert_abandoned(&mut state, output, focus);
        assert_eq!(locked_hints(&dispatcher, false), 0);
    }

    #[test]
    fn a_later_replacement_after_a_cancelled_one_locks_and_unlocks() {
        let mut state = state_for_tests();
        let mut dispatcher = Dispatcher::default();
        let (output, focus) = abandon_a_confirmed_lock(&mut state, &mut dispatcher);
        let mut cancelled = Client::new_for_tests(ClientId::from_raw(2));
        insert_manager(&mut cancelled, &mut state);
        lock(&mut cancelled, &mut state, &mut dispatcher, LOCK_ID);
        cancelled
            .process(&mut state, ClientAction::Close, &mut dispatcher)
            .unwrap();

        let mut replacement = Client::new_for_tests(ClientId::from_raw(4));
        insert_manager(&mut replacement, &mut state);
        lock(&mut replacement, &mut state, &mut dispatcher, LOCK_ID);
        assert_eq!(state.session_lock.phase(), SessionLockPhase::Locking);
        assert_eq!(state.session_lock.owner(), Some(ClientId::from_raw(4)));
        on_protected_frame_presented(&mut state, output, &mut dispatcher);
        assert_eq!(state.session_lock.phase(), SessionLockPhase::Locked);
        dispatch(
            &mut replacement,
            &mut state,
            &mut dispatcher,
            ExtSessionLockV1Id::from(LOCK_ID),
            request(LOCK_ID, 2, 0),
        );
        assert_eq!(state.session_lock.phase(), SessionLockPhase::Unlocked);
        assert_eq!(state.seats.seat0.keyboard_focus(), Some(focus));
        assert_eq!(locked_hints(&dispatcher, false), 1);
    }
```

No `use` change: `SurfaceFocus`, `WlSurface`, `WlSurfaceId`, `ObjectId`,
`LockBlank`, `SessionLockPhase`, `on_protected_frame_presented`,
`test_output_drm1`, `insert_manager`, `lock`, `dispatch`, `request`,
`closed`, `locked_hints` already exist in that module.

Tests (each fails before step 1: the phase is `Unlocked`):
1. `a_replacement_destroyed_before_locked_returns_to_abandoned`.
2. `a_replacement_that_disconnects_before_locked_returns_to_abandoned`.
3. `a_later_replacement_after_a_cancelled_one_locks_and_unlocks`: also shows
   the original focus is restored at the final unlock (unlimited replacements).

**Done when:**
- `cargo fmt` then `cargo fmt -- --check` passes;
- `cargo build` and `cargo test --no-run` print no `warning`;
- `cargo test ext_session_lock` passes (40 tests before this phase, 43 after it);
- full `cargo test` shows only the known failures (`R3_EXECUTOR_RULES.md`);
- `rg -c 'replaces_abandoned' src/session_lock.rs` prints `5`;
- `git status --short | grep -v '^??'` lists exactly `src/session_lock.rs`
  and `src/wayland_objects/ext_session_lock_manager_v1.rs`.

**Commit** (stage exactly those two files by name; message exactly):
```
Keep the session locked when a replacement locker gives up

After the confirmed locker died, a replacement lock destroyed or
disconnected before its own locked event reset the session to Unlocked
and uncovered the desktop. Return to Abandoned instead: still covered,
the focus to restore kept, and open to another replacement, as sway and
Hyprland keep a session locked until unlock_and_destroy.
```

---

## Manual tests (real session; not run by the executor)

1. Lock with hyprlock, `pkill -9 hyprlock`: red screen. Start
   `hyprlock --immediate` and `pkill -9` it before it shows its frame: the
   screen stays red, keyboard input does not reach desktop windows,
   `loginctl show-session $XDG_SESSION_ID -p LockedHint` stays `yes`.
2. Start hyprlock again and unlock: the desktop returns with the focus it had
   before the first lock.

## Risks / STOP

- `cancel_pending` or `abandon` bodies differ from the quoted ones.
- `LOCK_NOTIFY_PLAN.md` must land after this commit (its Phase 2 tests rely on
  the fixed behaviour and its test anchor is this plan's last test).
