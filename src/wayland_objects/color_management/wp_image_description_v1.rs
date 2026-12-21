use std::rc::Rc;

use crate::{
    clients::{Client, ClientDispatcher, EventWriter, RawRequest, Resolved},
    color::{fit_icc, ImageDescription},
    io_uring::{model::IoUringAction, ring::RingId},
    object::{RequestResult, WaylandObject},
    protocol_generated::{wp_image_description_v1, WaylandId, WpImageDescriptionV1Id},
    state::State,
    wayland_objects::{
        color_management::wp_image_description_info_v1::WpImageDescriptionInfoV1,
        wl_display::WlDisplay,
    },
};

/// One image description. `description == None` means creation failed.
#[derive(Debug)]
pub struct WpImageDescriptionV1 {
    id: WpImageDescriptionV1Id,
    version: u32,
    description: Option<Rc<ImageDescription>>,
    information_allowed: bool,
    ready: bool,
    failure: Option<(u32, String)>,
    /// The ICC file read this description waits for (`create` of an ICC creator).
    icc_read: Option<IccRead>,
}

/// The two io_uring operations of an ICC file read: the data read and the
/// read of its timeout timerfd. Each operation's completion closure owns its fd.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct IccRead {
    pub(crate) data_op: RingId,
    pub(crate) timer_op: RingId,
}

/// How an ICC file read ended.
#[derive(Debug)]
pub(crate) enum IccReadOutcome {
    Data(Box<[u8]>),
    Error(std::io::Error),
    TimedOut,
}

impl WpImageDescriptionV1 {
    pub(crate) fn ready(
        id: WpImageDescriptionV1Id,
        version: u32,
        description: Rc<ImageDescription>,
        information_allowed: bool,
    ) -> Self {
        Self {
            id,
            version,
            description: Some(description),
            information_allowed,
            ready: false,
            failure: None,
            icc_read: None,
        }
    }

    /// An ICC description whose file read is about to start ([`Self::set_icc_read`]).
    /// It is not ready and sends nothing until [`Self::finish_icc_read`].
    pub(crate) fn pending_icc(id: WpImageDescriptionV1Id, version: u32) -> Self {
        Self {
            id,
            version,
            description: None,
            information_allowed: false,
            ready: false,
            failure: None,
            icc_read: None,
        }
    }

    pub(crate) fn set_icc_read(&mut self, read: IccRead) {
        self.icc_read = Some(read);
    }

    /// Cancels a pending ICC read. Its completions are then ignored, and the
    /// closures that own the fds are dropped with them.
    fn cancel_icc_read(&mut self, dispatcher: &mut ClientDispatcher) {
        if let Some(read) = self.icc_read.take() {
            dispatcher.dispatch(IoUringAction::Cancel { target: read.data_op });
            dispatcher.dispatch(IoUringAction::Cancel { target: read.timer_op });
        }
    }

    pub(crate) fn failed(
        id: WpImageDescriptionV1Id,
        version: u32,
        cause: u32,
        message: &str,
    ) -> Self {
        Self {
            id,
            version,
            description: None,
            information_allowed: false,
            ready: false,
            failure: Some((cause, message.to_string())),
            icc_read: None,
        }
    }

    pub(crate) fn description(&self) -> Option<&Rc<ImageDescription>> {
        self.description.as_ref()
    }

    /// A description a surface may copy. Failed and not-yet-ready objects are `None`.
    pub(crate) fn ready_description(&self) -> Option<Rc<ImageDescription>> {
        self.ready.then(|| self.description.clone()).flatten()
    }

    pub(crate) fn information_allowed(&self) -> bool {
        self.information_allowed
    }

    /// Send `ready`, `ready2`, or `failed`. A v1 id that does not fit in 32 bits fails.
    pub(crate) fn publish(&mut self, dispatcher: &mut ClientDispatcher) {
        let Some(description) = self.description.clone() else {
            let (cause, message) = self.failure.clone().unwrap_or((
                wp_image_description_v1::Cause::Unsupported as u32,
                "failed".to_string(),
            ));
            self.send_event(
                wp_image_description_v1::Event::Failed { cause, msg: message },
                dispatcher,
            );
            return;
        };
        match ready_wire(self.version, description.id()) {
            ReadyWire::LowVersion => {
                self.description = None;
                self.ready = false;
                self.send_event(
                    wp_image_description_v1::Event::Failed {
                        cause: wp_image_description_v1::Cause::LowVersion as u32,
                        msg: "image description id does not fit in 32 bits".to_string(),
                    },
                    dispatcher,
                );
            }
            ReadyWire::Ready(identity) => {
                self.ready = true;
                self.send_event(wp_image_description_v1::Event::Ready { identity }, dispatcher);
            }
            ReadyWire::Ready2 { hi, lo } => {
                self.ready = true;
                self.send_event(
                    wp_image_description_v1::Event::Ready2 { identity_hi: hi, identity_lo: lo },
                    dispatcher,
                );
            }
        }
    }
}

