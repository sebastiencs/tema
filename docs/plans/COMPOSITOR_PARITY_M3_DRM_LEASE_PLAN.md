# M3: DRM Lease (`wp-drm-lease-v1`) Plan

Implement `wp-drm-lease-v1` in `tema` so VR headsets and other `non_desktop == 1` DRM displays are advertised per DRM device, leased via `DRM_IOCTL_MODE_CREATE_LEASE` with tracked `lessee_id`s, and cleanly revoked via `DRM_IOCTL_MODE_REVOKE_LEASE` on client drop, hot-unplug, or GPU loss.

## Prerequisites

- Design doc: `docs/designs/COMPOSITOR_PARITY_DESIGN.md` (M3, D3).
- Generated protocol types already exist in `src/protocol_generated.rs` (`wp_drm_lease_device_v1`, `wp_drm_lease_connector_v1`, `wp_drm_lease_request_v1`, `wp_drm_lease_v1`).
- No new Cargo dependencies.

## Read first

- `src/kms/abi.rs` (lines 360–375, 565–575, 640–650, 825–835)
- `src/kms/device.rs` (lines 695–720)
- `src/drm.rs` (lines 605–625, 2760–2790, 3030–3075, 3149–3180, 4450–4460, 7280–7315, 7865–7880, 8275–8315)
- `src/drm/node.rs` (lines 140–170)
- `src/udev.rs` (lines 220–230, 450–485, 705–755, 890–955, 1085–1110)
- `src/wayland_objects/mod.rs` (lines 225–240)
- `src/wayland_objects/wp_linux_drm_syncobj_manager_v1.rs` (lines 1–50 — per-DRM global template)
- `src/security_context.rs` (lines 165–210)
- `src/clients.rs` (lines 1178–1240, 1900–1980, 4450–4470 — `ClientAction`, `allocate_server_object_id` & server-ID `delete_id` rules)

## What it is, and what it is not

**What works when done:**
- Each DRM device registers a `wp_drm_lease_device_v1` global (hidden from sandboxed `wp-security-context-v1` clients).
- Binding `wp_drm_lease_device_v1` sends a non-master `drm_fd`, one `wp_drm_lease_connector_v1` per currently available (connected, `non_desktop == 1`, unleased) connector (with `name`, `description`, `connector_id`, `done`), and `done`.
- `wp_drm_lease_request_v1.submit` validates connectors (`wrong_device`, `duplicate_connector`, `empty_lease`), allocates a free CRTC + primary plane (disjoint from both desktop outputs and active leases) for each connector, creates a real KMS lease via `DRM_IOCTL_MODE_CREATE_LEASE`, withdraws leased connectors from bound devices (+ `done`), and sends `wp_drm_lease_v1.lease_fd`.
- Desktop hotplug (`init_drm_outputs`) excludes leased CRTCs and planes so a new monitor never steals or resets a leased pipeline.
- Hotplugging, unplugging, or VT-return reprobing of `non_desktop` connectors dynamically advertises or withdraws connectors (+ `done`) across bound lease devices; unplugging a leased connector or losing the DRM device synchronously revokes the KMS lease (`DRM_IOCTL_MODE_REVOKE_LEASE`) and sends `wp_drm_lease_v1.finished`.
- Destroying a `wp_drm_lease_v1` or disconnecting the client immediately revokes the KMS lease, frees its CRTC/planes, and re-advertises still-connected connectors (+ `done`).
- Across VT switches, kernel DRM master drop deactivates leases cleanly without `EACCES` revocation races.

**Out of scope:**
- Leasing regular desktop (`non_desktop == 0`) connectors.

## Decisions this plan relies on

| ID | Summary |
|---|---|
| D3 | Only `non_desktop == 1` connectors are leaseable; VT switches rely on kernel DRM master drop (no revoke on `PauseDevice`). |
| Server IDs | Withdrawn `WpDrmLeaseConnectorV1` objects stay in the client object table (marked `withdrawn = true`) until the client sends `destroy`, respecting `Client::delete_id` server-ID rules. |
| Lease Exclusivity | Granting a lease withdraws its connector(s) from bound lease devices; revoking/destroying the lease re-advertises still-connected connector(s). |

