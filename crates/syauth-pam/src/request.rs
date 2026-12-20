//! Collect the authenticating user and the request context from libpam.

use std::{
    ffi::{CStr, c_char, c_void},
    ptr,
};

use pam_sys::{PamHandle, PamItemType};
use syauth_core::AuthContext;

use crate::entry::PAM_SUCCESS;

/// The user to authenticate and what the phone should show for it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuthRequest {
    /// `PAM_USER`; selects the root-owned trust file.
    pub user: String,
    /// Context the phone displays and signs.
    pub context: AuthContext,
}

impl AuthRequest {
    /// Request for `user` with the current process command line and the
    /// given PAM service and terminal.
    #[must_use]
    pub fn new(user: String, service: String, tty: String) -> Self {
        let context = AuthContext {
            service,
            user: user.clone(),
            tty,
            command: own_command_line(),
        };
        Self { user, context }
    }
}

/// The calling process (e.g. `sudo pacman -Syu`) as one quoted line, or an
/// empty string when it cannot be read, which makes PAM fall back.
fn own_command_line() -> String {
    command_line(&std::fs::read("/proc/self/cmdline").unwrap_or_default())
}

/// Render `/proc/<pid>/cmdline` bytes: NUL-terminated arguments, where an
/// internal empty slice is a real empty argument.
fn command_line(raw: &[u8]) -> String {
    if raw.is_empty() {
        return String::new();
    }
    let raw = raw.strip_suffix(&[0]).unwrap_or(raw);
    let argv: Vec<String> = raw.split(|b| *b == 0).map(|a| String::from_utf8_lossy(a).into_owned()).collect();
    AuthContext::command_from_argv(&argv)
}

/// Read the request from a live PAM handle. Returns `None` when libpam
/// cannot name the user.
///
/// # Safety
/// `pamh` must be a live handle owned by libpam during module authentication.
pub(crate) unsafe fn from_handle(pamh: *mut PamHandle) -> Option<AuthRequest> {
    if pamh.is_null() {
        return None;
    }
    let mut user: *const c_char = ptr::null();
    // SAFETY: the handle is live and `user` is a writable out-pointer. A null
    // prompt selects libpam's default. libpam owns the returned string.
    let code = unsafe { pam_sys::raw::pam_get_user(pamh, &mut user, ptr::null()) };
    if code != PAM_SUCCESS || user.is_null() {
        return None;
    }
    // SAFETY: libpam returned a non-null NUL-terminated string that stays
    // valid until the item changes; it is copied immediately.
    let user = unsafe { CStr::from_ptr(user) }.to_str().ok()?.to_owned();
    // SAFETY: same live handle; string items are copied before returning.
    let (service, tty) = unsafe { (string_item(pamh, PamItemType::SERVICE), string_item(pamh, PamItemType::TTY)) };
    Some(AuthRequest::new(user, service, tty))
}

/// Copy a string-valued PAM item; missing or non-UTF-8 items become empty.
///
/// # Safety
/// `pamh` must be a live libpam handle.
unsafe fn string_item(pamh: *mut PamHandle, item: PamItemType) -> String {
    let mut value: *const c_void = ptr::null();
    // SAFETY: the handle is live and `value` is a writable out-pointer.
    let code = unsafe { pam_sys::raw::pam_get_item(pamh, item as i32, &mut value) };
    if code != PAM_SUCCESS || value.is_null() {
        return String::new();
    }
    // SAFETY: SERVICE and TTY items are NUL-terminated strings owned by
    // libpam; the contents are copied before returning.
    unsafe { CStr::from_ptr(value.cast()) }.to_string_lossy().into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn command_line_keeps_empty_arguments() {
        assert_eq!(command_line(b"sudo\0tool\0\0tail\0"), "sudo tool '' tail");
        assert_eq!(command_line(b"sudo\0true"), "sudo true");
        assert_eq!(command_line(b""), "");
    }

    #[test]
    fn context_names_this_process() {
        let request = AuthRequest::new("alice".into(), "sudo".into(), "/dev/pts/1".into());
        assert_eq!(request.context.user, "alice");
        assert!(!request.context.command.is_empty());
    }
}
