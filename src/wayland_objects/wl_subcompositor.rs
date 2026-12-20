use crate::{
    clients::{Client, ClientDispatcher, RawRequest, Resolved},
    globals::Global,
    object::{Object, Parser, RequestResult},
    protocol_generated::{wl_subcompositor, Constants, NewId, WaylandId, WlSubcompositorId},
    state::{GrabbedObject, State},
    wayland_objects::{wl_subsurface::WlSubsurface, wl_surface::WlSurface},
};

#[derive(Debug)]
pub struct WlSubcompositorGlobal;

impl WlSubcompositorGlobal {
    pub fn new() -> Box<dyn Global> {
        Box::new(Self {})
    }
}

impl Global for WlSubcompositorGlobal {
    fn interface(&self) -> (&'static str, u32) {
        (WlSubcompositor::INTERFACE_NAME, WlSubcompositor::INTERFACE_VERSION)
    }
    fn bind(
        &mut self,
        client: &mut Client,
        state: &mut State,
        id: NewId,
        _version: u32,
        _dispatcher: &mut ClientDispatcher,
    ) {
        let id = WlSubcompositorId::from(id);
        client.insert_object(state, WlSubcompositor { id });
    }
}

#[derive(Debug)]
pub struct WlSubcompositor {
    id: WlSubcompositorId,
}

impl WlSubcompositor {
    pub fn new(id: WlSubcompositorId) -> Self {
        Self { id }
    }

    fn delete_self(
        &self,
        client: &mut Client,
        state: &mut State,
        dispatcher: &mut ClientDispatcher,
    ) {
        use crate::wayland_objects::wl_display::WlDisplay;
        client.delete_id(&WlDisplay::default(), state, dispatcher, self.id.into());
    }
}

impl Object for WlSubcompositor {
    fn id(&self) -> WaylandId {
        self.id.into()
    }