## Versions

No new dependencies.

## Phase dependency graph

```
Phase 1 (KMS revoke ioctl + DrmLeaseManager + Drm encapsulation + init_drm_outputs exclusion)
   └──► Phase 2 (wp_drm_lease_{device,connector,request,lease}_v1 + State tracking)
           └──► Phase 3 (ClientAction delivery + udev/VT-restore hotplug & revocation + tests)
```

| Phase | Files touched |
|---|---|
| Phase 1 | `src/kms/abi.rs`, `src/kms/device.rs`, `src/drm/lease.rs` (create), `src/drm.rs` |
| Phase 2 | `src/state.rs`, `src/wayland_objects/mod.rs`, `src/wayland_objects/wp_drm_lease_device_v1.rs` (create), `src/wayland_objects/wp_drm_lease_connector_v1.rs` (create), `src/wayland_objects/wp_drm_lease_request_v1.rs` (create), `src/wayland_objects/wp_drm_lease_v1.rs` (create), `src/security_context.rs` |
| Phase 3 | `src/clients.rs`, `src/udev.rs`, `src/wayland_objects/wp_drm_lease_device_v1.rs`, `src/wayland_objects/wp_drm_lease_request_v1.rs`, `src/wayland_objects/wp_drm_lease_v1.rs` |

---

## Phase 1: KMS lease ioctls, `DrmLeaseManager` & `Drm` lease API

**Goal:** Add `DRM_IOCTL_MODE_REVOKE_LEASE` and `create_lease_with_id` to `src/kms/`, implement `DrmLeaseManager` in `src/drm/lease.rs`, expose encapsulated `pub(crate)` lease methods on `Drm`, and exclude leased CRTCs/planes from `Drm::init_drm_outputs`.

**Edit:**
- `src/kms/abi.rs`
- `src/kms/device.rs`
- `src/drm/lease.rs` (create)
- `src/drm.rs`

### Contracts

In `src/kms/abi.rs`:
```rust
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct drm_mode_revoke_lease {
    pub lessee_id: u32,
}

nix::ioctl_readwrite!(
    drm_ioctl_mode_revoke_lease,
    DRM_IOCTL_BASE,
    0xc9,
    drm_mode_revoke_lease
);
```

In `src/kms/device.rs`:
```rust
pub struct CreatedLease {
    pub lessee_id: u32,
    pub fd: OwnedFd,
}

impl KmsFd<'_> {
    pub fn create_lease_with_id(self, objects: &[u32], flags: u32) -> io::Result<CreatedLease>
    pub fn revoke_lease(self, lessee_id: u32) -> io::Result<()>
}
```
(`KmsFd::create_lease` delegates to `create_lease_with_id(...).map(|l| l.fd)`.)

In `src/drm/lease.rs` (`pub(crate) mod lease;` in `src/drm.rs`):
```rust
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LeaseableConnector {
    pub connector_id: ConnectorId,
    pub name: String,
    pub description: String, // e.g. "{manufacturer_id} {model_name}" trimmed, falling back to interface_name
    pub possible_crtcs: BTreeSet<CrtcId>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ConnectorDiff {
    pub added: Vec<LeaseableConnector>,
    pub removed: Vec<ConnectorId>,
}

#[derive(Clone, Debug)]
pub struct ActiveLease {
    pub lease_id: u64,
    pub lessee_id: u32,
    pub connectors: Vec<ConnectorId>,
    pub crtcs: Vec<CrtcId>,
    pub planes: Vec<PlaneId>,
}

#[derive(Default, Debug)]
pub struct DrmLeaseManager { /* connected non_desktop connectors, active leases, next_lease_id */ }
```

