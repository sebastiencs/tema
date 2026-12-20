//! `xdg_toplevel_session_v1`. Rename and destroy one toplevel inside a session.

use crate::{
    clients::{Client, ClientDispatcher, RawRequest, Resolved},
    object::{RequestResult, WaylandObject},
    protocol_generated::{
        xdg_session_v1, xdg_toplevel_session_v1, WaylandId, XdgSessionV1Id, XdgToplevelId,
        XdgToplevelSessionV1Id,
    },
    state::State,
    wayland_objects::wl_display::WlDisplay,
};

#[derive(Debug)]
pub struct XdgToplevelSessionV1 {
    id: XdgToplevelSessionV1Id,
    session_id: String,
    name: String,
    toplevel: Option<Resolved<XdgToplevelId>>,
    inert: bool,
    parent: Resolved<XdgSessionV1Id>,
}

impl XdgToplevelSessionV1 {
    pub(crate) fn new(
        id: XdgToplevelSessionV1Id,
        session_id: String,
        name: String,
        toplevel: Option<Resolved<XdgToplevelId>>,
        inert: bool,
        parent: Resolved<XdgSessionV1Id>,
    ) -> Self {
        Self { id, session_id, name, toplevel, inert, parent }
    }

    pub(crate) fn is_inert(&self) -> bool {
        self.inert
    }

    pub(crate) fn name(&self) -> &str {
        &self.name
    }

    pub(crate) fn session_id(&self) -> &str {
        &self.session_id
    }

    /// Drop the link to the toplevel. The caller clears `XdgToplevel.session` when it still can.
    pub(crate) fn make_inert(&mut self) -> Option<Resolved<XdgToplevelId>> {
        self.inert = true;
        self.toplevel.take()
    }

    fn protocol_error(
        this: Resolved<XdgToplevelSessionV1Id>,
        state: &State,
        client: &mut Client,
        dispatcher: &mut ClientDispatcher,
        code: xdg_session_v1::Error,
        message: &str,
    ) {
        let parent_wid = this.rref(state).parent.wayland_id().into();
        client.protocol_violation_disconnect(dispatcher, parent_wid, code as u32, message);
    }
}

impl WaylandObject for XdgToplevelSessionV1 {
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
        use xdg_toplevel_session_v1::Request::*;

        match client.parse::<Self>(req, dispatcher)? {
            Destroy => {
                let info = {
                    let ts = this.ref_mut(state);
                    if ts.inert {
                        None
                    } else {
                        ts.inert = true;
                        Some((ts.session_id.clone(), ts.name.clone(), ts.toplevel.take()))
                    }
                };
                if let Some((session_id, name, toplevel)) = info {
                    if let Some(window) = toplevel
                        .as_ref()
                        .map(|toplevel| toplevel.rref(state).window())
                    {
                        crate::session::sample_into_store(state, &session_id, &name, window);
                    }
                    if let Some(live) = state.live_sessions.get_mut(&session_id) {
                        live.toplevels.remove(&name);
                    }
                    if let Some(toplevel) = toplevel {
                        if let Some(toplevel) = toplevel.try_ref_mut(state) {
                            toplevel.set_session(None);
                        }
                    }
                }
                client.delete_id(
                    &WlDisplay::default(),
                    state,
                    dispatcher,
                    this.wayland_id().into(),
                );
            }
            Rename { name } => {
                let (inert, session_id, current_name) = {
                    let ts = this.rref(state);
                    (ts.inert, ts.session_id.clone(), ts.name.clone())
                };
                if inert {
                    return Ok(());
                }
                if name.is_empty() {
                    Self::protocol_error(
                        this,
                        state,
                        client,
                        dispatcher,
                        xdg_session_v1::Error::InvalidName,
                        "invalid toplevel name",
                    );
                    return Ok(());
                }
                if name == current_name {
                    return Ok(());
                }
                if state
                    .live_sessions
                    .get(&session_id)
                    .is_some_and(|live| live.toplevels.contains_key(&name))
                {
                    Self::protocol_error(
                        this,
                        state,
                        client,
                        dispatcher,
                        xdg_session_v1::Error::NameInUse,
                        "toplevel name in use",
                    );
                    return Ok(());
                }
                if let Some(store) = state.session_store.as_mut() {
                    store.rename_toplevel(&session_id, &current_name, &name);
                }
                if let Some(live) = state.live_sessions.get_mut(&session_id) {
                    if let Some(toplevel) = live.toplevels.remove(&current_name) {
                        live.toplevels.insert(name.clone(), toplevel);
                    }
                }
                this.ref_mut(state).name = name;
                crate::session_store::model::note_dirty(state, dispatcher);
            }
        }
        Ok(())
    }
}

crate::object::impl_object_for_wayland!(XdgToplevelSessionV1);
