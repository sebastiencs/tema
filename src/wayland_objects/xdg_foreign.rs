//! xdg-foreign v1 and v2: the handle registry shared by both versions, and the
//! parent links that imports set on toplevels of the importing client.
//! See `XDG_FOREIGN_PLAN.md`.

use std::collections::BTreeMap;

use crate::{
    clients::{Client, ClientAction, ClientDispatcher, ClientId, EventWriter, Resolved},
    protocol_generated::{
        zxdg_imported_v1, zxdg_imported_v2, WlSurfaceId, XdgToplevelId, ZxdgExportedV1Id,
        ZxdgExportedV2Id, ZxdgImportedV1Id, ZxdgImportedV2Id,
    },
    runner::Dispatcher,
    state::State,
    wayland_objects::xdg_surface::xdg_toplevel::XdgToplevel,
    window::WindowId,
};

/// One `zxdg_exported_v1` / `zxdg_exported_v2` object.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum ExportedRef {
    V1(Resolved<ZxdgExportedV1Id>),
    V2(Resolved<ZxdgExportedV2Id>),
}

/// One `zxdg_imported_v1` / `zxdg_imported_v2` object.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum ImportedRef {
    V1(Resolved<ZxdgImportedV1Id>),
    V2(Resolved<ZxdgImportedV2Id>),
}

impl ExportedRef {
    pub(crate) fn client_id(self) -> ClientId {
        match self {
            ExportedRef::V1(exported) => exported.client_id(),
            ExportedRef::V2(exported) => exported.client_id(),
        }
    }
}

impl ImportedRef {
    pub(crate) fn client_id(self) -> ClientId {
        match self {
            ImportedRef::V1(imported) => imported.client_id(),
            ImportedRef::V2(imported) => imported.client_id(),
        }
    }
}

/// Live exports one client may hold, v1 and v2 together.
pub(crate) const MAX_EXPORTS_PER_CLIENT: usize = 1024;
/// Import objects (live or inert) one client may hold, v1 and v2 together.
pub(crate) const MAX_IMPORTS_PER_CLIENT: usize = 1024;

/// Live exports of `client`.
pub(crate) fn exports_of(state: &State, client: ClientId) -> usize {
    state
        .xdg_foreign
        .exports
        .values()
        .filter(|export| export.exported.client_id() == client)
        .count()
}

/// Exports `client` holds for the cap: the larger of its live registry entries and
/// its live `zxdg_exported` objects (an export whose toplevel died stays as an inert
/// object until the client destroys it, and still counts).
pub(crate) fn exports_held(state: &State, client: &Client) -> usize {
    let objects = client.count_objects_of::<ZxdgExportedV1Id>(state)
        + client.count_objects_of::<ZxdgExportedV2Id>(state);
    exports_of(state, client.client_id()).max(objects)
}

/// Import objects `client` holds for the cap: the larger of the registry count and
/// its live `zxdg_imported` objects.
pub(crate) fn imports_held(state: &State, client: &Client) -> usize {
    let objects = client.count_objects_of::<ZxdgImportedV1Id>(state)
        + client.count_objects_of::<ZxdgImportedV2Id>(state);
    imports_of(state, client.client_id()).max(objects)
}

/// Import objects of `client`.
pub(crate) fn imports_of(state: &State, client: ClientId) -> usize {
    state
        .xdg_foreign
        .imports
        .keys()
        .filter(|imported| imported.client_id() == client)
        .count()
}

#[derive(Debug)]
struct ExportEntry {
    exported: ExportedRef,
    toplevel: Resolved<XdgToplevelId>,
    window: WindowId,
    /// Live imports of this handle.
    imports: Vec<ImportedRef>,
}

#[derive(Debug)]
struct ImportEntry {
    /// `None` once inert: the handle named no export, or the export ended.
    handle: Option<String>,
    /// Toplevels this import parented. A child's `foreign_parent` says whether
    /// the link is still this import's.
    children: Vec<Resolved<XdgToplevelId>>,
}

/// Live exports by handle, and every import object.
#[derive(Debug, Default)]
pub(crate) struct XdgForeignRegistry {
    exports: BTreeMap<String, ExportEntry>,
    imports: BTreeMap<ImportedRef, ImportEntry>,
}

impl XdgForeignRegistry {
    /// The import exists and its export is still live.
    pub(crate) fn is_live_import(&self, imported: ImportedRef) -> bool {
        self.imports
            .get(&imported)
            .is_some_and(|entry| entry.handle.is_some())
    }
}

/// The xdg toplevel whose root surface is `surface`, with its window.
pub(crate) fn toplevel_for_surface(
    state: &State,
    surface: Resolved<WlSurfaceId>,
) -> Option<(Resolved<XdgToplevelId>, WindowId)> {
    let window = state.window_for_root(surface)?;
    let role = state.window_role_object(window)?;
    let toplevel = state.objects.try_ref_object::<XdgToplevel>(role)?;
    Some((Resolved::new(surface.client_id(), toplevel.toplevel_id(), role), window))
}

