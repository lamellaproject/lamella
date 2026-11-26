//! The binder's type representation (ECMA-334 1st ed, clause 11).

use crate::special::SpecialType;
use alloc::boxed::Box;
use alloc::vec::Vec;
use core::fmt;
use lamella_syntax::ast::TypeParameter;

/// The declaration that introduces a type parameter in a compilation.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub enum TypeParameterOwner {
    /// The fully qualified metadata name, including the arity of each declaring type.
    SourceType(Box<str>),
    /// A method or local function, located by its first type parameter in the source.
    SourceMethod {
        /// Index of the compilation unit among this compilation's inputs.
        unit: usize,
        /// Byte offset of the first type parameter in the unit.
        start: u32,
    },
    /// A TypeDef or MethodDef in a referenced module.
    Metadata {
        /// Index of the reference in this compilation.
        reference: usize,
        /// Token of the declaration in that reference.
        declaration: lamella_token::Token,
    },
}

impl TypeParameterOwner {
    /// Declares consecutive signature slots, starting after any inherited type parameters.
    #[must_use]
    pub fn parameters<'a>(
        &self,
        first: u32,
        names: impl Iterator<Item = &'a str>,
    ) -> Vec<TypeParameterSymbol> {
        (first..).zip(names).map(|(position, name)| TypeParameterSymbol {
            owner: self.clone(),
            position,
            name: name.into(),
        }).collect()
    }

    pub(crate) fn source_method(unit: usize, parameters: &[TypeParameter]) -> Vec<TypeParameterSymbol> {
        let Some(first) = parameters.first() else {
            return Vec::new();
        };
        Self::SourceMethod { unit, start: first.span.start }
            .parameters(0, parameters.iter().map(|parameter| &*parameter.name))
    }

    pub(crate) fn source_type(full_name: &str, parameters: &[TypeParameter]) -> Vec<TypeParameterSymbol> {
        let inherited = full_name.rsplit_once('.').map_or(0, |(enclosing, _)| {
            enclosing.split('.').map(crate::symbols::mangled_arity).sum::<usize>()
        });
        Self::SourceType(full_name.into())
            .parameters(inherited as u32, parameters.iter().map(|parameter| &*parameter.name))
    }

    /// The parameter at a zero-based signature position. Nested types count inherited slots first.
    #[must_use]
    pub fn parameter(&self, position: u32, name: &str) -> TypeSymbol {
        TypeSymbol::Parameter(Box::new(TypeParameterSymbol {
            owner: self.clone(),
            position,
            name: name.into(),
        }))
    }

    /// Whether a signature encodes this declaration's parameters as method variables.
    #[must_use]
    pub fn is_method(&self) -> bool {
        match self {
            Self::SourceType(_) => false,
            Self::SourceMethod { .. } => true,
            Self::Metadata { declaration, .. } => {
                declaration.table() == lamella_metadata::tables::table::METHOD_DEF
            }
        }
    }
}

/// A generic parameter with its declaration identity and its name for diagnostics and metadata.
#[derive(Debug, Clone, Eq)]
pub struct TypeParameterSymbol {
    /// The type or method that declares the parameter.
    pub owner: TypeParameterOwner,
    /// Zero-based position in the declaring type or method's generic signature.
    pub position: u32,
    /// The name written in source or recorded in the GenericParam table.
    pub name: Box<str>,
}

impl PartialEq for TypeParameterSymbol {
    fn eq(&self, other: &Self) -> bool {
        self.owner == other.owner && self.position == other.position
    }
}

impl TypeParameterSymbol {
    /// The type denoted by a reference to this declaration.
    pub fn as_type(&self) -> TypeSymbol {
        TypeSymbol::Parameter(Box::new(self.clone()))
    }
}

impl AsRef<str> for TypeParameterSymbol {
    fn as_ref(&self) -> &str {
        &self.name
    }
}

