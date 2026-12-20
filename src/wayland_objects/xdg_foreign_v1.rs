//! `zxdg_exporter_v1`, `zxdg_importer_v1`, `zxdg_exported_v1`, `zxdg_imported_v1`.
//! Shared registry and rules: `super::xdg_foreign`. See `XDG_FOREIGN_PLAN.md`.

use crate::{
    clients::{Client, ClientAction, ClientDispatcher, EventWriter, RawRequest, Resolved},
    globals::Global,
    object::{RequestResult, WaylandObject},
    protocol_generated::{
        zxdg_exported_v1, zxdg_exporter_v1, zxdg_imported_v1, zxdg_importer_v1, Constants, NewId,
        WaylandId, ZxdgExportedV1Id, ZxdgExporterV1Id, ZxdgImportedV1Id, ZxdgImporterV1Id,
    },
    state::State,
    wayland_objects::{
        wl_display::WlDisplay,
        xdg_foreign::{self, ExportedRef, ImportedRef},
    },
};

/// Advertised at version 1. Visible to sandboxed clients.
#[derive(Debug)]
pub struct ZxdgExporterV1Global;

impl ZxdgExporterV1Global {
    pub fn new() -> Box<dyn Global> {
        Box::new(Self)
    }
}

impl Global for ZxdgExporterV1Global {
    fn interface(&self) -> (&'static str, u32) {
        (ZxdgExporterV1::INTERFACE_NAME, ZxdgExporterV1::INTERFACE_VERSION)
    }

    fn bind(
        &self,
        client: &mut Client,
        state: &mut State,
        id: NewId,
        _version: u32,
        _dispatcher: &mut ClientDispatcher,
    ) {
        client.insert_object(state, ZxdgExporterV1::new(ZxdgExporterV1Id::from(id)));
    }
}

/// Advertised at version 1. Visible to sandboxed clients.
#[derive(Debug)]
pub struct ZxdgImporterV1Global;

impl ZxdgImporterV1Global {
    pub fn new() -> Box<dyn Global> {
        Box::new(Self)
    }
}

impl Global for ZxdgImporterV1Global {
    fn interface(&self) -> (&'static str, u32) {
        (ZxdgImporterV1::INTERFACE_NAME, ZxdgImporterV1::INTERFACE_VERSION)
    }

    fn bind(
        &self,
        client: &mut Client,
        state: &mut State,
        id: NewId,
        _version: u32,
        _dispatcher: &mut ClientDispatcher,
    ) {
        client.insert_object(state, ZxdgImporterV1::new(ZxdgImporterV1Id::from(id)));
    }
}

#[derive(Debug)]
pub struct ZxdgExporterV1 {
    id: ZxdgExporterV1Id,
}

impl ZxdgExporterV1 {
    pub(crate) fn new(id: ZxdgExporterV1Id) -> Self {
        Self { id }
    }
}

impl WaylandObject for ZxdgExporterV1 {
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
        use zxdg_exporter_v1::Request::*;

        match client.parse::<Self>(req, dispatcher)? {
            Destroy => {
                client.delete_id(
                    &WlDisplay::default(),
                    state,
                    dispatcher,
                    this.wayland_id().into(),
                );
            }
            Export { id, surface } => {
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
                        crate::protocol_generated::wl_display::Error::InvalidObject as u32,
                        "export surface is not an xdg_toplevel",
                    );
                    return Ok(());
                };
                let (exported, _) = client.insert_object(state, ZxdgExportedV1::new(id));
                let handle =
                    xdg_foreign::export(state, ExportedRef::V1(exported), toplevel, window);
                exported
                    .rref(state)
                    .send_event(zxdg_exported_v1::Event::Handle { handle }, dispatcher);
            }
        }
        Ok(())
    }
}

crate::object::impl_object_for_wayland!(ZxdgExporterV1);

#[derive(Debug)]
pub struct ZxdgImporterV1 {
    id: ZxdgImporterV1Id,
}

impl ZxdgImporterV1 {
    pub(crate) fn new(id: ZxdgImporterV1Id) -> Self {
        Self { id }
    }
}

impl WaylandObject for ZxdgImporterV1 {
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
        use zxdg_importer_v1::Request::*;

