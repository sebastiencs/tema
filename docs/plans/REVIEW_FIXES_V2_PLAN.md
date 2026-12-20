# Review Fixes v2 Plan

This plan implements the four remaining critical/high-severity security and reliability fixes from the full project review on top of `wip` (`e4585d7`) in worktree `.claude/worktrees/review-fixes-v2` (branch `review-fixes-v2`), replacing the four excluded `review-fixes` commits (`1c5f04f`, `26b650a`, `f1c414d`, `0c8b155`) with hardened, cleaner designs: (1) hardened in-place `SIGBUS` protection for client SHM pools with `MAP_NORESERVE`, single-page fallback, proper seqlock fences, and `F_SEAL_SHRINK` skip optimization; (2) wire-level `new_id` validation inside a zero-allocation `RequestDecoder` with zero bloat in `src/protocol_generated.rs`; (3) an O(1) generational slot table for `io_uring` `RingId`s that packs `(generation: u32, slot: u32)` into `user_data: u64` so live operations can never collide on wraparound; and (4) a per-client coalescing `ClientOutbox` with non-blocking `sendmsg` fast path, one-shot `io_uring` `POLLOUT` fallback, bounded byte/fd backpressure, and removal of `IoUringAction::CloseWhenSent`, preceded by a purely mechanical test-helper migration so every phase stays green.

## Prerequisites

- Branch `review-fixes-v2` checked out in worktree `/home/sebastien/travaux/tema/.claude/worktrees/review-fixes-v2`, cut from `wip` at `e4585d7` (`Keep selection test pipes off the X connection's fd number`).
- Working tree is clean and `cargo test` passes on the base commit.
- Note: ten `x11::gen::xml` tests require `/usr/share/xcb/*.xml` if absent on the host; when running full `cargo test`, filter or note those only if the host lacks `xcb-proto` (on this machine `cargo test` passes all 2,871 + 30 tests as verified on `wip`).

## Read first

- [src/wayland_objects/wl_shm_pool.rs](src/wayland_objects/wl_shm_pool.rs) — `WlShmPool::new`, `WlShmPool::on`, `SharedMemory`, `sys::mmap`/`munmap` (lines 1–326)
- [src/wayland_objects/wl_shm.rs](src/wayland_objects/wl_shm.rs) — `WlShm::on`, `mod tests` (lines 90–255)
- [src/wayland_objects/wl_surface.rs](src/wayland_objects/wl_surface.rs) — `clear_failed_surface_commit`, `reject_release_callbacks_without_buffer`, `on_commit` (lines 2420–2465, 3190–3230)
- [src/buffer_content.rs](src/buffer_content.rs) — `AttachedBuffer`, `BufferContent`, `BufferBacking::Shm`, `shm_sample` (lines 1–75, 330–375)
- [src/signals.rs](src/signals.rs) — module doc comment and `SignalHandler::install` (lines 1–80)
- [src/main.rs](src/main.rs) — module declarations, `start_compositor`, `StartupError` (lines 200–229, 395–497)
- [src/object.rs](src/object.rs) — `AbortRequest`, `Parser`, `ParserError` (lines 110–155)
- [src/protocol.rs](src/protocol.rs) — `type_to_method_name`, `write_event_writer`, `write_parser`, `gen`, `protocol_gen_tests` (lines 120–285, 520–603)
- [src/clients.rs](src/clients.rs) — `MIN_SERVER_ID`, `ClientObjectEntry`, `Client`, `ClientAction`, `add_object_entry`, `parse_and_log`, `parse`, `ClientDispatcher`, `Client::process` (`Start`, `FdsReceived`, `MsgReceived`, `Close`), `RawEvent`, `RawRequest`, `Arguments`, `mod type_index_tests` (lines 900–965, 1170–1265, 1580–1625, 2910–2955, 3920–4095, 4545–4625, 4905–5125, 5415–5440, 7585–7740)
- [src/io_uring/ring.rs](src/io_uring/ring.rs) — `RingId`, `Operation`, `SubmissionQueueEntry::apply_operation`, `Completed`, `IoUring::push_entries` (lines 35–135, 145–235, 305–475, 718–760)
- [src/io_uring/model.rs](src/io_uring/model.rs) — `IoUringAction`, `IoUringState`, `Model::process`, `drain`, `process_completed`, `write_fds`, `mod drain_tests`, `mod write_fds_tests` (lines 25–700, 752–1321)
- [src/runner.rs](src/runner.rs) — `Dispatcher` struct, `#[cfg(test)] impl Dispatcher`, `Redispatcher::to_instance`, `Runner::maybe_remove_models` (lines 180–400, 495–525, 760–805)
- [src/x11/io.rs](src/x11/io.rs) — `start_arms_one_64_kib_read` (lines 350–375)

## What it is, and what it is not