/// Register a new export. Returns its handle (never log it).
pub(crate) fn export(
    state: &mut State,
    exported: ExportedRef,
    toplevel: Resolved<XdgToplevelId>,
    window: WindowId,
) -> String {
    let registry = &mut state.xdg_foreign;
    let handle = loop {
        let handle = crate::state::ActivationTokenStore::random_hex_token();
        if !registry.exports.contains_key(&handle) {
            break handle;
        }
    };
    registry
        .exports
        .insert(handle.clone(), ExportEntry { exported, toplevel, window, imports: Vec::new() });
    handle
}

/// Register an import object. `false`: the handle names no live export, the
/// import is inert, and the caller queues `destroyed`.
pub(crate) fn import(state: &mut State, imported: ImportedRef, handle: &str) -> bool {
    let live = state
        .xdg_foreign
        .exports
        .get(handle)
        .is_some_and(|export| export.toplevel.exists(state));
    if live {
        if let Some(export) = state.xdg_foreign.exports.get_mut(handle) {
            export.imports.push(imported);
        }
    }
    state.xdg_foreign.imports.insert(
        imported,
        ImportEntry {
            handle: live.then(|| handle.to_string()),
            children: Vec::new(),
        },
    );
    live
}

/// `set_parent_of(child)`. An inert import, a dead export, and a cycle do nothing.
pub(crate) fn set_parent_of(
    state: &mut State,
    dispatcher: &mut Dispatcher,
    imported: ImportedRef,
    child: Resolved<XdgToplevelId>,
) {
    let Some(handle) = state
        .xdg_foreign
        .imports
        .get(&imported)
        .and_then(|entry| entry.handle.clone())
    else {
        return;
    };
    let Some((parent, parent_window)) = state
        .xdg_foreign
        .exports
        .get(&handle)
        .map(|export| (export.toplevel, export.window))
    else {
        return;
    };
    if !parent.exists(state) {
        return;
    }
    // No toplevel is grabbed here (the grabbed object is the `zxdg_imported`), so
    // `try_ref` / `try_ref_mut` / `validate_parent` cannot hit a grabbed slot.
    let Some(child_toplevel) = child.try_ref(state) else {
        return;
    };
    if !child_toplevel.validate_parent(Some(parent), state) {
        log::debug!("xdg-foreign: set_parent_of ignored, the link would make a cycle");
        return;
    }
    let child_window = child_toplevel.window();
    let modal_before = child_toplevel.dialog_modal_parent();
    let Some(child_toplevel) = child.try_ref_mut(state) else {
        return;
    };
    child_toplevel.set_foreign_parent(parent, parent_window, imported);
    let modal_after = child_toplevel.dialog_modal_parent();
    // Prune children that no longer exist, then record this one.
    let mut children: Vec<Resolved<XdgToplevelId>> = state
        .xdg_foreign
        .imports
        .get(&imported)
        .map(|entry| {
            entry
                .children
                .iter()
                .copied()
                .filter(|other| other.exists(state))
                .collect()
        })
        .unwrap_or_default();
    if !children.contains(&child) {
        children.push(child);
    }
    if let Some(entry) = state.xdg_foreign.imports.get_mut(&imported) {
        entry.children = children;
    }
    crate::capture::note_window_parent(state, dispatcher, child_window, Some(parent_window));
    if modal_after != modal_before {
        crate::ipc::mark_dirty(state, dispatcher);
    }
}

/// Remove the links `imported` still owns on `children`.
///
/// `try_ref_mut` panics on a grabbed slot. Callers: an import/export request
/// (the grabbed object is not a toplevel), a disconnect hook of a
/// `zxdg_exported`/`zxdg_imported` (same), and `toplevel_destroyed` from the
/// grabbed exported toplevel, which is never a child of its own export.
fn clear_links(
    state: &mut State,
    dispatcher: &mut Dispatcher,
    imported: ImportedRef,
    children: Vec<Resolved<XdgToplevelId>>,
) {
    for child in children {
        let Some(toplevel) = child.try_ref_mut(state) else {
            continue;
        };
        let modal_before = toplevel.dialog_modal_parent();
        if !toplevel.clear_foreign_parent(imported) {
            continue;
        }
        let modal_after = toplevel.dialog_modal_parent();
        let window = toplevel.window();
        crate::capture::note_window_parent(state, dispatcher, window, None);
        if modal_after != modal_before {
            crate::ipc::mark_dirty(state, dispatcher);
        }
    }
}

/// Drop `imported` from the registry without touching its links (client disconnect).
pub(crate) fn forget_import(state: &mut State, imported: ImportedRef) {
    let Some(entry) = state.xdg_foreign.imports.remove(&imported) else {
        return;
    };
    if let Some(handle) = entry.handle {
        if let Some(export) = state.xdg_foreign.exports.get_mut(&handle) {
            export.imports.retain(|other| *other != imported);
        }
    }
}

