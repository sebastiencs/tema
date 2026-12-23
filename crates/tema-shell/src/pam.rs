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
            libc::free(ptr.cast());
        }
    }
    libc::free(resp_arr.cast());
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
}
