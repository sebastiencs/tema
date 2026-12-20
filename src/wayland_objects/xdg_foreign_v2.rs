//! `zxdg_exporter_v2`, `zxdg_importer_v2`, `zxdg_exported_v2`, `zxdg_imported_v2`.
//! Shared registry and rules: `super::xdg_foreign`. See `XDG_FOREIGN_PLAN.md`.

use crate::{
    clients::{Client, ClientAction, ClientDispatcher, EventWriter, RawRequest, Resolved},
    globals::Global,
    object::{RequestResult, WaylandObject},
    protocol_generated::{
        zxdg_exported_v2, zxdg_exporter_v2, zxdg_imported_v2, zxdg_importer_v2, Constants, NewId,
        WaylandId, ZxdgExportedV2Id, ZxdgExporterV2Id, ZxdgImportedV2Id, ZxdgImporterV2Id,
    },
    state::State,
    wayland_objects::{
        wl_display::WlDisplay,
        xdg_foreign::{self, ExportedRef, ImportedRef},
    },
};

/// Advertised at version 1. Visible to sandboxed clients.
#[derive(Debug)]
pub struct ZxdgExporterV2Global;

impl ZxdgExporterV2Global {
    pub fn new() -> Box<dyn Global> {
        Box::new(Self)
    }
}

impl Global for ZxdgExporterV2Global {
    fn interface(&self) -> (&'static str, u32) {
        (ZxdgExporterV2::INTERFACE_NAME, ZxdgExporterV2::INTERFACE_VERSION)
    }

    fn bind(
        &self,
        client: &mut Client,
        state: &mut State,
        id: NewId,
        _version: u32,
        _dispatcher: &mut ClientDispatcher,
    ) {
        client.insert_object(state, ZxdgExporterV2::new(ZxdgExporterV2Id::from(id)));
    }
}

/// Advertised at version 1. Visible to sandboxed clients.
#[derive(Debug)]
pub struct ZxdgImporterV2Global;

impl ZxdgImporterV2Global {
    pub fn new() -> Box<dyn Global> {
        Box::new(Self)
    }
}

impl Global for ZxdgImporterV2Global {
    fn interface(&self) -> (&'static str, u32) {
        (ZxdgImporterV2::INTERFACE_NAME, ZxdgImporterV2::INTERFACE_VERSION)
    }

    fn bind(
        &self,
        client: &mut Client,
        state: &mut State,
        id: NewId,
        _version: u32,
        _dispatcher: &mut ClientDispatcher,
    ) {
        client.insert_object(state, ZxdgImporterV2::new(ZxdgImporterV2Id::from(id)));
    }
}

#[derive(Debug)]
pub struct ZxdgExporterV2 {
    id: ZxdgExporterV2Id,
}

impl ZxdgExporterV2 {
    pub(crate) fn new(id: ZxdgExporterV2Id) -> Self {
        Self { id }
    }
}

impl WaylandObject for ZxdgExporterV2 {
    fn wayland_id(&self) -> WaylandId {
        self.id.into()
    }

    fn on(
        this: Resolved<Self::Id>,
        client: &mut Client,
        state: &mut State,
        req: RawRequest,
        dispatcher: &mut ClientDispatcher,
    ) -> RequestResult {
        use zxdg_exporter_v2::Request::*;

        match client.parse::<Self>(req, dispatcher)? {
            Destroy => {
                client.delete_id(
                    &WlDisplay::default(),
                    state,
                    dispatcher,
                    this.wayland_id().into(),
                );
            }
            ExportToplevel { id, surface } => {
                let surface = client.resolve_or_disconnect(surface, state, dispatcher)?;
                if xdg_foreign::exports_held(state, client) >= xdg_foreign::MAX_EXPORTS_PER_CLIENT {
                    client.protocol_violation_disconnect(
                        dispatcher,
                        this.wayland_id().into(),
                        crate::protocol_generated::wl_display::Error::NoMemory as u32,
                        "too many xdg-foreign exports",
                    );
                    return Ok(());
                }
                let Some((toplevel, window)) = xdg_foreign::toplevel_for_surface(state, surface)
                else {
                    client.protocol_violation_disconnect(
                        dispatcher,
                        this.wayland_id().into(),
                        zxdg_exporter_v2::Error::InvalidSurface as u32,
                        "export_toplevel surface is not an xdg_toplevel",
                    );
                    return Ok(());
                };
                let (exported, _) = client.insert_object(state, ZxdgExportedV2::new(id));
                let handle =
                    xdg_foreign::export(state, ExportedRef::V2(exported), toplevel, window);
                exported
                    .rref(state)
                    .send_event(zxdg_exported_v2::Event::Handle { handle }, dispatcher);
            }
        }
        Ok(())
    }
}

