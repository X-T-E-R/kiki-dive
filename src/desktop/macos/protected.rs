//! What the accessibility API says about password fields. The key display masks
//! typed text by it and recording blacks out by it; it never decides on input.

/// The accessibility API gave no usable answer about the focused control.
#[derive(Debug, PartialEq, Eq)]
pub struct UnknownFocus;

pub fn ax_attribute<T>(status: i32, value: Option<T>) -> Result<Option<T>, UnknownFocus> {
    const ATTRIBUTE_UNSUPPORTED: i32 = -25205;
    const NO_VALUE: i32 = -25212;
    match status {
        0 if value.is_some() => Ok(value),
        ATTRIBUTE_UNSUPPORTED | NO_VALUE => Ok(None),
        _ => Err(UnknownFocus),
    }
}

/// `None` when neither secure input nor the focused element settles it. Only
/// the subrole is optional: an element without a role proves nothing.
pub fn password_focus(
    secure_input_enabled: bool,
    focused_role: Option<&str>,
    focused_subrole: Result<Option<&str>, UnknownFocus>,
) -> Option<bool> {
    const SECURE: Option<&str> = Some("AXSecureTextField");
    if secure_input_enabled || focused_role == SECURE || focused_subrole == Ok(SECURE) {
        return Some(true);
    }
    let known = focused_role.is_some_and(|role| !role.is_empty())
        && focused_subrole.is_ok_and(|subrole| subrole != Some(""));
    known.then_some(false)
}

/// Recording only blacks out on positive evidence. In particular the desktop
/// and applications without a focused AX element are normal recording targets.
#[cfg(target_os = "macos")]
#[cfg_attr(test, allow(dead_code))]
pub fn is_protected_input_active() -> bool {
    use std::ffi::{CStr, c_char, c_void};

    type CFRef = *const c_void;
    #[link(name = "Carbon", kind = "framework")]
    unsafe extern "C" {
        fn IsSecureEventInputEnabled() -> u8;
    }
    #[link(name = "ApplicationServices", kind = "framework")]
    unsafe extern "C" {
        fn AXIsProcessTrusted() -> u8;
        fn AXUIElementCreateSystemWide() -> CFRef;
        fn AXUIElementGetTypeID() -> usize;
        fn AXUIElementSetMessagingTimeout(element: CFRef, timeout: f32) -> i32;
        fn AXUIElementCopyAttributeValue(element: CFRef, key: CFRef, value: *mut CFRef) -> i32;
    }
    #[link(name = "CoreFoundation", kind = "framework")]
    unsafe extern "C" {
        fn CFRelease(value: CFRef);
        fn CFGetTypeID(value: CFRef) -> usize;
        fn CFEqual(a: CFRef, b: CFRef) -> u8;
        fn CFStringCreateWithCString(
            allocator: CFRef,
            bytes: *const c_char,
            encoding: u32,
        ) -> CFRef;
    }

    // This module also builds standalone in the native macOS integration suite.
    struct OwnedCF(CFRef);
    impl Drop for OwnedCF {
        fn drop(&mut self) {
            unsafe { CFRelease(self.0) }
        }
    }

    impl OwnedCF {
        fn string(name: &CStr) -> Option<Self> {
            let value =
                unsafe { CFStringCreateWithCString(std::ptr::null(), name.as_ptr(), 0x08000100) };
            (!value.is_null()).then(|| Self(value))
        }

        fn attribute(&self, name: &CStr) -> Option<Self> {
            let key = Self::string(name)?;
            let mut value = std::ptr::null();
            let status = unsafe { AXUIElementCopyAttributeValue(self.0, key.0, &mut value) };
            ax_attribute(status, (!value.is_null()).then(|| Self(value)))
                .ok()
                .flatten()
        }
    }

    unsafe {
        if IsSecureEventInputEnabled() != 0 {
            return true;
        }
        if AXIsProcessTrusted() == 0 {
            return false;
        }
        let system = AXUIElementCreateSystemWide();
        if system.is_null() {
            return false;
        }
        let system = OwnedCF(system);
        AXUIElementSetMessagingTimeout(system.0, 0.15);
        let Some(focused) = system
            .attribute(c"AXFocusedUIElement")
            .filter(|el| CFGetTypeID(el.0) == AXUIElementGetTypeID())
        else {
            return false;
        };
        AXUIElementSetMessagingTimeout(focused.0, 0.15);
        let Some(secure) = OwnedCF::string(c"AXSecureTextField") else {
            return false;
        };
        [c"AXRole", c"AXSubrole"].into_iter().any(|key| {
            focused
                .attribute(key)
                .is_some_and(|value| CFEqual(value.0, secure.0) != 0)
        })
    }
}
