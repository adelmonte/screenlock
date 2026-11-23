use std::ffi::{CStr, CString, c_char, c_int, c_void};
use std::path::Path;
use std::ptr;

use calloop::channel::Sender;

const PAM_SUCCESS: c_int = 0;
const PAM_BUF_ERR: c_int = 5;
const PAM_CONV_ERR: c_int = 19;
const PAM_PROMPT_ECHO_OFF: c_int = 1;
const PAM_PROMPT_ECHO_ON: c_int = 2;
const PAM_ERROR_MSG: c_int = 3;
const PAM_TEXT_INFO: c_int = 4;
const PAM_REFRESH_CRED: c_int = 0x0010;
const PAM_MAX_NUM_MSG: c_int = 32;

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

type ConvFn = unsafe extern "C" fn(
    num_msg: c_int,
    msg: *mut *const PamMessage,
    resp: *mut *mut PamResponse,
    appdata_ptr: *mut c_void,
) -> c_int;

#[repr(C)]
struct PamConv {
    conv: Option<ConvFn>,
    appdata_ptr: *mut c_void,
}

#[link(name = "pam")]
unsafe extern "C" {
    fn pam_start(
        service_name: *const c_char,
        user: *const c_char,
        pam_conversation: *const PamConv,
        pamh: *mut *mut c_void,
    ) -> c_int;
    fn pam_authenticate(pamh: *mut c_void, flags: c_int) -> c_int;
    fn pam_setcred(pamh: *mut c_void, flags: c_int) -> c_int;
    fn pam_end(pamh: *mut c_void, pam_status: c_int) -> c_int;
    fn pam_strerror(pamh: *mut c_void, errnum: c_int) -> *const c_char;
}

#[derive(Debug)]
pub enum AuthEvent {
    Info(String),
    Error(String),
    Done(bool),
}

/// A secret that is wiped from memory when dropped.
pub struct Secret(Vec<u8>);