crate::object::impl_object_for_wayland!(ZxdgExporterV2);

#[derive(Debug)]
pub struct ZxdgImporterV2 {
    id: ZxdgImporterV2Id,
}

impl ZxdgImporterV2 {
    pub(crate) fn new(id: ZxdgImporterV2Id) -> Self {
        Self { id }
    }
}

impl WaylandObject for ZxdgImporterV2 {
    fn wayland_id(&self) -> WaylandId {
        self.id.into()
    }

    fn on(
        this: Resolved<Self::Id>,
        client: &mut Client,
        state: &mut State,
        req: RawRequest,
        dispatcher: &mut ClientDispatcher,
    ) -> RequestResult {
        use zxdg_importer_v2::Request::*;

        match client.parse::<Self>(req, dispatcher)? {
            Destroy => {
                client.delete_id(
                    &WlDisplay::default(),
                    state,
                    dispatcher,
                    this.wayland_id().into(),
                );
            }
            ImportToplevel { id, handle } => {
                if xdg_foreign::imports_held(state, client) >= xdg_foreign::MAX_IMPORTS_PER_CLIENT {
                    client.protocol_violation_disconnect(
                        dispatcher,
                        this.wayland_id().into(),
                        crate::protocol_generated::wl_display::Error::NoMemory as u32,
                        "too many xdg-foreign imports",
                    );
                    return Ok(());
                }
                let (imported, _) = client.insert_object(state, ZxdgImportedV2::new(id));
                let imported = ImportedRef::V2(imported);
                if !xdg_foreign::import(state, imported, &handle) {
                    dispatcher.dispatch_to(
                        client.client_id(),
                        ClientAction::XdgImportedDestroyed { imported },
                    );
                }
            }
        }
        Ok(())
    }
}

crate::object::impl_object_for_wayland!(ZxdgImporterV2);

/// Live while its export lives; inert afterwards.
#[derive(Debug)]
pub struct ZxdgExportedV2 {
    id: ZxdgExportedV2Id,
}

impl ZxdgExportedV2 {
    pub(crate) fn new(id: ZxdgExportedV2Id) -> Self {
        Self { id }
    }
}

impl WaylandObject for ZxdgExportedV2 {
    fn wayland_id(&self) -> WaylandId {
        self.id.into()
    }

    fn on(
        this: Resolved<Self::Id>,
        client: &mut Client,
        state: &mut State,
        req: RawRequest,
        dispatcher: &mut ClientDispatcher,
    ) -> RequestResult {
        use zxdg_exported_v2::Request::*;

        match client.parse::<Self>(req, dispatcher)? {
            Destroy => {
                xdg_foreign::destroy_export(state, dispatcher, ExportedRef::V2(this));
                client.delete_id(
                    &WlDisplay::default(),
                    state,
                    dispatcher,
                    this.wayland_id().into(),
                );
            }
        }
        Ok(())
    }

    fn on_client_disconnect(
        this: Resolved<Self::Id>,
        _client: &mut Client,
        state: &mut State,
        dispatcher: &mut ClientDispatcher,
    ) {
        xdg_foreign::destroy_export(state, dispatcher, ExportedRef::V2(this));
    }
}

crate::object::impl_object_for_wayland!(ZxdgExportedV2);

