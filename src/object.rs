use std::any::Any;

use crate::{
    clients::{Client, ClientDispatcher, ClientId, RawRequest, RequestDecoder, Resolved},
    protocol_generated::{Constants, WaylandId},
    state::{Grab, GrabbedObject, ObjectId, State},
    window::Toplevel,
};

/// Internal object-safe extension methods for `dyn Object`.
/// Needed because `Object::on(self: GrabbedObject<Self>, ..)` is not object-safe,
/// so the runtime needs a separate fixed-receiver bridge for dispatch and downcasting.
#[doc(hidden)]
pub trait ObjectDynExt: 'static {
    fn call_on(
        self: Box<Self>,
        grab: Grab<ObjectId, Box<dyn Object>>,
        client: &mut Client,
        state: &mut State,
        request: RawRequest,
        dispatcher: &mut ClientDispatcher,
    ) -> RequestResult;

    fn as_any(&self) -> &dyn Any;
    fn as_any_mut(&mut self) -> &mut dyn Any;
    fn into_any(self: Box<Self>) -> Box<dyn Any>;
}

/// Wayland object implementation. Kept object-safe so we can store `Box<dyn Object>`; protocol
/// id pairing lives on [`ObjectWithId`] + [`IdToObject`].
pub trait Object: ObjectDynExt {
    fn id(&self) -> WaylandId;

    fn id_on_fn(&self) -> Option<IdOnFn> {
        None
    }

    fn id_disconnect_fn(&self) -> Option<IdDisconnectFn> {
        None
    }

    fn on(
        self: GrabbedObject<Self>,
        _client: &mut Client,
        _state: &mut State,
        _request: RawRequest,
        _dispatcher: &mut ClientDispatcher,
    ) -> RequestResult
    where
        Self: Sized,
    {
        unreachable!("migrated WaylandObject dispatched through legacy Object::on")
    }

    /// Silent compositor-side cleanup before tearing down all objects owned by a disconnected
    /// client. Unlike normal protocol destruction, this should not try to talk to the client.
    fn on_client_disconnect(
        &mut self,
        _client: &mut Client,
        _state: &mut State,
        _dispatcher: &mut ClientDispatcher,
    ) {
        assert!(
            self.id_disconnect_fn().is_none(),
            "migrated WaylandObject dispatched through legacy Object::on_client_disconnect"
        );
    }

    /// This object as a managed toplevel. Surfaces and other roles return `None`.
    fn as_toplevel(&self) -> Option<&dyn Toplevel> {
        None
    }

    /// Mutable form of [`as_toplevel`](Object::as_toplevel).
    fn as_toplevel_mut(&mut self) -> Option<&mut dyn Toplevel> {
        None
    }
}

impl<T> ObjectDynExt for T
where
    T: Object,
{
    fn call_on(
        self: Box<Self>,
        grab: Grab<ObjectId, Box<dyn Object>>,
        client: &mut Client,
        state: &mut State,
        request: RawRequest,
        dispatcher: &mut ClientDispatcher,
    ) -> RequestResult {
        let grabbed = GrabbedObject::<Self>::new(self, grab);
        <Self as Object>::on(grabbed, client, state, request, dispatcher)
    }

    fn as_any(&self) -> &dyn Any {
        self
    }

    fn as_any_mut(&mut self) -> &mut dyn Any {
        self
    }

    fn into_any(self: Box<Self>) -> Box<dyn Any> {
        self
    }
}

impl dyn Object {
    pub fn downcast_ref<T: Object>(&self) -> Option<&T> {
        self.as_any().downcast_ref::<T>()
    }

    pub fn downcast_mut<T: Object>(&mut self) -> Option<&mut T> {
        self.as_any_mut().downcast_mut::<T>()
    }

