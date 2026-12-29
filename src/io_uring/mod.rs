pub use tema_runner::io_uring::ring;

pub mod model {
    pub use tema_runner::io_uring::model::{
        empty_msghdr, write_fds, IoUringAction, RECVMSG_BUFFER_LEN,
    };
    pub type IoUringState = tema_runner::io_uring::model::IoUringState<crate::State>;
}