#[derive(Debug)]
pub struct ZxdgImportedV2 {
    id: ZxdgImportedV2Id,
}

impl ZxdgImportedV2 {
    pub(crate) fn new(id: ZxdgImportedV2Id) -> Self {
        Self { id }
    }
}

impl WaylandObject for ZxdgImportedV2 {
    fn wayland_id(&self) -> WaylandId {
        self.id.into()
    }

    fn on(
        this: Resolved<Self::Id>,
        client: &mut Client,
        state: &mut State,
        req: RawRequest,
        dispatcher: &mut ClientDispatcher,
    ) -> RequestResult {
        use zxdg_imported_v2::Request::*;

        match client.parse::<Self>(req, dispatcher)? {
            Destroy => {
                xdg_foreign::destroy_import(state, dispatcher, ImportedRef::V2(this));
                client.delete_id(
                    &WlDisplay::default(),
                    state,
                    dispatcher,
                    this.wayland_id().into(),
                );
            }
            SetParentOf { surface } => {
                let surface = client.resolve_or_disconnect(surface, state, dispatcher)?;
                let imported = ImportedRef::V2(this);
                if !state.xdg_foreign.is_live_import(imported) {
                    return Ok(());
                }
                let Some((child, _)) = xdg_foreign::toplevel_for_surface(state, surface) else {
                    client.protocol_violation_disconnect(
                        dispatcher,
                        this.wayland_id().into(),
                        zxdg_imported_v2::Error::InvalidSurface as u32,
                        "set_parent_of surface is not an xdg_toplevel",
                    );
                    return Ok(());
                };
                xdg_foreign::set_parent_of(state, dispatcher, imported, child);
            }
        }
        Ok(())
    }

    fn on_client_disconnect(
        this: Resolved<Self::Id>,
        _client: &mut Client,
        state: &mut State,
        _dispatcher: &mut ClientDispatcher,
    ) {
        xdg_foreign::forget_import(state, ImportedRef::V2(this));
    }
}

crate::object::impl_object_for_wayland!(ZxdgImportedV2);

#[cfg(test)]
mod tests {
    use {
        super::*,
        crate::{
            clients::{ClientAction, ClientId},
            globals::{ClientClass, Global, Globals},
            protocol_generated::{
                Constants, NewId, WlSurfaceId, ZxdgExportedV2Id, ZxdgExporterV2Id,
                ZxdgImportedV2Id, ZxdgImporterV2Id,
            },
            runner::Model,
            state::ObjectId,
            test_support::{state_for_tests, test_client_and_dispatcher},
            wayland_objects::{
                wl_surface::WlSurface,
                xdg_foreign::{
                    export, exports_of, import, imports_of, testing::*, ExportedRef, ImportedRef,
                    MAX_EXPORTS_PER_CLIENT, MAX_IMPORTS_PER_CLIENT,
                },
            },
            window::Toplevel,
        },
    };

    fn setup() -> (Fixture, ObjectId, ObjectId) {
        let mut f = Fixture::new();
        let exporter = f
            .app
            .insert_object(&mut f.state, ZxdgExporterV2::new(ZxdgExporterV2Id::from(6)))
            .0
            .object_id();
        let importer = f
            .portal
            .insert_object(&mut f.state, ZxdgImporterV2::new(ZxdgImporterV2Id::from(7)))
            .0
            .object_id();
        (f, exporter, importer)
    }

    /// "link": export app 22's window as 40, import it as 50, parent portal 22 under it.
    /// Returns the handle.
    fn link(f: &mut Fixture, exporter: ObjectId, importer: ObjectId) -> String {
        f.export_req(exporter, 6, 40, 20).unwrap();
        let handle = f.handle(40);
        f.import_req(importer, 7, 50, &handle).unwrap();
        f.set_parent_of_req(Ver::V2, 50, 20).unwrap();
        handle
    }

