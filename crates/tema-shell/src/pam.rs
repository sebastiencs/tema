use std::{
    ffi::{CStr, CString},
    os::{
        fd::{AsRawFd, OwnedFd},
        raw::{c_char, c_int, c_void},
    },
    ptr,
    sync::{
        atomic::{compiler_fence, Ordering},
        mpsc,
    },
};

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum AuthResult {
    Authenticated,
    Failed(String),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PamPromptKind {
    Secret,  // PAM_PROMPT_ECHO_OFF
    Visible, // PAM_PROMPT_ECHO_ON
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum PamEvent {
    Prompt { kind: PamPromptKind, message: String },
    Info(String),
    Error(String),
    Finished(AuthResult),
}

pub enum PamReply {
    Response(String), // zeroized after PAM consumes it
    Cancel,
}

impl Drop for PamReply {
    fn drop(&mut self) {
        if let PamReply::Response(ref mut s) = self {
            unsafe {
                zeroize_bytes(s.as_bytes_mut());
            }
            s.clear();
        }
    }
}

pub struct PamSession {
    event_rx: mpsc::Receiver<PamEvent>,
    reply_tx: mpsc::Sender<PamReply>,
}

const PAM_SUCCESS: c_int = 0;
const PAM_BUF_ERR: c_int = 5;
const PAM_CONV_ERR: c_int = 19;

const PAM_PROMPT_ECHO_OFF: c_int = 1;
const PAM_PROMPT_ECHO_ON: c_int = 2;
const PAM_ERROR_MSG: c_int = 3;
const PAM_TEXT_INFO: c_int = 4;

#[repr(C)]
struct PamHandle {
    _private: [u8; 0],
}

#[repr(C)]
struct PamMessage {
    msg_style: c_int,
    msg: *const c_char,
}

#[repr(C)]
struct PamResponse {
    resp: *mut c_char,
    resp_retcode: c_int,
}

#[repr(C)]
struct PamConv {
    conv: Option<
        unsafe extern "C" fn(
            num_msg: c_int,
            msg: *mut *const PamMessage,
            resp: *mut *mut PamResponse,
            appdata_ptr: *mut c_void,
        ) -> c_int,
    >,
    appdata_ptr: *mut c_void,
}

#[link(name = "pam")]
extern "C" {
    fn pam_start(
        service_name: *const c_char,
        user: *const c_char,
        pam_conversation: *const PamConv,
        pamh: *mut *mut PamHandle,
    ) -> c_int;
    fn pam_authenticate(pamh: *mut PamHandle, flags: c_int) -> c_int;
    fn pam_acct_mgmt(pamh: *mut PamHandle, flags: c_int) -> c_int;
    fn pam_end(pamh: *mut PamHandle, pam_status: c_int) -> c_int;
    fn pam_strerror(pamh: *mut PamHandle, errnum: c_int) -> *const c_char;
}

unsafe fn free_responses(resp_arr: *mut PamResponse, allocated: usize) {
    for j in 0..allocated {
        let ptr = (*resp_arr.add(j)).resp;
        if !ptr.is_null() {
            let len = libc::strlen(ptr);
            if len > 0 {
                let slice = std::slice::from_raw_parts_mut(ptr.cast::<u8>(), len);
                zeroize_bytes(slice);
            }
            libc::free(ptr.cast());
        }
    }
    libc::free(resp_arr.cast());
}

fn wake_fd(fd: Option<&OwnedFd>) {
    let Some(fd) = fd else {
        return;
    };
    let byte = [1u8; 1];
    loop {
        let rc = unsafe { libc::write(fd.as_raw_fd(), byte.as_ptr().cast::<c_void>(), 1) };
        if rc >= 0 {
            break;
        }
        if std::io::Error::last_os_error().raw_os_error() != Some(libc::EINTR) {
            break;
        }
    }
}

unsafe fn alloc_c_string(bytes: &[u8]) -> *mut c_char {
    let len = bytes.len();
    let Some(alloc_len) = len.checked_add(1) else {
        return ptr::null_mut();
    };
    let buf = libc::malloc(alloc_len).cast::<u8>();
    if buf.is_null() {
        return ptr::null_mut();
    }
    if len > 0 {
        ptr::copy_nonoverlapping(bytes.as_ptr(), buf, len);
    }
    *buf.add(len) = 0;
    buf.cast::<c_char>()
}

unsafe extern "C" fn pam_conv_callback(
    num_msg: c_int,
    msg: *mut *const PamMessage,
    resp: *mut *mut PamResponse,
    appdata_ptr: *mut c_void,
) -> c_int {
    if num_msg <= 0 || msg.is_null() || resp.is_null() || appdata_ptr.is_null() {
        return PAM_CONV_ERR;
    }

    *resp = ptr::null_mut();
    let count = num_msg as usize;
    let resp_arr = libc::calloc(count, std::mem::size_of::<PamResponse>()).cast::<PamResponse>();
    if resp_arr.is_null() {
        return PAM_BUF_ERR;
    }

    let pw_buf = &*(appdata_ptr.cast::<Vec<u8>>());
    for i in 0..count {
        let msg_ptr = *msg.add(i);
        if msg_ptr.is_null() {
            free_responses(resp_arr, i);
            return PAM_CONV_ERR;
        }
        match (*msg_ptr).msg_style {
            PAM_PROMPT_ECHO_OFF | PAM_PROMPT_ECHO_ON => {
                let dup = libc::strdup(pw_buf.as_ptr().cast::<c_char>());
                if dup.is_null() {
                    free_responses(resp_arr, i);
                    return PAM_BUF_ERR;
                }
                (*resp_arr.add(i)).resp = dup;
                (*resp_arr.add(i)).resp_retcode = 0;
            }
            PAM_ERROR_MSG | PAM_TEXT_INFO => {
                (*resp_arr.add(i)).resp = ptr::null_mut();
                (*resp_arr.add(i)).resp_retcode = 0;
            }
            _ => {
                free_responses(resp_arr, i);
                return PAM_CONV_ERR;
            }
        }
    }

    *resp = resp_arr;
    PAM_SUCCESS
}

fn zeroize_bytes(bytes: &mut [u8]) {
    for b in bytes {
        unsafe {
            ptr::write_volatile(b, 0);
        }
    }
    compiler_fence(Ordering::SeqCst);
}

struct ZeroizeVec(Vec<u8>);

impl Drop for ZeroizeVec {
    fn drop(&mut self) {
        zeroize_bytes(&mut self.0);
    }
}

unsafe fn pam_error_string(pamh: *mut PamHandle, rc: c_int) -> String {
    let err_ptr = pam_strerror(pamh, rc);
    if err_ptr.is_null() {
        format!("PAM error ({rc})")
    } else {
        CStr::from_ptr(err_ptr).to_string_lossy().into_owned()
    }
}

pub fn current_username() -> String {
    let uid = unsafe { libc::geteuid() };
    let initial = unsafe { libc::sysconf(libc::_SC_GETPW_R_SIZE_MAX) };
    let mut buf_len = if initial > 0 { (initial as usize).clamp(1024, 16384) } else { 4096 };

    loop {
        let mut buf = vec![0u8; buf_len];
        let mut pwd = std::mem::MaybeUninit::<libc::passwd>::uninit();
        let mut result: *mut libc::passwd = ptr::null_mut();
        let rc = unsafe {
            libc::getpwuid_r(
                uid,
                pwd.as_mut_ptr(),
                buf.as_mut_ptr().cast::<c_char>(),
                buf.len(),
                &mut result,
            )
        };
        if rc == 0 {
            if !result.is_null() {
                let pwd = unsafe { pwd.assume_init() };
                if !pwd.pw_name.is_null() {
                    let name = unsafe { CStr::from_ptr(pwd.pw_name) }
                        .to_string_lossy()
                        .into_owned();
                    if !name.is_empty() {
                        return name;
                    }
                }
            }
            break;
        }
        if rc == libc::ERANGE && buf_len < 65536 {
            buf_len *= 2;
            continue;
        }
        break;
    }

    std::env::var("USER")
        .ok()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "user".to_string())
}

pub fn authenticate(service: &str, username: &str, password: &str) -> AuthResult {
    let Ok(c_service) = CString::new(service) else {
        return AuthResult::Failed("invalid PAM service name".into());
    };
    let Ok(c_user) = CString::new(username) else {
        return AuthResult::Failed("invalid username".into());
    };
    if password.as_bytes().contains(&0) {
        return AuthResult::Failed("invalid password".into());
    }

    let mut pw_vec = Vec::with_capacity(password.len() + 1);
    pw_vec.extend_from_slice(password.as_bytes());
    pw_vec.push(0);
    let mut pw_guard = ZeroizeVec(pw_vec);

    let conv = PamConv {
        conv: Some(pam_conv_callback),
        appdata_ptr: (&mut pw_guard.0 as *mut Vec<u8>).cast::<c_void>(),
    };

    let mut pamh: *mut PamHandle = ptr::null_mut();
    let rc = unsafe { pam_start(c_service.as_ptr(), c_user.as_ptr(), &conv, &mut pamh) };
    if rc != PAM_SUCCESS {
        let msg = unsafe { pam_error_string(pamh, rc) };
        if !pamh.is_null() {
            unsafe {
                pam_end(pamh, rc);
            }
        }
        return AuthResult::Failed(msg);
    }

    let rc = unsafe { pam_authenticate(pamh, 0) };
    if rc != PAM_SUCCESS {
        let msg = unsafe { pam_error_string(pamh, rc) };
        unsafe {
            pam_end(pamh, rc);
        }
        return AuthResult::Failed(msg);
    }

    let rc = unsafe { pam_acct_mgmt(pamh, 0) };
    if rc != PAM_SUCCESS {
        let msg = unsafe { pam_error_string(pamh, rc) };
        unsafe {
            pam_end(pamh, rc);
        }
        return AuthResult::Failed(msg);
    }

    unsafe {
        pam_end(pamh, PAM_SUCCESS);
    }
    AuthResult::Authenticated
}

pub fn spawn_auth_worker(
    service: String,
    username: String,
    mut password: String,
    wakeup_fd: Option<OwnedFd>,
) -> mpsc::Receiver<AuthResult> {
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let result = authenticate(&service, &username, &password);
        unsafe {
            zeroize_bytes(password.as_bytes_mut());
        }
        password.clear();
        drop(password);

        let _ = tx.send(result);
        if let Some(fd) = wakeup_fd {
            let byte = [1u8; 1];
            unsafe {
                let _ = libc::write(fd.as_raw_fd(), byte.as_ptr().cast::<c_void>(), 1);
            }
        }
    });
    rx
}

