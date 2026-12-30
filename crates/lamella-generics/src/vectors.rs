//! Generic interfaces implemented by vectors (ECMA-335 I.8.9.1).
//! The runtime supplies them at the element type of the interface view.
//! System.Array itself also represents rectangular arrays.

use super::{Instantiation, TypeArg};

const ENUMERATOR: &str = "System.SZGenericArrayEnumerator`1";
const HELPER: &str = "System.SZArrayHelper`1";

/// Each interface and the core library type that supplies its declared methods.
/// Inherited methods use their own declaring interface.
pub const INTERFACES: &[(&str, &str)] = &[
    ("System.Collections.Generic.IEnumerable`1", ENUMERATOR),
    ("System.Collections.Generic.ICollection`1", HELPER),
    ("System.Collections.Generic.IList`1", HELPER),
    ("System.Collections.Generic.IReadOnlyCollection`1", HELPER),
    ("System.Collections.Generic.IReadOnlyList`1", HELPER),
];

/// The static takes the array as its first argument, in the receiver's place.
pub fn serving_static<'a>(server: &str, member: &'a str) -> &'a str {
    if server == ENUMERATOR { "Of" } else { member }
}

/// A root for the same closure walk as an ordinary generic call. For example,
/// calling Contains on a vector also needs the equality comparer at that T.
pub fn server(found: &Instantiation, server: &str) -> TypeArg {
    TypeArg::Instance {
        definition: server.into(),
        value_type: false,
        arguments: found.arguments.clone(),
    }
}