impl Resolved<WpImageDescriptionV1Id> {
    /// Ends the ICC read `op`: fits the data and sends `ready2`/`ready` or
    /// `failed`. A completion for another or an already finished read is ignored.
    pub(crate) fn finish_icc_read(
        self,
        state: &mut State,
        dispatcher: &mut ClientDispatcher,
        op: RingId,
        outcome: IccReadOutcome,
    ) {
        let Some(read) = ({
            let Some(obj) = self.try_ref_mut(state) else {
                return;
            };
            let Some(read) = obj.icc_read.filter(|read| read.data_op == op) else {
                return;
            };
            obj.icc_read = None;
            Some(read)
        }) else {
            return;
        };
        use wp_image_description_v1::Cause;
        let result = match outcome {
            IccReadOutcome::Data(bytes) => {
                dispatcher.dispatch(IoUringAction::Cancel { target: read.timer_op });
                fit_icc(&bytes)
                    .map(|params| state.color_manager.intern(params))
                    .map_err(|message| (Cause::Unsupported, message))
            }
            IccReadOutcome::Error(error) => {
                dispatcher.dispatch(IoUringAction::Cancel { target: read.timer_op });
                if error.kind() == std::io::ErrorKind::UnexpectedEof {
                    Err((Cause::Unsupported, "the ICC file ended before offset + length".into()))
                } else {
                    Err((Cause::OperatingSystem, format!("reading the ICC file failed: {error}")))
                }
            }
            IccReadOutcome::TimedOut => {
                dispatcher.dispatch(IoUringAction::Cancel { target: read.data_op });
                Err((Cause::OperatingSystem, "reading the ICC file timed out".to_string()))
            }
        };
        if let Some(obj) = self.try_ref_mut(state) {
            match result {
                Ok(description) => obj.description = Some(description),
                Err((cause, message)) => {
                    log::debug!("ICC image description failed: {message}");
                    obj.failure = Some((cause as u32, message));
                }
            }
            obj.publish(dispatcher);
        }
    }
}

enum ReadyWire {
    Ready(u32),
    Ready2 { hi: u32, lo: u32 },
    LowVersion,
}

/// v1 sends `ready`. An id that does not fit in 32 bits fails with `low_version`.
/// v2 and later send `ready2`.
fn ready_wire(version: u32, identity: u64) -> ReadyWire {
    if version < wp_image_description_v1::READY2_SINCE {
        if identity > u64::from(u32::MAX) {
            ReadyWire::LowVersion
        } else {
            ReadyWire::Ready(identity as u32)
        }
    } else {
        ReadyWire::Ready2 { hi: (identity >> 32) as u32, lo: identity as u32 }
    }
}

impl WaylandObject for WpImageDescriptionV1 {
    fn wayland_id(&self) -> WaylandId {
        self.id.into()
    }

    fn on_client_disconnect(
        this: Resolved<Self::Id>,
        _client: &mut Client,
        state: &mut State,
        dispatcher: &mut ClientDispatcher,
    ) {
        if let Some(obj) = this.try_ref_mut(state) {
            obj.cancel_icc_read(dispatcher);
        }
    }

    fn on(
        this: Resolved<Self::Id>,
        client: &mut Client,
        state: &mut State,
        req: RawRequest,
        dispatcher: &mut ClientDispatcher,
    ) -> RequestResult {
        use wp_image_description_v1::Request::*;
        match client.parse::<Self>(req, dispatcher)? {
            Destroy => {
                this.ref_mut(state).cancel_icc_read(dispatcher);
                client.delete_id(
                    &WlDisplay::default(),
                    state,
                    dispatcher,
                    this.wayland_id().into(),
                );
            }
            GetInformation { information } => {
                let (ready, information_allowed, description, version) = {
                    let obj = this.rref(state);
                    (obj.ready, obj.information_allowed, obj.description.clone(), obj.version)
                };
                if !ready || description.is_none() {
                    client.send_protocol_error(
                        dispatcher,
                        this.wayland_id().into(),
                        wp_image_description_v1::Error::NotReady as u32,
                        "wp_image_description_v1 is not ready",
                    );
                    return Ok(());
                }
                if !information_allowed {
                    client.send_protocol_error(
                        dispatcher,
                        this.wayland_id().into(),
                        wp_image_description_v1::Error::NoInformation as u32,
                        "get_information is not allowed for this image description",
                    );
                    return Ok(());
                }
                let description = description.expect("ready descriptions exist");
                let info = WpImageDescriptionInfoV1::new(information, version);
                info.send_description(&description, dispatcher);
                client.insert_object(state, info);
                client.delete_id(&WlDisplay::default(), state, dispatcher, information.into());
            }
        }
        Ok(())
    }
}

crate::object::impl_object_for_wayland!(WpImageDescriptionV1);

#[cfg(test)]
mod tests {
    use super::{ready_wire, ReadyWire};

    #[test]
    fn ready_event_shape_follows_the_bind_version() {
        assert!(matches!(ready_wire(1, 7), ReadyWire::Ready(7)));
        assert!(matches!(ready_wire(1, u64::from(u32::MAX)), ReadyWire::Ready(u32::MAX)));
        assert!(matches!(ready_wire(1, u64::from(u32::MAX) + 1), ReadyWire::LowVersion));
        assert!(matches!(ready_wire(2, (1u64 << 32) | 9), ReadyWire::Ready2 { hi: 1, lo: 9 }));
        assert!(matches!(ready_wire(3, 4), ReadyWire::Ready2 { hi: 0, lo: 4 }));
    }
}
