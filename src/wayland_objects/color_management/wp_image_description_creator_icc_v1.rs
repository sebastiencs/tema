use std::{
    os::fd::{AsFd, AsRawFd, OwnedFd},
    rc::Rc,
    time::Duration,
};

use nix::{
    fcntl::{fcntl, FcntlArg, OFlag},
    sys::{
        stat::fstat,
        timerfd::{ClockId, Expiration, TimerFd, TimerFlags, TimerSetTimeFlags},
    },
    unistd::{lseek, Whence},
};

use crate::{
    clients::{Client, ClientAction, ClientDispatcher, ClientId, RawRequest, Resolved},
    color::{MAX_FITTED_ICC_SIZE, MAX_ICC_SIZE},
    io_uring::{
        model::IoUringAction,
        ring::{ReadWriteCompleted, RingId},
    },
    object::{RequestResult, WaylandObject},
    protocol_generated::{
        wp_image_description_creator_icc_v1, wp_image_description_v1, WaylandId,
        WpImageDescriptionCreatorIccV1Id, WpImageDescriptionV1Id,
    },
    runner::Redispatcher,
    state::State,
    wayland_objects::{
        color_management::{
            publish_failed_description,
            wp_image_description_v1::{IccRead, WpImageDescriptionV1},
        },
        wl_display::WlDisplay,
    },
};

/// How long the image description waits for the ICC file read before it fails.
const ICC_READ_TIMEOUT: Duration = Duration::from_secs(2);

/// Collects one ICC file. `create` starts reading it and destroys this object.
#[derive(Debug)]
pub struct WpImageDescriptionCreatorIccV1 {
    id: WpImageDescriptionCreatorIccV1Id,
    version: u32,
    file: Option<IccFile>,
}

/// The validated `set_icc_file` arguments. The fd is read only at `create`.
#[derive(Debug)]
struct IccFile {
    fd: Rc<OwnedFd>,
    offset: u32,
    length: u32,
}

/// Why `set_icc_file` refuses its arguments. Each is one protocol error.
#[derive(Debug, PartialEq, Eq)]
enum FileError {
    BadFd(&'static str),
    BadSize,
    OutOfFile,
}

impl WpImageDescriptionCreatorIccV1 {
    pub(crate) fn new(id: WpImageDescriptionCreatorIccV1Id, version: u32) -> Self {
        Self { id, version, file: None }
    }