/// `zxdg_imported_*.destroy`: drop the import and the links it still owns.
pub(crate) fn destroy_import(
    state: &mut State,
    dispatcher: &mut Dispatcher,
    imported: ImportedRef,
) {
    let children = state
        .xdg_foreign
        .imports
        .get(&imported)
        .map(|entry| entry.children.clone())
        .unwrap_or_default();
    forget_import(state, imported);
    clear_links(state, dispatcher, imported, children);
}

/// Make each import inert, drop its links, and queue `destroyed` to its client.
fn invalidate_imports(state: &mut State, dispatcher: &mut Dispatcher, imports: Vec<ImportedRef>) {
    for imported in imports {
        let Some(entry) = state.xdg_foreign.imports.get_mut(&imported) else {
            continue;
        };
        if entry.handle.take().is_none() {
            continue;
        }
        let children = std::mem::take(&mut entry.children);
        clear_links(state, dispatcher, imported, children);
        dispatcher
            .dispatch_to(imported.client_id(), ClientAction::XdgImportedDestroyed { imported });
    }
}

/// `zxdg_exported_*.destroy`, or the exporting client disconnects.
pub(crate) fn destroy_export(
    state: &mut State,
    dispatcher: &mut Dispatcher,
    exported: ExportedRef,
) {
    let Some(handle) = state
        .xdg_foreign
        .exports
        .iter()
        .find(|(_, export)| export.exported == exported)
        .map(|(handle, _)| handle.clone())
    else {
        return;
    };
    if let Some(export) = state.xdg_foreign.exports.remove(&handle) {
        invalidate_imports(state, dispatcher, export.imports);
    }
}

/// The exported `xdg_toplevel` is being destroyed: end all its exports. The
/// `zxdg_exported` objects stay until the client destroys them, inert.
pub(crate) fn toplevel_destroyed(
    state: &mut State,
    dispatcher: &mut Dispatcher,
    toplevel: Resolved<XdgToplevelId>,
) {
    let handles: Vec<String> = state
        .xdg_foreign
        .exports
        .iter()
        .filter(|(_, export)| export.toplevel == toplevel)
        .map(|(handle, _)| handle.clone())
        .collect();
    for handle in handles {
        if let Some(export) = state.xdg_foreign.exports.remove(&handle) {
            invalidate_imports(state, dispatcher, export.imports);
        }
    }
}

/// `ClientAction::XdgImportedDestroyed`: send `destroyed` if the import still
/// exists and is still inert.
pub(crate) fn send_destroyed(
    imported: ImportedRef,
    state: &State,
    dispatcher: &mut ClientDispatcher,
) {
    let inert = state
        .xdg_foreign
        .imports
        .get(&imported)
        .is_some_and(|entry| entry.handle.is_none());
    if !inert {
        return;
    }
    match imported {
        ImportedRef::V1(imported) => {
            if let Some(imported) = imported.try_ref(state) {
                imported.send_event(zxdg_imported_v1::Event::Destroyed, dispatcher);
            }
        }
        ImportedRef::V2(imported) => {
            if let Some(imported) = imported.try_ref(state) {
                imported.send_event(zxdg_imported_v2::Event::Destroyed, dispatcher);
            }
        }
    }
}

#[cfg(test)]
impl XdgForeignRegistry {
    pub(crate) fn test_handle_of(&self, exported: ExportedRef) -> Option<String> {
        self.exports
            .iter()
            .find(|(_, export)| export.exported == exported)
            .map(|(handle, _)| handle.clone())
    }

    /// `None`: no such import. `Some(None)`: inert.
    pub(crate) fn test_import_handle(&self, imported: ImportedRef) -> Option<Option<String>> {
        self.imports
            .get(&imported)
            .map(|entry| entry.handle.clone())
    }

    pub(crate) fn test_export_imports(&self, handle: &str) -> Vec<ImportedRef> {
        self.exports
            .get(handle)
            .map(|export| export.imports.clone())
            .unwrap_or_default()
    }
}

#[cfg(test)]
pub(crate) mod testing {
    //! The app (client 1) and the portal (client 2) deliberately use the **same
    //! wire ids** for their first toplevel (20/21/22). Never look an object up by
    //! wire id in the other client: always go through `self.app` or `self.portal`.