    pub fn downcast<T: Object>(self: Box<Self>) -> Result<Box<T>, Box<Self>> {
        if self.as_any().is::<T>() {
            Ok(self.into_any().downcast::<T>().unwrap())
        } else {
            Err(self)
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AbortRequest {
    InvalidObject,
    /// The request opcode or arguments could not be decoded. The client has
    /// already been sent `wl_display.error` and disconnected.
    Malformed,
}

pub type RequestResult = Result<(), AbortRequest>;

pub trait PostAction: 'static {
    fn execute(
        self: Box<Self>,
        client: &mut Client,
        state: &mut State,
        dispatcher: &mut ClientDispatcher,
    );
}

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

/// Compositor object type paired with a protocol id (see [`IdToObject`]).
pub trait ObjectWithId: Object {
    type Id: IdToObject<Object = Self>;
}

/// Maps a protocol id newtype to its compositor object type. The id type is always `Self`.
pub trait IdToObject: Copy + Into<WaylandId> + From<WaylandId> + 'static {
    type Object: ObjectWithId<Id = Self>;
}

pub type IdOnFn = for<'a, 'b, 'c, 'd, 'e> fn(
    ClientId,
    WaylandId,
    ObjectId,
    &'a mut Client,
    &'b mut State,
    RawRequest<'c>,
    &'d mut ClientDispatcher<'e>,
) -> RequestResult;

pub type IdDisconnectFn = for<'a, 'b, 'c, 'd> fn(
    ClientId,
    WaylandId,
    ObjectId,
    &'a mut Client,
    &'b mut State,
    &'c mut ClientDispatcher<'d>,
);

/// ID-first Wayland protocol object handler contract.
pub trait WaylandObject: Object + ObjectWithId {
    fn wayland_id(&self) -> WaylandId;

    fn on(
        id: Resolved<Self::Id>,
        client: &mut Client,
        state: &mut State,
        request: RawRequest,
        dispatcher: &mut ClientDispatcher,
    ) -> RequestResult
    where
        Self: Sized;

    /// Silent compositor-side cleanup before tearing down all objects owned by a disconnected
    /// client. Unlike normal protocol destruction, this should not try to talk to the client.
    fn on_client_disconnect(
        _id: Resolved<Self::Id>,
        _client: &mut Client,
        _state: &mut State,
        _dispatcher: &mut ClientDispatcher,
    ) where
        Self: Sized,
    {
    }
}

pub fn dispatch_wayland_on<O: WaylandObject>(
    client_id: ClientId,
    wid: WaylandId,
    object_id: ObjectId,
    client: &mut Client,
    state: &mut State,
    request: RawRequest,
    dispatcher: &mut ClientDispatcher,
) -> RequestResult {
    let id = Resolved::new(client_id, O::Id::from(wid), object_id);
    <O as WaylandObject>::on(id, client, state, request, dispatcher)
}

pub fn dispatch_wayland_disconnect<O: WaylandObject>(
    client_id: ClientId,
    wid: WaylandId,
    object_id: ObjectId,
    client: &mut Client,
    state: &mut State,
    dispatcher: &mut ClientDispatcher,
) {
    let id = Resolved::new(client_id, O::Id::from(wid), object_id);
    <O as WaylandObject>::on_client_disconnect(id, client, state, dispatcher);
}

macro_rules! impl_object_for_wayland {
    ($ty:ty) => {
        impl $crate::object::Object for $ty {
            fn id(&self) -> $crate::protocol_generated::WaylandId {
                <$ty as $crate::object::WaylandObject>::wayland_id(self)
            }

            fn id_on_fn(&self) -> Option<$crate::object::IdOnFn> {
                Some($crate::object::dispatch_wayland_on::<$ty>)
            }

            fn id_disconnect_fn(&self) -> Option<$crate::object::IdDisconnectFn> {
                Some($crate::object::dispatch_wayland_disconnect::<$ty>)
            }
        }
    };
    (toplevel $ty:ty) => {
        impl $crate::object::Object for $ty {
            fn id(&self) -> $crate::protocol_generated::WaylandId {
                <$ty as $crate::object::WaylandObject>::wayland_id(self)
            }

            fn id_on_fn(&self) -> Option<$crate::object::IdOnFn> {
                Some($crate::object::dispatch_wayland_on::<$ty>)
            }

            fn id_disconnect_fn(&self) -> Option<$crate::object::IdDisconnectFn> {
                Some($crate::object::dispatch_wayland_disconnect::<$ty>)
            }

            fn as_toplevel(&self) -> Option<&dyn $crate::window::Toplevel> {
                Some(self)
            }

            fn as_toplevel_mut(&mut self) -> Option<&mut dyn $crate::window::Toplevel> {
                Some(self)
            }
        }
    };
}
pub(crate) use impl_object_for_wayland;