    fn violation(
        this: Resolved<WpImageDescriptionCreatorIccV1Id>,
        client: &mut Client,
        dispatcher: &mut ClientDispatcher,
        code: wp_image_description_creator_icc_v1::Error,
        message: &str,
    ) {
        client.protocol_violation_disconnect(
            dispatcher,
            this.wayland_id().into(),
            code as u32,
            message,
        );
    }
}

/// `set_icc_file` checks, in this order: size, readable, seekable, regular
/// file, `offset + length` inside the file.
fn check_icc_file(fd: &OwnedFd, offset: u32, length: u32) -> Result<(), FileError> {
    if length == 0 || length > MAX_ICC_SIZE {
        return Err(FileError::BadSize);
    }
    let flags = fcntl(fd.as_fd(), FcntlArg::F_GETFL)
        .map_err(|_| FileError::BadFd("the ICC fd flags cannot be read"))?;
    if OFlag::from_bits_truncate(flags) & OFlag::O_ACCMODE == OFlag::O_WRONLY {
        return Err(FileError::BadFd("the ICC fd is not readable"));
    }
    if lseek(fd.as_fd(), 0, Whence::SeekCur).is_err() {
        return Err(FileError::BadFd("the ICC fd is not seekable"));
    }
    let stat = fstat(fd.as_fd()).map_err(|_| FileError::BadFd("the ICC fd cannot be stat'ed"))?;
    if stat.st_mode & libc::S_IFMT != libc::S_IFREG {
        return Err(FileError::BadFd("the ICC fd is not a regular file"));
    }
    if u64::from(offset) + u64::from(length) > stat.st_size.max(0) as u64 {
        return Err(FileError::OutOfFile);
    }
    Ok(())
}

/// A one-shot timerfd that expires after [`ICC_READ_TIMEOUT`].
fn icc_read_timer() -> nix::Result<TimerFd> {
    let timer =
        TimerFd::new(ClockId::CLOCK_MONOTONIC, TimerFlags::TFD_CLOEXEC | TimerFlags::TFD_NONBLOCK)?;
    timer.set(Expiration::OneShot(ICC_READ_TIMEOUT.into()), TimerSetTimeFlags::empty())?;
    Ok(timer)
}

/// Starts the io_uring read of `file` and of its timeout timer. Each completion
/// closure owns its fd, so neither fd is closed (and its number reused) while
/// the kernel may still use it.
fn start_icc_read(
    dispatcher: &mut ClientDispatcher,
    client_id: ClientId,
    image: Resolved<WpImageDescriptionV1Id>,
    file: IccFile,
    timer: TimerFd,
) -> IccRead {
    let read = IccRead { data_op: RingId::fresh(), timer_op: RingId::fresh() };
    let data_op = read.data_op;
    let fd = file.fd;
    let raw_fd = fd.as_raw_fd();
    dispatcher.dispatch(IoUringAction::Read {
        id: Some(read.data_op),
        fd: raw_fd,
        offset: file.offset as usize,
        length: file.length as usize,
        dispatch_to: Redispatcher::to_instance(
            client_id,
            move |result: std::io::Result<ReadWriteCompleted>| {
                let _keep_open: &Rc<OwnedFd> = &fd;
                ClientAction::IccFileRead {
                    image,
                    op: data_op,
                    result: result.map(|completed| completed.buffer),
                }
            },
        ),
    });
    let timer = Rc::new(timer);
    let raw_timer = timer.as_fd().as_raw_fd();
    dispatcher.dispatch(IoUringAction::Read {
        id: Some(read.timer_op),
        fd: raw_timer,
        offset: 0,
        length: std::mem::size_of::<u64>(),
        dispatch_to: Redispatcher::to_instance(
            client_id,
            move |result: std::io::Result<ReadWriteCompleted>| {
                let _keep_open: &Rc<TimerFd> = &timer;
                // Any completion of the timer means "give up". A failed timer read is
                // only logged: the data read is cancelled and the description fails.
                if let Err(error) = result {
                    log::warn!("the ICC read timer failed: {error}");
                }
                ClientAction::IccFileTimeout { image, op: data_op }
            },
        ),
    });
    read
}

impl WaylandObject for WpImageDescriptionCreatorIccV1 {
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
        use wp_image_description_creator_icc_v1::{Error, Request::*};
        match client.parse::<Self>(req, dispatcher)? {
            SetIccFile { icc_profile, offset, length } => {
                if this.rref(state).file.is_some() {
                    Self::violation(
                        this,
                        client,
                        dispatcher,
                        Error::AlreadySet,
                        "the ICC file is already set",
                    );
                    return Ok(());
                }
                match check_icc_file(&icc_profile, offset, length) {
                    Ok(()) => {
                        this.ref_mut(state).file = Some(IccFile { fd: icc_profile, offset, length })
                    }
                    Err(FileError::BadFd(message)) => {
                        Self::violation(this, client, dispatcher, Error::BadFd, message);
                    }
                    Err(FileError::BadSize) => Self::violation(
                        this,
                        client,
                        dispatcher,
                        Error::BadSize,
                        "the ICC length is 0 or larger than 32 MiB",
                    ),
                    Err(FileError::OutOfFile) => Self::violation(
                        this,
                        client,
                        dispatcher,
                        Error::OutOfFile,
                        "offset + length exceeds the ICC file size",
                    ),
                }
            }
            Create { image_description } => {
                let (file, version) = {
                    let obj = this.ref_mut(state);
                    (obj.file.take(), obj.version)
                };
                let Some(file) = file else {
                    Self::violation(
                        this,
                        client,
                        dispatcher,
                        Error::IncompleteSet,
                        "the ICC file is not set",
                    );
                    return Ok(());
                };
                if file.length > MAX_FITTED_ICC_SIZE {
                    publish_failed_description(
                        client,
                        state,
                        dispatcher,
                        image_description,
                        version,
                        wp_image_description_v1::Cause::Unsupported as u32,
                        "ICC profile is larger than 4 MiB",
                    );
                } else {
                    match icc_read_timer() {
                        Err(errno) => publish_failed_description(
                            client,
                            state,
                            dispatcher,
                            image_description,
                            version,
                            wp_image_description_v1::Cause::OperatingSystem as u32,
                            &format!("cannot create the ICC read timer: {errno}"),
                        ),
                        Ok(timer) => {
                            let client_id = client.client_id();
                            let (image, object) = client.insert_object(
                                state,
                                WpImageDescriptionV1::pending_icc(image_description, version),
                            );
                            let read = start_icc_read(dispatcher, client_id, image, file, timer);
                            object.set_icc_read(read);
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
        }
        Ok(())
    }
}

crate::object::impl_object_for_wayland!(WpImageDescriptionCreatorIccV1);

#[cfg(test)]
mod tests {
    use std::{
        fs::OpenOptions,
        os::fd::{AsRawFd, OwnedFd},
    };

    use {
        super::{check_icc_file, FileError},
        crate::test_support::memfd_with_bytes as memfd_with,
    };

    #[test]
    fn a_memfd_inside_its_size_is_accepted() {
        let fd = memfd_with(&[7u8; 100]);
        assert_eq!(check_icc_file(&fd, 0, 100), Ok(()));
        assert_eq!(check_icc_file(&fd, 40, 60), Ok(()));
    }

    #[test]
    fn length_zero_or_above_32_mib_is_bad_size() {
        let fd = memfd_with(&[7u8; 100]);
        assert_eq!(check_icc_file(&fd, 0, 0), Err(FileError::BadSize));
        assert_eq!(check_icc_file(&fd, 0, 32 * 1024 * 1024 + 1), Err(FileError::BadSize));
    }

    #[test]
    fn past_the_end_is_out_of_file_without_overflow() {
        let fd = memfd_with(&[7u8; 100]);
        assert_eq!(check_icc_file(&fd, 41, 60), Err(FileError::OutOfFile));
        assert_eq!(check_icc_file(&fd, u32::MAX, 100), Err(FileError::OutOfFile));
    }

    #[test]
    fn pipes_and_write_only_fds_are_bad_fd() {
        let (reader, _writer) = std::io::pipe().unwrap();
        assert!(matches!(check_icc_file(&OwnedFd::from(reader), 0, 1), Err(FileError::BadFd(_))));
        let fd = memfd_with(&[7u8; 100]);
        let path = format!("/proc/self/fd/{}", fd.as_raw_fd());
        let write_only = OwnedFd::from(OpenOptions::new().write(true).open(path).unwrap());
        assert!(matches!(check_icc_file(&write_only, 0, 1), Err(FileError::BadFd(_))));
    }
}