**What works when done:**
- Truncated or undersized client SHM pool files no longer kill the compositor with `SIGBUS`; the pool is replaced with `MAP_NORESERVE` anonymous zero pages (falling back to the single faulting page under strict overcommit), flagged as faulted, and the client is disconnected with `wl_shm.invalid_fd` on its next pool request or surface commit. `F_SEAL_SHRINK` memfds already at least `size` bytes skip registry overhead entirely.
- Every Wayland request carrying a `new_id` (typed or untyped, including `wl_registry.bind`) rejects null (`0`), in-use, server-range (`>= MIN_SERVER_ID`), and duplicate-within-request ids during decoding with a fatal `wl_display.invalid_object`, with zero generated `visit_new_ids` boilerplate and zero per-request heap allocations.
- `io_uring` operations use O(1) generational slots (`RingId { slot, generation }` packed into `u64` `user_data`), eliminating `BTreeMap` lookups and making wraparound collisions with long-lived polls/accepts/client reads impossible.
- Client Wayland events coalesce into a bounded per-client `ClientOutbox` (4 MiB bytes, 512 fds), flush via non-blocking `sendmsg(MSG_DONTWAIT | MSG_NOSIGNAL)` with zero-copy offset advancement on partial sends and `MAX_FDS_PER_SENDMSG = 28` chunking (matching `libwayland-client`'s `cmsg` buffer), arm one-shot `IoUringAction::PollOut` only on `EAGAIN`, disconnect slow peers cleanly inside `Client`, and flush pending `wl_display.error` best-effort on `ClientAction::Close` without `IoUringAction::CloseWhenSent`.

**What is out of scope:**
- Changing `ProcessManager`'s `SOCK_SEQPACKET` `IoUringAction::Sendmsg` transport (it preserves message boundaries and already maintains its own `send_in_flight` queue).
- Refactoring the ~290 panicking object lookup call sites or Clippy warnings (`mut_from_ref` in `device.rs` / `wl_shm_pool.rs`, stray `dbg!` in `ring.rs`).
- Other medium-priority review items (CI, `.gitignore`, capture optimization, DRM backoff, etc.).

## Decisions this plan relies on

| ID | Summary | Source |
|---|---|---|
| D1 | Match `libwayland-server`: allow `wl_shm.create_pool` / `wl_shm_pool.resize` without `fstat` size rejection; harden `SIGBUS` with `MAP_NORESERVE` + single-page fallback + seqlock fences + skip registering `F_SEAL_SHRINK` memfds whose `st_size >= size`. | User answer A3 |
| D2 | Validate `new_id` during decoding via `RequestDecoder` (`req.new_id()` / `req.new_id_with_interface()`) returning `ParserError::InvalidNewId(u32)` -> `wl_display.invalid_object`, plus a `debug_assert!` guard in `Client::add_object_entry`. | Recommended design, approved by user |
| D3 | Replace `BTreeMap<RingId, Operation>` and `ignored_completions: BTreeSet<RingId>` with an O(1) generational slot table packing `(generation: u32, slot: u32)` into `u64` `user_data`. | User answer A2 |
| D4 | Replace `IoUringAction::Sendmsg` for clients and `IoUringAction::CloseWhenSent` with a per-client coalescing `ClientOutbox` + non-blocking `sendmsg` fast path + one-shot `IoUringAction::PollOut` fallback; mechanically migrate the 54 test files to read `Dispatcher`'s `#[cfg(test)]` sent-event log first so every phase stays green. | User answer A1 |
| D5 | Cap `SCM_RIGHTS` fds per `sendmsg` call at `MAX_FDS_PER_SENDMSG = 28` so `libwayland-client`'s 28-fd `recvmsg` control buffer never suffers `MSG_CTRUNC`. | `libwayland` `connection.c` (`MAX_FDS_OUT = 28`) |

## Versions

No new crate dependencies. All Linux constants (`MAP_NORESERVE`, `F_GET_SEALS`, `F_SEAL_SHRINK`, `POLLOUT`, `MSG_DONTWAIT`, `MSG_NOSIGNAL`, `SCM_RIGHTS`, `_SC_PAGESIZE`) are already provided by the existing `libc` (`0.2.191`) dependency in `Cargo.lock`.

## Dependency graph

```text
Phase 1 (SHM SIGBUS)          [independent — can run in parallel with Phases 2 and 3]
Phase 2 (new_id validation)   [independent of Phases 1 and 3 — runs before Phase 4]
Phase 3 (RingId slot table)   [independent of Phases 1, 2, 4 — runs before Phase 5]
Phase 4 (Test event helper)   [depends on Phase 1 & Phase 2 (shared edits: clients.rs, wl_shm.rs, wl_surface.rs)]
Phase 5 (ClientOutbox+PollOut)[depends on Phase 3 & Phase 4]
```

**Parallel execution note:**
- Phases 1, 2, and 3 have **completely disjoint Edit lists** and can run in parallel in separate worktrees cut from `review-fixes-v2` (`e4585d7`), then merge into `review-fixes-v2` one at a time.
- Phase 4 starts once Phases 1 and 2 are merged (it edits `src/clients.rs`, `src/wayland_objects/wl_shm.rs`, `src/wayland_objects/wl_surface.rs`, plus 51 other test files and `src/runner.rs`).
- Phase 5 starts once Phases 3 and 4 are merged (it edits `src/clients.rs`, `src/io_uring/ring.rs`, `src/io_uring/model.rs`).

| Phase | Files touched |
|---|---|
| Phase 1 | `src/shm_sigbus.rs` (new), `src/main.rs`, `src/signals.rs`, `src/buffer_content.rs`, `src/wayland_objects/wl_shm_pool.rs`, `src/wayland_objects/wl_shm.rs`, `src/wayland_objects/wl_surface.rs` |
| Phase 2 | `src/object.rs`, `src/protocol.rs`, `src/protocol_generated.rs`, `src/clients.rs`, `src/wayland_objects/ext_session_lock_surface_v1.rs` |
| Phase 3 | `src/io_uring/ring.rs`, `src/io_uring/model.rs`, `src/x11/io.rs` |
| Phase 4 | `src/runner.rs` + the 54 files listed in Phase 4's Edit list (55 files total) |
| Phase 5 | `src/clients.rs`, `src/io_uring/ring.rs`, `src/io_uring/model.rs` |

---

## Phase 1: Hardened SIGBUS protection for client SHM pools

**Goal:** Survive `SIGBUS` on truncated or undersized client SHM pool mappings using an async-signal-safe registry with proper seqlock fences, `MAP_NORESERVE` + single-page fallback, `F_SEAL_SHRINK` skip optimization, and deferred client disconnection.

**Edit:**
- `src/shm_sigbus.rs` (create)
- `src/main.rs`
- `src/signals.rs`
- `src/buffer_content.rs`
- `src/wayland_objects/wl_shm_pool.rs`
- `src/wayland_objects/wl_shm.rs`
- `src/wayland_objects/wl_surface.rs`

### Contracts

In `src/shm_sigbus.rs`:

```rust
/// Host page size, initialized once in `install()` so `on_sigbus` never calls `sysconf`.
static PAGE_SIZE: AtomicUsize = AtomicUsize::new(4096);

#[derive(Debug)]
pub(crate) struct Mapping {
    /// Odd while `start` and `len` are being rewritten (seqlock counter).
    seq: AtomicUsize,
    start: AtomicUsize,
    /// Zero while the node is unused.
    len: AtomicUsize,
    faulted: AtomicBool,
    next: AtomicPtr<Mapping>,
}

impl Mapping {
    pub(crate) fn faulted(&self) -> bool {
        self.faulted.load(Ordering::Acquire)
    }
}

pub(crate) fn register(start: usize, len: usize) -> &'static Mapping;
pub(crate) fn unregister(node: &'static Mapping);
pub(crate) fn install() -> std::io::Result<()>;
```

Exact seqlock write protocol (`register` / `unregister` under `FREE: Mutex<Vec<&'static Mapping>>`):

```rust
// Writer (register):
node.seq.fetch_add(1, Ordering::Relaxed);
std::sync::atomic::fence(Ordering::Release);
node.faulted.store(false, Ordering::Relaxed);
node.start.store(start, Ordering::Relaxed);
node.len.store(len, Ordering::Relaxed);
node.seq.fetch_add(1, Ordering::Release);

// Writer (unregister):
node.seq.fetch_add(1, Ordering::Relaxed);
std::sync::atomic::fence(Ordering::Release);
node.len.store(0, Ordering::Relaxed);
node.seq.fetch_add(1, Ordering::Release);
free.push(node);
```

Exact seqlock read + `MAP_NORESERVE` + single-page fallback in `on_sigbus`:

```rust
extern "C" fn on_sigbus(
    _signal: libc::c_int,
    info: *mut libc::siginfo_t,
    _context: *mut libc::c_void,
) {
    unsafe {
        let errno = *libc::__errno_location();
        if !info.is_null() && (*info).si_code == libc::BUS_ADRERR {
            let addr = (*info).si_addr() as usize;
            let mut node = HEAD.load(Ordering::Acquire);
            while let Some(mapping) = node.as_ref() {
                let seq = mapping.seq.load(Ordering::Acquire);
                if seq % 2 == 0 {
                    let start = mapping.start.load(Ordering::Relaxed);
                    let len = mapping.len.load(Ordering::Relaxed);
                    std::sync::atomic::fence(Ordering::Acquire);
                    if mapping.seq.load(Ordering::Relaxed) == seq
                        && addr >= start
                        && addr - start < len
                    {
                        let flags = libc::MAP_FIXED
                            | libc::MAP_PRIVATE
                            | libc::MAP_ANONYMOUS
                            | libc::MAP_NORESERVE;
                        let mut replaced = libc::mmap(
                            start as *mut libc::c_void,
                            len,
                            libc::PROT_READ | libc::PROT_WRITE,
                            flags,
                            -1,
                            0,
                        );
                        if replaced == libc::MAP_FAILED {
                            // Under strict overcommit, fall back to replacing only the faulting page.
                            let page = PAGE_SIZE.load(Ordering::Relaxed);
                            let page_start = addr & !(page - 1);
                            replaced = libc::mmap(
                                page_start as *mut libc::c_void,
                                page,
                                libc::PROT_READ | libc::PROT_WRITE,
                                flags,
                                -1,
                                0,
                            );
                        }
                        if replaced == libc::MAP_FAILED {
                            break;
                        }
                        mapping.faulted.store(true, Ordering::Release);
                        *libc::__errno_location() = errno;
                        return;
                    }
                }
                node = mapping.next.load(Ordering::Acquire);
            }
        }
        let mut action: libc::sigaction = std::mem::zeroed();
        action.sa_sigaction = libc::SIG_DFL;
        libc::sigemptyset(&mut action.sa_mask);
        libc::sigaction(libc::SIGBUS, &action, ptr::null_mut());
        libc::raise(libc::SIGBUS);
    }
}
```

In `src/wayland_objects/wl_shm_pool.rs`:

```rust
/// Returns true when `fd` carries `F_SEAL_SHRINK` and is already at least `size` bytes,
/// so accesses within `0..size` can never fault past EOF.
fn is_shrink_sealed_at_least(fd: RawFd, size: usize) -> bool {
    let seals = unsafe { libc::fcntl(fd, libc::F_GET_SEALS) };
    if seals < 0 || (seals & libc::F_SEAL_SHRINK) == 0 {
        return false;
    }
    let mut stat: libc::stat = unsafe { std::mem::zeroed() };
    if unsafe { libc::fstat(fd, &mut stat) } < 0 {
        return false;
    }
    usize::try_from(stat.st_size).is_ok_and(|file_size| file_size >= size)
}

#[derive(Debug)]
pub struct SharedMemory {
    ptr: NonNull<u8>,
    length: usize,
    /// Entry in the `SIGBUS` handler's registry, from `mmap` to `munmap`. `None` for
    /// `F_SEAL_SHRINK` memfds already at least `length` bytes.
    ///
    /// SAFETY invariant: `SharedMemory` is `Rc` (`!Send`) and must remain confined to the
    /// runner thread so `unregister` + `munmap` cannot race with a concurrent fault on the
    /// same pool.
    registration: Option<&'static crate::shm_sigbus::Mapping>,
}
```

### Steps

1. Create `src/shm_sigbus.rs` with `HEAD: AtomicPtr<Mapping>`, `FREE: Mutex<Vec<&'static Mapping>>`, `PAGE_SIZE: AtomicUsize`, `Mapping`, `register`, `unregister`, `install`, and `on_sigbus`.
   - In `install()`, use `static INSTALL: std::sync::OnceLock<Result<(), i32>> = std::sync::OnceLock::new();` so a failure errno is cached and returned as `Err(std::io::Error::from_raw_os_error(code))` on repeat calls rather than silently turning into `Ok(())`. Inside `get_or_init`: query `libc::sysconf(libc::_SC_PAGESIZE)`; if `> 0` and `(page as usize).is_power_of_two()`, store it in `PAGE_SIZE` with `Ordering::Relaxed`. Then install `on_sigbus` via `libc::sigaction(libc::SIGBUS, &action, ptr::null_mut())` with `sa_flags = libc::SA_SIGINFO` and empty `sa_mask`.
   - In `register`:
     1. Lock `FREE` (recovering from poison via `PoisonError::into_inner`) and hold the guard through the end of `register`.
     2. If `free.pop()` returns `Some(node)`, reuse `node` in place **without** modifying `node.next` or `HEAD` (it is already linked in `HEAD`).
     3. If `free.pop()` returns `None`, allocate a leaked `Mapping` initialized with `seq: 0, start: 0, len: 0, faulted: false, next: AtomicPtr::new(HEAD.load(Ordering::Acquire))`, and publish it via `HEAD.store(ptr::from_ref(node).cast_mut(), Ordering::Release)` (holding `FREE` prevents concurrent `register` calls from racing on `HEAD`).
     4. While still holding `FREE`, run the exact seqlock write protocol above (`seq` odd, `fence(Release)`, store `faulted`/`start`/`len`, `seq` even `Release`) and return `node`.
   - In `unregister`, lock `FREE` via the same poison-recovering helper (`FREE.lock().unwrap_or_else(PoisonError::into_inner)`, so `Drop for SharedMemory` cannot panic on a poisoned mutex), run the exact seqlock write protocol setting `len = 0`, and push `node` back to `FREE`.
2. In `src/main.rs`:
   - Add `mod shm_sigbus;`.
   - In `start_compositor`, call `shm_sigbus::install().map_err(StartupError::ShmSigbus)?;` right before `signals::SignalHandler::install()`.
   - Add `ShmSigbus(std::io::Error)` to `StartupError` and its `Display` impl (`"SIGBUS handler: {error}"`).
3. In `src/signals.rs`:
   - Document in the module doc comment that `SIGBUS` stays unblocked and is handled in `crate::shm_sigbus`.
4. In `src/wayland_objects/wl_shm_pool.rs`:
   - Add `is_shrink_sealed_at_least(fd, size)`.
   - Add `registration: Option<&'static crate::shm_sigbus::Mapping>` to `SharedMemory`.
   - Make `SharedMemory::try_mmap` `pub(crate)`; after `sys::mmap(fd, size)?`, set `registration` to `None` if `is_shrink_sealed_at_least(fd, size)` else `Some(crate::shm_sigbus::register(ptr.as_ptr() as usize, size))`.
   - Add `pub(crate) fn faulted(&self) -> bool { self.registration.is_some_and(crate::shm_sigbus::Mapping::faulted) }` and `#[cfg(test)] pub(crate) fn is_registered_for_sigbus(&self) -> bool { self.registration.is_some() }`.
   - In `Drop for SharedMemory`, call `if let Some(reg) = self.registration { crate::shm_sigbus::unregister(reg); }` *before* `sys::munmap`.
   - Add `#[cfg(test)] pub(crate) fn memory_for_tests(&self) -> Rc<SharedMemory> { self.mem.clone() }` on `WlShmPool`.
   - At the start of `WlShmPool::on`, if `self.mem.faulted()`, call `client.protocol_violation_disconnect(dispatcher, self.id(), wl_shm::Error::InvalidFd as u32, "error accessing SHM pool"); return Ok(());`.
5. In `src/buffer_content.rs`:
   - Add `pub(crate) fn shm_faulted(&self) -> bool` on `BufferContent` returning `mem.faulted()` for `BufferBacking::Shm` and `false` for `Dmabuf` / `SinglePixel`.
6. In `src/wayland_objects/wl_surface.rs`:
   - Add `fn reject_faulted_shm_buffer(&self, client: &mut Client, state: &State, dispatcher: &mut ClientDispatcher) -> bool` checking `self.pending.buffer` (`Some(Some(b))`), `self.latest.buffer.as_ref()`, and `self.on_screen.buffer.as_ref()` for `buffer.content.shm_faulted()`.
   - Pick `error_object = if buffer.object.exists(state) { buffer.object.wayland_id().into() } else { self.id.into() };` (checking the generational `ObjectId` so a reused wire id cannot report `wl_shm.invalid_fd` on an unrelated object) and call `client.protocol_violation_disconnect(dispatcher, error_object, crate::protocol_generated::wl_shm::Error::InvalidFd as u32, "error accessing SHM buffer")`.
   - Call `if self.reject_faulted_shm_buffer(client, state, dispatcher) { self.clear_failed_surface_commit(); return; }` at the top of `WlSurface::on_commit` (before `reject_release_callbacks_without_buffer`, matching every other rejection path in `on_commit`).
7. Add tests in `src/shm_sigbus.rs`, `src/wayland_objects/wl_shm.rs`, and `src/wayland_objects/wl_surface.rs` (place the two `wl_surface` tests directly inside `mod tests`, above the trailing nested `mod fifo_and_timing`, so `wl_surface::tests::committing_on_a_` matches them).
   - Every test that triggers `SIGBUS` (in `shm_sigbus::tests`, `wl_shm::tests`, and `wl_surface::tests`) must call `crate::shm_sigbus::install().unwrap()` itself, since unit tests do not run `start_compositor()`, and page-boundary tests in `shm_sigbus::tests` should size buffers in multiples of `PAGE_SIZE.load(Ordering::Relaxed)`.
   - In `a_fault_outside_every_pool_still_kills_the_process`: call `super::install().unwrap()` *before* `libc::fork()` (avoiding deadlocks in a multi-threaded test binary), and in the child perform only async-signal-safe calls (`libc::setrlimit(RLIMIT_CORE, 0)`, raw `libc::mmap` on an unregistered truncated fd, `std::ptr::read_volatile`, and `libc::_exit` — no heap allocation, no `SharedMemory::try_mmap`, no `assert!`/`println!`).

### Tests

- `shm_sigbus::tests::reading_a_truncated_pool_yields_zeroes_and_flags_the_pool`
- `shm_sigbus::tests::a_pool_larger_than_its_file_faults_only_past_the_end`
- `shm_sigbus::tests::a_capture_write_into_a_truncated_pool_does_not_crash`
- `shm_sigbus::tests::a_fault_in_one_pool_leaves_other_pools_alone`
- `shm_sigbus::tests::a_remapped_range_starts_out_unfaulted`
- `shm_sigbus::tests::a_shrink_sealed_memfd_large_enough_skips_registration` (calls `super::install().unwrap()`, uses host page size `PAGE_SIZE.load(Ordering::Relaxed)`, creates `MFD_ALLOW_SEALING` memfd of 1 page, applies `F_SEAL_SHRINK`, asserts `!mem.is_registered_for_sigbus()`)
- `shm_sigbus::tests::a_shrink_sealed_memfd_smaller_than_pool_is_still_registered` (calls `super::install().unwrap()`, uses host page size `PAGE_SIZE.load(Ordering::Relaxed)`, creates `MFD_ALLOW_SEALING` memfd of 1 page, seals `F_SEAL_SHRINK`, maps 2 pages, asserts `mem.is_registered_for_sigbus()` and page 2 faults cleanly to zeroes)
- `shm_sigbus::tests::a_fault_outside_every_pool_still_kills_the_process` (installs before `fork`, child uses only async-signal-safe calls with `RLIMIT_CORE = 0`, parent verifies `WIFSIGNALED` and `WTERMSIG == SIGBUS`)
- `wl_shm::tests::a_request_on_a_pool_that_raised_sigbus_disconnects_the_client`
- `wl_surface::tests::committing_on_a_buffer_whose_pool_raised_sigbus_disconnects_the_client`
- `wl_surface::tests::committing_on_a_destroyed_faulted_buffer_reports_error_on_the_surface`

### Done when

- `cargo fmt -- --check` passes.
- `cargo check --bins` passes.
- `cargo test -- shm_sigbus wl_shm wl_surface::tests::committing_on_a_` passes.
- `cargo test` passes with 0 failures (before committing).

**Commit:** `Survive SIGBUS on client SHM pools`

---

## Phase 2: Wire-level `new_id` validation via `RequestDecoder`

**Goal:** Reject null, in-use, server-range, and duplicate-within-request `new_id` arguments inside a zero-allocation `RequestDecoder` during wire parsing, without generating `visit_new_ids` boilerplate in `src/protocol_generated.rs`.

**Edit:**
- `src/object.rs`
- `src/protocol.rs`
- `src/protocol_generated.rs`
- `src/clients.rs`
- `src/wayland_objects/ext_session_lock_surface_v1.rs`

### Contracts

In `src/object.rs`:

```rust
pub trait Parser: Constants {
    type Request: 'static;

    /// Decode the wire request and validate any `new_id` arguments against the client's
    /// live object table. Client-scoped object resolution for existing `object` arguments
    /// happens in request handlers after parsing.
    fn parse_request(req: RequestDecoder) -> Result<Self::Request, ParserError>;
}

#[derive(Debug, PartialEq, Eq)]
pub enum ParserError {
    Malformed,
    InvalidRequest,
    MissingFileDescriptor,
    /// String argument was not valid UTF-8
    InvalidString,
    /// A `new_id` argument was null (0), in the server range, already live, or duplicated
    /// within the same request.
    InvalidNewId(u32),
}
```

In `src/clients.rs`:

```rust
/// Wire request paired with optional validation of `new_id` arguments against a client's
/// live object table.
#[derive(derive_more::Deref, derive_more::DerefMut)]
pub struct RequestDecoder<'a> {
    #[deref]
    #[deref_mut]
    req: RawRequest<'a>,
    live_objects: Option<&'a BTreeMap<WaylandId, ClientObjectEntry>>,
    seen_inline: [u32; 4],
    seen_len: usize,
    seen_overflow: Vec<u32>,
}

impl<'a> RequestDecoder<'a> {
    fn for_client(
        req: RawRequest<'a>,
        live_objects: &'a BTreeMap<WaylandId, ClientObjectEntry>,
    ) -> Self {
        Self {
            req,
            live_objects: Some(live_objects),
            seen_inline: [0; 4],
            seen_len: 0,
            seen_overflow: Vec::new(),
        }
    }

    #[cfg(test)]
    pub(crate) fn without_client(req: RawRequest<'a>) -> Self {
        Self {
            req,
            live_objects: None,
            seen_inline: [0; 4],
            seen_len: 0,
            seen_overflow: Vec::new(),
        }
    }

    fn validate_new_id(&mut self, id: u32) -> Result<(), ParserError> {
        let Some(live_objects) = self.live_objects else {
            return Ok(());
        };
        if id == 0
            || id >= MIN_SERVER_ID
            || live_objects.contains_key(&WaylandId::from(id))
            || self.seen_inline[..self.seen_len].contains(&id)
            || self.seen_overflow.contains(&id)
        {
            return Err(ParserError::InvalidNewId(id));
        }
        if self.seen_len < self.seen_inline.len() {
            self.seen_inline[self.seen_len] = id;
            self.seen_len += 1;
        } else {
            self.seen_overflow.push(id);
        }
        Ok(())
    }

    /// Pop and validate a typed `new_id` argument.
    pub fn new_id<I: From<u32>>(&mut self) -> Result<I, ParserError> {
        let id = self.req.arguments.uint()?;
        self.validate_new_id(id)?;
        Ok(id.into())
    }

    /// Pop and validate an untyped `new_id` argument (interface string, version, id).
    pub fn new_id_with_interface<I: From<u32>>(&mut self) -> Result<(I, u32), ParserError> {
        let (id, version) = self.req.arguments.new_id_with_interface::<u32>()?;
        self.validate_new_id(id)?;
        Ok((id.into(), version))
    }
}
```

In `src/protocol.rs`:
- Keep `type_to_method_name` for `write_event_writer` unchanged (`RawEvent` uses `.id(...)` for typed `NewId`).
- Add `request_type_to_method_name(typ: protocol::Type, interface_name: Option<&String>) -> &'static str` used only in `write_parser`: identical to `type_to_method_name` except `protocol::Type::NewId` with `interface_name.is_some()` returns `"new_id"` (and `None` returns `"new_id_with_interface"`).
- In `write_parser`: emit `fn parse_request(mut req: RequestDecoder) -> Result<Self::Request, ParserError> {`.
- In `gen()` (around line 531): update the generated import to `use crate::{clients::{RequestDecoder, RawEvent, EventWriter}, object::{Parser, ParserError}};` (`RawRequest` has no other references in `src/protocol_generated.rs`).

### Steps

> **Ordering note:** `protocol_gen_tests::regenerate_protocol_generated` is a `#[test]` inside the `tema` crate itself (`src/protocol.rs:596-603`), so `src/protocol.rs` must be edited and run to regenerate `src/protocol_generated.rs` **before** changing `Parser::parse_request`'s signature in `src/object.rs` and `src/clients.rs`.

1. Update **only** `src/protocol.rs` first (keeping `src/object.rs`, `src/clients.rs`, and `src/protocol_generated.rs` compiling on `RawRequest`):
   - Add `request_type_to_method_name` returning `"new_id"` for typed `Type::NewId`.
   - Use `request_type_to_method_name` in `write_parser` (lines 254 and 269) and emit `mut req: RequestDecoder`.
   - Update the generated `use crate::...` header in `gen()` to import `RequestDecoder` (dropping unused `RawRequest`).
2. Regenerate `src/protocol_generated.rs` immediately by running:
   `cargo test regenerate_protocol_generated -- --ignored && cargo fmt`
   Verify with `git diff src/protocol_generated.rs` that the only changes are the header import, `parse_request(mut req: RequestDecoder)`, `req.id()?` -> `req.new_id()?` on `new_id` fields, and `rustfmt` line-wrapping of the few single-line match arms that cross 100 columns (zero new trait methods or `visit_new_ids` boilerplate).
3. Update `src/object.rs`: import `RequestDecoder` from `crate::clients`, change `Parser::parse_request` parameter from `RawRequest` to `RequestDecoder`, and add `ParserError::InvalidNewId(u32)`.
4. Update `src/clients.rs`:
   - Define `RequestDecoder<'a>` with `for_client`, `without_client` (`#[cfg(test)]`), `validate_new_id`, `new_id`, and `new_id_with_interface` (note: because `RequestDecoder` derefs to `RawRequest` which derefs to `Arguments`, `RequestDecoder::new_id_with_interface` takes precedence over `Arguments::new_id_with_interface` via inherent method resolution).
   - Update `Client::parse_and_log` to construct `RequestDecoder::for_client(req, &self.objects)` and call `R::parse_request(decoder)`.
   - Update `Client::parse` (and its doc comment at line 2926 to mention `wl_display.invalid_object` for invalid `new_id`s): match `Err(ParserError::InvalidNewId(id))` -> log a warning with `R::INTERFACE_NAME`, `object_id`, `self.id`, `id`, call `self.protocol_violation_disconnect(dispatcher, WaylandId::from(1u32), wl_display::Error::InvalidObject as u32, format!("invalid new id {id}"))`, and return `Err(AbortRequest::InvalidObject)`. Keep all other `Err(error)` arms returning `InvalidMethod` + `Err(AbortRequest::Malformed)`.
   - In `Client::add_object_entry`, add `debug_assert!(old.is_none(), "duplicate wayland id {wayland_id:?} inserted for client {:?}", self.id);` before unindexing `old` (defense-in-depth invariant check).
   - Import `RequestDecoder` in `mod clients_wire_tests` (`src/clients.rs:5157`) and update the 4 standalone `Parser::parse_request` calls (lines 5427–5430) to `RequestDecoder::without_client(request(50))`.
5. In `src/wayland_objects/ext_session_lock_surface_v1.rs` (line 513, inside `a_mapped_lock_surface_takes_input_without_entering_focus_history`), change the accidental `WlSurfaceId::from(21)` collision with `OUTPUT_OBJECT_ID = 21` to the unused id `WlSurfaceId::from(22)`.
6. Add tests in `src/clients.rs` (`mod type_index_tests`).

### Tests

- `clients::type_index_tests::a_new_id_that_is_null_in_use_or_in_the_server_range_is_fatal` (runs each `bad` id in `[0, 1, 3, MIN_SERVER_ID, u32::MAX]` against a fresh `(client, dispatcher)`, asserts `Err(AbortRequest::InvalidObject)`, `was_disconnected`, the queued `wl_display.error` wire payload has `object_id = 1` and `code = wl_display::Error::InvalidObject as u32`, original object 3 intact, `assert_type_index_consistent()`)
- `clients::type_index_tests::a_free_new_id_is_accepted_again_after_delete_id` (checks id `2`, `MIN_SERVER_ID - 1`, and id `3` after `delete_id(3)`)
- `clients::type_index_tests::a_registry_bind_to_an_id_in_use_is_fatal` (validates untyped `new_id_with_interface` path)
- `clients::type_index_tests::duplicate_new_ids_within_one_decoder_are_rejected` (constructs decoder with `RequestDecoder::for_client(req, &BTreeMap::new())`, decodes >4 distinct ids `[4, 5, 6, 7, 8]` to exercise both `seen_inline` and `seen_overflow`, then asserts duplicate inline id `4` and duplicate overflow id `8` both return `Err(ParserError::InvalidNewId(..))`)

### Done when

- `cargo fmt -- --check` passes.
- `cargo check --bins` passes.
- `git diff src/protocol_generated.rs` shows only import/signature/`req.new_id()?` replacements plus `rustfmt` wrapping (no generated `visit_new_ids` or helper methods).
- `cargo test -- clients::type_index_tests clients::clients_wire_tests` passes.
- `cargo test` passes with 0 failures (before committing).

**Commit:** `Reject invalid new_id arguments during wire decoding`

---

## Phase 3: Generational slot table for `io_uring` `RingId`

**Goal:** Replace the wrapping 32-bit `RingId` and `BTreeMap<RingId, Operation>` + `ignored_completions: BTreeSet<RingId>` with an O(1) generational slot table packing `(generation: u32, slot: u32)` into `io_uring`'s 64-bit `user_data`.

**Edit:**
- `src/io_uring/ring.rs`
- `src/io_uring/model.rs`
- `src/x11/io.rs`

### Contracts

In `src/io_uring/ring.rs`:

```rust
#[derive(Debug, Copy, Clone, Hash, Eq, PartialEq, PartialOrd, Ord)]
pub struct RingId {
    slot: u32,
    generation: u32,
}

impl RingId {
    /// Sentinel id that `fresh()` never returns (`slot == 0`).
    pub const INVALID: Self = Self { slot: 0, generation: 0 };

    /// Allocate a slot that is guaranteed not to be in use by any live operation on this thread.
    pub fn fresh() -> Self {
        RING_SLOT_POOL.with(|pool| pool.borrow_mut().alloc())
    }

    /// Return a retired operation's slot to the free list and advance its generation.
    /// Idempotent and safe to call on `INVALID` or already-released ids.
    pub(super) fn release(self) {
        RING_SLOT_POOL.with(|pool| pool.borrow_mut().release(self))
    }

    pub fn to_user_data(self) -> u64 {
        ((self.generation as u64) << 32) | (self.slot as u64)
    }

    pub fn from_user_data(user_data: u64) -> Self {
        Self {
            slot: (user_data & 0xFFFF_FFFF) as u32,
            generation: (user_data >> 32) as u32,
        }
    }

    pub(super) fn slot_index(self) -> usize {
        self.slot as usize
    }

    pub(super) fn generation(self) -> u32 {
        self.generation
    }
}

struct RingSlotPool {
    /// Generation of each slot. Index 0 is permanently reserved for `RingId::INVALID`.
    generations: Vec<u32>,
    /// Free slots available for O(1) reuse.
    free: Vec<u32>,
}

impl RingSlotPool {
    fn new() -> Self {
        Self { generations: vec![0], free: Vec::new() }
    }

    fn alloc(&mut self) -> RingId {
        if let Some(slot) = self.free.pop() {
            let generation = self.generations[slot as usize];
            return RingId { slot, generation };
        }
        let slot = u32::try_from(self.generations.len())
            .expect("io_uring slot table exhausted");
        self.generations.push(1);
        RingId { slot, generation: 1 }
    }

    fn release(&mut self, id: RingId) {
        let index = id.slot as usize;
        if index == 0 || index >= self.generations.len() {
            return;
        }
        if self.generations[index] != id.generation {
            return;
        }
        let next = self.generations[index].wrapping_add(1);
        self.generations[index] = if next == 0 { 1 } else { next };
        self.free.push(id.slot);
    }
}

thread_local! {
    static RING_SLOT_POOL: std::cell::RefCell<RingSlotPool> =
        std::cell::RefCell::new(RingSlotPool::new());
}
```

`Completed` in `src/io_uring/ring.rs`:

```rust
#[derive(Debug)]
pub struct Completed {
    pub id: RingId,
    pub result: i32,
}

impl From<&CompletionQueueEntry> for Completed {
    fn from(e: &CompletionQueueEntry) -> Self {
        Self { id: RingId::from_user_data(e.user_data), result: e.res }
    }
}
```

`PendingOps` in `src/io_uring/ring.rs`:

```rust
struct PendingSlot {
    generation: u32,
    op: Option<Operation>,
    ignored: bool,
}

#[derive(Default)]
pub(super) struct PendingOps {
    slots: Vec<PendingSlot>,
    len: usize,
}
```

Exact invariants of `PendingOps` methods (all `pub(super)` except internal `ensure_slot`; use `id.generation()` and `id.slot_index()` rather than raw field access so neither helper triggers `dead_code` in non-test builds):
- `pub(super) fn new() -> Self`: `Self::default()` (`slots: Vec::new()`, `len: 0`), used in `IoUringState::try_new`.
- `fn ensure_slot(&mut self, index: usize)`: grows `self.slots` with `PendingSlot { generation: 0, op: None, ignored: false }` while `self.slots.len() <= index`.
- `pub(super) fn insert(&mut self, id: RingId, op: Operation)`:
  - `let index = id.slot_index(); self.ensure_slot(index);`
  - `let slot = &mut self.slots[index];`
  - If `slot.generation != id.generation()`, set `slot.generation = id.generation(); slot.ignored = false;` (preserving `slot.ignored` when `Cancel`/`PollRemove` marked `id` ignored while `op` was still sitting in `to_push`).
  - `let prev = slot.op.replace(op); debug_assert!(prev.is_none(), "duplicate pending op for {id:?}"); if prev.is_none() { self.len += 1; }`
- `pub(super) fn remove(&mut self, id: RingId) -> Option<(Operation, bool)>`:
  - Bounds check `id.slot_index() < self.slots.len()` and `slot.generation == id.generation()`; if mismatch, return `None`.
  - `let op = slot.op.take()?;`
  - `self.len -= 1;`
  - `let ignored = std::mem::take(&mut slot.ignored);`
  - Return `Some((op, ignored))`.
- `pub(super) fn contains(&self, id: RingId) -> bool`: slot exists, `slot.generation == id.generation()`, and `slot.op.is_some()`.
- `pub(super) fn mark_ignored(&mut self, id: RingId)`:
  - `let index = id.slot_index(); if index == 0 { return; } self.ensure_slot(index);`
  - `let slot = &mut self.slots[index];`
  - If `slot.op.is_none()` and `slot.generation != id.generation()`, set `slot.generation = id.generation()`.
  - If `slot.generation == id.generation()`, set `slot.ignored = true`.
- `pub(super) fn clear_ignored_if_absent(&mut self, id: RingId)`:
  - If slot exists, `slot.generation == id.generation()`, and `slot.op.is_none()`, set `slot.ignored = false`.
- `pub(super) fn is_empty(&self) -> bool { self.len == 0 }` and `pub(super) fn len(&self) -> usize { self.len }`.
- `pub(super) fn values(&self) -> impl Iterator<Item = &Operation>`: iterates `self.slots.iter().filter_map(|s| s.op.as_ref())`.
- `pub(super) fn cancellable_ids(&self) -> Vec<RingId>`: iterates `self.slots.iter().enumerate()` where `op.as_ref().is_some_and(|op| !op.is_cancellation())`, returning `RingId { slot: index as u32, generation: slot.generation }`.
- `pub(super) fn clear_and_release(&mut self)`: for every `(index, slot)` in `self.slots.iter_mut().enumerate()`, clear `slot.ignored = false`, and if `slot.op.take().is_some()`, call `RingId { slot: index as u32, generation: slot.generation }.release()`; set `self.len = 0`.

### Steps

1. In `src/io_uring/ring.rs`:
   - Remove the unused `BTreeMap` import (if no longer used in `ring.rs`).
   - Replace `RingId(pub u32)` with the generational `RingId { slot, generation }`, `RingSlotPool`, and `RING_SLOT_POOL` thread-local above.
   - Change `Operation::id` visibility (`src/io_uring/ring.rs:307`) from `fn id(&self) -> Option<RingId>` to `pub(super) fn id(&self) -> Option<RingId>`.
   - Update `Completed` to drop `pub user_data: u32` and decode `id: RingId::from_user_data(e.user_data)`.
   - Add `#[derive(Default)] pub(super) struct PendingOps` (keeping `let mut pending = Default::default();` in `ring.rs:916, 933` compiling) and update `IoUring::push_entries` parameter from `pending: &mut BTreeMap<RingId, Operation>` to `pending: &mut PendingOps`.
2. In `src/io_uring/model.rs`:
   - Remove `BTreeMap` / `BTreeSet` imports if unused; import `PendingOps` from `super::ring`.
   - Replace `pending: BTreeMap<RingId, Operation>` and `ignored_completions: BTreeSet<RingId>` on `IoUringState` with `pending: PendingOps`.
   - Update `Cancel` / `PollRemove` arms: only call `self.pending.mark_ignored(target)` when `self.pending.contains(target) || self.to_push.iter().any(|op| op.id() == Some(target))` (prevents a stale cancel for an already-retired generation from overwriting a newer generation's `ignored` flag when the SQ is full).
   - Update `sendmsg_ids_on` to iterate `self.pending.values().chain(self.to_push.iter())`.
   - Update `drain`:
     - Replace `self.to_push.clear()` with `for op in self.to_push.drain(..) { if let Some(id) = op.id() { id.release(); } }`.
     - Replace `targets` collection with `self.pending.cancellable_ids()`, calling `self.pending.mark_ignored(target)`.
     - After the drain loop (covering early exit on submit/wait error or spin limit), drain and release any remaining `self.to_push` ids (`for op in self.to_push.drain(..) { if let Some(id) = op.id() { id.release(); } }`) and call `self.pending.clear_and_release()`.
   - Update `process_completed`:
     - Destructure `let Completed { id, result } = completed;`.
     - `let Some((op, was_ignored)) = self.pending.remove(id) else { self.pending.clear_ignored_if_absent(id); return; };`
     - On `self.draining || was_ignored`: close accepted fd if `Operation::Accept` and `result >= 0`, call `id.release()`, return.
     - On `result < 0`: update `Cancel`/`PollRemove` arms to call `self.pending.clear_ignored_if_absent(target)`, handle error redispatches as before, and call `id.release()` on every arm before returning.
     - On `result >= 0`:
       - `Operation::Poll { id, fd, dispatch_to: to }`: re-insert into `self.pending` (`self.pending.insert(id, ...)`), do **not** call `id.release()`.
       - `Operation::ReadSome { .. }`: call `id.release()` **before** the `if nbytes == 0` early `return;` (`src/io_uring/model.rs:588-591`) so EOF does not leak the slot.
       - `Operation::ReadWrite { .. }`: call `id.release()` on **both** early-return completion paths (`nbytes_processed == buffer.len()` at line 627 and `Self::is_eof` at line 633); do **not** call `id.release()` when re-queueing a partial read/write via `self.push_op`.
       - All other arms (`NoOp`, `Cancel`, `PollRemove`, `Recvmsg`, `Sendmsg`, `Accept`): handle normally (calling `self.pending.clear_ignored_if_absent(target)` for `Cancel`/`PollRemove`), and call `id.release()`.
   - Update `an_ignored_accept_completion_closes_the_accepted_fd` in `mod write_fds_tests`: replace `ring.ignored_completions.insert(id)` with `ring.pending.mark_ignored(id)` and `Completed { user_data: 0, id, result: raw }` with `Completed { id, result: raw }`.
3. In `src/x11/io.rs`:
   - Line 362: update `assert_ne!(read_id, RingId(0));` to `assert_ne!(read_id, RingId::INVALID);`.
4. Add unit tests in `src/io_uring/ring.rs` and `src/io_uring/model.rs`.

### Tests

- `io_uring::ring::ring_id_tests::released_slot_is_reused_with_a_higher_generation_and_distinct_user_data` (on a fresh local `RingSlotPool::new()`: alloc `a`, release `a`, alloc `b`: same slot, `b.generation() > a.generation()`, `a.to_user_data() != b.to_user_data()`, round-trips through `CompletionQueueEntry` -> `Completed::from`)
- `io_uring::ring::ring_id_tests::live_slot_is_never_reused_while_occupied` (on a fresh local `RingSlotPool::new()`: alloc `long_lived`, repeatedly alloc+release 1,000 transient ids: none equals `long_lived`, and `pool.generations.len() == 3` — reserved slot 0 plus the 2 allocated slots)
- `io_uring::ring::ring_id_tests::stale_generation_does_not_remove_or_clear_reused_slot` (insert `(slot, gen+1)` in `PendingOps`, call `remove` / `clear_ignored_if_absent` with `(slot, gen)`: returns `None`, live op untouched)
- `io_uring::ring::ring_id_tests::mark_ignored_before_insert_is_preserved_for_same_generation_and_cleared_for_new` (test `Cancel` arriving while op is in `to_push`)
- `io_uring::ring::ring_id_tests::double_release_and_invalid_release_are_no_ops`
- `io_uring::model::write_fds_tests::an_ignored_accept_completion_closes_the_accepted_fd` (updated existing test)

### Done when

- `cargo fmt -- --check` passes.
- `cargo check --bins` passes.
- `cargo test -- io_uring x11::io` passes.
- `cargo test` passes with 0 failures (before committing).

**Commit:** `Use a generational slot table for io_uring RingIds`

---

## Phase 4: Mechanical migration of client event test assertions to `Dispatcher` sent-event helpers

**Goal:** Record emitted client events on `Dispatcher` under `#[cfg(test)]` (`SentClientEvent` with `fd_count: usize`, retaining no `Rc<OwnedFd>`) and mechanically migrate all 54 test files from inspecting `IoUringAction::Sendmsg` to `Dispatcher::test_for_each_sent_event` / `test_has_sent_event`, with zero production behavior change.

**Edit:**
- `src/runner.rs`
- `src/clients.rs`
- `src/capture.rs`
- `src/seat.rs`
- `src/session.rs`
- `src/wayland_objects/color_management/tests.rs`
- `src/wayland_objects/ext_background_effect_manager_v1.rs`
- `src/wayland_objects/ext_idle_notifier_v1.rs`
- `src/wayland_objects/ext_transient_seat_manager_v1.rs`
- `src/wayland_objects/ext_workspace_manager_v1.rs`
- `src/wayland_objects/wl_data_offer.rs`
- `src/wayland_objects/wl_output.rs`
- `src/wayland_objects/wl_registry.rs`
- `src/wayland_objects/wl_seat.rs`
- `src/wayland_objects/wl_shm.rs`
- `src/wayland_objects/wl_surface.rs`
- `src/wayland_objects/wp_alpha_modifier_v1.rs`
- `src/wayland_objects/wp_color_representation_manager_v1.rs`
- `src/wayland_objects/wp_commit_timer_v1.rs`
- `src/wayland_objects/wp_content_type_manager_v1.rs`
- `src/wayland_objects/wp_fifo_manager_v1.rs`
- `src/wayland_objects/wp_fractional_scale_manager_v1.rs`
- `src/wayland_objects/wp_security_context_manager_v1.rs`
- `src/wayland_objects/wp_security_context_v1.rs`
- `src/wayland_objects/wp_tearing_control_manager_v1.rs`
- `src/wayland_objects/xdg_activation_v1.rs`
- `src/wayland_objects/xdg_foreign.rs`
- `src/wayland_objects/xdg_session_manager_v1.rs`
- `src/wayland_objects/xdg_surface.rs`
- `src/wayland_objects/xdg_toplevel_drag_v1.rs`
- `src/wayland_objects/xdg_toplevel_icon_manager_v1.rs`
- `src/wayland_objects/xwayland_shell_v1.rs`
- `src/wayland_objects/zwlr_layer_shell_v1.rs`
- `src/wayland_objects/zwlr_layer_surface_v1.rs`
- `src/wayland_objects/zwlr_output_configuration_v1.rs`
- `src/wayland_objects/zwlr_output_manager_v1.rs`
- `src/wayland_objects/zwlr_output_power_manager_v1.rs`
- `src/wayland_objects/zwlr_virtual_pointer_manager_v1.rs`
- `src/wayland_objects/zwlr_virtual_pointer_v1.rs`
- `src/wayland_objects/zwp_input_method_keyboard_grab_v2.rs`
- `src/wayland_objects/zwp_input_method_v2.rs`
- `src/wayland_objects/zwp_input_popup_surface_v2.rs`
- `src/wayland_objects/zwp_input_timestamps_v1.rs`
- `src/wayland_objects/zwp_keyboard_shortcuts_inhibit_manager_v1.rs`
- `src/wayland_objects/zwp_linux_buffer_params_v1.rs`
- `src/wayland_objects/zwp_linux_dmabuf_feedback_v1.rs`
- `src/wayland_objects/zwp_linux_dmabuf_v1.rs`
- `src/wayland_objects/zwp_pointer_gestures_v1.rs`
- `src/wayland_objects/zwp_relative_pointer_v1.rs`
- `src/wayland_objects/zwp_text_input_v3.rs`
- `src/wayland_objects/zwp_virtual_keyboard_v1.rs`
- `src/wayland_objects/zxdg_decoration_manager_v1.rs`
- `src/wayland_objects/zxdg_output_v1.rs`
- `src/xwayland/selection_source.rs`
- `src/xwayland/xwm/capture_tests.rs`

### Contracts

In `src/runner.rs`:

```rust
#[cfg(test)]
pub(crate) struct SentClientEvent {
    pub(crate) buffer: Box<[u8]>,
    pub(crate) fd_count: usize,
}
```

Add `#[cfg(test)] sent_events: Vec<SentClientEvent>` to `Dispatcher` (initialized to `Vec::new()` in `Dispatcher::default()`), and in `#[cfg(test)] impl Dispatcher`:

```rust
pub(crate) fn test_record_sent_event(&mut self, event: SentClientEvent) {
    self.sent_events.push(event);
}

pub(crate) fn test_for_each_sent_event(&self, mut visit: impl FnMut(&SentClientEvent)) {
    for event in &self.sent_events {
        visit(event);
    }
}

pub(crate) fn test_has_sent_event(&self, predicate: impl Fn(&SentClientEvent) -> bool) -> bool {
    self.sent_events.iter().any(predicate)
}

pub(crate) fn test_count_sent_events(&self, predicate: impl Fn(&SentClientEvent) -> bool) -> usize {
    self.sent_events.iter().filter(|event| predicate(event)).count()
}

pub(crate) fn test_clear_sent_events(&mut self) {
    self.sent_events.clear();
}
```

### Steps

1. In `src/runner.rs`, add `SentClientEvent`, the `#[cfg(test)] sent_events` field on `Dispatcher`, and `test_record_sent_event`, `test_for_each_sent_event`, `test_has_sent_event`, `test_count_sent_events`, `test_clear_sent_events`.
2. In `src/clients.rs`, inside `ClientDispatcher::send_event` (line 4025):
   - Convert `event.into_bytes()` once into `buffer: Box<[u8]>`.
   - Under `#[cfg(test)]`, call:
     ```rust
     self.dispatcher.test_record_sent_event(crate::runner::SentClientEvent {
         buffer: buffer.clone(),
         fd_count: fds.len(),
     });
     ```
   - Keep dispatching `IoUringAction::Sendmsg { fd: self.client_fd, buffer, fds, dispatch_to: Redispatcher::None }` in this phase so production behavior is unchanged.
3. Mechanically migrate every client-event test assertion in the 54 files listed in **Edit** (other than `src/runner.rs`):
   - `dispatcher.test_for_each_queued_action::<IoUringAction>(|action| { if let IoUringAction::Sendmsg { buffer, .. } = action { ... } })` -> `dispatcher.test_for_each_sent_event(|event| { let buffer = &event.buffer; ... })`
   - `dispatcher.test_has_queued_action::<IoUringAction>(|action| matches!(action, IoUringAction::Sendmsg { .. }))` -> `dispatcher.test_has_sent_event(|_| true)` (or with predicate on `&event.buffer`)
   - `dispatcher.test_count_queued_action::<IoUringAction>(|action| matches!(action, IoUringAction::Sendmsg { buffer, .. } if ...))` -> `dispatcher.test_count_sent_events(|event| ...)` (used in `src/wayland_objects/zwp_pointer_gestures_v1.rs:463` and `src/wayland_objects/zwp_relative_pointer_v1.rs:153, 189, 196`).
   - In `src/wayland_objects/zwp_keyboard_shortcuts_inhibit_manager_v1.rs:522-524, 549-551`: migrate the two `fixture.dispatcher.test_take_queued_actions::<IoUringAction>();` calls (which discard earlier sent events before checking `sent(&fixture.dispatcher)`) to `fixture.dispatcher.test_clear_sent_events();`.
   - In `src/wayland_objects/zwp_linux_dmabuf_feedback_v1.rs` (line 452): use `event.buffer` and `event.fd_count` (instead of `fds.len()`).
   - Remove now-unused `IoUringAction` imports in test modules where `IoUringAction` was only used for `Sendmsg` (to keep builds warning-free).
   - **Exception in `src/clients.rs`:** Leave `closing_a_client_hands_its_socket_to_the_ring_after_its_last_event` (line 7705) untouched in Phase 4 — it explicitly asserts on `IoUringAction::Sendmsg` vs `IoUringAction::CloseWhenSent` ordering and is replaced in Phase 5.
4. Verify with `git grep -n "IoUringAction::Sendmsg" src/ ':!src/io_uring/' ':!src/process/'` that only `ClientDispatcher::send_event` and `closing_a_client_hands_its_socket_to_the_ring_after_its_last_event` remain.

### Tests

- All existing 2,871+ `tema` tests and 30 `temactl` tests pass unchanged in behavior.

### Done when

- `cargo fmt -- --check` passes.
- `cargo check --bins` passes.
- `git grep -n "IoUringAction::Sendmsg" src/ ':!src/io_uring/' ':!src/process/'` returns only `src/clients.rs` (lines in `send_event` and `closing_a_client_hands_its_socket_to_the_ring_after_its_last_event`).
- `cargo test` passes with 0 failures (before committing).

**Commit:** `Record client events on Dispatcher for tests`

---

## Phase 5: Per-client coalescing `ClientOutbox`, non-blocking `sendmsg`, and one-shot `PollOut`

**Goal:** Coalesce outgoing Wayland events per client in a bounded `ClientOutbox`, send them synchronously via non-blocking `sendmsg(MSG_DONTWAIT | MSG_NOSIGNAL)` with zero-copy partial-send resumption, arm one-shot `IoUringAction::PollOut` only on `EAGAIN`, disconnect slow peers cleanly, and delete `IoUringAction::CloseWhenSent`.

**Edit:**
- `src/io_uring/ring.rs`
- `src/io_uring/model.rs`
- `src/clients.rs`

### Contracts

In `src/io_uring/ring.rs` and `src/io_uring/model.rs`:
- Add `IoUringAction::PollOut`:
  ```rust
  /// One-shot `POLLOUT` readiness notification (not multishot).
  PollOut {
      id: Option<RingId>,
      fd: RawFd,
      dispatch_to: Redispatcher<std::io::Result<PollCompleted>>,
  },
  ```
- Add `Operation::PollOut { id: RingId, fd: RawFd, dispatch_to: Redispatcher<std::io::Result<PollCompleted>> }`.
- In `SubmissionQueueEntry::apply_operation`:
  ```rust
  Operation::PollOut { id, fd, dispatch_to: _ } => {
      self.opcode = IORING_OP_POLL_ADD;
      self.fd = *fd;
      self.flags = libc::POLLOUT as u32;
      self.len = 0; // one-shot
      self.user_data = id.to_user_data();
  }
  ```
- In `IoUringState::process_completed`:
  - `result < 0`: `Operation::PollOut { dispatch_to, .. } => { dispatcher.redispatch_to(dispatch_to, Err(io_err())); id.release(); return; }`
  - `result >= 0`: `Operation::PollOut { dispatch_to: to, .. } => { dispatcher.redispatch_to(to, Ok(PollCompleted {})); id.release(); }` (never re-inserted into `self.pending`).
- Remove `IoUringAction::CloseWhenSent`, `IoUringState::closing`, `sendmsg_ids_on`, `sendmsg_finished`, `is_closing`, `PendingOps::values` (no longer needed once `sendmsg_ids_on` is gone), and the 3 `close_when_sent_*` tests in `src/io_uring/model.rs`.
- Make `write_fds` in `src/io_uring/model.rs` `pub(crate) fn write_fds(fds: &[impl AsRawFd]) -> Box<[u8]>` and re-export `pub(crate) use super::types::empty_msghdr;` from `src/io_uring/model.rs` (`src/io_uring/mod.rs` keeps `mod types;` private), so `ClientOutbox` calls `crate::io_uring::model::write_fds` and `crate::io_uring::model::empty_msghdr` directly.

In `src/clients.rs`:

```rust
/// Maximum queued outgoing bytes per client before disconnecting a peer that stopped reading.
pub(crate) const MAX_QUEUED_SEND_BYTES: usize = 4 * 1024 * 1024;
/// Maximum queued outgoing file descriptors per client before disconnecting.
pub(crate) const MAX_QUEUED_SEND_FDS: usize = 512;
/// `libwayland-client`'s `recvmsg` cmsg buffer holds at most 28 fds per message (`MAX_FDS_OUT`).
const MAX_FDS_PER_SENDMSG: usize = 28;
/// Compact the outbox buffer once at least this many leading bytes have been sent and half is dead.
const OUTBOX_COMPACT_THRESHOLD: usize = 64 * 1024;

struct QueuedFd {
    /// Monotonic stream byte offset where the event carrying this fd starts.
    byte_offset: u64,
    fd: Rc<OwnedFd>,
}

#[derive(Debug, Eq, PartialEq)]
enum OutboxOverflow {
    Bytes,
    Fds,
}

enum FlushResult {
    Drained,
    WouldBlock,
    Error(std::io::Error),
}

struct ClientOutbox {
    bytes: Vec<u8>,
    read_pos: usize,
    /// Monotonic byte offset corresponding to `bytes[0]`.
    base_offset: u64,
    fds: VecDeque<QueuedFd>,
    /// True once `ClientAction::Flush` has been dispatched and has not run yet.
    flush_scheduled: bool,
    /// Set on `ClientAction::Close` or `OutboxOverflow` so teardown/post-overflow code cannot
    /// refill the outbox or schedule new flushes.
    closing: bool,
}
```

Exact `ClientOutbox` chunking & sending rules:
1. `pending_bytes(&self) -> usize { self.bytes.len() - self.read_pos }`
2. `is_empty(&self) -> bool { self.read_pos == self.bytes.len() }`
3. `push(&mut self, event_bytes: &[u8], event_fds: Vec<Rc<OwnedFd>>) -> Result<(), OutboxOverflow>`:
   - Check `self.pending_bytes().saturating_add(event_bytes.len()) > MAX_QUEUED_SEND_BYTES` -> `Err(OutboxOverflow::Bytes)`.
   - Check `self.fds.len().saturating_add(event_fds.len()) > MAX_QUEUED_SEND_FDS` -> `Err(OutboxOverflow::Fds)`.
   - Compute `event_start = self.base_offset + self.bytes.len() as u64`.
   - `self.bytes.extend_from_slice(event_bytes);`
   - For each `fd` in `event_fds`, `self.fds.push_back(QueuedFd { byte_offset: event_start, fd });`
   - Return `Ok(())`.
4. `next_chunk(&self) -> (&[u8], usize /* fd_count */)`:
   - `let avail = &self.bytes[self.read_pos..];`
   - `let start_offset = self.base_offset + self.read_pos as u64;`
   - If `self.fds.is_empty()` -> `(avail, 0)`.
   - Else if `self.fds[0].byte_offset > start_offset`:
     - Send bytes up to the first fd's event boundary with 0 fds: `let len = (self.fds[0].byte_offset - start_offset) as usize; (&avail[..len], 0)`.
   - Else (`self.fds[0].byte_offset <= start_offset`):
     - Take up to `MAX_FDS_PER_SENDMSG` (`28`) fds from the front of `self.fds`.
     - If `self.fds.len() > MAX_FDS_PER_SENDMSG`:
       - Look at `boundary = self.fds[MAX_FDS_PER_SENDMSG].byte_offset`.
       - If `boundary > start_offset`, `chunk_len = (boundary - start_offset) as usize`.
       - Else (single event with >28 fds), `chunk_len = 1` (at least 1 byte is required for `SCM_RIGHTS` on `SOCK_STREAM`).
       - Return `(&avail[..chunk_len], MAX_FDS_PER_SENDMSG)`.
     - Else: return `(avail, self.fds.len())`.
5. `flush(&mut self, fd: RawFd) -> FlushResult`:
   - Loop while `!self.is_empty()`:
     - `(chunk, fd_count) = self.next_chunk()`.
     - Build `buffer_aux` via `crate::io_uring::model::write_fds(&raw_fds[..fd_count])` when `fd_count > 0` (collecting the first `fd_count` raw fds from `self.fds` into a stack `[RawFd; MAX_FDS_PER_SENDMSG]` array — zero heap allocation for the fd slice!).
     - Build `libc::iovec` pointing to `chunk` and `msghdr = crate::io_uring::model::empty_msghdr()`, setting `msg_control`/`msg_controllen` when `!buffer_aux.is_empty()`.
     - Call `libc::sendmsg(fd, &msghdr, libc::MSG_DONTWAIT | libc::MSG_NOSIGNAL)`.
     - If `res < 0`:
       - `let err = std::io::Error::last_os_error();`
       - If `err.kind() == std::io::ErrorKind::Interrupted` (`EINTR`): `continue;`.
       - If `err.kind() == std::io::ErrorKind::WouldBlock` (`EAGAIN`/`EWOULDBLOCK`): return `FlushResult::WouldBlock` (do **not** pop fds or advance `read_pos`).
       - Otherwise: `self.clear(); return FlushResult::Error(err);`.
     - If `res == 0`:
       - `self.clear(); return FlushResult::Error(std::io::ErrorKind::WriteZero.into());`.
     - `let sent = res as usize;`
     - Advance `self.read_pos += sent;`
     - Pop and drop `fd_count` entries from `self.fds` (the kernel transferred them with the first byte; dropping sole-owner `Rc<OwnedFd>`s closes clipboard pipe ends immediately).
     - Compact `self.bytes`:
       - If `self.read_pos == self.bytes.len()`: `self.base_offset += self.bytes.len() as u64; self.bytes.clear(); self.read_pos = 0;` and if `self.bytes.capacity() > OUTBOX_COMPACT_THRESHOLD`, call `self.bytes.shrink_to(OUTBOX_COMPACT_THRESHOLD);` (so a transient backpressure burst does not retain a multi-MiB idle buffer for the life of the client).
       - Else if `self.read_pos >= OUTBOX_COMPACT_THRESHOLD && self.read_pos * 2 >= self.bytes.len()`: `self.bytes.drain(..self.read_pos); self.base_offset += self.read_pos as u64; self.read_pos = 0;`
   - Return `FlushResult::Drained`.
6. `clear(&mut self)`: `self.base_offset += self.bytes.len() as u64; self.bytes.clear(); self.read_pos = 0; self.fds.clear();`

New `ClientAction` variants in `src/clients.rs`:

```rust
/// Flush coalesced outgoing Wayland events on the client socket.
Flush,
/// The client socket became writable after a non-blocking send hit `EAGAIN`.
Writable(std::io::Result<crate::io_uring::ring::PollCompleted>),
```

### Steps

1. In `src/io_uring/ring.rs`:
   - Add `Operation::PollOut { id, fd, dispatch_to }` with `Debug`, `Operation::id`, and `SubmissionQueueEntry::apply_operation` (`IORING_OP_POLL_ADD`, `POLLOUT`, `len = 0`).
   - Remove `PendingOps::values` (now unused once `sendmsg_ids_on` is deleted).
2. In `src/io_uring/model.rs`:
   - Add `IoUringAction::PollOut` (plus `Debug` arm and `Model::process` arm calling `self.push_op(Operation::PollOut { ... })`).
   - Handle `Operation::PollOut` in `process_completed` (both `result < 0` and `result >= 0`, calling `id.release()` and never re-inserting).
   - Remove `IoUringAction::CloseWhenSent`, `IoUringState::closing`, `sendmsg_ids_on`, `sendmsg_finished`, `is_closing`, the `is_closing` check in `Operation::Sendmsg` error logging, the `self.sendmsg_finished(fd);` calls in **both** `Operation::Sendmsg` arms (`result < 0` at line 543 and `result >= 0` at line 606), and the now-stale client-event comments in `Operation::Sendmsg` (`src/io_uring/model.rs:534-536, 598-600`).
   - Change `fn write_fds` to `pub(crate) fn write_fds` and replace the private `types::empty_msghdr` import at `src/io_uring/model.rs:22` with `pub(crate) use super::types::empty_msghdr;` (avoiding duplicate-import `E0252`).
   - Remove the 3 `close_when_sent_*` tests and the now-unused `fn read_to_end` helper (`src/io_uring/model.rs:1125-1143`) in `mod write_fds_tests`, and add a `poll_out` test verifying one-shot `POLLOUT` delivery on a writable socketpair.
3. In `src/clients.rs`:
   - Update imports: add `RefCell` (`std::cell::{Cell, RefCell}`) and `PollCompleted` (`crate::io_uring::ring::{AcceptCompleted, PollCompleted, RecvmsgCompleted, RingId}`).
   - Implement `ClientOutbox` (`MAX_QUEUED_SEND_BYTES`, `MAX_QUEUED_SEND_FDS`, `MAX_FDS_PER_SENDMSG`, `push`, `next_chunk`, `flush`, `clear`, `pending_bytes`, `is_empty`).
   - Update `Client`:
     - Change `fd: Rc<OwnedFd>` to `fd: OwnedFd` (remove stale `CloseWhenSent` comment).
     - Add `outbox: Rc<RefCell<ClientOutbox>>`, `poll_out_op_id: Option<RingId>`, and `#[cfg(test)] dummy_fd: bool`.
     - Initialize `dummy_fd: false` in `Client::new` (so real socketpair tests and `Runner` tests exercise the full `Flush`/`sendmsg`/`PollOut` path), and set `client.dummy_fd = true` inside `Client::new_for_tests` and `Client::new_xwayland_for_tests` (which open `/dev/null`, so unit tests that drain `ClientAction`s never hit `ENOTSOCK` on `/dev/null` or observe unexpected `ClientAction::Flush` entries in `Dispatcher`). Provide `fn is_dummy_fd(&self) -> bool` on both `Client` and `ClientDispatcher` (`#[cfg(test)] { self.dummy_fd }` / `#[cfg(not(test))] { false }`).
   - Update `ClientDispatcher`:
     - Replace `client_fd: RawFd` (no longer used once `send_event` writes to `outbox`, and update the doc comment at line 3920) with `outbox: Rc<RefCell<ClientOutbox>>` and `#[cfg(test)] dummy_fd: bool` (copied from `client` in `ClientDispatcher::make`).
     - Keep `send_wl_display_error` sending the `wl_display.error` and calling `self.disconnect_client(self.client_id)` (preserving existing unit tests that invoke `object.on(...)` multiple times on one `Client` to test several error codes in one fixture; `disconnect_client` still deduplicates `Close` via `self.client_dead.replace(true)` and `Client::process` still drops subsequent `MsgReceived`/`FdsReceived` when `self.dead.get()` is true).
     - Update `ClientDispatcher::send_event`:
       - Borrow `let mut outbox = self.outbox.borrow_mut();` and if `outbox.closing`, return early (teardown / post-overflow does not refill the outbox).
       - Serialize `let fds = event.take_fds(); #[cfg(test)] let fd_count = fds.len(); let buffer = event.into_bytes();`.
       - Match `outbox.push(&buffer, fds)`:
         - On `Err(reason)`: log warning (`"client {:?} outgoing backlog exceeded ({reason:?}), disconnecting"`), set `outbox.closing = true`, call `outbox.clear()`, drop `outbox`, call `self.disconnect_client(self.client_id)`, return.
         - On `Ok(())`:
           - Under `#[cfg(test)]`, record `SentClientEvent { buffer, fd_count }` via `self.dispatcher.test_record_sent_event(...)` (only when `push` succeeded, so overflow-rejected events are not recorded as sent).
           - If `!self.is_dummy_fd() && !outbox.flush_scheduled`, set `outbox.flush_scheduled = true`, drop `outbox`, and call `self.dispatch_to(self.client_id, ClientAction::Flush)`.
   - Add `Client::flush_outbox(&mut self, dispatcher: &mut ClientDispatcher)`:
     - If `self.is_dummy_fd()`, return early.
     - Bind `let result = self.outbox.borrow_mut().flush(self.fd.as_raw_fd());` before matching so the `RefMut` borrow is dropped before calling `dispatcher`:
       - `FlushResult::Drained` -> nothing to do.
       - `FlushResult::WouldBlock` -> if `!self.dead.get()` && `self.poll_out_op_id.is_none()`: allocate `let poll_id = RingId::fresh(); self.poll_out_op_id = Some(poll_id);` and dispatch `IoUringAction::PollOut { id: Some(poll_id), fd: self.fd.as_raw_fd(), dispatch_to: Redispatcher::to_instance(self.id, ClientAction::Writable) }`.
       - `FlushResult::Error(error)` -> log debug/warn and `dispatcher.disconnect_client(self.id)`.
   - In `Client::process`:
     - Handle `ClientAction::Flush`:
       - `self.outbox.borrow_mut().flush_scheduled = false;`
       - If `self.poll_out_op_id.is_none()`, call `self.flush_outbox(&mut dispatcher)`.
     - Handle `ClientAction::Writable(result)`:
       - `self.poll_out_op_id = None;`
       - Match `result`: `Ok(_)` -> `self.flush_outbox(&mut dispatcher)`, `Err(error)` -> log and `dispatcher.disconnect_client(self.id)`.
     - Update `ClientAction::Close`:
       - At the **top** of the `Close` arm (before `on_client_disconnect`), set `self.dead.set(true);` and `self.outbox.borrow_mut().closing = true;` so disconnect cleanup cannot push events or schedule `ClientAction::Flush` on the closing client.
       - If `let Some(poll_id) = self.poll_out_op_id.take()`, dispatch `IoUringAction::PollRemove { target: poll_id }`.
       - Best-effort non-blocking flush before dropping the socket: `if !self.is_dummy_fd() { let _ = self.outbox.borrow_mut().flush(self.fd.as_raw_fd()); } self.outbox.borrow_mut().clear();`.
       - Remove `dispatcher.dispatch(IoUringAction::CloseWhenSent { ... });`.
   - Replace `closing_a_client_hands_its_socket_to_the_ring_after_its_last_event` in `src/clients.rs` with real-socketpair tests (`Client::new(...)`, so `dummy_fd == false`) for `ClientOutbox` and `Client::Close`.

### Tests

- `io_uring::model::write_fds_tests::poll_out_fires_once_when_socket_becomes_writable` (fills socket buffer, arms `PollOut`, drains peer, verifies callback fires once and `ring.pending.is_empty()`)
- `clients::outbox_tests::multiple_events_coalesce_into_one_flush_in_order`
- `clients::outbox_tests::partial_send_resumes_at_offset_and_delivers_fds_once` (shrunk `SO_SNDBUF`, 300 KiB event with pipe fd + second event, verify exact byte stream, exactly 1 fd received, and sole-owner pipe closes -> reader sees EOF)
- `clients::outbox_tests::fd_batches_exceeding_28_are_split_across_sendmsg_calls` (queues 35 events each carrying 1 fd, verifies receiver with a 28-fd `cmsg` buffer receives all 35 fds with zero `MSG_CTRUNC`)
- `clients::outbox_tests::eagain_arms_one_poll_out_and_writable_drains_the_rest` (fills send buffer, verifies `ClientAction::Flush` queues exactly one `IoUringAction::PollOut`, draining peer + `ClientAction::Writable(Ok(PollCompleted {}))` drains the remainder)
- `clients::outbox_tests::backlog_exceeding_max_bytes_or_fds_clears_outbox_and_disconnects` (tests both `MAX_QUEUED_SEND_BYTES` and `MAX_QUEUED_SEND_FDS`, verifies `ClientManagerAction::Close` queued, outbox cleared, and overflow event not recorded in `SentClientEvent`)
- `clients::outbox_tests::closing_a_client_flushes_fatal_error_cancels_poll_out_and_closes_socket` (real socketpair: queues `wl_display.error`, arms a pending `poll_out_op_id`, runs `ClientAction::Close`, verifies `PollRemove` queued, peer reads the `wl_display.error` bytes, and dropping `Client` yields EOF on peer)
- `clients::outbox_tests::closing_a_client_whose_peer_stopped_reading_does_not_block` (full send buffer + `ClientAction::Close` returns immediately and closes socket)

### Done when

- `cargo fmt -- --check` passes.
- `cargo check --bins` passes.
- `git grep -n "CloseWhenSent" src/` returns no matches.
- `cargo test -- io_uring clients::outbox_tests clients::type_index_tests` passes.
- `cargo test` passes with 0 failures (before committing).

**Commit:** `Coalesce client events in a bounded non-blocking outbox with POLLOUT fallback`