struct InteractiveConvState<'a> {
    event_tx: &'a mpsc::Sender<PamEvent>,
    reply_rx: &'a mpsc::Receiver<PamReply>,
    wakeup_fd: Option<&'a OwnedFd>,
    initial_password: Option<ZeroizeVec>,
}

unsafe fn request_prompt_reply(
    state: &InteractiveConvState<'_>,
    kind: PamPromptKind,
    message: String,
) -> Result<*mut c_char, c_int> {
    if state
        .event_tx
        .send(PamEvent::Prompt { kind, message })
        .is_err()
    {
        return Err(PAM_CONV_ERR);
    }
    wake_fd(state.wakeup_fd);
    match state.reply_rx.recv() {
        Ok(PamReply::Response(ref s)) => {
            if s.as_bytes().contains(&0) {
                return Err(PAM_CONV_ERR);
            }
            let c_resp = alloc_c_string(s.as_bytes());
            if c_resp.is_null() {
                return Err(PAM_BUF_ERR);
            }
            Ok(c_resp)
        }
        Ok(PamReply::Cancel) | Err(_) => Err(PAM_CONV_ERR),
    }
}

unsafe extern "C" fn interactive_pam_conv_callback(
    num_msg: c_int,
    msg: *mut *const PamMessage,
    resp: *mut *mut PamResponse,
    appdata_ptr: *mut c_void,
) -> c_int {
    if num_msg <= 0 || msg.is_null() || resp.is_null() || appdata_ptr.is_null() {
        return PAM_CONV_ERR;
    }

    *resp = ptr::null_mut();
    let count = num_msg as usize;
    let resp_arr = libc::calloc(count, std::mem::size_of::<PamResponse>()).cast::<PamResponse>();
    if resp_arr.is_null() {
        return PAM_BUF_ERR;
    }

    let state = &mut *(appdata_ptr.cast::<InteractiveConvState<'_>>());
    for i in 0..count {
        let msg_ptr = *msg.add(i);
        if msg_ptr.is_null() {
            free_responses(resp_arr, i);
            return PAM_CONV_ERR;
        }
        let message = if (*msg_ptr).msg.is_null() {
            String::new()
        } else {
            CStr::from_ptr((*msg_ptr).msg)
                .to_string_lossy()
                .into_owned()
        };
        match (*msg_ptr).msg_style {
            PAM_TEXT_INFO => {
                let _ = state.event_tx.send(PamEvent::Info(message));
                wake_fd(state.wakeup_fd);
                (*resp_arr.add(i)).resp = ptr::null_mut();
                (*resp_arr.add(i)).resp_retcode = 0;
            }
            PAM_ERROR_MSG => {
                let _ = state.event_tx.send(PamEvent::Error(message));
                wake_fd(state.wakeup_fd);
                (*resp_arr.add(i)).resp = ptr::null_mut();
                (*resp_arr.add(i)).resp_retcode = 0;
            }
            PAM_PROMPT_ECHO_OFF => {
                let reply_res = if let Some(pw) = state.initial_password.take() {
                    let c_resp = alloc_c_string(&pw.0);
                    if c_resp.is_null() {
                        Err(PAM_BUF_ERR)
                    } else {
                        Ok(c_resp)
                    }
                } else {
                    request_prompt_reply(state, PamPromptKind::Secret, message)
                };
                match reply_res {
                    Ok(c_resp) => {
                        (*resp_arr.add(i)).resp = c_resp;
                        (*resp_arr.add(i)).resp_retcode = 0;
                    }
                    Err(rc) => {
                        free_responses(resp_arr, i);
                        return rc;
                    }
                }
            }
            PAM_PROMPT_ECHO_ON => {
                match request_prompt_reply(state, PamPromptKind::Visible, message) {
                    Ok(c_resp) => {
                        (*resp_arr.add(i)).resp = c_resp;
                        (*resp_arr.add(i)).resp_retcode = 0;
                    }
                    Err(rc) => {
                        free_responses(resp_arr, i);
                        return rc;
                    }
                }
            }
            _ => {
                free_responses(resp_arr, i);
                return PAM_CONV_ERR;
            }
        }
    }

    *resp = resp_arr;
    PAM_SUCCESS
}

fn run_interactive_pam(
    c_service: &CStr,
    c_user: &CStr,
    initial_password: Option<ZeroizeVec>,
    event_tx: &mpsc::Sender<PamEvent>,
    reply_rx: &mpsc::Receiver<PamReply>,
    wakeup_fd: Option<&OwnedFd>,
) -> AuthResult {
    let mut state = InteractiveConvState { event_tx, reply_rx, wakeup_fd, initial_password };
    let conv = PamConv {
        conv: Some(interactive_pam_conv_callback),
        appdata_ptr: (&mut state as *mut InteractiveConvState<'_>).cast::<c_void>(),
    };

    let mut pamh: *mut PamHandle = ptr::null_mut();
    let rc = unsafe { pam_start(c_service.as_ptr(), c_user.as_ptr(), &conv, &mut pamh) };
    if rc != PAM_SUCCESS {
        let msg = unsafe { pam_error_string(pamh, rc) };
        if !pamh.is_null() {
            unsafe {
                pam_end(pamh, rc);
            }
        }
        return AuthResult::Failed(msg);
    }

    let rc = unsafe { pam_authenticate(pamh, 0) };
    if rc != PAM_SUCCESS {
        let msg = unsafe { pam_error_string(pamh, rc) };
        unsafe {
            pam_end(pamh, rc);
        }
        return AuthResult::Failed(msg);
    }

    let rc = unsafe { pam_acct_mgmt(pamh, 0) };
    if rc != PAM_SUCCESS {
        let msg = unsafe { pam_error_string(pamh, rc) };
        unsafe {
            pam_end(pamh, rc);
        }
        return AuthResult::Failed(msg);
    }

    unsafe {
        pam_end(pamh, PAM_SUCCESS);
    }
    AuthResult::Authenticated
}

impl PamSession {
    /// Starts an interactive PAM conversation on a background thread.
    /// If `initial_password` is `Some`, it automatically answers the first `Secret` prompt
    /// (preserving instant single-enter unlock on password-only stacks while still handling
    /// subsequent FIDO2/OTP/info messages interactively).
    pub fn start(
        service: String,
        username: String,
        initial_password: Option<String>,
        wakeup_fd: Option<OwnedFd>,
    ) -> Self {
        let (event_tx, event_rx) = mpsc::channel();
        let (reply_tx, reply_rx) = mpsc::channel();

        let initial_pw = initial_password.map(|pw| ZeroizeVec(pw.into_bytes()));

        let Ok(c_service) = CString::new(service) else {
            let _ = event_tx
                .send(PamEvent::Finished(AuthResult::Failed("invalid PAM service name".into())));
            wake_fd(wakeup_fd.as_ref());
            return Self { event_rx, reply_tx };
        };
        let Ok(c_user) = CString::new(username) else {
            let _ =
                event_tx.send(PamEvent::Finished(AuthResult::Failed("invalid username".into())));
            wake_fd(wakeup_fd.as_ref());
            return Self { event_rx, reply_tx };
        };
        if initial_pw.as_ref().is_some_and(|pw| pw.0.contains(&0)) {
            let _ =
                event_tx.send(PamEvent::Finished(AuthResult::Failed("invalid password".into())));
            wake_fd(wakeup_fd.as_ref());
            return Self { event_rx, reply_tx };
        }

        std::thread::spawn(move || {
            let result = run_interactive_pam(
                &c_service,
                &c_user,
                initial_pw,
                &event_tx,
                &reply_rx,
                wakeup_fd.as_ref(),
            );
            let _ = event_tx.send(PamEvent::Finished(result));
            wake_fd(wakeup_fd.as_ref());
        });

        Self { event_rx, reply_tx }
    }

    pub fn try_recv(&self) -> Result<PamEvent, mpsc::TryRecvError> {
        self.event_rx.try_recv()
    }

    pub fn respond(&self, response: String) -> bool {
        self.reply_tx.send(PamReply::Response(response)).is_ok()
    }

    pub fn cancel(&self) {
        let _ = self.reply_tx.send(PamReply::Cancel);
    }

    #[cfg(test)]
    pub(crate) fn from_channels_for_test(
        event_rx: mpsc::Receiver<PamEvent>,
        reply_tx: mpsc::Sender<PamReply>,
    ) -> Self {
        Self { event_rx, reply_tx }
    }
}

impl Drop for PamSession {
    fn drop(&mut self) {
        self.cancel();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pam_current_username_is_non_empty() {
        let user = current_username();
        assert!(!user.is_empty());
    }

    #[test]
    fn pam_rejects_interior_nul_bytes() {
        assert_eq!(
            authenticate("log\0in", "alice", "secret"),
            AuthResult::Failed("invalid PAM service name".into())
        );
        assert_eq!(
            authenticate("login", "al\0ice", "secret"),
            AuthResult::Failed("invalid username".into())
        );
        assert_eq!(
            authenticate("login", "alice", "sec\0ret"),
            AuthResult::Failed("invalid password".into())
        );
    }

    #[test]
    fn pam_session_rejects_interior_nul_in_service_or_username() {
        let session =
            PamSession::start("log\0in".into(), "alice".into(), Some("secret".into()), None);
        assert_eq!(
            session.try_recv(),
            Ok(PamEvent::Finished(AuthResult::Failed("invalid PAM service name".into(),)))
        );

        let session =
            PamSession::start("login".into(), "al\0ice".into(), Some("secret".into()), None);
        assert_eq!(
            session.try_recv(),
            Ok(PamEvent::Finished(AuthResult::Failed("invalid username".into(),)))
        );

        let session =
            PamSession::start("login".into(), "alice".into(), Some("sec\0ret".into()), None);
        assert_eq!(
            session.try_recv(),
            Ok(PamEvent::Finished(AuthResult::Failed("invalid password".into(),)))
        );
    }

    #[test]
    fn pam_session_drop_sends_cancel_without_blocking() {
        let (_event_tx, event_rx) = mpsc::channel();
        let (reply_tx, reply_rx) = mpsc::channel();
        let session = PamSession::from_channels_for_test(event_rx, reply_tx);
        drop(session);
        assert!(matches!(reply_rx.try_recv(), Ok(PamReply::Cancel)));

        let (_event_tx, event_rx) = mpsc::channel();
        let (reply_tx, reply_rx) = mpsc::channel();
        drop(reply_rx);
        let session = PamSession::from_channels_for_test(event_rx, reply_tx);
        drop(session);
    }

    #[test]
    fn interactive_conv_streams_events_consumes_initial_password_and_cancels() {
        let (event_tx, event_rx) = mpsc::channel();
        let (reply_tx, reply_rx) = mpsc::channel();
        let mut state = InteractiveConvState {
            event_tx: &event_tx,
            reply_rx: &reply_rx,
            wakeup_fd: None,
            initial_password: Some(ZeroizeVec(b"first-pw".to_vec())),
        };

        let info_msg = CString::new("Touch YubiKey").unwrap();
        let err_msg = CString::new("Try again").unwrap();
        let secret_msg = CString::new("Password: ").unwrap();
        let visible_msg = CString::new("OTP: ").unwrap();
        let messages = [
            PamMessage { msg_style: PAM_TEXT_INFO, msg: info_msg.as_ptr() },
            PamMessage { msg_style: PAM_ERROR_MSG, msg: err_msg.as_ptr() },
            PamMessage { msg_style: PAM_PROMPT_ECHO_OFF, msg: secret_msg.as_ptr() },
            PamMessage { msg_style: PAM_PROMPT_ECHO_ON, msg: visible_msg.as_ptr() },
            PamMessage { msg_style: PAM_PROMPT_ECHO_OFF, msg: ptr::null() },
        ];
        let mut msg_ptrs: Vec<*const PamMessage> =
            messages.iter().map(|m| m as *const PamMessage).collect();

        reply_tx.send(PamReply::Response("123456".into())).unwrap();
        reply_tx
            .send(PamReply::Response("second-pw".into()))
            .unwrap();

        let mut resp_arr: *mut PamResponse = ptr::null_mut();
        let rc = unsafe {
            interactive_pam_conv_callback(
                msg_ptrs.len() as c_int,
                msg_ptrs.as_mut_ptr(),
                &mut resp_arr,
                (&mut state as *mut InteractiveConvState<'_>).cast::<c_void>(),
            )
        };
        assert_eq!(rc, PAM_SUCCESS);
        assert!(!resp_arr.is_null());

        assert_eq!(event_rx.try_recv(), Ok(PamEvent::Info("Touch YubiKey".into())));
        assert_eq!(event_rx.try_recv(), Ok(PamEvent::Error("Try again".into())));
        assert_eq!(
            event_rx.try_recv(),
            Ok(PamEvent::Prompt { kind: PamPromptKind::Visible, message: "OTP: ".into() })
        );
        assert_eq!(
            event_rx.try_recv(),
            Ok(PamEvent::Prompt { kind: PamPromptKind::Secret, message: String::new() })
        );
        assert!(event_rx.try_recv().is_err());

        unsafe {
            assert!((*resp_arr.add(0)).resp.is_null());
            assert!((*resp_arr.add(1)).resp.is_null());
            assert_eq!(CStr::from_ptr((*resp_arr.add(2)).resp).to_str().unwrap(), "first-pw");
            assert_eq!(CStr::from_ptr((*resp_arr.add(3)).resp).to_str().unwrap(), "123456");
            assert_eq!(CStr::from_ptr((*resp_arr.add(4)).resp).to_str().unwrap(), "second-pw");
            free_responses(resp_arr, msg_ptrs.len());
        }

        // Cancel during a multi-message conversation cleans up prior allocations and returns PAM_CONV_ERR.
        let mut state_cancel = InteractiveConvState {
            event_tx: &event_tx,
            reply_rx: &reply_rx,
            wakeup_fd: None,
            initial_password: Some(ZeroizeVec(b"prior-secret".to_vec())),
        };
        let cancel_msgs = [
            PamMessage { msg_style: PAM_PROMPT_ECHO_OFF, msg: secret_msg.as_ptr() },
            PamMessage { msg_style: PAM_PROMPT_ECHO_ON, msg: visible_msg.as_ptr() },
        ];
        let mut cancel_ptrs: Vec<*const PamMessage> =
            cancel_msgs.iter().map(|m| m as *const PamMessage).collect();
        reply_tx.send(PamReply::Cancel).unwrap();

        let mut resp_cancel: *mut PamResponse = ptr::null_mut();
        let rc = unsafe {
            interactive_pam_conv_callback(
                cancel_ptrs.len() as c_int,
                cancel_ptrs.as_mut_ptr(),
                &mut resp_cancel,
                (&mut state_cancel as *mut InteractiveConvState<'_>).cast::<c_void>(),
            )
        };
        assert_eq!(rc, PAM_CONV_ERR);
        assert!(resp_cancel.is_null());
    }
}