Encapsulated `pub(crate)` methods on `Drm` (`src/drm.rs`):
```rust
impl Drm {
    pub(crate) fn sync_lease_connectors(&mut self) -> lease::ConnectorDiff
    pub(crate) fn available_lease_connectors(&self) -> Vec<lease::LeaseableConnector>
    pub(crate) fn create_drm_lease(&mut self, requested: &[ConnectorId]) -> Result<(u64, OwnedFd, Vec<ConnectorId>), lease::LeaseAllocError>
    pub(crate) fn revoke_drm_lease(&mut self, lease_id: u64) -> Vec<lease::LeaseableConnector>
    pub(crate) fn revoke_leases_for_connector(&mut self, connector_id: ConnectorId) -> (Vec<u64>, Vec<lease::LeaseableConnector>)
    pub(crate) fn revoke_all_leases(&mut self) -> Vec<u64>
}
```

### Steps

1. In `src/kms/abi.rs`: add `drm_mode_revoke_lease`, `drm_ioctl_mode_revoke_lease` (`0xc9`), and ABI size/align + request-code unit tests matching `drm_mode_create_lease`.
2. In `src/kms/device.rs`: implement `create_lease_with_id` (returning `CreatedLease { lessee_id: arg.lessee_id, fd }`) and `revoke_lease(self, lessee_id: u32)`.
3. Create `src/drm/lease.rs` (`pub(crate) mod lease;` in `src/drm.rs`):
   - `sync_connectors(&mut self, resources: &DrmResources) -> ConnectorDiff`: compares connected `non_desktop == true` connectors in `resources.connectors` against tracked connectors, returning newly added (unleased) and removed connectors. Format `description` from `connector.manufacturer_id` + `connector.model_name` (trimmed, falling back to `connector.interface_name`).
   - `available_connectors(&self) -> Vec<LeaseableConnector>`: returns connected `non_desktop` connectors not currently in an active lease.
   - `allocate_objects(&self, resources: &DrmResources, desktop_crtcs: &BTreeSet<CrtcId>, desktop_planes: &BTreeSet<PlaneId>, requested: &[ConnectorId]) -> Result<(Vec<CrtcId>, Vec<PlaneId>, Vec<u32>), LeaseAllocError>`:
     - Rejects any connector not currently available (missing or already leased).
     - For each requested connector, picks a free CRTC in `connector.crtcs` not in `desktop_crtcs` or any active lease, plus one free `PlaneType::Primary` plane not in `desktop_planes` or any active lease whose `possible_crtcs` bit matches that CRTC's index.
   - `leased_crtcs(&self) -> BTreeSet<CrtcId>` and `leased_planes(&self) -> BTreeSet<PlaneId>`.
4. In `src/drm.rs`:
   - Add `leases: lease::DrmLeaseManager` to `Drm`.
   - Add `DrmFd::create_lease_with_objects(&self, objects: &[u32]) -> io::Result<CreatedLease>` (passing `libc::O_CLOEXEC as u32`, matching `try_create_lease` at L2781) and `DrmFd::revoke_lease(&self, lessee_id: u32) -> io::Result<()>`.
   - Implement the 6 encapsulated `pub(crate)` methods on `Drm` (note: `revoke_*` calls `self.fd.revoke_lease(lessee_id)` ignoring `ENOENT`/`EACCES`/`ENODEV`).
   - In `Drm::init_drm_outputs` (L7284–7308): exclude `self.leases.leased_crtcs()` and `self.leases.leased_planes()` from free CRTCs, free planes, and `reset_stale_pipelines` so desktop hotplug never steals or resets a leased pipeline.

### Tests

Unit tests in `src/drm/lease.rs` and `src/kms/abi.rs`:
1. ABI size/align and ioctl request code test for `drm_mode_revoke_lease`.
2. `allocate_objects` assigns disjoint free CRTCs + primary planes, excludes `desktop_crtcs`, `desktop_planes`, and already-leased resources, and errors cleanly when exhausted.
3. `sync_connectors` reports added/removed `non_desktop` connectors cleanly.

### Done when

```bash
cargo fmt -- --check && cargo test --bin tema lease -- --test-threads=8 && cargo test --bin tema kms::abi -- --test-threads=8
```

**Commit:** `kms: add DRM lease revocation ioctl, DrmLeaseManager, and Drm lease API`

---

## Phase 2: Implement `wp_drm_lease_*` Wayland objects & `State` tracking

