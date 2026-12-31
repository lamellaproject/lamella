//! The environment of the desktop process that runs a managed program.

use lamella_cil_runtime::Vm;
use lamella_cil_runtime::environment::{EnvironmentBackend, OsVersion};
use std::ffi::OsStr;
use std::path::Path;

mod version;

/// Gives this program access to the environment of the current process.
pub fn install(vm: &mut Vm) {
    vm.set_environment_backend(Box::new(HostEnvironment));
}

/// The absolute path of the input program, independent of the interpreter executable.
#[must_use]
pub fn program_path(path: &Path) -> String {
    let absolute = std::path::absolute(path).unwrap_or_else(|_| path.to_owned());
    #[cfg(unix)]
    let absolute = {
        let mut result = std::path::PathBuf::new();
        for part in absolute.components() {
            if part == std::path::Component::ParentDir {
                result.pop();
            } else {
                result.push(part);
            }
        }
        result
    };
    absolute.to_string_lossy().into_owned()
}

#[derive(Debug)]
struct HostEnvironment;

impl EnvironmentBackend for HostEnvironment {
    fn os_version(&self) -> Option<OsVersion> {
        version::current()
    }

    fn uses_line_feed(&self) -> bool {
        cfg!(unix)
    }

    fn variable(&self, name: &[u16]) -> Option<Vec<u16>> {
        let name = name.split(|&unit| unit == 0).next()?;
        if name.is_empty() {
            return None;
        }
        #[cfg(windows)]
        {
            use std::os::windows::ffi::OsStringExt;
            let key = std::ffi::OsString::from_wide(name);
            std::env::var_os(key).map(|value| units(&value))
        }
        #[cfg(not(windows))]
        {
            unix_variable(name, |key| std::env::var_os(key))
        }
    }

    fn variables(&self) -> Vec<(Vec<u16>, Vec<u16>)> {
        std::env::vars_os()
            .filter(|(key, _)| !key.is_empty() && !key.as_encoded_bytes().starts_with(b"="))
            .map(|(key, value)| (units(&key), units(&value)))
            .collect()
    }

    fn temp_path(&self) -> Option<Vec<u16>> {
        #[cfg(windows)]
        {
            // The Windows API chooses the directory. Resolving it keeps symbolic
            // links intact and works even if the directory does not exist.
            let path = std::path::absolute(std::env::temp_dir()).ok()?;
            Some(units(path.as_os_str()))
        }
        #[cfg(not(windows))]
        {
            Some(unix_temp_path(|key| std::env::var_os(key)))
        }
    }
}

#[cfg(windows)]
fn units(text: &OsStr) -> Vec<u16> {
    use std::os::windows::ffi::OsStrExt;
    text.encode_wide().collect()
}

#[cfg(not(windows))]
fn units(text: &OsStr) -> Vec<u16> {
    text.to_string_lossy().encode_utf16().collect()
}

#[cfg(any(not(windows), test))]
fn unix_variable(
    name: &[u16],
    lookup: impl FnOnce(&str) -> Option<std::ffi::OsString>,
) -> Option<Vec<u16>> {
    let value = lookup(&String::from_utf16_lossy(name))?;
    Some(value.to_string_lossy().encode_utf16().collect())
}

#[cfg(any(not(windows), test))]
fn unix_temp_path(lookup: impl FnOnce(&str) -> Option<std::ffi::OsString>) -> Vec<u16> {
    let path = lookup("TMPDIR")
        .filter(|path| !path.is_empty())
        .unwrap_or_else(|| "/tmp/".into());
    let mut path: Vec<_> = path.to_string_lossy().encode_utf16().collect();
    let slash = u16::from(b'/');
    if path.last() != Some(&slash) {
        path.push(slash);
    }
    path
}

#[cfg(test)]
mod tests {
    use super::{unix_temp_path, unix_variable};

    #[test]
    fn unix_passes_the_exact_name_and_keeps_an_empty_value() {
        let lookup = |name: &str| (name == "Lamella_Mixed").then(std::ffi::OsString::new);
        let read = |name: &str| unix_variable(&name.encode_utf16().collect::<Vec<_>>(), lookup);
        assert_eq!(read("Lamella_Mixed"), Some(Vec::new()));
        assert_eq!(read("LAMELLA_MIXED"), None);
    }

    #[test]
    fn linux_and_macos_keep_the_spelling_of_tmpdir() {
        for (dir, expected) in [
            (None, "/tmp/"),
            (Some(""), "/tmp/"),
            (Some("/"), "/"),
            (Some("relative/../dir"), "relative/../dir/"),
            (Some("/one//"), "/one//"),
            (Some("dir\\"), "dir\\/"),
        ] {
            let path = unix_temp_path(|name| {
                assert_eq!(name, "TMPDIR");
                dir.map(Into::into)
            });
            assert_eq!(String::from_utf16(&path).unwrap(), expected);
        }
    }
}