impl Secret {
    pub fn new() -> Self {
        Self(Vec::with_capacity(128))
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub fn char_count(&self) -> usize {
        std::str::from_utf8(&self.0).map_or(0, |s| s.chars().count())
    }

    pub fn push_str(&mut self, s: &str) {
        // Grow by hand so a reallocation never leaves an unwiped copy behind.
        if self.0.len() + s.len() > self.0.capacity() {
            let mut bigger =
                Vec::with_capacity((self.0.len() + s.len()).max(self.0.capacity() * 2));
            bigger.extend_from_slice(&self.0);
            wipe(&mut self.0);
            self.0 = bigger;
        }
        self.0.extend_from_slice(s.as_bytes());
    }

    pub fn pop(&mut self) {
        let Ok(s) = std::str::from_utf8(&self.0) else {
            self.clear();
            return;
        };
        if let Some((idx, _)) = s.char_indices().next_back() {
            for b in &mut self.0[idx..] {
                unsafe { ptr::write_volatile(b, 0) };
            }
            self.0.truncate(idx);
        }
    }

    pub fn clear(&mut self) {
        wipe(&mut self.0);
        self.0.clear();
    }

    pub fn take(&mut self) -> Secret {
        std::mem::replace(self, Secret::new())
    }
}

impl Drop for Secret {
    fn drop(&mut self) {
        wipe(&mut self.0);
    }
}

fn wipe(buf: &mut [u8]) {
    for b in buf.iter_mut() {
        unsafe { ptr::write_volatile(b, 0) };
    }
    std::sync::atomic::compiler_fence(std::sync::atomic::Ordering::SeqCst);
}

pub fn current_user() -> Option<String> {
    unsafe {
        let uid = libc::getuid();
        let mut pwd: libc::passwd = std::mem::zeroed();
        let mut buf = vec![0 as c_char; 4096];
        let mut result: *mut libc::passwd = ptr::null_mut();
        let rc = libc::getpwuid_r(uid, &mut pwd, buf.as_mut_ptr(), buf.len(), &mut result);
        if rc != 0 || result.is_null() {
            return None;
        }
        Some(CStr::from_ptr(pwd.pw_name).to_string_lossy().into_owned())
    }
}

/// Picks the PAM service. A service without a file falls through to PAM's
/// deny-all `other` stack, which would make unlocking impossible.
pub fn resolve_service(configured: Option<&str>) -> String {
    let exists = |name: &str| {
        ["/etc/pam.d", "/usr/lib/pam.d", "/usr/share/pam.d"]
            .iter()
            .any(|dir| Path::new(dir).join(name).is_file())
    };
    if let Some(name) = configured {
        if exists(name) {
            return name.to_string();
        }
        warn!("PAM service `{name}` not found, falling back");
    }
    if exists("screenlock") {
        return "screenlock".into();
    }
    warn!("/etc/pam.d/screenlock is not installed, using the `login` service");
    "login".into()
}

struct ConvData {
    password: *const c_char,
    events: Sender<AuthEvent>,
}

unsafe extern "C" fn conversation(
    num_msg: c_int,
    msg: *mut *const PamMessage,
    resp: *mut *mut PamResponse,
    appdata_ptr: *mut c_void,
) -> c_int {
    if num_msg <= 0 || num_msg > PAM_MAX_NUM_MSG || msg.is_null() || resp.is_null() {
        return PAM_CONV_ERR;
    }
    let data = unsafe { &*(appdata_ptr as *const ConvData) };
    let count = num_msg as usize;
    let replies =
        unsafe { libc::calloc(count, std::mem::size_of::<PamResponse>()) } as *mut PamResponse;
    if replies.is_null() {
        return PAM_BUF_ERR;
    }

    for i in 0..count {
        // Linux-PAM passes an array of pointers, one per message.
        let m = unsafe { *msg.add(i) };
        if m.is_null() {
            continue;
        }
        let (style, text) = unsafe {
            let m = &*m;
            let text = if m.msg.is_null() {
                String::new()
            } else {
                CStr::from_ptr(m.msg).to_string_lossy().into_owned()
            };
            (m.msg_style, text)
        };
        match style {
            PAM_PROMPT_ECHO_OFF | PAM_PROMPT_ECHO_ON => {
                let copy = unsafe { libc::strdup(data.password) };
                if copy.is_null() {
                    for j in 0..i {
                        unsafe { free_reply(replies.add(j)) };
                    }
                    unsafe { libc::free(replies as *mut c_void) };
                    return PAM_BUF_ERR;
                }
                unsafe { (*replies.add(i)).resp = copy };
            }
            PAM_ERROR_MSG => {
                let _ = data.events.send(AuthEvent::Error(text));
            }
            PAM_TEXT_INFO => {
                let _ = data.events.send(AuthEvent::Info(text));
            }
            _ => {}
        }
    }
    unsafe { *resp = replies };
    PAM_SUCCESS
}

unsafe fn free_reply(reply: *mut PamResponse) {
    unsafe {
        let r = (*reply).resp;
        if !r.is_null() {
            let len = libc::strlen(r);
            for k in 0..len {
                ptr::write_volatile(r.add(k), 0);
            }
            libc::free(r as *mut c_void);
        }
    }
}

/// Runs one PAM authentication on a worker thread. Progress and the final
/// result arrive on `events`.
pub fn spawn_check(service: String, user: String, password: Secret, events: Sender<AuthEvent>) {
    let spawned = std::thread::Builder::new().name("pam".into()).spawn({
        let events = events.clone();
        move || {
            let ok = authenticate(&service, &user, password, &events);
            let _ = events.send(AuthEvent::Done(ok));
        }
    });
    if let Err(err) = spawned {
        warn!("cannot start PAM thread: {err}");
        let _ = events.send(AuthEvent::Error("Cannot start authentication".into()));
        let _ = events.send(AuthEvent::Done(false));
    }
}

fn authenticate(
    service: &str,
    user: &str,
    mut password: Secret,
    events: &Sender<AuthEvent>,
) -> bool {
    let (Ok(c_service), Ok(c_user)) = (CString::new(service), CString::new(user)) else {
        return false;
    };
    if password.0.contains(&0) {
        return false;
    }
    password.push_str("\0");

    let data = ConvData {
        password: password.0.as_ptr() as *const c_char,
        events: events.clone(),
    };
    let conv = PamConv {
        conv: Some(conversation),
        appdata_ptr: &data as *const ConvData as *mut c_void,
    };
    let mut handle: *mut c_void = ptr::null_mut();

    unsafe {
        let rc = pam_start(c_service.as_ptr(), c_user.as_ptr(), &conv, &mut handle);
        if rc != PAM_SUCCESS || handle.is_null() {
            warn!("pam_start failed for service `{service}`");
            return false;
        }
        let rc = pam_authenticate(handle, 0);
        if rc != PAM_SUCCESS {
            let reason = pam_strerror(handle, rc);
            if !reason.is_null() {
                debug!(
                    "pam_authenticate: {}",
                    CStr::from_ptr(reason).to_string_lossy()
                );
            }
        }
        let cred = pam_setcred(handle, PAM_REFRESH_CRED);
        pam_end(handle, cred);
        rc == PAM_SUCCESS
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn secret_edits() {
        let mut s = Secret::new();
        s.push_str("ab");
        s.push_str("é");
        assert_eq!(s.char_count(), 3);
        s.pop();
        assert_eq!(s.0, b"ab");
        let long = "x".repeat(300);
        s.push_str(&long);
        assert_eq!(s.char_count(), 302);
        let t = s.take();
        assert!(s.is_empty());
        assert_eq!(t.char_count(), 302);
    }
}