**Goal:** Replace the four `fake_obj!` stubs with full `wp_drm_lease_device_v1`, `wp_drm_lease_connector_v1`, `wp_drm_lease_request_v1`, and `wp_drm_lease_v1` implementations, tracked on `State`.

**Edit:**
- `src/state.rs`
- `src/wayland_objects/mod.rs`
- `src/wayland_objects/wp_drm_lease_device_v1.rs` (create)
- `src/wayland_objects/wp_drm_lease_connector_v1.rs` (create)
- `src/wayland_objects/wp_drm_lease_request_v1.rs` (create)
- `src/wayland_objects/wp_drm_lease_v1.rs` (create)
- `src/security_context.rs`

### Contracts

In `src/state.rs` (next to `backend_syncobj_globals` at L1275):
```rust
pub backend_drm_lease_globals: BTreeMap<DrmId, GlobalName>,
pub drm_lease_devices: Vec<Resolved<WpDrmLeaseDeviceV1Id>>,
pub drm_leases: Vec<Resolved<WpDrmLeaseV1Id>>,
```

In `src/wayland_objects/wp_drm_lease_device_v1.rs`:
```rust
use crate::protocol_generated::Constants;

#[derive(Debug)]
pub struct WpDrmLeaseDeviceV1Global {
    drm_id: DrmId,
}

impl Global for WpDrmLeaseDeviceV1Global {
    fn interface(&self) -> (&'static str, u32) {
        (WpDrmLeaseDeviceV1::INTERFACE_NAME, WpDrmLeaseDeviceV1::INTERFACE_VERSION)
    }
    fn sandbox_hidden(&self) -> bool { true }
    fn bind(...) { ... }
}
```

### Steps

1. In `src/state.rs`: add `backend_drm_lease_globals`, `drm_lease_devices`, and `drm_leases`.
2. Remove the 4 `fake_obj!` stubs in `src/wayland_objects/mod.rs:232-235` and declare the 4 new submodules.
3. Implement `wp_drm_lease_device_v1.rs`:
   - On `bind`: insert `WpDrmLeaseDeviceV1 { id, drm_id, released: false, connectors: BTreeMap<ConnectorId, Resolved<WpDrmLeaseConnectorV1Id>> }`.
   - Look up `state.drm.try_get(self.drm_id)` and open non-master DRM FD via `drm.fd().open_primary_node()`. If the DRM device is already gone or `open_primary_node()` fails, send only `Event::Done` and do **not** push into `state.drm_lease_devices` (preventing any future hotplug from sending `Connector` without `DrmFd`).
   - Otherwise send `Event::DrmFd { fd: Rc::new(fd) }`, push `device_id` into `state.drm_lease_devices`, then for each connector in `drm.available_lease_connectors()`, allocate a server ID via `client.allocate_server_object_id::<WpDrmLeaseConnectorV1Id>()`, insert `WpDrmLeaseConnectorV1 { id, device_id, drm_id, connector_id, withdrawn: false }`, send `device.Connector { id }`, connector `Name`, `Description`, `ConnectorId`, `Done`, and finally `device.Done`.
   - Handle `CreateLeaseRequest { id }` (creates `WpDrmLeaseRequestV1` recording both `device_id` and `drm_id`), `Release` (removes from `state.drm_lease_devices`, sends `Released`, deletes self), and `on_client_disconnect` (removes from `state.drm_lease_devices`).
   - Expose static helpers taking `this: Resolved<WpDrmLeaseDeviceV1Id>` (not `&mut self`, avoiding `state` double-borrow):
     - `announce_connectors(this, client, state, connectors, dispatcher) -> bool`
     - `withdraw_connectors(this, state, connector_ids, dispatcher) -> bool` (removes withdrawn `connector_id` from `device.connectors` while leaving the `WpDrmLeaseConnectorV1` object in `client`/`state` marked `withdrawn = true` until client `Destroy`).
     Neither helper emits `Event::Done`; callers emit `Event::Done` once when `withdrew || announced`.