/// A type, as the binder understands it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TypeSymbol {
    /// A predefined type (4.1.4).
    Special(SpecialType),
    /// A named type given by its dotted name, not yet bound to a declaration.
    Named(Box<[Box<str>]>),
    /// A type parameter bound to its declaring type or method.
    Parameter(Box<TypeParameterSymbol>),
    /// A constructed generic type -- one instantiation of a generic definition, `List<int>`
    /// (ECMA-334 4th ed 25.5; ECMA-335 4th ed II.23.2.12 `GENERICINST`).
    ///
    /// `arguments` is never empty, and the arity is part of the identity (25.5.1): `Box` and
    /// `Box<T>` are different types, which is why the metadata spells the definition with a
    /// backtick arity. An empty argument list would make them one.
    Instantiation {
        /// The generic definition's dotted name, as [`TypeSymbol::Named`] carries one.
        definition: Box<[Box<str>]>,
        /// The type arguments, in declaration order; at least one.
        arguments: Box<[TypeSymbol]>,
    },
    /// An array type: `rank` dimensions of `element` (`int[]` is rank 1,
    /// `int[,]` rank 2).
    Array {
        /// The element type.
        element: Box<TypeSymbol>,
        /// The number of dimensions (at least 1).
        rank: u32,
    },
    /// An unsafe pointer type `T*` (III.1.1.5): a raw managed pointer to `element`.
    Pointer(Box<TypeSymbol>),
    /// A managed-pointer (`ref`/`out`) parameter type `T&` (III.1.1.4.2): the referent is
    /// `element`. It arises only on a method signature's parameter -- declared in source or
    /// preserved from a referenced assembly's metadata -- so the signature encodes the byref
    /// and overloading distinguishes the passing mode (10.6). The parameter's BODY use reads
    /// and writes the referent through the address it holds.
    ByRef(Box<TypeSymbol>),
    /// A type that could not be resolved; emitted with a diagnostic so binding
    /// continues.
    Error,
}

impl TypeSymbol {
    /// Compares types in two method signatures. Each method's own type parameters correspond
    /// by ordinal position (ECMA-334 4th ed 10.6). Other types retain their identity.
    #[must_use]
    pub fn same_signature_type(
        &self,
        other: &Self,
        own_parameters: &[TypeParameterSymbol],
        other_parameters: &[TypeParameterSymbol],
    ) -> bool {
        let same = |a: &Self, b: &Self| a.same_signature_type(b, own_parameters, other_parameters);
        match (self, other) {
            (Self::Parameter(a), Self::Parameter(b)) => {
                match (own_parameters.contains(a), other_parameters.contains(b)) {
                    (true, true) => a.position == b.position,
                    (false, false) => a == b,
                    _ => false,
                }
            }
            (Self::Array { element: a, rank: ar }, Self::Array { element: b, rank: br }) => {
                ar == br && same(a, b)
            }
            (Self::Pointer(a), Self::Pointer(b)) | (Self::ByRef(a), Self::ByRef(b)) => same(a, b),
            (
                Self::Instantiation { definition: a, arguments: aa },
                Self::Instantiation { definition: b, arguments: ba },
            ) => a == b && aa.len() == ba.len() && aa.iter().zip(ba).all(|(l, r)| same(l, r)),
            _ => self == other,
        }
    }

    /// A predefined-type symbol.
    #[must_use]
    pub fn special(special: SpecialType) -> TypeSymbol {
        TypeSymbol::Special(special)
    }

    /// An array of `self`.
    #[must_use]
    pub fn into_array(self, rank: u32) -> TypeSymbol {
        TypeSymbol::Array {
            element: Box::new(self),
            rank,
        }
    }

    /// This symbol with a written-out `System` built-in folded to its special form:
    /// `System.Int32` written in source and the `int` keyword are ONE type (4.1.4),
    /// whether the built-in comes from a reference or from a corlib-style compilation's
    /// own `System` declarations. Every constructor of a named symbol folds through
    /// this, so the two spellings never diverge in comparisons.
    #[must_use]
    pub fn fold_builtin(self) -> TypeSymbol {
        if let TypeSymbol::Named(parts) = &self {
            if let [namespace, name] = &parts[..] {
                if let Some(special) = crate::reference::special_for_named(namespace, name) {
                    return TypeSymbol::Special(special);
                }
            }
        }
        self
    }

    /// Whether this is `void`.
    #[must_use]
    pub fn is_void(&self) -> bool {
        matches!(self, TypeSymbol::Special(SpecialType::Void))
    }

    /// Whether this is the error type (resolution failed).
    #[must_use]
    pub fn is_error(&self) -> bool {
        matches!(self, TypeSymbol::Error)
    }
}

