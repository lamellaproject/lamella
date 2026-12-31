//! The process environment a host supplies to one interpreter.

#[cfg(feature = "host-environment")]
use alloc::string::String;
use alloc::vec::Vec;

/// The operating system version reported by a desktop host.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum OsVersion {
    /// Windows NT reports a version and an optional service pack.
    Windows {
        /// The major version, minor version and build number.
        version: [i32; 3],
        /// The service pack name in UTF-16, empty if there is none.
        service_pack: Vec<u16>,
    },
    /// The first four numbers in the Linux kernel release, padded with zeros.
    Linux([i32; 4]),
    /// The major, minor and patch numbers of the macOS product version.
    MacOS([i32; 3]),
}

/// The environment visible to a managed program. Names and values are UTF-16
/// code units, as in a managed string. The provider owns the name comparison.
pub trait EnvironmentBackend: core::fmt::Debug {
    /// The value for this name. An absent variable gives `None`. A variable
    /// set to the empty string gives `Some` with no code units.
    fn variable(&self, name: &[u16]) -> Option<Vec<u16>>;

    /// A snapshot of the names and values visible to the program.
    fn variables(&self) -> Vec<(Vec<u16>, Vec<u16>)>;

    /// The temporary directory with its trailing separator, or `None` on failure.
    fn temp_path(&self) -> Option<Vec<u16>>;

    /// Whether a line ends with a single line feed instead of a carriage return and a line feed.
    fn uses_line_feed(&self) -> bool;

    /// The operating system and version, or `None` if the system call failed.
    fn os_version(&self) -> Option<OsVersion>;
}

/// The Windows program name treats backslashes literally. Unix quotes the
/// program name like any other argument. See .NET 11, System.Private.CoreLib,
/// PasteArguments.Windows.cs and PasteArguments.Unix.cs, Paste.
#[cfg(feature = "host-environment")]
pub(crate) fn command_line(path: &str, args: &[String], windows: bool) -> String {
    let mut line = String::new();
    for (index, arg) in core::iter::once(path)
        .chain(args.iter().map(String::as_str))
        .enumerate()
    {
        if index != 0 {
            line.push(' ');
        }
        if !arg.is_empty() && !arg.contains('"') && !arg.contains(char::is_whitespace) {
            line.push_str(arg);
            continue;
        }
        line.push('"');
        if windows && index == 0 {
            line.push_str(arg);
        } else {
            // Each backslash before a literal or closing quote needs a second
            // backslash. A literal quote needs one more (PasteArguments.cs,
            // .NET 11, AppendArgument).
            let mut slashes = 0;
            for ch in arg.chars() {
                if ch == '"' {
                    line.extend(core::iter::repeat_n('\\', slashes + 1));
                }
                line.push(ch);
                slashes = if ch == '\\' { slashes + 1 } else { 0 };
            }
            line.extend(core::iter::repeat_n('\\', slashes));
        }
        line.push('"');
    }
    line
}

#[cfg(test)]
mod tests {
    use crate::Vm;

    #[cfg(feature = "host-environment")]
    #[test]
    fn the_program_path_has_its_own_quoting_rules_only_on_windows() {
        let args = ["", "x\\", "y z\\", "p\"q", "a\u{a0}b"].map(String::from);
        let tail = r#" "" x\ "y z\\" "p\"q" "a b""#;
        for windows in [false, true] {
            let path = if windows { r#""a b\""# } else { r#""a b\\""# };
            assert_eq!(
                super::command_line("a b\\", &args, windows),
                format!("{path}{tail}")
            );
            assert_eq!(super::command_line("main", &[], windows), "main");
        }
        assert_eq!(super::command_line("/a\"b", &[], false), r#""/a\"b""#);
    }

    #[test]
    fn a_new_machine_has_no_environment() {
        assert!(Vm::new().environment_backend().is_none());
    }

    #[cfg(feature = "host-environment")]
    #[test]
    fn a_provider_belongs_to_one_machine() {
        #[derive(Debug)]
        struct Example;

        impl super::EnvironmentBackend for Example {
            fn variable(&self, name: &[u16]) -> Option<Vec<u16>> {
                (name == [u16::from(b'A')]).then(Vec::new)
            }

            fn variables(&self) -> Vec<(Vec<u16>, Vec<u16>)> {
                vec![(vec![u16::from(b'A')], Vec::new())]
            }

            fn temp_path(&self) -> Option<Vec<u16>> {
                None
            }

            fn uses_line_feed(&self) -> bool {
                true
            }

            fn os_version(&self) -> Option<super::OsVersion> {
                None
            }
        }

        let mut vm = Vm::new();
        vm.set_environment_backend(Box::new(Example));
        let environment = vm.environment_backend().unwrap();
        assert_eq!(environment.variable(&[u16::from(b'A')]), Some(Vec::new()));
        assert_eq!(environment.variable(&[u16::from(b'B')]), None);
        assert!(Vm::new().environment_backend().is_none());
    }
}
