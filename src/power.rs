//! On-demand idle sleep prevention for `codeany serve`.
//!
//! While local agent work is running, holds a lightweight OS sleep assertion so
//! the machine does not enter idle system sleep mid-turn. Releases it as soon
//! as all local work finishes (and always on drop).

use std::marker::PhantomData;

/// Holds an OS idle-sleep assertion while active.
///
/// `!Send` so platforms with thread-affine power APIs (Windows
/// `SetThreadExecutionState`) always acquire and release on the same thread.
pub struct SleepGuard {
    inner: platform::Inner,
    _not_send: PhantomData<*const ()>,
}

impl SleepGuard {
    pub fn new() -> Self {
        Self {
            inner: platform::Inner::new(),
            _not_send: PhantomData,
        }
    }

    pub fn set_busy(&mut self, busy: bool) {
        self.inner.set_busy(busy);
    }

    #[cfg(test)]
    pub fn is_active(&self) -> bool {
        self.inner.is_active()
    }
}

impl Default for SleepGuard {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for SleepGuard {
    fn drop(&mut self) {
        self.inner.set_busy(false);
    }
}

#[cfg(target_os = "macos")]
mod platform {
    use std::ffi::c_void;

    type CFStringRef = *const c_void;
    type IOReturn = i32;
    type IOPMAssertionID = u32;

    const K_CF_STRING_ENCODING_UTF8: u32 = 0x0800_0100;
    const K_IOPM_ASSERTION_LEVEL_ON: u32 = 255;
    const ASSERTION_TYPE: &[u8] = b"PreventUserIdleSystemSleep";
    const ASSERTION_NAME: &[u8] = b"CodeAny is running agent tasks";

    #[link(name = "CoreFoundation", kind = "framework")]
    unsafe extern "C" {
        fn CFStringCreateWithBytes(
            alloc: *const c_void,
            bytes: *const u8,
            num_bytes: isize,
            encoding: u32,
            is_external_representation: u8,
        ) -> CFStringRef;
        fn CFRelease(cf: *const c_void);
    }

    #[link(name = "IOKit", kind = "framework")]
    unsafe extern "C" {
        fn IOPMAssertionCreateWithName(
            assertion_type: CFStringRef,
            assertion_level: u32,
            assertion_name: CFStringRef,
            assertion_id: *mut IOPMAssertionID,
        ) -> IOReturn;
        fn IOPMAssertionRelease(assertion_id: IOPMAssertionID) -> IOReturn;
    }

    pub struct Inner {
        id: Option<IOPMAssertionID>,
    }

    impl Inner {
        pub fn new() -> Self {
            Self { id: None }
        }

        #[cfg(test)]
        pub fn is_active(&self) -> bool {
            self.id.is_some()
        }

        pub fn set_busy(&mut self, busy: bool) {
            if busy {
                if self.id.is_some() {
                    return;
                }
                // SAFETY: Valid UTF-8 byte slices with exact lengths; both CFStrings
                // are checked for null and released before returning.
                unsafe {
                    let kind = CFStringCreateWithBytes(
                        std::ptr::null(),
                        ASSERTION_TYPE.as_ptr(),
                        ASSERTION_TYPE.len() as isize,
                        K_CF_STRING_ENCODING_UTF8,
                        0,
                    );
                    if kind.is_null() {
                        return;
                    }
                    let name = CFStringCreateWithBytes(
                        std::ptr::null(),
                        ASSERTION_NAME.as_ptr(),
                        ASSERTION_NAME.len() as isize,
                        K_CF_STRING_ENCODING_UTF8,
                        0,
                    );
                    if name.is_null() {
                        CFRelease(kind);
                        return;
                    }
                    let mut id: IOPMAssertionID = 0;
                    let status = IOPMAssertionCreateWithName(
                        kind,
                        K_IOPM_ASSERTION_LEVEL_ON,
                        name,
                        &mut id,
                    );
                    CFRelease(name);
                    CFRelease(kind);
                    if status == 0 {
                        self.id = Some(id);
                    }
                }
            } else if let Some(id) = self.id.take() {
                // SAFETY: `id` was returned by a successful IOPMAssertionCreateWithName call.
                unsafe {
                    let _ = IOPMAssertionRelease(id);
                }
            }
        }
    }
}

#[cfg(windows)]
mod platform {
    const ES_SYSTEM_REQUIRED: u32 = 0x0000_0001;
    const ES_CONTINUOUS: u32 = 0x8000_0000;

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn SetThreadExecutionState(es_flags: u32) -> u32;
    }

    pub struct Inner {
        active: bool,
    }

    impl Inner {
        pub fn new() -> Self {
            Self { active: false }
        }

        #[cfg(test)]
        pub fn is_active(&self) -> bool {
            self.active
        }

        pub fn set_busy(&mut self, busy: bool) {
            if busy == self.active {
                return;
            }
            let flags = if busy {
                ES_CONTINUOUS | ES_SYSTEM_REQUIRED
            } else {
                ES_CONTINUOUS
            };
            // SAFETY: Standard Win32 thread execution state API; called on a single thread.
            let prev = unsafe { SetThreadExecutionState(flags) };
            if prev != 0 {
                self.active = busy;
            } else if !busy {
                self.active = false;
            }
        }
    }
}

#[cfg(target_os = "linux")]
mod platform {
    use std::process::{Child, Command, Stdio};

    pub struct Inner {
        child: Option<Child>,
        unavailable: bool,
    }

    impl Inner {
        pub fn new() -> Self {
            Self {
                child: None,
                unavailable: false,
            }
        }

        #[cfg(test)]
        pub fn is_active(&self) -> bool {
            self.child.is_some()
        }

        pub fn set_busy(&mut self, busy: bool) {
            if busy {
                if let Some(child) = self.child.as_mut() {
                    if matches!(child.try_wait(), Ok(None)) {
                        return;
                    }
                    self.child = None;
                }
                if self.unavailable {
                    return;
                }
                match Command::new("systemd-inhibit")
                    .args([
                        "--what=idle",
                        "--who=CodeAny",
                        "--why=CodeAny is running agent tasks",
                        "--mode=block",
                        "sleep",
                        "infinity",
                    ])
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .spawn()
                {
                    Ok(child) => self.child = Some(child),
                    Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                        self.unavailable = true;
                    }
                    Err(_) => {}
                }
            } else if let Some(mut child) = self.child.take() {
                let _ = child.kill();
                let _ = child.wait();
            }
        }
    }
}

#[cfg(not(any(target_os = "macos", windows, target_os = "linux")))]
mod platform {
    pub struct Inner {
        active: bool,
    }

    impl Inner {
        pub fn new() -> Self {
            Self { active: false }
        }

        #[cfg(test)]
        pub fn is_active(&self) -> bool {
            self.active
        }

        pub fn set_busy(&mut self, busy: bool) {
            self.active = busy;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::SleepGuard;

    #[test]
    fn acquires_and_releases_sleep_guard() {
        let mut guard = SleepGuard::new();
        assert!(!guard.is_active());
        guard.set_busy(true);
        // Calling set_busy(true) again is idempotent (may remain inactive in
        // restricted sandboxes/containers where OS power management is blocked).
        let active_once = guard.is_active();
        guard.set_busy(true);
        assert_eq!(guard.is_active(), active_once);
        guard.set_busy(false);
        assert!(!guard.is_active());
        // Dropping while busy releases cleanly without panicking.
        guard.set_busy(true);
        drop(guard);
    }
}