/// Whether a definition and its arguments are `System.Nullable<T>` -- the type `T?` denotes
/// (11.4). One argument and the two-part `System.Nullable` name; the last part is unmangled here,
/// as [`TypeSymbol::Instantiation`] holds it everywhere.
#[must_use]
pub(crate) fn is_nullable(definition: &[Box<str>], arguments: &[TypeSymbol]) -> bool {
    arguments.len() == 1
        && matches!(definition, [namespace, name]
            if &**namespace == "System" && &**name == "Nullable")
}

/// Renders a type as C# SOURCE would spell it, for a diagnostic.
///
/// **THIS IS NOT THE CANONICAL INSTANTIATION SPELLING AND MUST NEVER BECOME IT.** An
/// instantiation has two strings and they are deliberately different
/// (the generics identity rule): the IDENTITY, which is
/// `` System.Collections.Generic.List`1[System.Int32] `` and exists to be unique, deterministic and
/// frozen; and the DISPLAY name, `List<int>`, which exists to match what the programmer wrote.
/// One string serving both forces a choice between a correctness key nobody may prettify and a
/// device carrying bracketed identities in its name table. `Display` is the second of the two.
///
/// The identity's rule is `lamella_aot::generics::TypeArg::spell`, and when the binder needs to
/// produce one it takes it from there rather than growing a second implementation here.
impl fmt::Display for TypeSymbol {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write_type(f, self, &|_| 0)
    }
}