    use {
        super::{export, import, set_parent_of, ExportedRef, ImportedRef},
        crate::{
            clients::{
                Client, ClientAction, ClientDispatcher, ClientId, ClientManagerAction, RawEvent,
                RawRequest, Resolved,
            },
            io_uring::model::IoUringAction,
            object::{Object, RequestResult},
            protocol_generated::{
                WaylandId, WlSurfaceId, XdgSurfaceId, XdgToplevelId, XdgWmBaseId, ZxdgExportedV1Id,
                ZxdgExportedV2Id, ZxdgImportedV1Id, ZxdgImportedV2Id,
            },
            runner::{Dispatcher, Model},
            state::{ObjectId, State},
            test_support::{get_toplevel_request, raw_request_from_event, state_for_tests},
            wayland_objects::{
                wl_surface::{Role, WlSurface},
                xdg_surface::XdgSurface,
            },
            window::{Toplevel, WindowId},
        },
    };

    pub(crate) const APP: u64 = 1;
    pub(crate) const PORTAL: u64 = 2;

    /// Protocol version of an exported / imported object, for the builders.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub(crate) enum Ver {
        V1,
        V2,
    }

    /// A ref with no object behind it (phase 1 core tests, and cap tests).
    pub(crate) fn fake_exported(client: u64, wire: u32) -> ExportedRef {
        ExportedRef::V2(Resolved::new(
            ClientId::from_raw(client),
            ZxdgExportedV2Id::from(wire),
            ObjectId::from(900_000usize + wire as usize),
        ))
    }

    /// A ref with no object behind it (phase 1 core tests, and cap tests).
    pub(crate) fn fake_imported(client: u64, wire: u32) -> ImportedRef {
        ImportedRef::V2(Resolved::new(
            ClientId::from_raw(client),
            ZxdgImportedV2Id::from(wire),
            ObjectId::from(910_000usize + wire as usize),
        ))
    }

    pub(crate) struct Opened {
        pub(crate) window: WindowId,
        pub(crate) root: Resolved<WlSurfaceId>,
        pub(crate) toplevel: Resolved<XdgToplevelId>,
    }

    /// `window.rs` tests `open_toplevel`, returning the resolved toplevel.
    pub(crate) fn open_toplevel(
        state: &mut State,
        client: &mut Client,
        dispatcher: &mut ClientDispatcher<'_>,
        wl_surface_id: u32,
        xdg_surface_id: u32,
        toplevel_id: u32,
    ) -> Opened {
        let wl_surface_id = WlSurfaceId::from(wl_surface_id);
        let xdg_surface_id = XdgSurfaceId::from(xdg_surface_id);
        let toplevel_id = XdgToplevelId::from(toplevel_id);
        let (root, _) =
            client.insert_object(state, WlSurface::new(wl_surface_id, client.client_id(), 6));
        {
            let mut surface = state.objects.grab_object::<WlSurface>(root.object_id());
            assert!(surface.set_role(Role::XdgSurface, dispatcher).is_ok());
        }
        state.register_root_surface(root);
        let (xdg_surface, _) = client.insert_object(
            state,
            XdgSurface::new(
                xdg_surface_id,
                Resolved::new(
                    client.client_id(),
                    XdgWmBaseId::from(1),
                    ObjectId::from(1_000_000usize),
                ),
                root,
                7,
            ),
        );
        {
            let mut surface = state.objects.grab_object::<WlSurface>(root.object_id());
            surface.set_xdg_surface_impl(xdg_surface);
        }
        {
            let xdg_surface = state
                .objects
                .grab_object::<XdgSurface>(xdg_surface.object_id());
            xdg_surface
                .on(client, state, get_toplevel_request(xdg_surface_id, toplevel_id), dispatcher)
                .unwrap();
        }
        let window = state.window_for_root(root).unwrap();
        let toplevel = client.resolve(toplevel_id, state).unwrap();
        Opened { window, root, toplevel }
    }

    pub(crate) struct Fixture {
        pub(crate) state: State,
        pub(crate) app: Client,
        pub(crate) portal: Client,
        pub(crate) dispatcher: Dispatcher,
        /// App toplevel: wl_surface 20, xdg_surface 21, xdg_toplevel 22.
        pub(crate) a: Opened,
        /// Portal toplevel with the same wire ids as `a`, on purpose.
        pub(crate) p: Opened,
        /// Second portal toplevel: 33, 34, 35.
        pub(crate) q: Opened,
    }

    impl Fixture {
        pub(crate) fn new() -> Self {
            let mut state = state_for_tests();
            let mut dispatcher = Dispatcher::default();
            let mut app = Client::new_for_tests(ClientId::from_raw(APP));
            let mut portal = Client::new_for_tests(ClientId::from_raw(PORTAL));
            let a = {
                let mut cd = app.test_dispatcher(&mut dispatcher);
                open_toplevel(&mut state, &mut app, &mut cd, 20, 21, 22)
            };
            let (p, q) = {
                let mut cd = portal.test_dispatcher(&mut dispatcher);
                let p = open_toplevel(&mut state, &mut portal, &mut cd, 20, 21, 22);
                let q = open_toplevel(&mut state, &mut portal, &mut cd, 33, 34, 35);
                (p, q)
            };
            Self { state, app, portal, dispatcher, a, p, q }
        }

        /// Run one request as the app (`portal == false`) or the portal.
        pub(crate) fn dispatch(
            &mut self,
            portal: bool,
            object: ObjectId,
            wire: u32,
            request: RawRequest<'static>,
        ) -> RequestResult {
            let client = if portal { &mut self.portal } else { &mut self.app };
            let mut client_dispatcher = client.test_dispatcher(&mut self.dispatcher);
            client_dispatcher.set_requester_object_id_for_tests(WaylandId::from(wire));
            self.state.objects.grab(object).on(
                client,
                &mut self.state,
                request,
                &mut client_dispatcher,
            )
        }

        pub(crate) fn closed(&self, client: u64) -> bool {
            self.dispatcher.test_has_queued_action(|action: &ClientManagerAction| {
                matches!(action, ClientManagerAction::Close { id } if *id == ClientId::from_raw(client))
            })
        }

        pub(crate) fn parent_of(&self, window: WindowId) -> Option<WindowId> {
            self.state.toplevel(window).unwrap().parent_window()
        }

        pub(crate) fn foreign_parent_of(
            &self,
            toplevel: Resolved<XdgToplevelId>,
        ) -> Option<ImportedRef> {
            toplevel.rref(&self.state).foreign_parent()
        }

        /// `xdg_toplevel.set_parent` on a portal toplevel; `parent_wire` 0 is null.
        pub(crate) fn portal_set_parent(
            &mut self,
            child_wire: u32,
            parent_wire: u32,
        ) -> RequestResult {
            let mut event = RawEvent::new(WaylandId::from(child_wire), 1, 1);
            event.id(XdgToplevelId::from(parent_wire));
            let object = self
                .portal
                .resolve(XdgToplevelId::from(child_wire), &self.state)
                .unwrap()
                .object_id();
            self.dispatch(true, object, child_wire, raw_request_from_event(event))
        }

        /// `xdg_toplevel.destroy` on the app toplevel 22.
        pub(crate) fn destroy_app_toplevel(&mut self) -> RequestResult {
            let object = self.a.toplevel.object_id();
            let event = RawEvent::new(WaylandId::from(22), 0, 0);
            self.dispatch(false, object, 22, raw_request_from_event(event))
        }

        /// `XdgImportedDestroyed` actions queued for the portal, in order.
        pub(crate) fn queued_destroyed(&self) -> Vec<ImportedRef> {
            let mut queued = Vec::new();
            self.dispatcher
                .test_matching_actions_for::<ClientAction, ClientId>(
                    ClientId::from_raw(PORTAL),
                    |action| {
                        if let ClientAction::XdgImportedDestroyed { imported } = action {
                            queued.push(*imported);
                        }
                    },
                );
            queued
        }

        /// Run every queued `XdgImportedDestroyed` for the portal. Other queued
        /// portal `ClientAction`s are dropped.
        pub(crate) fn deliver_destroyed(&mut self) {
            let actions = self
                .dispatcher
                .test_take_actions_for::<ClientAction, ClientId>(ClientId::from_raw(PORTAL));
            for action in actions {
                if matches!(action, ClientAction::XdgImportedDestroyed { .. }) {
                    self.portal
                        .process(&mut self.state, action, &mut self.dispatcher)
                        .unwrap();
                }
            }
        }

        /// Core-only link (fake refs): export `a` as app ref 40, import it as
        /// portal ref 50, parent `p` under `a`.
        pub(crate) fn linked(&mut self) -> (ExportedRef, String, ImportedRef) {
            let exported = fake_exported(APP, 40);
            let handle = export(&mut self.state, exported, self.a.toplevel, self.a.window);
            let imported = fake_imported(PORTAL, 50);
            assert!(import(&mut self.state, imported, &handle));
            set_parent_of(&mut self.state, &mut self.dispatcher, imported, self.p.toplevel);
            (exported, handle, imported)
        }

        // ---- Request builders for phases 2 and 3. The wire format of every
        // xdg-foreign request is the same in v1 and v2 (same opcodes, same
        // argument kinds), so only the object lookups depend on `Ver`.

        /// `export` / `export_toplevel` (opcode 1) on the app's exporter object.
        pub(crate) fn export_req(
            &mut self,
            exporter: ObjectId,
            exporter_wire: u32,
            exported_wire: u32,
            surface_wire: u32,
        ) -> RequestResult {
            let mut event = RawEvent::new(WaylandId::from(exporter_wire), 1, 2);
            event.id(exported_wire);
            event.id(surface_wire);
            self.dispatch(false, exporter, exporter_wire, raw_request_from_event(event))
        }

        /// `import` / `import_toplevel` (opcode 1) on the portal's importer object.
        pub(crate) fn import_req(
            &mut self,
            importer: ObjectId,
            importer_wire: u32,
            imported_wire: u32,
            handle: &str,
        ) -> RequestResult {
            let mut event = RawEvent::new(WaylandId::from(importer_wire), 1, 2);
            event.id(imported_wire);
            event.string(handle);
            self.dispatch(true, importer, importer_wire, raw_request_from_event(event))
        }

        /// `set_parent_of(surface)` (opcode 1) on the portal's imported object.
        pub(crate) fn set_parent_of_req(
            &mut self,
            ver: Ver,
            imported_wire: u32,
            surface_wire: u32,
        ) -> RequestResult {
            let object = self.imported_object(ver, imported_wire);
            let mut event = RawEvent::new(WaylandId::from(imported_wire), 1, 1);
            event.id(surface_wire);
            self.dispatch(true, object, imported_wire, raw_request_from_event(event))
        }

        /// `destroy` (opcode 0) on the app's exported object.
        pub(crate) fn destroy_exported_req(
            &mut self,
            ver: Ver,
            exported_wire: u32,
        ) -> RequestResult {
            let object = self.exported_object(ver, exported_wire);
            let event = RawEvent::new(WaylandId::from(exported_wire), 0, 0);
            self.dispatch(false, object, exported_wire, raw_request_from_event(event))
        }

        /// `destroy` (opcode 0) on the portal's imported object.
        pub(crate) fn destroy_imported_req(
            &mut self,
            ver: Ver,
            imported_wire: u32,
        ) -> RequestResult {
            let object = self.imported_object(ver, imported_wire);
            let event = RawEvent::new(WaylandId::from(imported_wire), 0, 0);
            self.dispatch(true, object, imported_wire, raw_request_from_event(event))
        }

        /// The app's exported object `wire`, as a registry ref.
        pub(crate) fn exported_ref(&self, ver: Ver, wire: u32) -> ExportedRef {
            match ver {
                Ver::V1 => ExportedRef::V1(
                    self.app
                        .resolve(ZxdgExportedV1Id::from(wire), &self.state)
                        .unwrap(),
                ),
                Ver::V2 => ExportedRef::V2(
                    self.app
                        .resolve(ZxdgExportedV2Id::from(wire), &self.state)
                        .unwrap(),
                ),
            }
        }

        /// The portal's imported object `wire`, as a registry ref.
        pub(crate) fn imported_ref(&self, ver: Ver, wire: u32) -> ImportedRef {
            match ver {
                Ver::V1 => ImportedRef::V1(
                    self.portal
                        .resolve(ZxdgImportedV1Id::from(wire), &self.state)
                        .unwrap(),
                ),
                Ver::V2 => ImportedRef::V2(
                    self.portal
                        .resolve(ZxdgImportedV2Id::from(wire), &self.state)
                        .unwrap(),
                ),
            }
        }

        fn exported_object(&self, ver: Ver, wire: u32) -> ObjectId {
            match self.exported_ref(ver, wire) {
                ExportedRef::V1(exported) => exported.object_id(),
                ExportedRef::V2(exported) => exported.object_id(),
            }
        }

        fn imported_object(&self, ver: Ver, wire: u32) -> ObjectId {
            match self.imported_ref(ver, wire) {
                ImportedRef::V1(imported) => imported.object_id(),
                ImportedRef::V2(imported) => imported.object_id(),
            }
        }

        /// Last handle sent on the app's exported object `exported_wire`.
        pub(crate) fn handle(&self, exported_wire: u32) -> String {
            sent_strings(&self.dispatcher, exported_wire, 0)
                .pop()
                .expect("no handle event")
        }
    }

    /// Queued events `(object, opcode)` whose first argument is a string, decoded.
    pub(crate) fn sent_strings(dispatcher: &Dispatcher, object: u32, opcode: u32) -> Vec<String> {
        let mut strings = Vec::new();
        dispatcher.test_for_each_queued_action::<IoUringAction>(|action| {
            let IoUringAction::Sendmsg { buffer, .. } = action else {
                return;
            };
            if buffer.len() < 12 {
                return;
            }
            let id = u32::from_ne_bytes(buffer[0..4].try_into().unwrap());
            let op = u32::from_ne_bytes(buffer[4..8].try_into().unwrap()) & 0xffff;
            if id != object || op != opcode {
                return;
            }
            let len = u32::from_ne_bytes(buffer[8..12].try_into().unwrap()) as usize;
            strings.push(String::from_utf8(buffer[12..12 + len - 1].to_vec()).unwrap());
        });
        strings
    }

    /// `wl_display.error` events queued to the client, as `(object id, code)`.
    pub(crate) fn wl_display_errors(dispatcher: &Dispatcher) -> Vec<(u32, u32)> {
        let mut errors = Vec::new();
        dispatcher.test_for_each_queued_action::<IoUringAction>(|action| {
            let IoUringAction::Sendmsg { buffer, .. } = action else {
                return;
            };
            if buffer.len() < 16 {
                return;
            }
            let id = u32::from_ne_bytes(buffer[0..4].try_into().unwrap());
            let op = u32::from_ne_bytes(buffer[4..8].try_into().unwrap()) & 0xffff;
            if id != 1 || op != 0 {
                return;
            }
            let object = u32::from_ne_bytes(buffer[8..12].try_into().unwrap());
            let code = u32::from_ne_bytes(buffer[12..16].try_into().unwrap());
            errors.push((object, code));
        });
        errors
    }

    /// Asserts that the only queued `wl_display.error` is for `object` with `code`.
    pub(crate) fn assert_protocol_error(dispatcher: &Dispatcher, object: u32, code: u32) {
        assert_eq!(wl_display_errors(dispatcher), vec![(object, code)]);
    }

    /// Number of queued events `(object, opcode)`.
    pub(crate) fn sent_count(dispatcher: &Dispatcher, object: u32, opcode: u32) -> usize {
        let mut count = 0;
        dispatcher.test_for_each_queued_action::<IoUringAction>(|action| {
            let IoUringAction::Sendmsg { buffer, .. } = action else {
                return;
            };
            if buffer.len() >= 8
                && u32::from_ne_bytes(buffer[0..4].try_into().unwrap()) == object
                && u32::from_ne_bytes(buffer[4..8].try_into().unwrap()) & 0xffff == opcode
            {
                count += 1;
            }
        });
        count
    }
}