        match client.parse::<Self>(req, dispatcher)? {
            Destroy => {
                client.delete_id(
                    &WlDisplay::default(),
                    state,
                    dispatcher,
                    this.wayland_id().into(),
                );
            }
            Import { id, handle } => {
                if xdg_foreign::imports_held(state, client) >= xdg_foreign::MAX_IMPORTS_PER_CLIENT {
                    client.protocol_violation_disconnect(
                        dispatcher,
                        this.wayland_id().into(),
                        crate::protocol_generated::wl_display::Error::NoMemory as u32,
                        "too many xdg-foreign imports",
                    );
                    return Ok(());
                }
                let (imported, _) = client.insert_object(state, ZxdgImportedV1::new(id));
                let imported = ImportedRef::V1(imported);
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

crate::object::impl_object_for_wayland!(ZxdgImporterV1);

/// Live while its export lives; inert afterwards.
#[derive(Debug)]
pub struct ZxdgExportedV1 {
    id: ZxdgExportedV1Id,
}

impl ZxdgExportedV1 {
    pub(crate) fn new(id: ZxdgExportedV1Id) -> Self {
        Self { id }
    }
}

impl WaylandObject for ZxdgExportedV1 {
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
        use zxdg_exported_v1::Request::*;

        match client.parse::<Self>(req, dispatcher)? {
            Destroy => {
                xdg_foreign::destroy_export(state, dispatcher, ExportedRef::V1(this));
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
        xdg_foreign::destroy_export(state, dispatcher, ExportedRef::V1(this));
    }
}

crate::object::impl_object_for_wayland!(ZxdgExportedV1);

#[derive(Debug)]
pub struct ZxdgImportedV1 {
    id: ZxdgImportedV1Id,
}

impl ZxdgImportedV1 {
    pub(crate) fn new(id: ZxdgImportedV1Id) -> Self {
        Self { id }
    }
}

impl WaylandObject for ZxdgImportedV1 {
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
        use zxdg_imported_v1::Request::*;

        match client.parse::<Self>(req, dispatcher)? {
            Destroy => {
                xdg_foreign::destroy_import(state, dispatcher, ImportedRef::V1(this));
                client.delete_id(
                    &WlDisplay::default(),
                    state,
                    dispatcher,
                    this.wayland_id().into(),
                );
            }
            SetParentOf { surface } => {
                let surface = client.resolve_or_disconnect(surface, state, dispatcher)?;
                let imported = ImportedRef::V1(this);
                if !state.xdg_foreign.is_live_import(imported) {
                    return Ok(());
                }
                let Some((child, _)) = xdg_foreign::toplevel_for_surface(state, surface) else {
                    client.protocol_violation_disconnect(
                        dispatcher,
                        this.wayland_id().into(),
                        crate::protocol_generated::wl_display::Error::InvalidObject as u32,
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
        xdg_foreign::forget_import(state, ImportedRef::V1(this));
    }
}

crate::object::impl_object_for_wayland!(ZxdgImportedV1);

#[cfg(test)]
mod tests {
    use {
        super::*,
        crate::{
            globals::{ClientClass, Global, Globals},
            protocol_generated::{
                Constants, NewId, WlSurfaceId, ZxdgExportedV1Id, ZxdgExporterV1Id,
                ZxdgExporterV2Id, ZxdgImportedV1Id, ZxdgImporterV1Id, ZxdgImporterV2Id,
            },
            state::ObjectId,
            test_support::{state_for_tests, test_client_and_dispatcher},
            wayland_objects::{
                wl_surface::WlSurface,
                xdg_foreign::testing::*,
                xdg_foreign_v2::{ZxdgExporterV2, ZxdgImporterV2},
            },
            window::Toplevel,
        },
    };

    /// Returns `[exp_v1, imp_v1, exp_v2, imp_v2]`, all on the fixture's clients.
    fn setup() -> (Fixture, [ObjectId; 4]) {
        let mut f = Fixture::new();
        let exp_v1 = f
            .app
            .insert_object(&mut f.state, ZxdgExporterV1::new(ZxdgExporterV1Id::from(6)))
            .0
            .object_id();
        let imp_v1 = f
            .portal
            .insert_object(&mut f.state, ZxdgImporterV1::new(ZxdgImporterV1Id::from(7)))
            .0
            .object_id();
        let exp_v2 = f
            .app
            .insert_object(&mut f.state, ZxdgExporterV2::new(ZxdgExporterV2Id::from(8)))
            .0
            .object_id();
        let imp_v2 = f
            .portal
            .insert_object(&mut f.state, ZxdgImporterV2::new(ZxdgImporterV2Id::from(9)))
            .0
            .object_id();
        (f, [exp_v1, imp_v1, exp_v2, imp_v2])
    }

    #[test]
    fn both_v1_globals_are_advertised_at_version_one() {
        let mut globals = Globals::new();
        globals.initialize();
        assert!(globals.contains_interface(ZxdgExporterV1::INTERFACE_NAME));
        assert!(globals.contains_interface(ZxdgImporterV1::INTERFACE_NAME));

        let mut state = state_for_tests();
        let (mut client, mut dispatcher) = test_client_and_dispatcher(1);
        let mut client_dispatcher = client.test_dispatcher(&mut dispatcher);
        let exporter = ZxdgExporterV1Global;
        exporter.bind(&mut client, &mut state, NewId::from(6), 1, &mut client_dispatcher);
        assert!(client.contains_object(ZxdgExporterV1Id::from(6), &state));
        let importer = ZxdgImporterV1Global;
        importer.bind(&mut client, &mut state, NewId::from(7), 1, &mut client_dispatcher);
        assert!(client.contains_object(ZxdgImporterV1Id::from(7), &state));
        assert_eq!(ZxdgExporterV1Global.interface(), ("zxdg_exporter_v1", 1));
        assert_eq!(ZxdgImporterV1Global.interface(), ("zxdg_importer_v1", 1));
    }

    #[test]
    fn export_sends_a_handle() {
        let (mut f, [exp_v1, ..]) = setup();
        f.export_req(exp_v1, 6, 40, 20).unwrap();
        let handles = sent_strings(&f.dispatcher, 40, 0);
        assert_eq!(handles.len(), 1);
        assert_eq!(handles[0].len(), 32);
    }

    #[test]
    fn exporting_a_surface_that_is_not_a_toplevel_disconnects() {
        let (mut f, [exp_v1, ..]) = setup();
        f.app.insert_object(
            &mut f.state,
            WlSurface::new(WlSurfaceId::from(60), f.app.client_id(), 6),
        );
        let _ = f.export_req(exp_v1, 6, 40, 60);
        assert!(f.closed(APP));
        assert_protocol_error(&f.dispatcher, 6, 0);
    }

    #[test]
    fn a_v1_import_of_a_v2_handle_parents_the_dialog() {
        let (mut f, [_, imp_v1, exp_v2, _]) = setup();
        f.export_req(exp_v2, 8, 40, 20).unwrap();
        let handle = f.handle(40);
        f.import_req(imp_v1, 7, 50, &handle).unwrap();
        f.set_parent_of_req(Ver::V1, 50, 20).unwrap();
        assert_eq!(f.parent_of(f.p.window), Some(f.a.window));
    }

    #[test]
    fn a_v2_import_of_a_v1_handle_parents_the_dialog() {
        let (mut f, [exp_v1, _, _, imp_v2]) = setup();
        f.export_req(exp_v1, 6, 40, 20).unwrap();
        let handle = f.handle(40);
        f.import_req(imp_v2, 9, 51, &handle).unwrap();
        f.set_parent_of_req(Ver::V2, 51, 20).unwrap();
        assert_eq!(f.parent_of(f.p.window), Some(f.a.window));
    }

    #[test]
    fn an_unknown_handle_sends_destroyed_on_v1() {
        let (mut f, [_, imp_v1, _, _]) = setup();
        f.import_req(imp_v1, 7, 50, "0123").unwrap();
        f.deliver_destroyed();
        assert_eq!(sent_count(&f.dispatcher, 50, 0), 1);
    }

    #[test]
    fn set_parent_of_a_surface_that_is_not_a_toplevel_disconnects() {
        let (mut f, [exp_v1, imp_v1, _, _]) = setup();
        f.export_req(exp_v1, 6, 40, 20).unwrap();
        let handle = f.handle(40);
        f.import_req(imp_v1, 7, 50, &handle).unwrap();
        f.portal.insert_object(
            &mut f.state,
            WlSurface::new(WlSurfaceId::from(60), f.portal.client_id(), 6),
        );
        let _ = f.set_parent_of_req(Ver::V1, 50, 60);
        assert!(f.closed(PORTAL));
        assert_protocol_error(&f.dispatcher, 50, 0);
    }

    #[test]
    fn destroying_a_v1_export_sends_destroyed_to_a_v2_import() {
        let (mut f, [exp_v1, _, _, imp_v2]) = setup();
        f.export_req(exp_v1, 6, 40, 20).unwrap();
        let handle = f.handle(40);
        f.import_req(imp_v2, 9, 51, &handle).unwrap();
        f.set_parent_of_req(Ver::V2, 51, 20).unwrap();
        f.destroy_exported_req(Ver::V1, 40).unwrap();
        assert_eq!(f.parent_of(f.p.window), None);
        f.deliver_destroyed();
        assert_eq!(sent_count(&f.dispatcher, 51, 0), 1);
    }

    #[test]
    fn sandboxed_clients_see_both_v1_globals() {
        let class = ClientClass { xwayland: false, sandboxed: true };
        assert!(class.may_see(&ZxdgExporterV1Global));
        assert!(class.may_see(&ZxdgImporterV1Global));
    }
}
