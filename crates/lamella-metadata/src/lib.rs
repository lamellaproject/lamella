#![cfg_attr(not(test), no_std)]
#![forbid(unsafe_code)]

//! The in-memory metadata model and managed-PE reader.

extern crate alloc;

pub mod bytes;
pub mod coded;
pub mod constant;
pub mod demands;
pub mod flags;
pub mod heaps;
pub mod image;
pub mod layout;
pub mod pdb;
pub mod pe;
pub mod reader;
pub mod rows;
pub mod runtime_async;
pub mod signature;
pub mod tables;

pub use bytes::{ReadError, Reader};
pub use coded::CodedIndex;
pub use constant::{ConstantValue, decode_constant};
pub use heaps::{
    BlobHeap, GuidHeap, HeapError, StringsHeap, UserStringsHeap, read_compressed_i32,
    read_compressed_u32,
};
pub use image::{MetadataError, MetadataImage};
pub use layout::{DeclaredLayout, LayoutError, TargetLayout, TypeLayout, layout_declared_value_type, layout_value_type};
pub use pdb::{LocalVariable, PortablePdb, SequencePoint};
pub use pe::{PeError, PeImage};
pub use reader::{
    Assembly, AssemblyRef, AttrArg, AttrElement, AttrNamed, AttributeConstructors, CharSet, CustomAttribute,
    DecodedAttribute, Event, ExceptionClause, ExceptionHandlerKind, Field, MemberRef, Method, MethodKind, MethodOwners,
    Param, Property, ResolvedMethod, ToldApart, TypeDef, TypeName, TypeRef, decode_custom_attribute,
    encode_exception_base_chain, exception_tag_for_name, fnv1a32,
};
pub use rows::{Col, Row, Tables, columns};
pub use signature::{
    LocalVar, MethodSig, SigError, SigType, StackClass, parse_field, parse_local_vars, parse_method,
    parse_method_spec, parse_type,
};
pub use tables::{TableError, TablesHeader};

/// The private class emitted for delegate-value copies through C# 4.
/// Its sole method takes a fresh destination delegate bound to the source's Invoke.
pub const DELEGATE_COPY_TYPE: &str = "<>f__DelegateCopy";

impl Assembly<'_> {
    /// Recognize the compiler's copy routine by its reserved owner and complete signature.
    /// Both Lamella engines can copy a binding without recovering its MethodInfo.
    #[must_use]
    pub fn is_delegate_copy(
        &self,
        owner: Option<TypeName<'_>>,
        method: &Method<'_>,
        signature: Option<&MethodSig>,
    ) -> bool {
        if owner != Some(TypeName { namespace: "", name: DELEGATE_COPY_TYPE })
            || method.name() != Some("Copy") || !method.is_static()
        {
            return false;
        }
        let Some(sig) = signature else { return false };
        let SigType::Class(token) = sig.return_type else { return false };
        !sig.has_this && !sig.explicit_this && !sig.is_vararg && sig.generic_param_count == 0
            && sig.parameters.as_slice() == core::slice::from_ref(&sig.return_type)
            && self.type_token_name(token) == Some(TypeName { namespace: "System", name: "Delegate" })
    }

    /// The body that runs when `method`, a method of `owner`, is called: its own, and none for the compiler's copy
    /// routine, in whose place both engines copy the entries themselves ([`Self::is_delegate_copy`]).
    ///
    /// Whatever reads a program to find out what it needs reads bodies through this. A body that never runs needs
    /// nothing: what only it names belongs in no image, and a class library without it runs the program.
    #[must_use]
    pub fn body_that_runs(&self, owner: Option<TypeName<'_>>, method: &Method<'_>) -> Option<lamella_cil::MethodBodyImage> {
        let replaced = owner.is_some_and(|owner| owner.name == DELEGATE_COPY_TYPE)
            && self.is_delegate_copy(owner, method, method.signature().as_ref());
        if replaced { None } else { method.body() }
    }
}

/// The inherited vtable slot that a virtual method declared without `newslot` overrides, as an index
/// into `inherited`: the most-derived slot whose signature matches, or `None` when none matches and
/// the method takes a slot of its own.
///
/// A vtable laid out base-first appends each type's new slots after its base's, so a later matching
/// slot belongs to a more-derived declaration. When one type hides a virtual method with `newslot`
/// and a type below it overrides that method, the override replaces the hiding method's slot; the
/// hidden method's slot keeps its own body, and a call made through the older base still reaches it.
pub fn overridden_slot<S>(inherited: &[S], same_signature: impl FnMut(&S) -> bool) -> Option<usize> {
    inherited.iter().rposition(same_signature)
}