#[cfg(test)]
mod tests {
    use {
        super::{testing::*, *},
        crate::{
            clients::{ClientAction, ClientId, Resolved},
            protocol_generated::{WlSurfaceId, ZxdgExportedV2Id, ZxdgImportedV2Id},
            runner::Model,
            state::ObjectId,
            wayland_objects::wl_surface::WlSurface,
            window::Toplevel,
        },
    };

    // Phase 1 core tests (fake refs, no xdg-foreign objects yet).
    //
    // `exported(..)` / `imported(..)` below mean `fake_exported(..)` / `fake_imported(..)`.

    #[test]
    fn a_handle_is_32_lowercase_hex_digits_and_unique() {
        let mut f = Fixture::new();
        let h1 = export(&mut f.state, fake_exported(APP, 40), f.a.toplevel, f.a.window);
        let h2 = export(&mut f.state, fake_exported(APP, 41), f.a.toplevel, f.a.window);
        assert_ne!(h1, h2);
        for h in [&h1, &h2] {
            assert_eq!(h.len(), 32);
            assert!(h.chars().all(|c| matches!(c, '0'..='9' | 'a'..='f')));
        }
    }

    #[test]
    fn only_the_root_of_an_xdg_toplevel_is_found() {
        let mut f = Fixture::new();
        assert_eq!(toplevel_for_surface(&f.state, f.a.root), Some((f.a.toplevel, f.a.window)));
        let plain = f
            .app
            .insert_object(
                &mut f.state,
                WlSurface::new(WlSurfaceId::from(60), f.app.client_id(), 6),
            )
            .0;
        assert_eq!(toplevel_for_surface(&f.state, plain), None);
    }