    #[test]
    fn both_globals_are_advertised_at_version_one() {
        let mut globals = Globals::new();
        globals.initialize();
        assert!(globals.contains_interface(ZxdgExporterV2::INTERFACE_NAME));
        assert!(globals.contains_interface(ZxdgImporterV2::INTERFACE_NAME));

        let mut state = state_for_tests();
        let (mut client, mut dispatcher) = test_client_and_dispatcher(1);
        let mut client_dispatcher = client.test_dispatcher(&mut dispatcher);
        let exporter = ZxdgExporterV2Global;
        exporter.bind(&mut client, &mut state, NewId::from(6), 1, &mut client_dispatcher);
        assert!(client.contains_object(ZxdgExporterV2Id::from(6), &state));
        let importer = ZxdgImporterV2Global;
        importer.bind(&mut client, &mut state, NewId::from(7), 1, &mut client_dispatcher);
        assert!(client.contains_object(ZxdgImporterV2Id::from(7), &state));
        assert_eq!(ZxdgExporterV2Global.interface(), ("zxdg_exporter_v2", 1));
        assert_eq!(ZxdgImporterV2Global.interface(), ("zxdg_importer_v2", 1));
    }

    #[test]
    fn export_toplevel_sends_one_handle() {
        let (mut f, exporter, _) = setup();
        f.export_req(exporter, 6, 40, 20).unwrap();
        let handles = sent_strings(&f.dispatcher, 40, 0);
        assert_eq!(handles.len(), 1);
        assert_eq!(handles[0].len(), 32);
        assert_eq!(
            Some(handles[0].clone()),
            f.state
                .xdg_foreign
                .test_handle_of(f.exported_ref(Ver::V2, 40))
        );
    }

    #[test]
    fn exporting_a_surface_that_is_not_a_toplevel_is_invalid_surface() {
        let (mut f, exporter, _) = setup();
        let plain = f
            .app
            .insert_object(
                &mut f.state,
                WlSurface::new(WlSurfaceId::from(60), f.app.client_id(), 6),
            )
            .0;
        assert!(plain.exists(&f.state));
        let _ = f.export_req(exporter, 6, 40, 60);
        assert!(f.closed(APP));
        assert_protocol_error(&f.dispatcher, 6, 0);
        assert!(!f.app.contains_object(ZxdgExportedV2Id::from(40), &f.state));
    }

    #[test]
    fn an_import_parents_the_portal_dialog() {
        let (mut f, exporter, importer) = setup();
        link(&mut f, exporter, importer);
        assert_eq!(f.parent_of(f.p.window), Some(f.a.window));
        assert!(f.queued_destroyed().is_empty());
        assert!(!f.closed(APP));
        assert!(!f.closed(PORTAL));
    }

    #[test]
    fn an_unknown_handle_sends_destroyed() {
        let (mut f, _, importer) = setup();
        f.import_req(importer, 7, 50, "0123").unwrap();
        assert_eq!(f.queued_destroyed().len(), 1);
        f.deliver_destroyed();
        assert_eq!(sent_count(&f.dispatcher, 50, 0), 1);
        f.set_parent_of_req(Ver::V2, 50, 20).unwrap();
        assert!(!f.closed(PORTAL));
        assert_eq!(f.parent_of(f.p.window), None);
    }

    #[test]
    fn set_parent_of_a_surface_that_is_not_a_toplevel_is_invalid_surface() {
        let (mut f, exporter, importer) = setup();
        link(&mut f, exporter, importer);
        f.portal.insert_object(
            &mut f.state,
            WlSurface::new(WlSurfaceId::from(60), f.portal.client_id(), 6),
        );
        let _ = f.set_parent_of_req(Ver::V2, 50, 60);
        assert!(f.closed(PORTAL));
        assert_protocol_error(&f.dispatcher, 50, 0);
    }

    #[test]
    fn destroying_the_exported_object_sends_destroyed_and_drops_the_link() {
        let (mut f, exporter, importer) = setup();
        link(&mut f, exporter, importer);
        f.destroy_exported_req(Ver::V2, 40).unwrap();
        assert_eq!(f.parent_of(f.p.window), None);
        f.deliver_destroyed();
        assert_eq!(sent_count(&f.dispatcher, 50, 0), 1);
        assert!(!f.app.contains_object(ZxdgExportedV2Id::from(40), &f.state));
    }