4. Implement `wp_drm_lease_connector_v1.rs`:
   - Holds `{ id, device_id: Resolved<WpDrmLeaseDeviceV1Id>, drm_id: DrmId, connector_id: ConnectorId, withdrawn: bool }`.
   - `mark_withdrawn` sends `Event::Withdrawn` once and sets `withdrawn = true` (keeps object in client table until client sends `Destroy`).
   - Handle `Request::Destroy` (only removes `self.connector_id` from `device.connectors` if `device.connectors.get(&self.connector_id) == Some(&this)`, so destroying an old withdrawn connector never clobbers a re-advertised one; then deletes self) and `on_client_disconnect`.
5. Implement `wp_drm_lease_request_v1.rs`:
   - Holds `{ id, device_id: Resolved<WpDrmLeaseDeviceV1Id>, drm_id: DrmId, connectors: Vec<ConnectorId>, withdrawn_seen: bool }`.
   - `RequestConnector { connector }`: validate `connector.device_id == self.device_id` else `WrongDevice`; validate `!self.connectors.contains(&connector.connector_id)` else `DuplicateConnector`; always push `connector.connector_id` and set `self.withdrawn_seen |= connector.withdrawn` (so duplicate withdrawn connectors still raise `DuplicateConnector`).
   - `Submit { id }`: if `self.connectors.is_empty()`, protocol error `EmptyLease`. Create `WpDrmLeaseV1` (push into `state.drm_leases`) and delete the request object (`Submit` is a destructor). If `withdrawn_seen` or `state.drm.try_get_mut(drm_id)` is missing or `drm.create_drm_lease(&self.connectors)` fails, immediately send `WpDrmLeaseV1::Event::Finished` and remove from `state.drm_leases`. Otherwise record `lease_id` on `WpDrmLeaseV1` and send `WpDrmLeaseV1::Event::LeaseFd { leased_fd: Rc::new(fd) }` (connector withdrawal broadcast wired in Phase 3).
6. Implement `wp_drm_lease_v1.rs`:
   - Holds `{ id, drm_id: DrmId, lease_id: Option<u64>, finished: bool }`.
   - `send_finished(this, state, dispatcher)`: removes from `state.drm_leases`, sets `lease_id = None`, emits `Event::Finished` if `!finished`, sets `finished = true`.
   - Handle `Request::Destroy` and `on_client_disconnect` by revoking the lease via `drm.revoke_drm_lease(lease_id)` if active and removing from `state.drm_leases`.
7. In `src/security_context.rs`: move `"wp_drm_lease_device_v1"` from `an_unknown_interface_is_hidden` (L201) to `hidden_globals_from_the_decision_table_are_hidden` (L169–197).

### Tests

Unit tests in `src/wayland_objects/wp_drm_lease_request_v1.rs` / `wp_drm_lease_v1.rs`:
1. Protocol errors: `EmptyLease`, `DuplicateConnector` (including duplicate withdrawn connector), and `WrongDevice` (two bindings to same DRM global).
2. Submitting a request containing a withdrawn connector succeeds protocol-wise and immediately emits `WpDrmLeaseV1::Event::Finished`.
3. `WpDrmLeaseConnectorV1` remains in client object table after `Withdrawn` until client sends `Destroy`.
4. Binding after DRM device removal sends `Done` without panicking or emitting `Connector` without `DrmFd`.

### Done when

```bash
cargo fmt -- --check && cargo test --bin tema drm_lease -- --test-threads=8 && cargo test --bin tema security_context -- --test-threads=8
```

**Commit:** `wayland: implement wp-drm-lease-v1 protocol objects and state tracking`

---

## Phase 3: Wire `ClientAction` delivery, `udev`/VT-restore hotplug & revocation

**Goal:** Add `ClientAction` delivery for asynchronous lease device/lease events, register/remove `WpDrmLeaseDeviceV1Global` per DRM device in `src/udev.rs`, propagate connector hotplugs (including VT-restore) and lease-grant/revoke connector updates, and synchronously revoke active leases on unplug or GPU removal.

**Edit:**
- `src/clients.rs`
- `src/udev.rs`
- `src/wayland_objects/wp_drm_lease_device_v1.rs`
- `src/wayland_objects/wp_drm_lease_request_v1.rs`
- `src/wayland_objects/wp_drm_lease_v1.rs`

### Contracts