    #[test]
    fn set_parent_of_links_a_child_of_another_client() {
        let mut f = Fixture::new();
        let (e, h, i) = f.linked();
        assert_eq!(f.parent_of(f.p.window), Some(f.a.window));
        assert_eq!(f.foreign_parent_of(f.p.toplevel), Some(i));
        assert_eq!(f.state.xdg_foreign.test_export_imports(&h), vec![i]);
        assert_eq!(f.state.xdg_foreign.test_handle_of(e), Some(h));
    }

    #[test]
    fn an_unknown_handle_gives_an_inert_import() {
        let mut f = Fixture::new();
        let i = fake_imported(PORTAL, 50);
        assert!(!import(&mut f.state, i, "nope"));
        assert_eq!(f.state.xdg_foreign.test_import_handle(i), Some(None));
        set_parent_of(&mut f.state, &mut f.dispatcher, i, f.p.toplevel);
        assert_eq!(f.parent_of(f.p.window), None);
    }

    #[test]
    fn destroying_the_import_drops_its_link() {
        let mut f = Fixture::new();
        let (_, h, i) = f.linked();
        destroy_import(&mut f.state, &mut f.dispatcher, i);
        assert_eq!(f.parent_of(f.p.window), None);
        assert_eq!(f.foreign_parent_of(f.p.toplevel), None);
        assert_eq!(f.state.xdg_foreign.test_import_handle(i), None);
        assert!(f.state.xdg_foreign.test_export_imports(&h).is_empty());
        assert!(f.queued_destroyed().is_empty());
    }