    #[test]
    fn destroying_the_imported_object_keeps_the_export() {
        let (mut f, exporter, importer) = setup();
        let handle = link(&mut f, exporter, importer);
        f.destroy_imported_req(Ver::V2, 50).unwrap();
        assert_eq!(f.parent_of(f.p.window), None);
        assert!(f.queued_destroyed().is_empty());
        f.import_req(importer, 7, 51, &handle).unwrap();
        f.set_parent_of_req(Ver::V2, 51, 20).unwrap();
        assert_eq!(f.parent_of(f.p.window), Some(f.a.window));
    }

    #[test]
    fn destroying_the_exported_toplevel_sends_destroyed() {
        let (mut f, exporter, importer) = setup();
        link(&mut f, exporter, importer);
        f.destroy_app_toplevel().unwrap();
        assert_eq!(f.parent_of(f.p.window), None);
        f.deliver_destroyed();
        assert_eq!(sent_count(&f.dispatcher, 50, 0), 1);
        f.destroy_exported_req(Ver::V2, 40).unwrap();
        assert!(!f.closed(APP));
    }

    #[test]
    fn the_exporting_client_disconnecting_invalidates_imports() {
        let (mut f, exporter, importer) = setup();
        link(&mut f, exporter, importer);
        f.app
            .process(&mut f.state, ClientAction::Close, &mut f.dispatcher)
            .unwrap();
        assert_eq!(f.parent_of(f.p.window), None);
        f.deliver_destroyed();
        assert_eq!(sent_count(&f.dispatcher, 50, 0), 1);
    }

    #[test]
    fn the_importing_client_disconnecting_forgets_its_imports() {
        let (mut f, exporter, importer) = setup();
        let handle = link(&mut f, exporter, importer);
        f.portal
            .process(&mut f.state, ClientAction::Close, &mut f.dispatcher)
            .unwrap();
        assert!(f.state.xdg_foreign.test_export_imports(&handle).is_empty());
        assert_eq!(imports_of(&f.state, ClientId::from_raw(PORTAL)), 0);
    }

    #[test]
    fn sandboxed_clients_may_export_and_import() {
        let class = ClientClass { xwayland: false, sandboxed: true };
        assert!(class.may_see(&ZxdgExporterV2Global));
        assert!(class.may_see(&ZxdgImporterV2Global));
    }

    #[test]
    fn too_many_exports_disconnect_with_no_memory() {
        let (mut f, exporter, _) = setup();
        for wire in 0..MAX_EXPORTS_PER_CLIENT as u32 {
            export(&mut f.state, fake_exported(APP, 1000 + wire), f.a.toplevel, f.a.window);
        }
        assert_eq!(exports_of(&f.state, ClientId::from_raw(APP)), MAX_EXPORTS_PER_CLIENT);
        let _ = f.export_req(exporter, 6, 40, 20);
        assert!(f.closed(APP));
        assert_protocol_error(
            &f.dispatcher,
            6,
            crate::protocol_generated::wl_display::Error::NoMemory as u32,
        );
        assert!(!f.app.contains_object(ZxdgExportedV2Id::from(40), &f.state));
    }

    #[test]
    fn too_many_imports_disconnect_with_no_memory() {
        let (mut f, _, importer) = setup();
        for wire in 0..MAX_IMPORTS_PER_CLIENT as u32 {
            import(&mut f.state, fake_imported(PORTAL, 1000 + wire), "nope");
        }
        let _ = f.import_req(importer, 7, 50, "nope");
        assert!(f.closed(PORTAL));
        assert_protocol_error(
            &f.dispatcher,
            7,
            crate::protocol_generated::wl_display::Error::NoMemory as u32,
        );
        assert!(!f
            .portal
            .contains_object(ZxdgImportedV2Id::from(50), &f.state));
    }