    fn on(
        mut self: GrabbedObject<Self>,
        client: &mut Client,
        state: &mut State,
        req: RawRequest,
        dispatcher: &mut ClientDispatcher,
    ) -> RequestResult {
        use wl_subcompositor::Request::*;

        match client.parse::<Self>(req, dispatcher)? {
            Destroy => self.delete_self(client, state, dispatcher),
            GetSubsurface { id, surface, parent } => {
                let surface = client.resolve_or_disconnect(surface, state, dispatcher)?;
                let parent = client.resolve_or_disconnect(parent, state, dispatcher)?;

                if surface.object_id() == parent.object_id() {
                    client.send_protocol_error(
                        dispatcher,
                        self.id.into(),
                        wl_subcompositor::Error::BadParent as u32,
                        "get_subsurface parent must be different from the child surface",
                    );
                    return Ok(());
                }

                {
                    let surface_ref = surface.rref(state);
                    if surface_ref.has_role() || surface_ref.subsurface_object().is_some() {
                        client.send_protocol_error(
                            dispatcher,
                            self.id.into(),
                            wl_subcompositor::Error::BadSurface as u32,
                            "get_subsurface surface already has a role or subsurface object",
                        );
                        return Ok(());
                    }
                    if surface_ref.is_ancestor_of(surface, state, parent) {
                        client.send_protocol_error(
                            dispatcher,
                            self.id.into(),
                            wl_subcompositor::Error::BadParent as u32,
                            "get_subsurface parent must not be a descendant of the child surface",
                        );
                        return Ok(());
                    }
                }

                let parent_depth =
                    crate::wayland_objects::wl_surface::surface_tree_ancestor_depth(parent, state);
                let child_height =
                    crate::wayland_objects::wl_surface::surface_tree_descendant_depth(
                        surface, state,
                    );
                if parent_depth.saturating_add(1).saturating_add(child_height)
                    > crate::wayland_objects::wl_surface::MAX_SURFACE_TREE_DEPTH
                {
                    client.send_protocol_error(
                        dispatcher,
                        self.id.into(),
                        wl_subcompositor::Error::BadParent as u32,
                        "get_subsurface exceeds maximum surface tree nesting depth",
                    );
                    return Ok(());
                }

                let (subsurface, _) =
                    client.insert_object(state, WlSubsurface::new(id, surface, parent));
                state.unregister_root_surface(surface);

                {
                    let surface_ref = surface.ref_mut(state);
                    surface_ref.assign_subsurface(subsurface, parent);
                }
                {
                    let parent_ref = parent.ref_mut(state);
                    parent_ref.add_pending_child(surface);
                }
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use {
        super::WlSubcompositor,
        crate::{
            clients::{Client, ClientId, RawEvent},
            object::{Object, RequestResult},
            protocol_generated::{WlSubcompositorId, WlSubsurfaceId, WlSurfaceId},
            runner::Dispatcher,
            state::State,
            test_support::{state_for_tests, test_client_and_dispatcher},
            wayland_objects::wl_surface::WlSurface,
        },
    };

    fn get_subsurface_request(
        object_id: WlSubcompositorId,
        id: WlSubsurfaceId,
        surface: WlSurfaceId,
        parent: WlSurfaceId,
    ) -> crate::clients::RawRequest<'static> {
        let mut event = RawEvent::new(object_id.into(), 1, 3);
        event.id(id);
        event.id(surface);
        event.id(parent);
        (&*event.into_bytes()).try_into().unwrap()
    }

    #[test]
    fn get_subsurface_rejects_parent_cycle() {
        let mut state = state_for_tests();
        let (mut client, mut dispatcher) = test_client_and_dispatcher(4);
        let mut client_dispatcher = client.test_dispatcher(&mut dispatcher);

        let (parent_resolved, _) = client.insert_object(
            &mut state,
            WlSurface::new(WlSurfaceId::from(10), client.client_id(), 6),
        );
        let parent_object_id = parent_resolved.object_id();
        state.register_root_surface(parent_resolved);
        let (child_resolved, _) = client.insert_object(
            &mut state,
            WlSurface::new(WlSurfaceId::from(11), client.client_id(), 6),
        );
        let child_object_id = child_resolved.object_id();
        state.register_root_surface(child_resolved);

        client.insert_object(&mut state, WlSubcompositor::new(WlSubcompositorId::from(1)));
        client
            .grab_object(WlSubcompositorId::from(1), &mut state)
            .on(
                &mut client,
                &mut state,
                get_subsurface_request(
                    WlSubcompositorId::from(1),
                    WlSubsurfaceId::from(21),
                    WlSurfaceId::from(11),
                    WlSurfaceId::from(10),
                ),
                &mut client_dispatcher,
            );
        client
            .grab_object(WlSubcompositorId::from(1), &mut state)
            .on(
                &mut client,
                &mut state,
                get_subsurface_request(
                    WlSubcompositorId::from(1),
                    WlSubsurfaceId::from(22),
                    WlSurfaceId::from(10),
                    WlSurfaceId::from(11),
                ),
                &mut client_dispatcher,
            );

        let parent = state
            .objects
            .get(parent_object_id)
            .downcast_ref::<WlSurface>()
            .unwrap();
        assert!(parent.is_root());
        assert!(parent.subsurface_object().is_none());
        assert!(!client.contains_object(WlSubsurfaceId::from(22), &state));
    }

    #[test]
    fn get_subsurface_rejects_nesting_past_max_depth() {
        let mut state = state_for_tests();
        let (mut client, mut dispatcher) = test_client_and_dispatcher(4);
        let mut client_dispatcher = client.test_dispatcher(&mut dispatcher);
        client.insert_object(&mut state, WlSubcompositor::new(WlSubcompositorId::from(1)));

        let max_depth = crate::wayland_objects::wl_surface::MAX_SURFACE_TREE_DEPTH;
        let mut next_surface_id = 10u32;
        let mut next_subsurface_id = 1000u32;

        // Build a chain of depth `max_depth` (root + max_depth subsurfaces).
        let (root, _) = client.insert_object(
            &mut state,
            WlSurface::new(WlSurfaceId::from(next_surface_id), client.client_id(), 6),
        );
        state.register_root_surface(root);
        let mut current_parent = next_surface_id;
        next_surface_id += 1;

        for _ in 0..max_depth {
            let child_id = WlSurfaceId::from(next_surface_id);
            next_surface_id += 1;
            let (child, _) =
                client.insert_object(&mut state, WlSurface::new(child_id, client.client_id(), 6));
            state.register_root_surface(child);
            let sub_id = WlSubsurfaceId::from(next_subsurface_id);
            next_subsurface_id += 1;
            client
                .grab_object(WlSubcompositorId::from(1), &mut state)
                .on(
                    &mut client,
                    &mut state,
                    get_subsurface_request(
                        WlSubcompositorId::from(1),
                        sub_id,
                        child_id,
                        WlSurfaceId::from(current_parent),
                    ),
                    &mut client_dispatcher,
                )
                .unwrap();
            assert!(client.contains_object(sub_id, &state));
            current_parent = u32::from(child_id);
        }

        // Next attachment at depth max_depth + 1 must be rejected.
        let extra_id = WlSurfaceId::from(next_surface_id);
        next_surface_id += 1;
        let (extra, _) =
            client.insert_object(&mut state, WlSurface::new(extra_id, client.client_id(), 6));
        state.register_root_surface(extra);
        let rejected_sub_id = WlSubsurfaceId::from(next_subsurface_id);
        next_subsurface_id += 1;
        client
            .grab_object(WlSubcompositorId::from(1), &mut state)
            .on(
                &mut client,
                &mut state,
                get_subsurface_request(
                    WlSubcompositorId::from(1),
                    rejected_sub_id,
                    extra_id,
                    WlSurfaceId::from(current_parent),
                ),
                &mut client_dispatcher,
            )
            .unwrap();
        assert!(!client.contains_object(rejected_sub_id, &state));

        // Attaching a pre-built subtree of height 2 onto a parent at depth max_depth - 1
        // makes total depth max_depth + 2 > max_depth, so it must also be rejected.
        let subtree_root_id = WlSurfaceId::from(next_surface_id);
        next_surface_id += 1;
        let (subtree_root, _) = client
            .insert_object(&mut state, WlSurface::new(subtree_root_id, client.client_id(), 6));
        state.register_root_surface(subtree_root);
        let subtree_mid_id = WlSurfaceId::from(next_surface_id);
        next_surface_id += 1;
        let (subtree_mid, _) =
            client.insert_object(&mut state, WlSurface::new(subtree_mid_id, client.client_id(), 6));
        state.register_root_surface(subtree_mid);
        let subtree_leaf_id = WlSurfaceId::from(next_surface_id);
        let (subtree_leaf, _) = client
            .insert_object(&mut state, WlSurface::new(subtree_leaf_id, client.client_id(), 6));
        state.register_root_surface(subtree_leaf);

        let sub1 = WlSubsurfaceId::from(next_subsurface_id);
        next_subsurface_id += 1;
        client
            .grab_object(WlSubcompositorId::from(1), &mut state)
            .on(
                &mut client,
                &mut state,
                get_subsurface_request(
                    WlSubcompositorId::from(1),
                    sub1,
                    subtree_mid_id,
                    subtree_root_id,
                ),
                &mut client_dispatcher,
            )
            .unwrap();
        let sub2 = WlSubsurfaceId::from(next_subsurface_id);
        next_subsurface_id += 1;
        client
            .grab_object(WlSubcompositorId::from(1), &mut state)
            .on(
                &mut client,
                &mut state,
                get_subsurface_request(
                    WlSubcompositorId::from(1),
                    sub2,
                    subtree_leaf_id,
                    subtree_mid_id,
                ),
                &mut client_dispatcher,
            )
            .unwrap();

        // Parent at depth max_depth - 1 has surface ID 10 + (max_depth - 1).
        let deep_parent_id = WlSurfaceId::from(10 + (max_depth as u32 - 1));
        let rejected_subtree_sub = WlSubsurfaceId::from(next_subsurface_id);
        client
            .grab_object(WlSubcompositorId::from(1), &mut state)
            .on(
                &mut client,
                &mut state,
                get_subsurface_request(
                    WlSubcompositorId::from(1),
                    rejected_subtree_sub,
                    subtree_root_id,
                    deep_parent_id,
                ),
                &mut client_dispatcher,
            )
            .unwrap();
        assert!(!client.contains_object(rejected_subtree_sub, &state));

        drop(client_dispatcher);
        let mut errors = Vec::new();
        dispatcher.test_for_each_sent_event(|event| {
            let buffer = &event.buffer;
            let word = |index: usize| {
                u32::from_ne_bytes(buffer[index * 4..index * 4 + 4].try_into().unwrap())
            };
            if word(0) == 1 && (word(1) & 0xffff) == 0 {
                errors.push((word(2), word(3)));
            }
        });
        assert_eq!(
            errors,
            vec![
                (1, super::wl_subcompositor::Error::BadParent as u32),
                (1, super::wl_subcompositor::Error::BadParent as u32),
            ]
        );
    }
}