    #[test]
    fn the_childs_own_set_parent_replaces_the_link_and_survives_the_import() {
        let mut f = Fixture::new();
        let (_, _, i) = f.linked();
        assert!(f.portal_set_parent(22, 35).is_ok());
        assert_eq!(f.parent_of(f.p.window), Some(f.q.window));
        assert_eq!(f.foreign_parent_of(f.p.toplevel), None);
        destroy_import(&mut f.state, &mut f.dispatcher, i);
        assert_eq!(f.parent_of(f.p.window), Some(f.q.window));
    }

    #[test]
    fn set_parent_of_replaces_the_childs_own_parent() {
        let mut f = Fixture::new();
        assert!(f.portal_set_parent(22, 35).is_ok());
        let (_, _, i) = f.linked();
        assert_eq!(f.parent_of(f.p.window), Some(f.a.window));
        assert_eq!(f.foreign_parent_of(f.p.toplevel), Some(i));
    }

    #[test]
    fn ending_the_export_invalidates_its_imports() {
        let mut f = Fixture::new();
        let (e, h, i) = f.linked();
        destroy_export(&mut f.state, &mut f.dispatcher, e);
        assert_eq!(f.parent_of(f.p.window), None);
        assert_eq!(f.state.xdg_foreign.test_import_handle(i), Some(None));
        assert_eq!(f.queued_destroyed(), vec![i]);
        assert!(!import(&mut f.state, fake_imported(PORTAL, 51), &h));
        set_parent_of(&mut f.state, &mut f.dispatcher, i, f.p.toplevel);
        assert_eq!(f.parent_of(f.p.window), None);
        destroy_export(&mut f.state, &mut f.dispatcher, e);
        assert_eq!(f.queued_destroyed(), vec![i]);
    }