    use crate::{
        clients::Resolved,
        protocol_generated::{XdgDialogV1Id, XdgSurfaceId},
        state::ManagedWindowMode,
        wayland_objects::xdg_foreign::exports_held,
    };

    fn attach_dialog(f: &mut Fixture) {
        let dialog = Resolved::new(
            ClientId::from_raw(PORTAL),
            XdgDialogV1Id::from(70),
            ObjectId::from(920_000usize),
        );
        f.p.toplevel.ref_mut(&mut f.state).attach_dialog(dialog);
    }

    /// The portal's initial commit on its xdg_surface 21 (no link yet).
    fn initial_commit_of_portal_child(f: &mut Fixture) {
        // A root with no workspace yet looks up its popup parent through the grabbed
        // xdg_surface; register the workspace first, as a real window has by then.
        f.state
            .insert_output(crate::test_support::test_output_drm0_wh(800, 600));
        f.state.ensure_root_surface_workspace(f.p.root);
        let xdg_surface = f.portal.resolve(XdgSurfaceId::from(21), &f.state).unwrap();
        let mut cd = f.portal.test_dispatcher(&mut f.dispatcher);
        crate::wayland_objects::xdg_surface::XdgSurface::test_commit(
            xdg_surface,
            &mut f.portal,
            &mut f.state,
            &mut cd,
            false,
            false,
            None,
        );
    }

    #[test]
    fn a_dialog_linked_before_its_first_commit_is_a_floating_candidate() {
        let (mut f, exporter, importer) = setup();
        attach_dialog(&mut f);
        link(&mut f, exporter, importer);
        let child = f.p.toplevel.rref(&f.state);
        assert!(child.floats_as_dialog());
        assert_eq!(child.dialog_parent_window(), Some(f.a.window));
    }

    #[test]
    fn a_link_made_after_the_first_commit_does_not_float() {
        let (mut f, exporter, importer) = setup();
        initial_commit_of_portal_child(&mut f);
        attach_dialog(&mut f);
        link(&mut f, exporter, importer);
        assert_eq!(f.parent_of(f.p.window), Some(f.a.window));
        assert!(f.state.managed_window_state(f.p.window).is_some());
        assert!(!f
            .state
            .managed_window_state(f.p.window)
            .is_some_and(|managed| managed.mode == ManagedWindowMode::Floating));
        assert!(!f.p.toplevel.rref(&f.state).test_center_on_map());
    }

    #[test]
    fn inert_exported_objects_count_toward_the_export_cap() {
        let (mut f, exporter, _) = setup();
        f.export_req(exporter, 6, 40, 20).unwrap();
        f.destroy_app_toplevel().unwrap();
        // The export is inert: no registry entry, but its zxdg_exported object lives on.
        assert_eq!(exports_of(&f.state, ClientId::from_raw(APP)), 0);
        assert_eq!(exports_held(&f.state, &f.app), 1);
        for wire in 1000..1000 + MAX_EXPORTS_PER_CLIENT as u32 - 1 {
            f.app
                .insert_object(&mut f.state, ZxdgExportedV2::new(ZxdgExportedV2Id::from(wire)));
        }
        assert_eq!(exports_held(&f.state, &f.app), MAX_EXPORTS_PER_CLIENT);
        // Checked before the surface, so the error is the cap, not invalid_surface.
        let _ = f.export_req(exporter, 6, 41, 20);
        assert!(f.closed(APP));
        assert_protocol_error(
            &f.dispatcher,
            6,
            crate::protocol_generated::wl_display::Error::NoMemory as u32,
        );
    }

    #[test]
    fn a_dialog_linked_before_its_first_commit_floats() {
        let (mut f, exporter, importer) = setup();
        attach_dialog(&mut f);
        link(&mut f, exporter, importer);
        initial_commit_of_portal_child(&mut f);
        assert!(f
            .state
            .managed_window_state(f.p.window)
            .is_some_and(|managed| managed.mode == ManagedWindowMode::Floating));
        assert!(f.p.toplevel.rref(&f.state).test_center_on_map());
    }
}