/// Writes `ty` as C# source spells it, leaving out of each named or constructed type the leading
/// parts of its dotted name that `namespace_parts` counts as its namespace.
///
/// [`Display`](fmt::Display) leaves out none, which is the form a conversion's diagnostics quote
/// (`System.Collections.Generic.List<int>`). A member lookup's diagnostics quote a type without
/// its namespace but with every type it is nested in (`List<int>`, `Outer.Inner`), and they come
/// here with a count taken from the declarations. Type arguments are written the same way as the
/// type that carries them.
pub(crate) fn write_type(
    f: &mut dyn fmt::Write,
    ty: &TypeSymbol,
    namespace_parts: &dyn Fn(&TypeSymbol) -> usize,
) -> fmt::Result {
    match ty {
        TypeSymbol::Special(special) => f.write_str(special.keyword()),
        TypeSymbol::Parameter(parameter) => f.write_str(&parameter.name),
        TypeSymbol::Named(parts) => {
            let first = namespace_parts(ty).min(parts.len().saturating_sub(1));
            for (index, part) in parts.iter().enumerate().skip(first) {
                if index > first {
                    f.write_str(".")?;
                }
                f.write_str(part)?;
            }
            Ok(())
        }
        TypeSymbol::Instantiation {
            definition,
            arguments,
        } if is_nullable(definition, arguments) => {
            write_type(f, &arguments[0], namespace_parts)?;
            f.write_str("?")
        }
        TypeSymbol::Instantiation {
            definition,
            arguments,
        } => {
            let first = namespace_parts(ty).min(definition.len().saturating_sub(1));
            let mut taken = 0usize;
            for (index, part) in definition.iter().enumerate() {
                let own = if index + 1 == definition.len() {
                    arguments.len().saturating_sub(taken)
                } else {
                    crate::symbols::mangled_arity(part)
                };
                let end = taken.saturating_add(own).min(arguments.len());
                if index >= first {
                    if index > first {
                        f.write_str(".")?;
                    }
                    f.write_str(&crate::symbols::unmangled_type_name(part))?;
                    if taken < end {
                        f.write_str("<")?;
                        for (position, argument) in arguments[taken..end].iter().enumerate() {
                            if position > 0 {
                                f.write_str(", ")?;
                            }
                            write_type(f, argument, namespace_parts)?;
                        }
                        f.write_str(">")?;
                    }
                }
                taken = end;
            }
            Ok(())
        }
        TypeSymbol::Array { element, rank } => {
            write_type(f, element, namespace_parts)?;
            f.write_str("[")?;
            for _ in 1..*rank {
                f.write_str(",")?;
            }
            f.write_str("]")
        }
        TypeSymbol::Pointer(element) => {
            write_type(f, element, namespace_parts)?;
            f.write_str("*")
        }
        TypeSymbol::ByRef(element) => {
            f.write_str("ref ")?;
            write_type(f, element, namespace_parts)
        }
        TypeSymbol::Error => f.write_str("<error>"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::format;
    use alloc::string::ToString;

    fn named(parts: &[&str]) -> TypeSymbol {
        TypeSymbol::Named(parts.iter().map(|&p| p.into()).collect())
    }

    #[test]
    fn a_type_parameter_is_identified_by_its_declaration_and_position() {
        let owner = TypeParameterOwner::SourceType("Outer`1.Inner`2".into());
        let parameter = owner.parameter(1, "T");
        assert_eq!(parameter.to_string(), "T");
        assert_ne!(parameter, named(&["T"]));
        assert_eq!(parameter, owner.parameter(1, "Renamed"));
        assert_ne!(parameter, owner.parameter(2, "T"));
        let other = TypeParameterOwner::SourceType("Other`2".into());
        assert_ne!(parameter, other.parameter(1, "T"));

        let source_method = |unit, start| TypeParameterOwner::SourceMethod { unit, start };
        let method = source_method(0, 27);
        assert_ne!(method.parameter(1, "T"), parameter);
        assert_ne!(method.parameter(0, "T"), source_method(1, 27).parameter(0, "T"));
        assert_ne!(method.parameter(0, "T"), source_method(0, 121).parameter(0, "T"));

        let imported = |reference, table, row| TypeParameterOwner::Metadata {
            reference,
            declaration: lamella_token::Token::new(table, row),
        }.parameter(0, "T");
        use lamella_metadata::tables::table::{METHOD_DEF, TYPE_DEF};
        assert_ne!(imported(0, TYPE_DEF, 1), imported(0, METHOD_DEF, 1));
        assert_ne!(imported(0, METHOD_DEF, 1), imported(0, METHOD_DEF, 2));
        assert_ne!(imported(0, METHOD_DEF, 1), imported(1, METHOD_DEF, 1));
        assert_ne!(imported(0, METHOD_DEF, 1), method.parameter(0, "T"));
    }

    #[test]
    fn display_uses_keywords_and_dotted_names() {
        assert_eq!(TypeSymbol::special(SpecialType::Int32).to_string(), "int");
        assert_eq!(
            TypeSymbol::special(SpecialType::String).to_string(),
            "string"
        );
        assert_eq!(
            named(&["System", "IO", "Stream"]).to_string(),
            "System.IO.Stream"
        );
    }

    #[test]
    fn arrays_render_with_rank_commas() {
        let int_array = TypeSymbol::special(SpecialType::Int32).into_array(1);
        assert_eq!(int_array.to_string(), "int[]");
        let rank2 = TypeSymbol::special(SpecialType::Int32).into_array(2);
        assert_eq!(rank2.to_string(), "int[,]");
        let jagged = TypeSymbol::special(SpecialType::Int32)
            .into_array(1)
            .into_array(1);
        assert_eq!(format!("{jagged}"), "int[][]");
    }

    #[test]
    fn void_and_error_are_recognized() {
        assert!(TypeSymbol::special(SpecialType::Void).is_void());
        assert!(!TypeSymbol::special(SpecialType::Int32).is_void());
        assert!(TypeSymbol::Error.is_error());
    }
}

impl TypeSymbol {
    /// The type's name WITHOUT its namespace, as csc renders it in a handful of messages.
    ///
    ///
    /// Structural rather than string surgery: dropping everything before the last `.` would also
    /// cut into a type ARGUMENT (`Func<System.Guid, int>`), which is a different type's name.
    #[must_use]
    pub fn short_name(&self) -> alloc::string::String {
        use alloc::string::ToString;
        match self {
            TypeSymbol::Named(parts) => parts
                .last()
                .map_or_else(|| self.to_string(), |name| (**name).to_string()),
            TypeSymbol::Instantiation {
                definition,
                arguments,
            } => {
                let mut out = definition
                    .last()
                    .map_or_else(alloc::string::String::new, |name| (**name).to_string());
                out.push('<');
                for (index, argument) in arguments.iter().enumerate() {
                    if index > 0 {
                        out.push_str(", ");
                    }
                    out.push_str(&argument.to_string());
                }
                out.push('>');
                out
            }
            _ => self.to_string(),
        }
    }
}
