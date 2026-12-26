//! Type, field, and method attribute flags (ECMA-335 1st ed, II.23.1).

/// `TypeAttributes` bits (II.23.1.15).
pub mod type_attr {
    /// The visibility sub-field.
    pub const VISIBILITY_MASK: u32 = 0x0000_0007;
    /// Public top-level visibility.
    pub const PUBLIC: u32 = 0x0000_0001;
    /// The class-semantics sub-field (class vs. interface).
    pub const CLASS_SEMANTICS_MASK: u32 = 0x0000_0020;
    /// The type is an interface.
    pub const INTERFACE: u32 = 0x0000_0020;
    /// The layout sub-field: auto, sequential or explicit.
    pub const LAYOUT_MASK: u32 = 0x0000_0018;
    /// Explicit layout: each field at the offset its `FieldLayout` row states.
    pub const EXPLICIT_LAYOUT: u32 = 0x0000_0010;
    /// The type is abstract.
    pub const ABSTRACT: u32 = 0x0000_0080;
    /// The type is sealed.
    pub const SEALED: u32 = 0x0000_0100;
    /// The type's initializer may run at or any time BEFORE first access to one of its static
    /// fields, rather than exactly at a trigger (II.23.1.15; the semantics are I.8.9.5).
    pub const BEFORE_FIELD_INIT: u32 = 0x0010_0000;
}

/// `FieldAttributes` bits (II.23.1.5).
pub mod field_attr {
    /// The accessibility sub-field.
    pub const ACCESS_MASK: u32 = 0x0007;
    /// Public accessibility.
    pub const PUBLIC: u32 = 0x0006;
    /// The field is static.
    pub const STATIC: u32 = 0x0010;
    /// The field is initialize-only (`readonly`).
    pub const INIT_ONLY: u32 = 0x0020;
    /// The field is a compile-time constant (`const`).
    pub const LITERAL: u32 = 0x0040;
    /// The field has initial data in the program file.
    pub const HAS_FIELD_RVA: u32 = 0x0100;
}

/// `MethodAttributes` bits (II.23.1.10).
pub mod method_attr {
    /// The accessibility sub-field.
    pub const ACCESS_MASK: u32 = 0x0007;
    /// Public accessibility.
    pub const PUBLIC: u32 = 0x0006;
    /// The method is static.
    pub const STATIC: u32 = 0x0010;
    /// The method is final (cannot be overridden).
    pub const FINAL: u32 = 0x0020;
    /// The method is virtual.
    pub const VIRTUAL: u32 = 0x0040;
    /// The method takes a new vtable slot (a fresh virtual, not an override of a base slot).
    pub const NEWSLOT: u32 = 0x0100;
    /// The method is abstract (no body).
    pub const ABSTRACT: u32 = 0x0400;
}

/// `MethodImplAttributes` bits (II.23.1.11): how a method's body is provided.
///
/// The 2-bit `CodeTypeMask` selects the body's form. ECMA-335 requires it to be
/// exactly one of `IL`, `Native`, or `Runtime` in a conforming image (II.15.4.3 / the
/// MethodDef validity rules). `Runtime` -- "the implementation is provided by the
/// runtime" -- is the standard seam for a method the runtime supplies (delegates,
/// array `Get`/`Set`, and runtime-provided BCL members). Note that `InternalCall` (0x1000) is a
/// *separate* bit that II.23.1.11 reserves as "shall be zero in conforming
/// implementations"; it is deliberately not modeled here.
pub mod method_impl {
    /// The code-type sub-field.
    pub const CODE_TYPE_MASK: u32 = 0x0003;
    /// The body is CIL.
    pub const IL: u32 = 0x0000;
    /// The body is native code addressed by the method RVA.
    pub const NATIVE: u32 = 0x0001;
    /// The body is provided by the runtime.
    pub const RUNTIME: u32 = 0x0003;
}

/// Whether a type's flags mark it public.
#[must_use]
pub fn type_is_public(flags: u32) -> bool {
    flags & type_attr::VISIBILITY_MASK == type_attr::PUBLIC
}

/// Whether a type's flags mark it nested (any `Nested*` visibility, II.23.1.15): such a
/// type has no namespace of its own and is named through its enclosing type.
#[must_use]
pub fn type_is_nested(flags: u32) -> bool {
    flags & type_attr::VISIBILITY_MASK > type_attr::PUBLIC
}

/// Whether a type's flags mark it an interface.
#[must_use]
pub fn type_is_interface(flags: u32) -> bool {
    flags & type_attr::CLASS_SEMANTICS_MASK == type_attr::INTERFACE
}