    #[test]
    fn destroying_the_exported_toplevel_invalidates_its_imports() {
        let mut f = Fixture::new();
        let (e, _, i) = f.linked();
        assert!(f.destroy_app_toplevel().is_ok());
        assert_eq!(f.parent_of(f.p.window), None);
        assert_eq!(f.queued_destroyed(), vec![i]);
        assert_eq!(f.state.xdg_foreign.test_handle_of(e), None);
    }

    #[test]
    fn a_link_that_would_make_a_cycle_is_ignored() {
        let mut f = Fixture::new();
        f.linked();
        let h2 = export(&mut f.state, fake_exported(PORTAL, 41), f.p.toplevel, f.p.window);
        let i2 = fake_imported(APP, 60);
        assert!(import(&mut f.state, i2, &h2));
        set_parent_of(&mut f.state, &mut f.dispatcher, i2, f.a.toplevel);
        assert_eq!(f.parent_of(f.a.window), None);
        assert_eq!(f.parent_of(f.p.window), Some(f.a.window));
    }

    #[test]
    fn unmapping_the_child_keeps_the_imported_parent_window() {
        let mut f = Fixture::new();
        let (_, _, i) = f.linked();
        f.p.toplevel.ref_mut(&mut f.state).reset_on_unmap();
        assert_eq!(f.parent_of(f.p.window), Some(f.a.window));
        assert_eq!(f.foreign_parent_of(f.p.toplevel), Some(i));
        destroy_import(&mut f.state, &mut f.dispatcher, i);
        assert_eq!(f.parent_of(f.p.window), None);
    }

    #[test]
    fn the_destroyed_action_sends_nothing_for_a_live_import() {
        let mut f = Fixture::new();
        let (_, _, i) = f.linked();
        f.portal
            .process(
                &mut f.state,
                ClientAction::XdgImportedDestroyed { imported: i },
                &mut f.dispatcher,
            )
            .unwrap();
        assert_eq!(sent_count(&f.dispatcher, 50, 0), 0);
    }

    #[test]
    fn client_counts_follow_the_registry() {
        let mut f = Fixture::new();
        assert_eq!(exports_of(&f.state, ClientId::from_raw(APP)), 0);
        let (e, _, i) = f.linked();
        assert_eq!(exports_of(&f.state, ClientId::from_raw(APP)), 1);
        assert_eq!(imports_of(&f.state, ClientId::from_raw(PORTAL)), 1);
        assert!(!import(&mut f.state, fake_imported(PORTAL, 51), "nope"));
        assert_eq!(imports_of(&f.state, ClientId::from_raw(PORTAL)), 2);
        destroy_export(&mut f.state, &mut f.dispatcher, e);
        assert_eq!(exports_of(&f.state, ClientId::from_raw(APP)), 0);
        assert_eq!(imports_of(&f.state, ClientId::from_raw(PORTAL)), 2);
        destroy_import(&mut f.state, &mut f.dispatcher, i);
        assert_eq!(imports_of(&f.state, ClientId::from_raw(PORTAL)), 1);
    }

    #[test]
    fn the_own_set_parent_still_rejects_a_same_client_cycle() {
        let mut f = Fixture::new();
        assert!(f.portal_set_parent(35, 22).is_ok());
        assert!(f.portal_set_parent(22, 35).is_ok());
        assert_eq!(f.parent_of(f.p.window), None);
        assert_eq!(f.parent_of(f.q.window), Some(f.p.window));
    }
}
