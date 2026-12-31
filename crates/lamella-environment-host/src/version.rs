//! The operating system version reported to a desktop program.

use lamella_cil_runtime::environment::OsVersion;

#[cfg(windows)]
pub(super) fn current() -> Option<OsVersion> {
    use windows_sys::Wdk::System::SystemServices::RtlGetVersion;
    use windows_sys::Win32::System::SystemInformation::OSVERSIONINFOEXW;

    let mut info = OSVERSIONINFOEXW {
        dwOSVersionInfoSize: u32::try_from(size_of::<OSVERSIONINFOEXW>()).ok()?,
        ..Default::default()
    };
    // SAFETY: RtlGetVersion accepts the extended structure through the base
    // pointer. Its size identifies the writable buffer for the entire call.
    #[allow(unsafe_code)]
    let status = unsafe { RtlGetVersion((&raw mut info).cast()) };
    if status != 0 {
        return None;
    }
    Some(OsVersion::Windows {
        version: [
            i32::try_from(info.dwMajorVersion).ok()?,
            i32::try_from(info.dwMinorVersion).ok()?,
            i32::try_from(info.dwBuildNumber).ok()?,
        ],
        service_pack: info.szCSDVersion.split(|&c| c == 0).next()?.to_vec(),
    })
}

#[cfg(target_os = "linux")]
pub(super) fn current() -> Option<OsVersion> {
    let mut info = core::mem::MaybeUninit::<libc::utsname>::zeroed();
    // SAFETY: uname fills the fields of the zeroed buffer on success. Its
    // release field stays alive while the terminated byte string is read.
    #[allow(unsafe_code)]
    unsafe {
        if libc::uname(info.as_mut_ptr()) != 0 {
            return Some(linux_version(b""));
        }
        let info = info.assume_init();
        let release = std::ffi::CStr::from_ptr(info.release.as_ptr());
        Some(linux_version(release.to_bytes()))
    }
}

#[cfg(any(target_os = "linux", test))]
fn linux_version(mut release: &[u8]) -> OsVersion {
    // The four components are successive runs of ASCII digits. On overflow
    // the digit that did not fit starts the next search.
    OsVersion::Linux(core::array::from_fn(|_| {
        let start = release
            .iter()
            .position(u8::is_ascii_digit)
            .unwrap_or(release.len());
        release = &release[start..];
        let mut number = 0i32;
        while let Some(digit @ b'0'..=b'9') = release.first().copied() {
            let Some(value) = number
                .checked_mul(10)
                .and_then(|n| n.checked_add(i32::from(digit - b'0')))
            else {
                return i32::MAX;
            };
            number = value;
            release = &release[1..];
        }
        number
    }))
}

#[cfg(target_os = "macos")]
pub(super) fn current() -> Option<OsVersion> {
    macos_version(apple::process_version())
}

#[cfg(any(target_os = "macos", test))]
fn macos_version([major, minor, patch]: [isize; 3]) -> Option<OsVersion> {
    // NSProcessInfo can give the compatibility version 16 for macOS 26.
    let major = if major == 16 { 26 } else { major };
    Some(OsVersion::MacOS([
        i32::try_from(major).ok()?,
        i32::try_from(minor).ok()?,
        i32::try_from(patch).ok()?,
    ]))
}

#[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
pub(super) fn current() -> Option<OsVersion> {
    None
}

#[cfg(target_os = "macos")]
#[allow(unsafe_code)]
mod apple {
    use core::ffi::{c_char, c_void};

    type Object = *const c_void;

    #[repr(C)]
    #[derive(Default)]
    struct Version {
        major: isize,
        minor: isize,
        patch: isize,
    }

    #[link(name = "Foundation", kind = "framework")]
    unsafe extern "C" {
        #[link_name = "OBJC_CLASS_$_NSProcessInfo"]
        static PROCESS_INFO: c_void;
    }

    #[link(name = "objc")]
    unsafe extern "C" {
        fn sel_registerName(name: *const c_char) -> Object;
        #[link_name = "objc_msgSend"]
        fn process_info(class: Object, selector: Object) -> Object;

        // Objective-C dispatch uses the return type of each selector.
        #[cfg(target_arch = "aarch64")]
        #[allow(clashing_extern_declarations)]
        #[link_name = "objc_msgSend"]
        fn system_version(receiver: Object, selector: Object) -> Version;
        #[cfg(target_arch = "x86_64")]
        #[link_name = "objc_msgSend_stret"]
        fn system_version(result: *mut Version, receiver: Object, selector: Object);
    }

    pub(super) fn process_version() -> [isize; 3] {
        // SAFETY: The class is supplied by Foundation. Both selectors have no
        // arguments. The singleton stays alive for the second message. Intel
        // returns the three native integers through a separate output pointer.
        unsafe {
            let info = process_info(
                &raw const PROCESS_INFO,
                sel_registerName(c"processInfo".as_ptr()),
            );
            if info.is_null() {
                return [0; 3];
            }
            let selector = sel_registerName(c"operatingSystemVersion".as_ptr());
            #[cfg(target_arch = "aarch64")]
            let value = system_version(info, selector);
            #[cfg(target_arch = "x86_64")]
            let value = {
                let mut result = Version::default();
                system_version(&raw mut result, info, selector);
                result
            };
            [value.major, value.minor, value.patch]
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{OsVersion, linux_version, macos_version};

    #[test]
    fn linux_uses_the_first_four_numbers_in_the_release() {
        for (release, expected) in [
            ("6.8.0-47-generic", [6, 8, 0, 47]),
            ("v2.6.19-1.2895.fc6", [2, 6, 19, 1]),
            ("6.11", [6, 11, 0, 0]),
            ("", [0; 4]),
            ("4.15.0-24201807041620-generic", [4, 15, 0, i32::MAX]),
            ("2147483648.2.3", [i32::MAX, 8, 2, 3]),
        ] {
            assert_eq!(
                linux_version(release.as_bytes()),
                OsVersion::Linux(expected)
            );
        }
    }

    #[test]
    fn macos_uses_the_product_version_and_maps_the_compatibility_major() {
        for (input, expected) in [
            ([14, 6, 1], [14, 6, 1]),
            ([16, 1, 0], [26, 1, 0]),
            ([26, 2, 3], [26, 2, 3]),
            ([0; 3], [0; 3]),
        ] {
            assert_eq!(macos_version(input), Some(OsVersion::MacOS(expected)));
        }
    }
}