/// Whether a type's initializer has RELAXED timing (`beforefieldinit`).
///
/// # The distinction, and why an implementation cannot ignore it
///
/// ECMA-335 I.8.9.5 gives two rules, and which one applies is this bit:
///
/// * **Marked**: the initializer runs *at, or sometime before,* first access to any static field of
///   the type. An implementation may run it as early as it likes -- including at startup.
/// * **Not marked**: it is *triggered by* first access to a static field, first invocation of a
///   static method, first invocation of an instance or virtual method of a VALUE type, or first
///   invocation of any constructor.
///
/// So a type without this bit has asked for precise timing, and running its initializer early is a
/// deviation whose only symptom is a side effect happening sooner than the program said. C# emits
/// the bit for a type whose statics are field initializers and WITHHOLDS it for one with an explicit
/// `static Foo()`, which is exactly how a C# author asks for the strict rule.
///
/// **Without this predicate an implementation cannot tell a conformant early initialization from
/// a deviating one**, because both look like "the initializer ran". That is why it is modeled
/// before the AOT tier's lazy trigger rather than after.
#[must_use]
pub fn type_is_before_field_init(flags: u32) -> bool {
    flags & type_attr::BEFORE_FIELD_INIT != 0
}

/// Whether a type's flags give it explicit layout (`[StructLayout(LayoutKind.Explicit)]`).
#[must_use]
pub fn type_is_explicit_layout(flags: u32) -> bool {
    flags & type_attr::LAYOUT_MASK == type_attr::EXPLICIT_LAYOUT
}

/// Whether a type's flags mark it abstract.
#[must_use]
pub fn type_is_abstract(flags: u32) -> bool {
    flags & type_attr::ABSTRACT != 0
}

/// Whether a type's flags mark it sealed.
#[must_use]
pub fn type_is_sealed(flags: u32) -> bool {
    flags & type_attr::SEALED != 0
}

/// Whether a field's flags mark it static.
#[must_use]
pub fn field_is_static(flags: u32) -> bool {
    flags & field_attr::STATIC != 0
}

/// Whether a field's flags mark it a literal (`const`).
#[must_use]
pub fn field_is_literal(flags: u32) -> bool {
    flags & field_attr::LITERAL != 0
}

/// Whether a field's flags say that only its type's initializer writes it (`readonly`).
#[must_use]
pub fn field_is_init_only(flags: u32) -> bool {
    flags & field_attr::INIT_ONLY != 0
}

/// Whether a field's flags say that it has initial data in the program file (`HasFieldRVA`, ECMA-335 6th ed II.16.3).
#[must_use]
pub fn field_has_data(flags: u32) -> bool {
    flags & field_attr::HAS_FIELD_RVA != 0
}

/// Whether a method's flags mark it static.
#[must_use]
pub fn method_is_static(flags: u32) -> bool {
    flags & method_attr::STATIC != 0
}

/// Whether a method's flags mark it virtual.
#[must_use]
pub fn method_is_virtual(flags: u32) -> bool {
    flags & method_attr::VIRTUAL != 0
}

/// Whether a method's flags mark it abstract.
#[must_use]
pub fn method_is_abstract(flags: u32) -> bool {
    flags & method_attr::ABSTRACT != 0
}

/// Whether a method's flags mark it as taking a new vtable slot (a fresh virtual). A virtual
/// method WITHOUT this bit reuses -- overrides -- its base's slot.
#[must_use]
pub fn method_is_newslot(flags: u32) -> bool {
    flags & method_attr::NEWSLOT != 0
}

/// Whether a method is `final`: it closes its vtable slot, so no derived class may
/// override it. On a virtual that also reuses a base slot this is C#'s `sealed override`.
#[must_use]
pub fn method_is_final(flags: u32) -> bool {
    flags & method_attr::FINAL != 0
}

/// The code-type a method's implementation flags select (II.23.1.11): one of
/// [`method_impl::IL`], [`method_impl::NATIVE`], or [`method_impl::RUNTIME`].
#[must_use]
pub fn method_impl_code_type(impl_flags: u32) -> u32 {
    impl_flags & method_impl::CODE_TYPE_MASK
}

/// Whether a method's body is provided by the runtime (II.23.1.11 `Runtime`) -- the
/// conforming seam a managed BCL method crosses to a native runtime implementation.
#[must_use]
pub fn method_impl_is_runtime(impl_flags: u32) -> bool {
    method_impl_code_type(impl_flags) == method_impl::RUNTIME
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn type_predicates() {
        let flags = type_attr::PUBLIC | type_attr::SEALED;
        assert!(type_is_public(flags));
        assert!(type_is_sealed(flags));
        assert!(!type_is_interface(flags));
        assert!(!type_is_abstract(flags));
        let interface = type_attr::PUBLIC | type_attr::INTERFACE | type_attr::ABSTRACT;
        assert!(type_is_interface(interface));
        assert!(type_is_abstract(interface));
    }

    #[test]
    fn member_predicates() {
        let field = field_attr::PUBLIC | field_attr::STATIC | field_attr::LITERAL;
        assert!(field_is_static(field));
        assert!(field_is_literal(field));
        let method = method_attr::PUBLIC | method_attr::VIRTUAL;
        assert!(method_is_virtual(method));
        assert!(!method_is_static(method));
        assert!(!method_is_abstract(method));
    }

    #[test]
    fn method_impl_predicates() {
        assert!(method_impl_is_runtime(method_impl::RUNTIME));
        assert_eq!(
            method_impl_code_type(method_impl::RUNTIME),
            method_impl::RUNTIME
        );
        assert!(!method_impl_is_runtime(method_impl::IL));
        assert!(!method_impl_is_runtime(0x1000));
        assert_eq!(method_impl_code_type(0x1000), method_impl::IL);
    }
}