In `src/clients.rs` (`ClientAction`):
```rust
DrmLeaseDeviceSync {
    device: Resolved<WpDrmLeaseDeviceV1Id>,
    added: Vec<crate::drm::lease::LeaseableConnector>,
    removed: Vec<crate::kms::ConnectorId>,
},
DrmLeaseFinished {
    lease: Resolved<WpDrmLeaseV1Id>,
},
```

### Steps

1. In `src/clients.rs`: handle `ClientAction::DrmLeaseDeviceSync` (calls `withdrew = WpDrmLeaseDeviceV1::withdraw_connectors(device, state, &removed, &mut client_dispatcher)` and `announced = WpDrmLeaseDeviceV1::announce_connectors(device, self, state, &added, &mut client_dispatcher)`; if `withdrew || announced`, sends `wp_drm_lease_device_v1::Event::Done` once) and `ClientAction::DrmLeaseFinished` (calls `WpDrmLeaseV1::send_finished(lease, state, &mut client_dispatcher)`).
2. Add a small helper `broadcast_lease_connector_diff(state, drm_id, added, removed, dispatcher)` in `wp_drm_lease_device_v1.rs` that dispatches `ClientAction::DrmLeaseDeviceSync` to every bound `WpDrmLeaseDeviceV1` for `drm_id`, and `finish_leases_by_ids(state, drm_id, lease_ids, dispatcher)` in `wp_drm_lease_v1.rs` that dispatches `ClientAction::DrmLeaseFinished` for each revoked `lease_id`.
3. Wire lease-exclusivity connector updates:
   - On successful `Submit` in `wp_drm_lease_request_v1.rs`: call `broadcast_lease_connector_diff(state, drm_id, Vec::new(), leased_connectors, dispatcher)`.
   - On `Destroy` / `on_client_disconnect` in `wp_drm_lease_v1.rs`: call `broadcast_lease_connector_diff(state, drm_id, re_available, Vec::new(), dispatcher)` with the `Vec<LeaseableConnector>` returned by `drm.revoke_drm_lease(lease_id)`.
4. In `src/udev.rs`:
   - In `on_drm_taken` (L1090): run `drm.sync_lease_connectors()`, insert `WpDrmLeaseDeviceV1Global::new(drm_id)`, store `GlobalName` in `state.backend_drm_lease_globals`, and broadcast `RegistryGlobalAdded`.
   - Add helper `sync_drm_lease_hotplug(state, drm_id, dispatcher)` calling `drm.sync_lease_connectors()`:
     - For each `removed` connector: synchronously call `let (revoked_ids, surviving) = drm.revoke_leases_for_connector(connector_id);`, dispatch `finish_leases_by_ids`, and append any still-connected `surviving` connectors (from a partial multi-connector unplug) to `diff.added`.
     - If `!diff.added.is_empty() || !diff.removed.is_empty()`, call `broadcast_lease_connector_diff`.
   - Call `sync_drm_lease_hotplug` in **both** `handle_drm_change_for_devnum` (right after `remove_unplugged_outputs` and **before** `add_plugged_outputs` so freed CRTCs/planes are immediately available to newly plugged desktop monitors) **and** `restore_ready_drm` (L914, right after `remove_unplugged_outputs` / `reprobe_connectors`).
   - In `remove_drm_backend` (L730, **synchronously before** `FinalizeBackendRemoval` drops `Drm`): call `drm.revoke_all_leases()` → `finish_leases_by_ids`, withdraw all remaining connectors on bound devices, remove `backend_drm_lease_globals`, and broadcast `RegistryGlobalRemoved`.

### Tests

1. Unit test verifying `sync_drm_lease_hotplug` on connector unplug synchronously revokes the active lease, dispatches `DrmLeaseFinished`, and withdraws the connector (+ `Done`) on bound devices; and verifying `remove_drm_backend` revokes all leases and removes the global.

### Done when

```bash
cargo fmt -- --check && cargo test --bin tema drm_lease -- --test-threads=8 && cargo test --bin tema lease -- --test-threads=8
```

**Commit:** `drm: wire wp-drm-lease-v1 lifecycle, hotplug, VT-restore, and revocation`
