#![cfg_attr(not(test), no_std)]
#![forbid(unsafe_code)]

//! The closed generic instantiation set a program uses, and the canonical spelling that names
//! each instantiation.

extern crate alloc;

mod answers;
mod endless;
mod methods;
pub mod vectors;

pub use answers::{Answer, RowAt, TypeAt};
pub use methods::{CYCLE_DEPTH, Callee, Closed, MethodInstantiation, Roots, Seam, Unanswered};

use alloc::borrow::ToOwned;
use alloc::boxed::Box;
use alloc::collections::{BTreeMap, BTreeSet, VecDeque};
use alloc::format;
use alloc::rc::Rc;
use alloc::string::String;
use alloc::vec::Vec;
use core::cell::RefCell;

use lamella_cil::Operand;
use lamella_ir::TypeHandle;
use lamella_metadata::signature::element;
use lamella_metadata::tables::table;
use lamella_metadata::{
    Assembly, Method, MethodSig, SigType, TypeDef, exception_tag_for_name, fnv1a32, parse_local_vars, parse_method,
    parse_method_spec,
};
use lamella_token::Token;

use lamella_metadata::signature::element_byte as sig_element_byte;

use methods::{MOST_LEVELS, method_name, nests_too_deep};

/// A backstop on the recursion depth of the closure walk. It is NOT the refusal criterion --
/// [`Refusal::GrowthOnCycle`] is, and a bare depth cap is explicitly not equivalent to it, because a
/// cap rejects legal programs that merely nest deeply. Growth-on-a-cycle fires at the first strictly
/// deeper revisit, and the finite case's path is bounded by the number of distinct instantiations,
/// so this is unreachable unless the walk itself is wrong. It exists so a walk bug is a named
/// refusal instead of a blown stack. [`Program::closed`] has no such limit: its walk does not call
/// itself, and [`CYCLE_DEPTH`] ends a way that has no end.
const PATH_BACKSTOP: usize = 128;

/// A type as a monomorphizer must see it: a tree, with generic definitions named rather than
/// tokenized.
///
/// **NAMES, NOT TOKENS, AND THAT IS THE POINT.** A metadata token is meaningful only inside its
/// own assembly, so the same token number in a program and in its corlib are different types. The
/// canonical name is the only identity that survives the assembly boundary -- which is the same
/// reason it is the interface tag's spelling, and the reason it is this set's key.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub enum TypeArg {
    /// A built-in element type carried as its ECMA-335 element byte (II.23.1.16) -- `I4`, `STRING`,
    /// `OBJECT`, `I`, `TYPEDBYREF` and the rest of the payload-free bytes.
    Primitive(u8),
    /// A named non-generic type: `CLASS` or `VALUETYPE` followed by a `TypeDefOrRef`.
    Named {
        /// The type's full name, nested chain and namespace included.
        name: Box<str>,
        /// Whether it was spelled `VALUETYPE` rather than `CLASS`.
        value_type: bool,
    },
    /// A constructed generic type: `GENERICINST (CLASS|VALUETYPE) <TypeDefOrRef> GenArgCount Type*`.
    Instance {
        /// The generic definition's full name, backtick arity included (`` List`1 ``).
        definition: Box<str>,
        /// Whether the definition is a value type.
        value_type: bool,
        /// The type arguments, in declaration order.
        arguments: Vec<TypeArg>,
    },
    /// `!n` -- a type parameter of the enclosing TYPE.
    Var(u32),
    /// `!!n` -- a type parameter of the enclosing METHOD.
    MVar(u32),
    /// `T[]`.
    SzArray(Box<TypeArg>),
    /// `T[,]` and wider. The bounds and sizes a signature may carry do not name a type, so only the
    /// rank is kept.
    Array {
        /// The element type.
        element: Box<TypeArg>,
        /// The number of dimensions.
        rank: u32,
    },
    /// `T*`.
    Pointer(Box<TypeArg>),
    /// `ref T`.
    ByRef(Box<TypeArg>),
}

impl TypeArg {
    /// The primitive represented by a full type name in reflection metadata.
    #[must_use]
    pub fn primitive(name: &str) -> Option<Self> {
        (element::VOID..=element::OBJECT)
            .find(|&byte| name != "?" && primitive_name(byte) == name)
            .map(Self::Primitive)
    }

    /// Whether this type mentions no type parameter anywhere inside it -- the property that makes an
    /// instantiation emittable.
    #[must_use]
    pub fn is_closed(&self) -> bool {
        match self {
            TypeArg::Var(_) | TypeArg::MVar(_) => false,
            TypeArg::Primitive(_) | TypeArg::Named { .. } => true,
            TypeArg::Instance { arguments, .. } => arguments.iter().all(TypeArg::is_closed),
            TypeArg::SzArray(inner)
            | TypeArg::Array { element: inner, .. }
            | TypeArg::Pointer(inner)
            | TypeArg::ByRef(inner) => inner.is_closed(),
        }
    }

    /// The type-argument NESTING depth: 0 for a leaf, and one more than its deepest argument for an
    /// instantiation. This is the quantity the growth-on-a-cycle criterion compares, so
    /// `C<C<int>>` (2) is deeper than `C<int>` (1) while `C<int>` and `C<string>` are equal.
    #[must_use]
    pub fn depth(&self) -> u32 {
        match self {
            TypeArg::Primitive(_)
            | TypeArg::Named { .. }
            | TypeArg::Var(_)
            | TypeArg::MVar(_) => 0,
            TypeArg::Instance { arguments, .. } => {
                1 + arguments.iter().map(TypeArg::depth).max().unwrap_or(0)
            }
            TypeArg::SzArray(inner)
            | TypeArg::Array { element: inner, .. }
            | TypeArg::Pointer(inner)
            | TypeArg::ByRef(inner) => inner.depth(),
        }
    }

    /// [`depth`](Self::depth), with each array, pointer and reference around a type a level as well, so
    /// that `T[]` is deeper than `T`.
    fn levels(&self) -> u32 {
        match self {
            TypeArg::Primitive(_)
            | TypeArg::Named { .. }
            | TypeArg::Var(_)
            | TypeArg::MVar(_) => 0,
            TypeArg::Instance { arguments, .. } => {
                1 + arguments.iter().map(TypeArg::levels).max().unwrap_or(0)
            }
            TypeArg::SzArray(inner)
            | TypeArg::Array { element: inner, .. }
            | TypeArg::Pointer(inner)
            | TypeArg::ByRef(inner) => 1 + inner.levels(),
        }
    }

    /// Whether a value of this type is a reference to an object. Of a type parameter it is not known, and this says no.
    fn is_reference_type(&self) -> bool {
        match self {
            TypeArg::Primitive(byte) => matches!(*byte, element::STRING | element::OBJECT),
            TypeArg::Named { value_type, .. } | TypeArg::Instance { value_type, .. } => !value_type,
            TypeArg::SzArray(_) | TypeArg::Array { .. } => true,
            TypeArg::Var(_) | TypeArg::MVar(_) | TypeArg::Pointer(_) | TypeArg::ByRef(_) => false,
        }
    }

    /// This type with `!n` replaced by `type_args[n]` and `!!n` by `method_args[n]`.
    ///
    /// `None` when a parameter number has no argument -- a signature referring to `!3` of a
    /// two-parameter type is not something to substitute a default into. That is the same rule the
    /// undecodable-signature guard follows: a refusal a caller maps to a default is not a refusal.
    #[must_use]
    pub fn substitute(&self, type_args: &[TypeArg], method_args: &[TypeArg]) -> Option<TypeArg> {
        Some(match self {
            TypeArg::Var(n) => type_args.get(*n as usize)?.clone(),
            TypeArg::MVar(n) => method_args.get(*n as usize)?.clone(),
            TypeArg::Primitive(_) | TypeArg::Named { .. } => self.clone(),
            TypeArg::Instance {
                definition,
                value_type,
                arguments,
            } => TypeArg::Instance {
                definition: definition.clone(),
                value_type: *value_type,
                arguments: arguments
                    .iter()
                    .map(|argument| argument.substitute(type_args, method_args))
                    .collect::<Option<Vec<_>>>()?,
            },
            TypeArg::SzArray(inner) => {
                TypeArg::SzArray(Box::new(inner.substitute(type_args, method_args)?))
            }
            TypeArg::Array { element, rank } => TypeArg::Array {
                element: Box::new(element.substitute(type_args, method_args)?),
                rank: *rank,
            },
            TypeArg::Pointer(inner) => {
                TypeArg::Pointer(Box::new(inner.substitute(type_args, method_args)?))
            }
            TypeArg::ByRef(inner) => {
                TypeArg::ByRef(Box::new(inner.substitute(type_args, method_args)?))
            }
        })
    }

    /// The canonical spelling of this type, appended to `out`.
    ///
    /// See the module documentation for the shape and where it came from. An open type spells its
    /// parameter as `!n` / `!!n`, which is deliberately NOT a legal instantiation name -- an open
    /// type never reaches the tag, and a spelling that silently looked closed would be the shape
    /// that puts two types under one tag.
    pub fn spell(&self, out: &mut String) {
        match self {
            TypeArg::Primitive(byte) => out.push_str(primitive_name(*byte)),
            TypeArg::Named { name, .. } => out.push_str(name),
            TypeArg::Instance {
                definition,
                arguments,
                ..
            } => {
                out.push_str(definition);
                out.push('[');
                for (index, argument) in arguments.iter().enumerate() {
                    if index > 0 {
                        out.push(',');
                    }
                    argument.spell(out);
                }
                out.push(']');
            }
            TypeArg::Var(n) => out.push_str(&format!("!{n}")),
            TypeArg::MVar(n) => out.push_str(&format!("!!{n}")),
            TypeArg::SzArray(inner) => {
                inner.spell(out);
                out.push_str("[]");
            }
            TypeArg::Array { element, rank } => {
                element.spell(out);
                out.push('[');
                for _ in 1..*rank {
                    out.push(',');
                }
                out.push(']');
            }
            TypeArg::Pointer(inner) => {
                inner.spell(out);
                out.push('*');
            }
            TypeArg::ByRef(inner) => {
                inner.spell(out);
                out.push('&');
            }
        }
    }

    /// The canonical spelling of this type as an owned string -- [`spell`](Self::spell) for a caller
    /// that wants the whole name rather than a piece of one.
    #[must_use]
    pub fn name(&self) -> String {
        let mut out = String::new();
        self.spell(&mut out);
        out
    }

    /// The same type with `name` of each full name in it, a generic type's definition included.
    fn renamed(&self, name: &dyn Fn(&str) -> Box<str>) -> TypeArg {
        let within = |inner: &TypeArg| Box::new(inner.renamed(name));
        match self {
            TypeArg::Named { name: full, value_type } => TypeArg::Named {
                name: name(full),
                value_type: *value_type,
            },
            TypeArg::Instance {
                definition,
                value_type,
                arguments,
            } => TypeArg::Instance {
                definition: name(definition),
                value_type: *value_type,
                arguments: arguments.iter().map(|argument| argument.renamed(name)).collect(),
            },
            TypeArg::SzArray(inner) => TypeArg::SzArray(within(inner)),
            TypeArg::Array { element, rank } => TypeArg::Array {
                element: within(element),
                rank: *rank,
            },
            TypeArg::Pointer(inner) => TypeArg::Pointer(within(inner)),
            TypeArg::ByRef(inner) => TypeArg::ByRef(within(inner)),
            TypeArg::Primitive(_) | TypeArg::Var(_) | TypeArg::MVar(_) => self.clone(),
        }
    }
}

/// The table byte a SYNTHESIZED instantiation's [`TypeHandle`] rides.
///
/// A handle is `TypeHandle(token.0)` -- a table byte over a row -- and an instantiation has no
/// metadata row at all (the resolver reads a READ-ONLY `Assembly`), so it takes a byte no type
/// table occupies and carries a value derived from its NAME instead of a row number.
///
/// **THE BYTE IS ALLOCATED IN `lamella-ir` AND RE-EXPORTED HERE, NOT DECLARED HERE.** The handle
/// space is shared with every front end that mints a synthesized identity, so a byte chosen against
/// this tier's view of it is a byte chosen against half the population -- which is how an
/// instantiation and a front-end synthesized array came to share `0x04`, and a descriptor is
/// deduplicated BY HANDLE.
///
/// **AND THE CEILING THAT ARGUMENT WAS MADE AGAINST WAS NEVER REAL:** the
/// handle space is ALREADY past bit 27 -- a TypeSpec handle is table byte `0x1B` and sets bits 28 and
/// 27, in every rank-N array in shipping code, with both backends correct anyway. So `0x04` was not
/// chosen from a full space; it was chosen against a stale census.
pub use lamella_ir::INSTANTIATION_HANDLE_TABLE;

/// The handle for the instantiation spelled `name`.
///
/// **DERIVED FROM THE NAME, BECAUSE THE NAME IS THE IDENTITY AND A ROW NUMBER IS NOT.** The same
/// instantiation named from a program and from a library must get the SAME handle, or the two
/// assemblies emit two descriptors for one type and `o is Box<int>` stops working across the
/// boundary. A per-assembly row number cannot do that; the canonical spelling can, because it is
/// already the thing both sides agree on.
///
/// **AND 24 BITS OF HASH CAN COLLIDE, SO A COLLISION IS A REFUSAL RATHER THAN A RISK.** Two
/// distinct instantiations sharing a handle share a DESCRIPTOR -- two types under one tag, which is
/// the precise failure the by-name rule exists to prevent, arriving through the allocator instead
/// of through a cast. [`Program::instantiations`] checks the whole set and refuses by name; see
/// [`Refusal::HandleCollision`].
///
/// **The check protects a build that RUNS THE COLLECTOR.** Emission does not run it yet, so a
/// build that mints a handle through `lamella_aot::resolver` alone is currently unchecked. That is a
/// named gap, not a silent one, and it closes when the collector joins the build path.
#[must_use]
pub fn instantiation_handle(name: &str) -> TypeHandle {
    TypeHandle((INSTANTIATION_HANDLE_TABLE << 24) | (exception_tag_for_name("", name) & 0x00ff_ffff))
}

/// `ty` with `!n` replaced by `arguments[n]`, as a [`SigType`] rather than a [`TypeArg`].
///
/// # Why this exists beside [`TypeArg::substitute`], which does the same thing to a different type
///
/// [`TypeArg`] is the SET's currency: name-keyed, assembly-independent, built to be an identity.
/// `SigType` is the LAYOUT's currency -- it is what `layout_value_type` sizes, and sizing is where
/// substitution has to happen for an instantiation to have a shape at all. Converting a `TypeArg`
/// back to a `SigType` is not possible without inventing tokens, so the two directions are separate
/// functions over separate types rather than one function with a conversion in it.
///
/// **A METHOD parameter (`!!n`) resolves from the METHOD's arguments, which are a separate list.**
/// This form passes an empty one, so every `!!n` answers `None` here exactly as it always has --
/// see [`substitute_sig_with`] for why that is now a consequence of the rule rather than a rule of
/// its own.
///
/// `None` when a parameter number has no argument, for the same reason
/// [`TypeArg::substitute`] refuses: a signature naming `!3` of a two-parameter type is not something
/// to substitute a default into.
#[must_use]
pub fn substitute_sig(ty: &SigType, arguments: &[SigType]) -> Option<SigType> {
    substitute_sig_with(ty, arguments, &[])
}

/// `ty` with `!n` replaced from `type_arguments` and `!!n` from `method_arguments`.
///
/// **TWO LISTS, BECAUSE THERE ARE TWO AXES AND ECMA-335 SPELLS THEM WITH DIFFERENT BYTES.** A
/// TYPE's arguments come from the `TypeSpec` naming the instantiation; a generic METHOD's come from
/// a `MethodSpec` AT THE CALL SITE, and no amount of looking at the enclosing type will produce
/// them. Collapsing the two into one list would make `Pick<int>` inside `Box<string>` resolve `!!0`
/// to `string`, which is a wrong answer rather than a missing one.
///
/// **THE OLD UNCONDITIONAL `!!n` REFUSAL SURVIVES AS A CONSEQUENCE, NOT AS A SPECIAL CASE.** The
/// type axis calls [`substitute_sig`], which passes an EMPTY method list, so `method_arguments.get`
/// answers `None` for every `!!n` exactly as the hard-coded arm did. That is deliberate: the runtime
/// tier reached the same arrangement independently in its own loader, and having the two tiers agree
/// by construction is worth more than either being clever.
///
/// **Silently leaving `!!0` in place is the failure this refuses.** It would produce a type that
/// looks closed and is not, and it would then be laid out as whatever the layout code makes of an
/// unresolved parameter -- a size and a trace map invented from nothing.
#[must_use]
pub fn substitute_sig_with(
    ty: &SigType,
    type_arguments: &[SigType],
    method_arguments: &[SigType],
) -> Option<SigType> {
    let recur = |inner: &SigType| substitute_sig_with(inner, type_arguments, method_arguments);
    Some(match ty {
        SigType::Var(number) => type_arguments.get(*number as usize)?.clone(),
        SigType::MVar(number) => method_arguments.get(*number as usize)?.clone(),
        SigType::GenericInst {
            definition,
            arguments: inner,
        } => SigType::GenericInst {
            definition: Box::new(recur(definition)?),
            arguments: inner.iter().map(recur).collect::<Option<Vec<_>>>()?,
        },
        SigType::Pointer(inner) => SigType::Pointer(Box::new(recur(inner)?)),
        SigType::ByRef(inner) => SigType::ByRef(Box::new(recur(inner)?)),
        SigType::SzArray(inner) => SigType::SzArray(Box::new(recur(inner)?)),
        SigType::Array { element, rank } => SigType::Array {
            element: Box::new(recur(element)?),
            rank: *rank,
        },
        other => other.clone(),
    })
}

/// Converts a decoded [`SigType`] into a [`TypeArg`], resolving every token to a NAME.
///
/// **THIS IS WHERE THE TIER'S IDENTITY CHANGES FROM A TOKEN TO A NAME, AND IT IS THE WHOLE REASON
/// [`TypeArg`] EXISTS RATHER THAN `SigType` BEING USED DIRECTLY.** A token is meaningful only inside
/// its own assembly, so `SigType::Class(0x01000004)` from a program and the same number from its
/// corlib are different types. The canonical name is the only identity that survives the assembly
/// boundary -- which is also why it is the interface tag's spelling and the instantiation set's key.
///
/// It takes ONE assembly because that is all it needs: a `TypeRef` row carries its own namespace and
/// name, so naming never requires the defining assembly to be loaded.
pub fn sig_to_type_arg(assembly: &Assembly<'_>, ty: &SigType) -> Result<TypeArg, Refusal> {
    type_arg_naming(assembly, ty, &|token| type_def_full_name(assembly, token))
}

/// [`sig_to_type_arg`] with `name` saying what the type at a `TypeDef` or `TypeRef` row of `assembly` is
/// called.
fn type_arg_naming(
    assembly: &Assembly<'_>,
    ty: &SigType,
    name: &dyn Fn(Token) -> Option<String>,
) -> Result<TypeArg, Refusal> {
    let recur = |inner: &SigType| type_arg_naming(assembly, inner, name);
    let named = |token: Token| -> Result<Box<str>, Refusal> {
        name(token)
            .map(String::into_boxed_str)
            .ok_or_else(|| undecodable("type name"))
    };
    Ok(match ty {
        SigType::Var(number) => TypeArg::Var(*number),
        SigType::MVar(number) => TypeArg::MVar(*number),
        SigType::GenericInst {
            definition,
            arguments,
        } => {
            let (token, value_type) = match definition.as_ref() {
                SigType::Class(token) => (*token, false),
                SigType::ValueType(token) => (*token, true),
                _ => return Err(undecodable("GenericInst definition")),
            };
            let mut decoded = Vec::new();
            for argument in arguments {
                decoded.push(recur(argument)?);
            }
            TypeArg::Instance {
                definition: named(token)?,
                value_type,
                arguments: decoded,
            }
        }
        SigType::Class(token) | SigType::ValueType(token) => {
            if token.table() == table::TYPE_SPEC {
                let sig = assembly
                    .type_spec_signature(*token)
                    .ok_or_else(|| undecodable("TypeSpec"))?;
                recur(&sig)?
            } else {
                TypeArg::Named {
                    name: named(*token)?,
                    value_type: matches!(ty, SigType::ValueType(_)),
                }
            }
        }
        SigType::Pointer(inner) => TypeArg::Pointer(Box::new(recur(inner)?)),
        SigType::ByRef(inner) => TypeArg::ByRef(Box::new(recur(inner)?)),
        SigType::SzArray(inner) => TypeArg::SzArray(Box::new(recur(inner)?)),
        SigType::Array { element, rank } => TypeArg::Array {
            element: Box::new(recur(element)?),
            rank: *rank,
        },
        other => TypeArg::Primitive(sig_element_byte(other)),
    })
}

/// The INVERSE of [`sig_to_type_arg`]: a name-keyed [`TypeArg`] back to a signature the assembly
/// being lowered could have written itself.
///
/// **RESOLVING A NAME IS NOT INVENTING A TOKEN, AND THAT DISTINCTION IS THE WHOLE REASON THIS IS
/// SOUND.** The closure walk hands back NAMES, because a token means nothing outside the assembly
/// that issued it. This looks each name up in `tokens` -- an index of the target assembly's OWN
/// `TypeDef` and `TypeRef` rows -- and takes the token that assembly ALREADY HAS. A `List<Alpha>`
/// closes over `ListEnumerator<Alpha>`; `Alpha` is the program's own type at the program's own row,
/// so the signature this builds is one the program could have spelled.
///
/// `None` the moment a part cannot be expressed -- an unresolvable name, or a `!n`/`!!n`, which is
/// an OPEN type and names no instantiation at all. Declining is the safe direction: the caller
/// leaves the call site refused rather than putting a fabricated type in an image.
///
/// A primitive carries no token anywhere (`int`, `string`, `object` are element BYTES, II.23.1.16),
/// which is why the whole BCL case -- `List<int>`, `EqualityComparer<int>` -- needs no `tokens`
/// entry at all.
pub fn type_arg_to_sig(
    argument: &TypeArg,
    tokens: &BTreeMap<String, Token>,
) -> Option<SigType> {
    let named = |name: &str, value_type: bool| -> Option<Token> {
        let _ = value_type;
        tokens.get(name).copied()
    };
    match argument {
        TypeArg::Primitive(byte) => lamella_metadata::signature::payload_free_sig(*byte),
        TypeArg::Named { name, value_type } => {
            let token = named(name, *value_type)?;
            Some(if *value_type {
                SigType::ValueType(token)
            } else {
                SigType::Class(token)
            })
        }
        TypeArg::Instance {
            definition,
            value_type,
            arguments,
        } => {
            let token = named(definition, *value_type)?;
            let inner: Option<Vec<SigType>> = arguments
                .iter()
                .map(|a| type_arg_to_sig(a, tokens))
                .collect();
            Some(SigType::GenericInst {
                definition: Box::new(if *value_type {
                    SigType::ValueType(token)
                } else {
                    SigType::Class(token)
                }),
                arguments: inner?,
            })
        }
        TypeArg::SzArray(element) => Some(SigType::SzArray(Box::new(type_arg_to_sig(
            element, tokens,
        )?))),
        TypeArg::Array { element, rank } => Some(SigType::Array {
            element: Box::new(type_arg_to_sig(element, tokens)?),
            rank: *rank,
        }),
        TypeArg::Var(_) | TypeArg::MVar(_) => None,
        // Neither may be a type argument (ECMA-335 6th ed II.9.4).
        TypeArg::Pointer(_) | TypeArg::ByRef(_) => None,
    }
}

/// The canonical spelling of a `SigType`, through [`TypeArg::spell`].
///
/// It exists so a caller holding a `SigType` never formats one itself. **A second spelling of a
/// frozen identity is the hazard this prevents** -- two implementations that agree today and
/// diverge on the first nested or array argument.
#[must_use]
pub fn spell_sig(assembly: &Assembly<'_>, ty: &SigType) -> Option<String> {
    sig_to_type_arg(assembly, ty).ok().map(|arg| arg.name())
}

/// A method's signature as a call in one assembly and the method in another have it in common: the generic (uninstantiated) signature
/// by which a member of a constructed type is named (ECMA-335 6th ed II.9.8), with each type by its canonical name.
///
/// A type's token is a row of the assembly that wrote it, so the tokens of the two never compare. And the result belongs to the
/// signature: `op_Explicit` can be declared once for each type that an operand converts to (I.10.2, CLS Rule 38).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SpelledSignature {
    /// How many type parameters the method has itself.
    arity: u32,
    /// Whether it is called on an object.
    has_this: bool,
    /// Whether it takes a list of arguments of any number (ECMA-335 6th ed II.23.2.3).
    is_vararg: bool,
    /// The type of the result, then those of the parameters. A type parameter is spelled by its number.
    types: Vec<String>,
}

impl SpelledSignature {
    /// `signature`, whose tokens are rows of `assembly`. `None` when a type in it has no name.
    #[must_use]
    pub fn of(assembly: &Assembly<'_>, signature: &MethodSig) -> Option<SpelledSignature> {
        Self::spelled_by(signature, |ty| spell_sig(assembly, ty))
    }

    /// `signature` with each of its types as `name` spells it.
    fn spelled_by(
        signature: &MethodSig,
        name: impl Fn(&SigType) -> Option<String>,
    ) -> Option<SpelledSignature> {
        let own = signature.sentinel_index.unwrap_or(signature.parameters.len());
        Some(SpelledSignature {
            arity: signature.generic_param_count,
            has_this: signature.has_this,
            is_vararg: signature.is_vararg,
            types: core::iter::once(&signature.return_type)
                .chain(signature.parameters.iter().take(own))
                .map(name)
                .collect::<Option<_>>()?,
        })
    }
}

/// Whether `one` and `other`, signatures that are spelled alike ([`SpelledSignature`]), have the same types. `same` says it of two rows, one of each
/// signature's assembly.
///
/// Two libraries can each show a type of one full name, and a class can have an overload for either (ECMA-335 6th ed I.8.5.2). Their signatures
/// are spelled alike, and only what their rows mean tells them apart.
#[must_use]
pub fn same_types(one: &MethodSig, other: &MethodSig, same: &dyn Fn(Token, Token) -> bool) -> bool {
    fn alike(one: &SigType, other: &SigType, same: &dyn Fn(Token, Token) -> bool) -> bool {
        match (one, other) {
            (SigType::Class(one) | SigType::ValueType(one), SigType::Class(other) | SigType::ValueType(other)) => {
                same(*one, *other)
            }
            (
                SigType::GenericInst { definition: one, arguments: given },
                SigType::GenericInst { definition: other, arguments: also },
            ) => alike(one, other, same) && given.iter().zip(also).all(|(one, other)| alike(one, other, same)),
            (SigType::SzArray(one), SigType::SzArray(other))
            | (SigType::Array { element: one, .. }, SigType::Array { element: other, .. })
            | (SigType::Pointer(one), SigType::Pointer(other))
            | (SigType::ByRef(one), SigType::ByRef(other)) => alike(one, other, same),
            _ => true,
        }
    }
    alike(&one.return_type, &other.return_type, same)
        && one.parameters.iter().zip(&other.parameters).all(|(one, other)| alike(one, other, same))
}

/// The method of `type_def`, a type of `declaring`, that a reference written in `caller` names by `name` and `signature`
/// (ECMA-335 6th ed II.22.25). `None` when the type declares none. `same` says whether a type row of `caller` and one of `declaring` mean one type, and
/// is asked only where the type has several methods whose signatures are spelled alike ([`same_types`]).
#[must_use]
pub fn member_named<'a>(
    declaring: &Assembly<'a>,
    type_def: &TypeDef<'a>,
    caller: &Assembly<'_>,
    name: &str,
    signature: &MethodSig,
    same: &dyn Fn(Token, Token) -> bool,
) -> Option<Method<'a>> {
    let wanted = SpelledSignature::of(caller, signature)?;
    let mut alike = type_def.methods().filter(|candidate| {
        candidate.name() == Some(name)
            && candidate.signature().is_some_and(|declared| {
                SpelledSignature::of(declaring, &declared).as_ref() == Some(&wanted)
            })
    });
    let first = alike.next()?;
    let Some(second) = alike.next() else {
        return Some(first);
    };
    let means = |method: &Method<'a>| method.signature().is_some_and(|declared| same_types(signature, &declared, same));
    [first, second].into_iter().chain(alike).find(means)
}

/// The canonical spelling of an OPEN signature whose `!n` are filled from a DIFFERENT assembly --
/// the one shape where a definition and its type arguments are written in two different worlds.
///
/// **A MONOMORPHIZED BODY DECLARED NEXT DOOR IS THE CASE.** Its CIL is the OWNER's, so a `TypeSpec`
/// in it names the owner's definition; the instantiation's type arguments are the CALLER's, because
/// the caller is what spelled the instantiation. Substituting first and spelling second reads BOTH
/// through one assembly, and whichever one is wrong gets a name out of the other's tables -- a real,
/// unrelated type, and a lookup that misses or, worse, hits.
///
/// So each side is decoded in its own world FIRST and composed after: `definition` through
/// `definition_assembly`, every argument through `argument_assembly`, then substituted. It is
/// [`spell_sig`] for the ordinary one-world case and stays that, byte for byte, when the two
/// assemblies are the same.
///
/// `None` when either side does not decode, which is [`spell_sig`]'s own refusal rather than a
/// second rule: a spelling that cannot be produced exactly must not be produced approximately.
#[must_use]
pub fn spell_sig_across(
    definition_assembly: &Assembly<'_>,
    argument_assembly: &Assembly<'_>,
    open: &SigType,
    arguments: &[SigType],
) -> Option<String> {
    spell_sig_across_with_methods(definition_assembly, argument_assembly, open, arguments, &[])
}

/// [`spell_sig_across`] inside a generic METHOD's body as well, where the signature can also hold
/// the method's own parameters: `!!n` is filled from `method_arguments` as `!n` is from
/// `type_arguments`, both decoded in `argument_assembly`. `Holder<T>.Count` read in `Note<T>`'s body
/// is `Holder`1[!!0]`, and with no method arguments it spells nothing.
#[must_use]
pub fn spell_sig_across_with_methods(
    definition_assembly: &Assembly<'_>,
    argument_assembly: &Assembly<'_>,
    open: &SigType,
    type_arguments: &[SigType],
    method_arguments: &[SigType],
) -> Option<String> {
    let definition = sig_to_type_arg(definition_assembly, open).ok()?;
    let decode = |arguments: &[SigType]| -> Option<Vec<TypeArg>> {
        arguments
            .iter()
            .map(|argument| sig_to_type_arg(argument_assembly, argument).ok())
            .collect()
    };
    Some(
        definition
            .substitute(&decode(type_arguments)?, &decode(method_arguments)?)?
            .name(),
    )
}

/// Whether a signature instantiates a VALUE type -- `Holder<int>`, never `List<int>`.
///
/// **ONE PREDICATE, BECAUSE TWO SITES REFUSE ON IT AND THEY MUST REFUSE ON THE SAME SHAPE.** The
/// AOT types a method's slots twice -- once in the resolver, for what a diagnostic reads, and once
/// inline in the build, for what the image is emitted from -- and each has to reject this shape.
/// Written out at both, they are two hand-kept-in-step arms, which is exactly the arrangement that
/// let the defect sit: the pair already carried *"must stay in step"* comments and had drifted
/// anyway.
///
/// The distinction is not cosmetic. An instantiation of a CLASS is an object reference whatever its
/// arguments are, so it is answerable with no layout at all. An instantiation of a VALUE type
/// carries a SIZE and a trace map that only the substituted layout can supply -- so wherever that
/// layout cannot be computed exactly, the honest answer is a refusal rather than a guess one field
/// wide.
///
/// Keyed POSITIVELY on `ValueType`, not as "anything that is not a `Class`". `GENERICINST` is
/// followed by exactly one of those two element bytes (ECMA-335 II.23.2.12), so the two readings
/// agree on every well-formed blob -- and on a malformed one the positive form leaves behavior
/// where it is instead of turning a decoding gap into a build failure.
#[must_use]
pub fn is_value_type_instantiation(ty: &SigType) -> bool {
    matches!(ty, SigType::GenericInst { definition, .. } if matches!(**definition, SigType::ValueType(_)))
}

/// Whether a closed type NAMES a type -- carries a `Class` or `ValueType` token anywhere in its
/// spelling -- where a primitive, `string` or `object` is spelled by a signature byte and carries
/// none.
///
/// A token means something only in the assembly that wrote it, so a type argument that carries one
/// cannot be read in the tables of a different assembly. The question is asked STRUCTURALLY rather
/// than by listing the safe cases: every composite spelling is token-bearing exactly when one of its
/// parts is. A list of primitives would go quiet the day a new primitive `SigType` is added; this
/// does not.
#[must_use]
pub fn names_a_type(sig: &SigType) -> bool {
    match sig {
        SigType::Class(_) | SigType::ValueType(_) => true,
        SigType::SzArray(element) | SigType::ByRef(element) | SigType::Pointer(element) => {
            names_a_type(element)
        }
        SigType::Array { element, .. } => names_a_type(element),
        SigType::GenericInst {
            definition,
            arguments,
        } => names_a_type(definition) || arguments.iter().any(names_a_type),
        _ => false,
    }
}

/// The type arguments a `TypeSpec` token instantiates its definition with, and the definition's own
/// name -- the pair a caller needs to find the definition and substitute into it.
///
/// `None` when the token is not a `TypeSpec`, or its blob is not a `GENERICINST` (an array or
/// pointer `TypeSpec` is a perfectly ordinary thing that this is simply not about).
#[must_use]
pub fn instantiation_of(assembly: &Assembly<'_>, token: Token) -> Option<(String, Vec<SigType>)> {
    let SigType::GenericInst {
        definition,
        arguments,
    } = assembly.type_spec_signature(token)?
    else {
        return None;
    };
    let definition_token = match definition.as_ref() {
        SigType::Class(token) | SigType::ValueType(token) => *token,
        _ => return None,
    };
    Some((type_def_full_name(assembly, definition_token)?, arguments))
}

/// A fingerprint of the SPELLING RULE, so two artifacts built at different times can tell whether
/// they agree about what an instantiation is called.
///
/// # Why this exists, and why a version NUMBER would not do
///
/// The interpreter's loader interns a type by `(namespace, name)`, which is what lets a baked image
/// and a separately-loaded PE share one identity space. It also means that **if the two sides spell
/// `List<int>` differently by one character, they are two types where there should be one** -- a
/// cast that fails, a static field that exists twice, an `is` that answers wrong. Today one codebase
/// produces both sides so the agreement is accidental; the moment a device baked by one toolchain
/// loads a PE instantiated by another, the spelling is a WIRE CONTRACT.
///
/// **IT IS DERIVED, NOT DECLARED, AND THAT IS THE WHOLE POINT.** A hand-maintained
/// `SPELLING_VERSION` constant is a twin of the thing it describes, and this project has already
/// been bitten by a hand-maintained twin drifting from its original. This hashes what the rule
/// actually PRODUCES over a corpus with one entry per clause of the rule, so **changing a separator,
/// an argument order, an arity suffix, a nesting join, a compound suffix or a primitive's BCL name
/// moves the fingerprint whether or not anyone remembers to bump it.** Forgetting is not available.
///
/// **The corpus below is the specification.** A clause with no entry here is a clause this
/// fingerprint does not cover, so an addition to the rule needs a matching addition to the corpus --
/// [`tests::the_spelling_rule_fingerprint_is_pinned`] fails loudly when the value moves, which is
/// the prompt to check that the move was intended and to say so where consumers can see it.
#[must_use]
pub fn spelling_rule_fingerprint() -> u32 {
    let named = |name: &str| TypeArg::Named {
        name: name.to_owned().into_boxed_str(),
        value_type: false,
    };
    let instance = |definition: &str, arguments: Vec<TypeArg>| TypeArg::Instance {
        definition: definition.to_owned().into_boxed_str(),
        value_type: false,
        arguments,
    };
    let int = TypeArg::Primitive(element::I4);
    let corpus = alloc::vec![
        instance("N.List`1", alloc::vec![int.clone()]),
        instance(
            "N.Pair`2",
            alloc::vec![int.clone(), TypeArg::Primitive(element::STRING)]
        ),
        instance("N.List`1", alloc::vec![instance("N.List`1", alloc::vec![int.clone()])]),
        instance("N.Outer`1+Inner`1", alloc::vec![int.clone(), named("N.Foo")]),
        instance("N.List`1", alloc::vec![TypeArg::SzArray(Box::new(int.clone()))]),
        instance(
            "N.List`1",
            alloc::vec![TypeArg::Array {
                element: Box::new(int.clone()),
                rank: 3
            }]
        ),
        instance("N.List`1", alloc::vec![TypeArg::Pointer(Box::new(int.clone()))]),
        instance("N.List`1", alloc::vec![TypeArg::ByRef(Box::new(int.clone()))]),
        instance("N.List`1", alloc::vec![named("N.Foo")]),
        instance("N.List`1", alloc::vec![named("N.Bar")]),
        instance("N.List`1", alloc::vec![TypeArg::Var(0)]),
        instance("N.List`1", alloc::vec![TypeArg::MVar(0)]),
    ];
    let mut hash = 0x811c_9dc5u32;
    for entry in &corpus {
        hash = fnv1a32(hash, entry.name().as_bytes());
        hash = fnv1a32(hash, b"\n");
    }
    for byte in 0x01..=0x20u8 {
        hash = fnv1a32(hash, primitive_name(byte).as_bytes());
        hash = fnv1a32(hash, b"\n");
    }
    hash
}

/// The BCL name a built-in element type spells as, measured from .NET's own `Type.ToString()`
/// rather than recalled. A byte with no built-in name spells as `?<byte>`, which cannot collide
/// with a real type name and is visible in a tag rather than silently equal to another byte's.
fn primitive_name(byte: u8) -> &'static str {
    match byte {
        element::VOID => "System.Void",
        element::BOOLEAN => "System.Boolean",
        element::CHAR => "System.Char",
        element::I1 => "System.SByte",
        element::U1 => "System.Byte",
        element::I2 => "System.Int16",
        element::U2 => "System.UInt16",
        element::I4 => "System.Int32",
        element::U4 => "System.UInt32",
        element::I8 => "System.Int64",
        element::U8 => "System.UInt64",
        element::R4 => "System.Single",
        element::R8 => "System.Double",
        element::STRING => "System.String",
        element::OBJECT => "System.Object",
        element::I => "System.IntPtr",
        element::U => "System.UIntPtr",
        element::TYPEDBYREF => "System.TypedReference",
        _ => "?",
    }
}

/// A canonical spelling as a C# program writes the type, for a message:
/// `` System.Collections.Generic.List`1[System.Int32] `` reads `List<int>`.
///
/// - A type's namespace is left out, and a type that C# has a keyword for reads as the keyword.
/// - Each argument stands at the type that declares its parameter:
///   `` Shelf`1+Enumerator[System.Int32] `` reads `Shelf<int>.Enumerator`.
/// - `` System.Nullable`1[System.Int32] `` reads `int?`.
/// - An array of arrays has its dimensions in C#'s order, outermost first. The canonical spelling has
///   them innermost first, so `System.Int32[,][]`, an array of two-dimensional arrays, reads `int[][,]`.
/// - A generic method's spelling reads the same way: `` Program+Pick``1[System.Int32] `` is
///   `Program.Pick<int>`.
///
/// **IT IS NO IDENTITY.** Two types of one name in two namespaces read alike. What tells types apart is the
/// canonical spelling, and a spelling that is not one comes back as it was given.
#[must_use]
pub fn csharp_spelling(canonical: &str) -> String {
    match csharp_type(canonical) {
        Some((spelled, "")) => spelled,
        _ => String::from(canonical),
    }
}

/// The type at the start of `text` as C# writes it, and what follows it, or `None` where its argument
/// list does not close.
fn csharp_type(text: &str) -> Option<(String, &str)> {
    let end = text.find(['[', ']', ',', '*', '&']).unwrap_or(text.len());
    let (name, mut rest) = text.split_at(end);
    let mut arguments = Vec::new();
    if name.contains('`')
        && let Some(mut next) = rest.strip_prefix('[')
    {
        loop {
            let (argument, after) = csharp_type(next)?;
            arguments.push(argument);
            if let Some(another) = after.strip_prefix(',') {
                next = another;
            } else {
                rest = after.strip_prefix(']')?;
                break;
            }
        }
    }
    let mut spelled = csharp_name(name, arguments);
    loop {
        let mut dimensions = Vec::new();
        while rest.starts_with('[')
            && let Some(close) = rest.find(']')
            && rest[1..close].bytes().all(|byte| byte == b',')
        {
            let (dimension, after) = rest.split_at(close + 1);
            dimensions.push(dimension);
            rest = after;
        }
        spelled.extend(dimensions.into_iter().rev());
        let Some(after) = rest.strip_prefix('*') else {
            return Some((spelled, rest));
        };
        spelled.push('*');
        rest = after;
    }
}

/// The type of full name `name`, its nested chain included, with `arguments` for the chain's type
/// parameters in order.
fn csharp_name(name: &str, arguments: Vec<String>) -> String {
    if let Some((assembly, name)) = name.split_once(OF_ASSEMBLY) {
        return format!("{assembly}{OF_ASSEMBLY}{}", csharp_name(name, arguments));
    }
    if let Some(keyword) = csharp_keyword(name) {
        return String::from(keyword);
    }
    if name == "System.Nullable`1"
        && let [underlying] = arguments.as_slice()
    {
        return format!("{underlying}?");
    }
    let mut arguments = arguments.into_iter();
    let mut spelled = String::new();
    for (index, part) in name.split('+').enumerate() {
        let (simple, arity) = part.split_once('`').unwrap_or((part, ""));
        if index == 0 {
            spelled.push_str(simple.rsplit('.').next().unwrap_or(simple));
        } else {
            spelled.push('.');
            spelled.push_str(simple);
        }
        let arity = arity.trim_start_matches('`').parse().unwrap_or(0);
        let own: Vec<String> = arguments.by_ref().take(arity).collect();
        if !own.is_empty() {
            spelled.push('<');
            spelled.push_str(&own.join(", "));
            spelled.push('>');
        }
    }
    spelled
}

/// The C# keyword for the type of full name `name`, where there is one.
fn csharp_keyword(name: &str) -> Option<&'static str> {
    Some(match name {
        "System.Boolean" => "bool",
        "System.Byte" => "byte",
        "System.SByte" => "sbyte",
        "System.Char" => "char",
        "System.Int16" => "short",
        "System.UInt16" => "ushort",
        "System.Int32" => "int",
        "System.UInt32" => "uint",
        "System.Int64" => "long",
        "System.UInt64" => "ulong",
        "System.Single" => "float",
        "System.Double" => "double",
        "System.Decimal" => "decimal",
        "System.String" => "string",
        "System.Object" => "object",
        _ => return None,
    })
}

/// One instantiation of one generic definition, closed: no type parameter survives anywhere in it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Instantiation {
    /// The generic definition's full name with its backtick arity (`` System.Collections.Generic.List`1 ``).
    /// This is what a monomorphizer looks up to find the body to substitute into. A program that tells names
    /// apart can have an assembly before it ([`Program::telling_names_apart`]), as in the arguments.
    pub definition: Box<str>,
    /// The type arguments, in declaration order.
    pub arguments: Vec<TypeArg>,
    /// Whether the definition is a value type. An instantiation of either kind has code of its own,
    /// and no code is shared between two of them.
    pub value_type: bool,
    /// The canonical spelling. This is the instantiation's identity and the set's key, except where a program
    /// tells names apart ([`Program::telling_names_apart`]): two instantiations of its set can have one.
    pub name: Box<str>,
    /// The type tag [`exception_tag_for_name`] mints from [`name`](Self::name) -- the same function,
    /// and therefore the same tag space, that every non-generic type's identity already comes from.
    pub tag: u32,
    /// The synthesized [`TypeHandle`] this instantiation is emitted under, from
    /// [`instantiation_handle`]. Cross-assembly stable, because it comes from the name.
    pub handle: TypeHandle,
}

/// Why the collector refused. Every arm is a REFUSAL and none has a fallback: a monomorphizer that
/// silently drops an instantiation emits a body that is never called or, worse, leaves a call
/// pointing at nothing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Refusal {
    /// The program's static instantiation set is INFINITE. `class C<T> { void M() { new C<C<T>>(); } }`
    /// is legal C# whose closure never terminates, and a monomorphizing tier cannot enumerate it.
    ///
    /// The criterion is GROWTH ON A CYCLE, not recursion: an edge revisiting a definition already
    /// on the current path at STRICTLY GREATER type-argument nesting depth. `class Node<T> { Node<T>
    /// next; }` revisits at equal depth and is finite and perfectly ordinary.
    GrowthOnCycle {
        /// The definition the walk re-entered.
        definition: Box<str>,
        /// The instantiation that re-entered it, spelled.
        name: Box<str>,
        /// The shallowest ARGUMENT nesting this definition already sits at on the path -- 0 for
        /// `C<int>`, whose one argument is a leaf.
        was: u32,
        /// The strictly greater argument nesting that refused it -- 1 for `C<C<int>>`.
        now: u32,
    },
    /// A signature blob did not decode. It is refused rather than skipped for the reason the AOT's
    /// `decodable_params` guard (`lamella_aot::resolver`) exists: a member that silently
    /// ceases to exist is worse than one that loudly fails to load.
    Undecodable {
        /// Where the blob came from, for a message that names something.
        at: Box<str>,
    },
    /// The closure walk exceeded [`PATH_BACKSTOP`]. Not the refusal criterion -- see that constant.
    PathBackstop,
    /// Two DISTINCT instantiations minted the same [`TypeHandle`] from
    /// [`instantiation_handle`]'s 24-bit hash of their names.
    ///
    /// **REFUSED RATHER THAN RISKED, BECAUSE THE FAILURE IS THE ONE THE WHOLE SCHEME EXISTS TO
    /// PREVENT.** Two types under one handle share a DESCRIPTOR: one GC trace map for two layouts,
    /// one tag for two identities. It arrives through the allocator rather than through a cast, but
    /// it is the same hole `generics-identity-and-sharing` s2 forbids. A build that cannot name a
    /// type uniquely must stop, not pick one.
    HandleCollision {
        /// One instantiation's canonical name.
        first: Box<str>,
        /// The other's.
        second: Box<str>,
        /// The handle they both minted.
        handle: u32,
    },
    /// Two types of one full name, which two assemblies declare, stand where a compiled program has only that
    /// name to tell them apart: as the arguments of one generic type, or of one virtual generic method.
    ///
    /// A program's tables find a constructed type, and the body that a call of a virtual generic method runs, by
    /// spellings with no assembly in them ([`Instantiation::name`]). With both in one program, one type would
    /// have the other's layout, or one call would run the other's body.
    OneFullName {
        /// One of the two, with the assembly before the type's name where the two differ ([`Refusal::one_full_name`]):
        /// `` Cell`1[A::Item] ``.
        first: Box<str>,
        /// The other: `` Cell`1[B::Item] ``.
        second: Box<str>,
    },
    /// Two virtual methods of one class or of its base classes, or two methods of one interface, that differ only in the assembly of a type
    /// in their signatures. A build finds a slot, and a compiled program an interface's method, by the full names of those types, so one of
    /// the two would run for both.
    OneTableEntry {
        /// The class or the interface and the method's name: `Scale.Read`.
        method: Box<str>,
        /// The type of the one, with its assembly before it: `A::Item`.
        first: Box<str>,
        /// That of the other: `B::Item`.
        second: Box<str>,
    },
    /// [`Program::closed`] found more types and methods than any program needs: a generic instantiates
    /// itself without end, in several ways at once.
    TooMany {
        /// How many it had found when it stopped.
        count: usize,
        /// The generic type or method that most of them are of, by its name without arguments: `` Twice`1 ``.
        most: Box<str>,
    },
    /// A call names a generic method that none of the given assemblies declares: the type is in an
    /// assembly that was not given, or it has no method of that name with that signature.
    NoSuchMethod {
        /// The method, with its number of type parameters: `` Program+Pick``1 ``.
        name: Box<str>,
    },
    /// A call gives a generic method a type parameter of the body that the call stands in, and the question
    /// was asked without that body's arguments, so the method it means is not known.
    OpenCall {
        /// The method, as [`Self::NoSuchMethod`] names one.
        name: Box<str>,
    },
    /// A call names a generic method whose body in the class library is a placeholder, and the method is
    /// no runtime seam that a tier serves ([`Seam`]). The placeholder answers zero or null, which the
    /// program cannot tell from an answer.
    UnservedSeam {
        /// The method, as [`Self::NoSuchMethod`] names one.
        name: Box<str>,
    },
}

impl Refusal {
    /// [`Refusal::OneFullName`] for two types, or two generic methods, that have one canonical spelling. `one` and `other` spell them with the
    /// assembly before each type ([`Program::spelled_with_assemblies`]). The refusal keeps the assembly where the two differ alone.
    #[must_use]
    pub fn one_full_name(one: &str, other: &str) -> Refusal {
        let parts = |spelling: &str| -> Vec<String> {
            spelling.split_inclusive(['[', ',', ']', '*', '&']).map(String::from).collect()
        };
        let (one, other) = (parts(one), parts(other));
        let told = |these: &[String], those: &[String]| {
            let each = these.iter().enumerate().map(|(place, part)| match those.get(place) == Some(part) {
                true => without_assemblies(part),
                false => part.clone(),
            });
            each.collect::<String>().into_boxed_str()
        };
        Refusal::OneFullName {
            first: told(&one, &other),
            second: told(&other, &one),
        }
    }
}

/// A program and the assemblies its definitions live in.
///
/// Index 0 is the program; the rest are its references. Every assembly in the slice, the program
/// included, supplies DEFINITIONS the closure walks into. Where the walk's ROOTS come from depends
/// on what the caller is asking for: [`Self::instantiations`] roots in every assembly at once,
/// [`Self::instantiations_from_program`] in the program alone -- what the program reaches -- and
/// [`Self::instantiations_from_references_deriving`] in the references alone -- the plan their own
/// code brings. A definition in an assembly outside the slice is still named -- a `TypeRef` carries
/// its own name, so the spelling never needs the defining assembly -- but its own instantiations
/// are not discovered.
pub struct Program<'a> {
    assemblies: &'a [Assembly<'a>],
    /// Full name -> (assembly index, TypeDef row). Built once; a definition is looked up by NAME
    /// because that is the only identity that crosses an assembly boundary.
    definitions: BTreeMap<Box<str>, (usize, u32)>,
    /// Each later declaration of a name [`definitions`](Self::definitions) already holds: a name two
    /// assemblies declare is two types, and an instantiation of it reaches what either's body names.
    later_declarations: BTreeMap<Box<str>, Vec<(usize, u32)>>,
    /// Whether [`telling_names_apart`](Self::telling_names_apart) was asked for.
    names_apart: bool,
    /// Whether [`naming_each_assembly`](Self::naming_each_assembly) was asked for.
    each_assembly: bool,
    /// Whether [`with_caught_types`](Self::with_caught_types) was asked for.
    caught_types: bool,
}

/// What stands between an assembly and a type's full name in the name that
/// [`Program::telling_names_apart`] gives a type.
const OF_ASSEMBLY: &str = "::";

impl<'a> Program<'a> {
    /// Indexes `assemblies` by type name. Index 0 is the program; the rest are its references.
    #[must_use]
    pub fn new(assemblies: &'a [Assembly<'a>]) -> Program<'a> {
        let mut definitions: BTreeMap<Box<str>, (usize, u32)> = BTreeMap::new();
        let mut later_declarations: BTreeMap<Box<str>, Vec<(usize, u32)>> = BTreeMap::new();
        for (index, assembly) in assemblies.iter().enumerate() {
            for type_def in assembly.type_defs() {
                if let Some(name) = type_def_full_name(assembly, type_def.token()) {
                    let declared = (index, type_def.token().row());
                    let name = name.into_boxed_str();
                    if definitions.contains_key(&name) {
                        later_declarations.entry(name).or_default().push(declared);
                    } else {
                        definitions.insert(name, declared);
                    }
                }
            }
        }
        Program {
            assemblies,
            definitions,
            later_declarations,
            names_apart: false,
            each_assembly: false,
            caught_types: false,
        }
    }

    /// The same program, whose sets hold the types that only a `catch` clause of a generic body names, too: `catch (Problem<T>)`.
    ///
    /// It is for a tier that finds the type of such a clause in the set. One that makes the clause's tag from the type's spelling
    /// needs no such type: an object of the type is found where some code makes it.
    #[must_use]
    pub fn with_caught_types(mut self) -> Program<'a> {
        self.caught_types = true;
        self
    }

    /// The same program, for a tier that has to know which of two types of one full name a [`TypeArg`] means.
    ///
    /// Two assemblies can declare a type of one full name, and those are two types: a type's name is scoped
    /// by the assembly that has its implementation (ECMA-335 6th ed I.8.5.2). The first declaration, in the
    /// order of the assemblies, keeps the plain name, so the program's own types always have it. A later one
    /// is called `Lib::N.Item`, by its assembly's name and its own, wherever [`callee`](Self::callee) and
    /// [`closed`](Self::closed) name it, as an argument or as a generic definition.
    ///
    /// **THE CANONICAL SPELLING OF A CONSTRUCTED TYPE HAS NO ASSEMBLY IN IT, HERE EITHER**
    /// ([`Instantiation::name`]). Tags, handles and symbols are made of it, and each assembly makes them by
    /// itself. So two constructed types can have one spelling, and a tier that finds a type by its spelling
    /// has to ask which one it holds.
    #[must_use]
    pub fn telling_names_apart(mut self) -> Program<'a> {
        self.names_apart = true;
        self
    }

    /// The same program, which calls each type by its assembly's name and its own, `Lib::N.Item`, whether or not two
    /// assemblies declare the name.
    ///
    /// Then a type has the same name in another program with other assemblies beside its own, whichever comes first in it.
    /// It is for [`answer_on`](Self::answer_on), whose caller keeps the arguments of a type from one program to the next.
    #[must_use]
    pub fn naming_each_assembly(mut self) -> Program<'a> {
        self.each_assembly = true;
        self
    }

    /// What this program calls the type that the `TypeDef` or `TypeRef` row `token` of `assembly` names.
    fn name_of(&self, assembly: &Assembly<'a>, token: Token) -> Option<String> {
        let name = type_def_full_name(assembly, token)?;
        let has_two = || self.names_apart && self.later_declarations.contains_key(name.as_str());
        if !self.each_assembly && !has_two() {
            return Some(name);
        }
        let position = self
            .assemblies
            .iter()
            .position(|each| core::ptr::eq(each, assembly));
        debug_assert!(position.is_some(), "`{name}` is in an assembly that this Program has");
        let Some(position) = position else {
            return Some(name);
        };
        if self.each_assembly {
            let declaring = self.type_declared(position, token).and_then(|meant| self.assemblies[meant.0].assembly_name());
            return Some(declaring.map_or(name.clone(), |assembly| format!("{assembly}{OF_ASSEMBLY}{name}")));
        }
        let meant = self.type_declared(position, token)?;
        if self.definitions.get(name.as_str()) == Some(&meant) {
            return Some(name);
        }
        let assembly = self.assemblies[meant.0].assembly_name()?;
        Some(format!("{assembly}{OF_ASSEMBLY}{name}"))
    }

    /// The type's full name in `name`, one of this program's own, and the position of the assembly before it
    /// when [`name_of`](Self::name_of) put one there.
    fn parts_of<'n>(&self, name: &'n str) -> (Option<usize>, &'n str) {
        if self.definitions.contains_key(name) {
            return (None, name);
        }
        let named = |assembly: &str| {
            self.assemblies
                .iter()
                .position(|each| each.assembly_name() == Some(assembly))
        };
        if self.names_apart
            && let Some((assembly, full)) = name.split_once(OF_ASSEMBLY)
            && let Some(position) = named(assembly)
        {
            return (Some(position), full);
        }
        (None, name)
    }

    /// The types that `name` can mean, by the assembly that declares each and its row there: the one, when
    /// this program tells names apart, and every declaration of the name when it does not.
    fn declarations(&self, name: &str) -> Vec<RowAt> {
        let (assembly, full) = self.parts_of(name);
        let first = self.definitions.get(full).copied();
        let later = self.later_declarations.get(full).into_iter().flatten();
        let mut all = first.into_iter().chain(later.copied());
        match assembly {
            Some(position) => all.find(|&(owner, _)| owner == position).into_iter().collect(),
            None if self.names_apart => first.into_iter().collect(),
            None => all.collect(),
        }
    }

    /// The canonical spelling of `ty`, which says no assembly.
    fn canonical(&self, ty: &TypeArg) -> String {
        if !self.names_apart || self.later_declarations.is_empty() {
            return ty.name();
        }
        ty.renamed(&|name| Box::from(self.parts_of(name).1)).name()
    }

    /// The canonical spelling of `ty` with the assembly that declares each type before the type's name: two assemblies mean one type by one
    /// canonical spelling exactly when these are equal too. A primitive type has no assembly in a signature, so none has one here. For a
    /// program that tells names apart ([`telling_names_apart`](Self::telling_names_apart)).
    #[must_use]
    pub fn spelled_with_assemblies(&self, ty: &Instantiation) -> String {
        self.with_assemblies(&TypeArg::Instance {
            definition: ty.definition.clone(),
            value_type: ty.value_type,
            arguments: ty.arguments.clone(),
        })
    }

    /// [`spelled_with_assemblies`](Self::spelled_with_assemblies) for any type.
    fn with_assemblies(&self, ty: &TypeArg) -> String {
        let told = |name: &str| {
            let plain = self.parts_of(name).1;
            let primitive = (0x01..=0x20u8).any(|byte| primitive_name(byte) == plain);
            let declared = self.declarations(name).first().and_then(|&(owner, _)| self.assemblies[owner].assembly_name());
            match declared.filter(|_| !primitive && !plain.contains(OF_ASSEMBLY)) {
                Some(assembly) => format!("{assembly}{OF_ASSEMBLY}{plain}").into_boxed_str(),
                None => Box::from(plain),
            }
        };
        ty.renamed(&told).name()
    }

    /// Whether a definition named by the set lives in an assembly this `Program` was given, and can
    /// therefore be walked INTO. A caller reports the count of those it cannot, because a closure
    /// that silently stops at an assembly boundary looks exactly like a closure that finished.
    #[must_use]
    pub fn can_walk(&self, definition: &str) -> bool {
        self.definitions.contains_key(definition)
    }

    /// How many methods a definition declares -- the number of BODIES monomorphizing one
    /// instantiation of it would emit. `None` when the definition is not one of ours to see.
    ///
    /// It counts DECLARED methods, not `T`-dependent ones. A measured corpus put `M` at 58.9% of a generic
    /// type's methods as `T`-dependent and reported it as a LOWER BOUND, so the honest reading of a
    /// total built from this is an UPPER bound on bodies that must duplicate -- and both bounds are
    /// compile-time: an image carries the bodies the program reaches.
    #[must_use]
    pub fn definition_method_count(&self, definition: &str) -> Option<usize> {
        let &(index, row) = self.definitions.get(definition)?;
        Some(self.assemblies[index].type_def(row)?.methods().count())
    }

    /// Whether a definition is an INTERFACE, or `None` when it is not one of ours to see.
    ///
    /// It is on the price rather than on the shape: an interface instantiation costs a tag and an
    /// itable entry and NO body, while a class or struct instantiation costs a body per method. A
    /// count that does not separate them prices a program at several times what it pays.
    #[must_use]
    pub fn is_interface(&self, definition: &str) -> Option<bool> {
        let &(index, row) = self.definitions.get(definition)?;
        Some(self.assemblies[index].type_def(row)?.is_interface())
    }

    /// The closed instantiation set, in discovery order, or the refusal that stopped it. It is
    /// rooted in the rows of EVERY assembly in the set, so it includes what a reference's own code
    /// names.
    pub fn instantiations(&self) -> Result<Vec<Instantiation>, Refusal> {
        self.instantiations_deriving(&|_| Vec::new())
    }

    /// The closed instantiation set the PROGRAM reaches, in discovery order, or the refusal that
    /// stopped it. It is rooted in the program's own rows alone, and closed through the
    /// definitions of every assembly in the set.
    ///
    /// It is for a tier that builds each assembly on its own. A reference's own methods are built
    /// with that reference, whose build plans what they name, so an instantiation that only a
    /// reference's own code names is not the program's to build. [`Self::instantiations`] would
    /// hand every program each closed instantiation its class library names anywhere, whether the
    /// program reaches it or not.
    ///
    /// What the program reaches THROUGH a reference is still here: a generic definition declared
    /// there is walked under the program's arguments, so an instantiation its body names joins the
    /// set. A program that writes `List<int>` also gets the enumerator `List<int>.GetEnumerator`
    /// creates, though no row of the program spells it.
    pub fn instantiations_from_program(&self) -> Result<Vec<Instantiation>, Refusal> {
        self.instantiations_from_program_deriving(&|_| Vec::new())
    }

    /// [`Self::instantiations_from_program`], widened by what a consumer DERIVES from it, as
    /// [`Self::instantiations_deriving`] widens [`Self::instantiations`].
    ///
    /// It is the program's own set for a tier that runs the references' code in the program's
    /// module. What that code names is lowered there too, but as each reference's own PLAN
    /// ([`Self::instantiations_from_references_deriving`]), so this set holds what the program
    /// reaches and nothing a reference's methods name for themselves.
    pub fn instantiations_from_program_deriving(
        &self,
        derive: &dyn Fn(&Instantiation) -> Vec<TypeArg>,
    ) -> Result<Vec<Instantiation>, Refusal> {
        let program = self.assemblies.get(..1).unwrap_or_default();
        self.close(self.roots_in(program).roots()?, derive)
    }

    /// The closed instantiation set the REFERENCES' own rows reach, in discovery order, widened by
    /// `derive`, or the refusal that stopped it: the PLAN each reference brings with its code.
    ///
    /// It is for a tier that holds a reference's code beside the program's. Every method the
    /// module holds can run, so every instantiation its body names has to exist there, whether or
    /// not the program names it: a library method that builds a `Span<byte>` internally is called
    /// by a program whose own rows never spell `Span<byte>`. That set belongs to the reference --
    /// it is what a tier that builds each assembly on its own plans with that assembly -- so it is
    /// kept apart from the program's.
    ///
    /// Its union with [`Self::instantiations_from_program_deriving`] is the set
    /// [`Self::instantiations_deriving`] answers for the same deriver: the two root sets split that
    /// walk's roots between them. Each is closed, and checked for handle collisions, on its own.
    pub fn instantiations_from_references_deriving(
        &self,
        derive: &dyn Fn(&Instantiation) -> Vec<TypeArg>,
    ) -> Result<Vec<Instantiation>, Refusal> {
        let references = self.assemblies.get(1..).unwrap_or_default();
        self.close(self.roots_in(references).roots()?, derive)
    }

    /// [`Self::instantiations_from_references_deriving`] for the assemblies from `first` on alone:
    /// the plan their own rows bring, every row of each rooting.
    ///
    /// A tier that holds some references whole and one member by member asks this for the ones it
    /// holds whole, and [`Self::instantiations_from_rows_deriving`] for the other.
    ///
    /// `first` indexes the assemblies this `Program` was built with, 0 being the program.
    pub fn instantiations_from_assemblies_deriving(
        &self,
        first: usize,
        derive: &dyn Fn(&Instantiation) -> Vec<TypeArg>,
    ) -> Result<Vec<Instantiation>, Refusal> {
        debug_assert!(first <= self.assemblies.len(), "assembly {first} is past this Program's last");
        let tail = self.assemblies.get(first..).unwrap_or_default();
        self.close(self.roots_in(tail).roots()?, derive)
    }

    /// The closed instantiation set that some ROWS of assembly `assembly` name, in discovery order,
    /// widened by `derive`, or the refusal that stopped it.
    ///
    /// The roots are what those rows name:
    /// - each method in `methods` (`MethodDef` rows): its signature, its locals, every type, method
    ///   instantiation and member signature its body's operands name, and the type each of its typed
    ///   `catch` clauses names;
    /// - each type in `types` (`TypeDef` rows): its fields, its base type and the interfaces it
    ///   implements.
    ///
    /// The set is closed, as every set here is, through the definitions of every assembly in the set.
    ///
    /// It is the PLAN of a reference held member by member rather than whole. A tier that
    /// materializes only the members a program reaches needs only what those members name, and
    /// [`Self::instantiations_from_references_deriving`] roots in every row instead.
    ///
    /// **Only the listed rows root, so the caller lists every member its listed members reach.** Two
    /// operands name no instantiation themselves and root only through their own rows:
    /// - a direct call's `MethodDef`, through that method's signature;
    /// - a `FieldDef`, through its declaring type's fields.
    ///
    /// The same holds for a listed type's virtual and interface methods, whose signatures root once
    /// they are listed. A list that leaves out a method a listed body calls, or a type whose field it
    /// touches, gives a plan short by what those name, without a word.
    pub fn instantiations_from_rows_deriving(
        &self,
        assembly: usize,
        methods: &[u32],
        types: &[u32],
        derive: &dyn Fn(&Instantiation) -> Vec<TypeArg>,
    ) -> Result<Vec<Instantiation>, Refusal> {
        debug_assert!(assembly < self.assemblies.len(), "assembly {assembly} is not in this Program");
        let Some(owner) = self.assemblies.get(assembly) else {
            return Ok(Vec::new());
        };
        self.close(self.roots_in_rows(owner, methods, types).roots()?, derive)
    }

    /// [`Self::instantiations`], widened by what a consumer DERIVES from it: every instantiation the
    /// walk finds is offered to `derive`, and each type `derive` answers is walked as a root of its
    /// own, so that the instantiations ITS bodies reach are closed as a named one's are.
    ///
    /// It is for a tier that emits an instantiation nothing names. The interpreter hands a vector
    /// out as an `IEnumerable<X>` through the corlib's enumerator at X, and serves its
    /// `ICollection<X>` members through a helper at X, so it adds those beside each interface
    /// instantiation the walk finds. Added AFTER the walk, a helper whose body calls
    /// `EqualityComparer<X>.Default` would find that comparer in the set only if something else had
    /// closed it; walked as roots here, it finds it every time.
    ///
    /// ONE WALK, NOT TWO: the derived roots are visited by the same [`Walk`] after the named ones, as
    /// a worklist over what it has found so far, so a derived root's own finds are offered to
    /// `derive` in turn, and a rule the walk learns reaches both. With a deriver that answers
    /// nothing, the derived-root loop visits nothing, and this is exactly [`Self::instantiations`],
    /// which is how it is called.
    ///
    /// `derive` answers CLOSED types. The walk passes over an open one without a word, which for a
    /// derived root would be the very miss this exists to remove, so a debug build asserts it.
    pub fn instantiations_deriving(
        &self,
        derive: &dyn Fn(&Instantiation) -> Vec<TypeArg>,
    ) -> Result<Vec<Instantiation>, Refusal> {
        self.close(self.roots_in(self.assemblies).roots()?, derive)
    }

    /// The closure of `roots`, widened by `derive`, with its handle-collision check: the one walk
    /// behind the root sets of the types.
    fn close(
        &self,
        roots: Vec<TypeArg>,
        derive: &dyn Fn(&Instantiation) -> Vec<TypeArg>,
    ) -> Result<Vec<Instantiation>, Refusal> {
        let mut walk = Walk::new(self, Rule::Refuse);
        for root in roots {
            walk.visit(&root, None)?;
        }
        let mut next = 0;
        while next < walk.found.len() {
            for root in derive(&walk.found[next]) {
                debug_assert!(root.is_closed(), "a derived root must be closed: {}", root.name());
                walk.visit_derived(&root, next)?;
            }
            next += 1;
        }
        refuse_collisions(&walk.found)?;
        Ok(walk.found)
    }

    /// Every type the given assemblies name directly: their `TypeSpec` rows, the type arguments of
    /// their `MethodSpec` rows, the field and method signatures of their own types, their
    /// `MemberRef` signatures and their local-variable signatures.
    ///
    /// The closed instantiations in them are the roots. An open one is not a root and is no refusal:
    /// `List<!0>` inside a generic definition is an EDGE from that definition's own instantiations,
    /// and the closure walk is what closes it.
    ///
    fn roots_in(&self, assemblies: &[Assembly<'a>]) -> Edges {
        let mut edges = Edges::default();
        for assembly in assemblies {
            let tables = assembly.tables();
            for index in 1..=tables.row_count(table::TYPE_SPEC) {
                let token = Token::new(table::TYPE_SPEC, index);
                edges.take(self.type_spec(assembly, token));
            }
            for index in 1..=tables.row_count(table::METHOD_SPEC) {
                let Some(row) = tables.row(table::METHOD_SPEC, index) else {
                    continue;
                };
                edges.take_all(self.method_spec_arguments(assembly, row.raw(1)));
            }
            for type_def in assembly.type_defs() {
                for field in type_def.fields() {
                    edges.take(self.field_signature(assembly, field.token()));
                }
                for method in type_def.methods() {
                    edges.take_all(self.method_signature(assembly, method.signature_blob()));
                }
            }
            for index in 1..=tables.row_count(table::MEMBER_REF) {
                let Some(member) = assembly.member_ref(index) else {
                    continue;
                };
                if member.is_field() {
                    if let Some(ty) = member.field_type() {
                        edges.take(self.from_sig(assembly, &ty));
                    }
                } else {
                    edges.take_all(self.method_signature(assembly, member.signature_blob()));
                }
            }
            for index in 1..=tables.row_count(table::STAND_ALONE_SIG) {
                let token = Token::new(table::STAND_ALONE_SIG, index);
                edges.take_all(self.local_var_types(assembly, token));
            }
        }
        edges
    }

    /// What [`Self::roots_in`] collects, from the given rows of `assembly` alone. A `TypeSpec`,
    /// `MethodSpec`, `MemberRef` or `StandAloneSig` row that none of the listed members uses is
    /// never read.
    fn roots_in_rows(&self, assembly: &Assembly<'a>, methods: &[u32], types: &[u32]) -> Edges {
        let mut edges = Edges::default();
        for &row in types {
            let Some(type_def) = assembly.type_def(row) else {
                continue;
            };
            for field in type_def.fields() {
                edges.take(self.field_signature(assembly, field.token()));
            }
            for named in core::iter::once(type_def.extends()).chain(type_def.interfaces()) {
                if named.table() == table::TYPE_SPEC {
                    edges.take(self.type_spec(assembly, named));
                }
            }
        }
        for &row in methods {
            let Some(method) = assembly.method(row) else {
                continue;
            };
            edges.take_all(self.method_signature(assembly, method.signature_blob()));
            let Some(body) = method.body() else {
                continue;
            };
            if let Some(locals) = body.local_var_sig {
                edges.take_all(self.local_var_types(assembly, locals));
            }
            for instruction in body.code.iter() {
                if let Operand::Token(token) = instruction.operand {
                    self.roots_of_operand(assembly, token, &mut edges);
                }
            }
            for clause in body.handlers.iter() {
                if let lamella_cil::EhKind::Catch(token) = clause.kind {
                    self.roots_of_operand(assembly, token, &mut edges);
                }
            }
        }
        edges
    }

    /// The types one operand token names: a `TypeSpec` itself; a `MethodSpec`'s type arguments and
    /// the method it instantiates; a `MemberRef`'s signature and its parent when that is a
    /// `TypeSpec`. A token of any other table names no instantiation of its own.
    fn roots_of_operand(&self, assembly: &Assembly<'a>, token: Token, edges: &mut Edges) {
        match token.table() {
            table::TYPE_SPEC => edges.take(self.type_spec(assembly, token)),
            table::METHOD_SPEC => {
                let Some(row) = assembly.tables().row(table::METHOD_SPEC, token.row()) else {
                    return;
                };
                edges.take_all(self.method_spec_arguments(assembly, row.raw(1)));
                let method = row.token(0);
                if method.table() == table::MEMBER_REF {
                    self.roots_of_operand(assembly, method, edges);
                }
            }
            table::MEMBER_REF => {
                let Some(member) = assembly.member_ref(token.row()) else {
                    return;
                };
                if member.is_field() {
                    if let Some(ty) = member.field_type() {
                        edges.take(self.from_sig(assembly, &ty));
                    }
                } else {
                    edges.take_all(self.method_signature(assembly, member.signature_blob()));
                }
                self.parent_edge(assembly, token, edges);
            }
            _ => {}
        }
    }

    /// What the type at `TypeDef` row `row` of assembly `index` names: its base type and interfaces, its fields, and what its
    /// methods name ([`body_edges`](Self::body_edges)), with the calls of generic methods in them.
    fn named_in_type(&self, index: usize, row: u32) -> (Edges, Vec<Token>) {
        let (mut edges, mut calls) = (Edges::default(), Vec::new());
        let assembly = &self.assemblies[index];
        let Some(type_def) = assembly.type_def(row) else {
            return (edges, calls);
        };
        for token in core::iter::once(type_def.extends()).chain(type_def.interfaces()) {
            if token.table() == table::TYPE_SPEC {
                edges.take(self.type_spec(assembly, token));
            }
        }
        for field in type_def.fields() {
            edges.take(self.field_signature(assembly, field.token()));
        }
        for method in type_def.methods() {
            self.body_edges(assembly, &method, &mut edges, &mut calls);
        }
        (edges, calls)
    }

    /// What a generic definition's method names, for the walk to close at an instantiation's
    /// arguments: the types of its signature and locals, each `TypeSpec` its instructions name, the
    /// type arguments of each generic method it calls, and the constructed type that declares each
    /// member it calls or reads. `calls` gets the `MethodSpec` row of each of those calls.
    fn body_edges(
        &self,
        assembly: &Assembly<'a>,
        method: &Method<'a>,
        edges: &mut Edges,
        calls: &mut Vec<Token>,
    ) {
        edges.take_all(self.method_signature(assembly, method.signature_blob()));
        let Some(body) = method.body() else {
            return;
        };
        if let Some(locals) = body.local_var_sig {
            edges.take_all(self.local_var_types(assembly, locals));
        }
        for instruction in body.code.iter() {
            let Operand::Token(token) = instruction.operand else {
                continue;
            };
            match token.table() {
                table::TYPE_SPEC => edges.take(self.type_spec(assembly, token)),
                table::METHOD_SPEC => {
                    let Some(row) = assembly.tables().row(table::METHOD_SPEC, token.row()) else {
                        continue;
                    };
                    edges.take_all(self.method_spec_arguments(assembly, row.raw(1)));
                    self.parent_edge(assembly, row.token(0), edges);
                    calls.push(token);
                }
                table::MEMBER_REF => self.parent_edge(assembly, token, edges),
                _ => {}
            }
        }
        if self.caught_types {
            for clause in body.handlers.iter() {
                if let lamella_cil::EhKind::Catch(token) = clause.kind
                    && token.table() == table::TYPE_SPEC
                {
                    edges.take(self.type_spec(assembly, token));
                }
            }
        }
    }

    /// The type that declares the member `token` names, when that type is an instantiation: a
    /// `MemberRef` whose parent is a `TypeSpec`. Any other token names none.
    fn parent_edge(&self, assembly: &Assembly<'a>, token: Token, edges: &mut Edges) {
        if token.table() != table::MEMBER_REF {
            return;
        }
        let Some(member) = assembly.member_ref(token.row()) else {
            return;
        };
        let parent = member.parent();
        if parent.table() == table::TYPE_SPEC {
            edges.take(self.type_spec(assembly, parent));
        }
    }

    /// The decoded type a `TypeSpec` row stands for.
    fn type_spec(&self, assembly: &Assembly<'a>, token: Token) -> Result<TypeArg, Refusal> {
        let sig = assembly
            .type_spec_signature(token)
            .ok_or_else(|| undecodable("TypeSpec"))?;
        self.from_sig(assembly, &sig)
    }

    /// The decoded type of a `Field` row.
    fn field_signature(&self, assembly: &Assembly<'a>, token: Token) -> Result<TypeArg, Refusal> {
        let sig = assembly
            .field_signature(token)
            .ok_or_else(|| undecodable("Field signature"))?;
        self.from_sig(assembly, &sig)
    }

    /// Every type a METHOD signature mentions: its return type, then its parameters.
    fn method_signature(
        &self,
        assembly: &Assembly<'a>,
        blob: &[u8],
    ) -> Result<Vec<TypeArg>, Refusal> {
        if blob.is_empty() {
            return Ok(Vec::new());
        }
        let sig = parse_method(blob).map_err(|_| undecodable("MethodDef signature"))?;
        let mut types = alloc::vec![self.from_sig(assembly, &sig.return_type)?];
        for parameter in &sig.parameters {
            types.push(self.from_sig(assembly, parameter)?);
        }
        Ok(types)
    }

    /// A `MethodSpec`'s type arguments (II.23.2.15).
    ///
    /// This module walked the blob itself for a few hours because `lamella-metadata` exposed no
    /// decoder for this one shape, finding each argument's end by the shortest prefix `parse_type`
    /// accepted. `parse_method_spec` retires that: **one decoder owns
    /// the format, with no shape left over.**
    fn method_spec_arguments(
        &self,
        assembly: &Assembly<'a>,
        blob_index: u32,
    ) -> Result<Vec<TypeArg>, Refusal> {
        let blob = assembly
            .image()
            .blob()
            .get(blob_index)
            .map_err(|_| undecodable("MethodSpec"))?;
        let decoded = parse_method_spec(blob).map_err(|_| undecodable("MethodSpec"))?;
        let mut arguments = Vec::new();
        for argument in &decoded {
            arguments.push(self.from_sig(assembly, argument)?);
        }
        Ok(arguments)
    }

    /// The local-variable types a `StandAloneSig` row declares (II.23.2.6). A generic instantiation
    /// hides here as readily as in a field: `List<T> local` is a local, not a signature.
    fn local_var_types(
        &self,
        assembly: &Assembly<'a>,
        token: Token,
    ) -> Result<Vec<TypeArg>, Refusal> {
        let Some(blob) = assembly
            .tables()
            .row(table::STAND_ALONE_SIG, token.row())
            .and_then(|row| assembly.image().blob().get(row.raw(0)).ok())
        else {
            return Ok(Vec::new());
        };
        let Ok(locals) = parse_local_vars(blob) else {
            return Ok(Vec::new());
        };
        let mut types = Vec::new();
        for local in &locals {
            types.push(self.from_sig(assembly, &local.ty)?);
        }
        Ok(types)
    }

    /// Converts a decoded [`SigType`] into a [`TypeArg`], as [`sig_to_type_arg`] does, with each type called
    /// what this program calls it ([`telling_names_apart`](Self::telling_names_apart)).
    fn from_sig(&self, assembly: &Assembly<'a>, ty: &SigType) -> Result<TypeArg, Refusal> {
        type_arg_naming(assembly, ty, &|token| self.name_of(assembly, token))
    }
}

/// Appends every CLOSED instantiation inside `ty` -- itself included when it is one -- to `out`.
/// An open one contributes nothing: it is an edge, not a root.
fn collect_closed(ty: &TypeArg, out: &mut Vec<TypeArg>) {
    match ty {
        TypeArg::Instance { arguments, .. } => {
            if ty.is_closed() {
                out.push(ty.clone());
            }
            for argument in arguments {
                collect_closed(argument, out);
            }
        }
        TypeArg::SzArray(inner)
        | TypeArg::Array { element: inner, .. }
        | TypeArg::Pointer(inner)
        | TypeArg::ByRef(inner) => collect_closed(inner, out),
        TypeArg::Primitive(_) | TypeArg::Named { .. } | TypeArg::Var(_) | TypeArg::MVar(_) => {}
    }
}

fn undecodable(at: &str) -> Refusal {
    Refusal::Undecodable {
        at: at.to_owned().into_boxed_str(),
    }
}

/// The types that a walk reads off an assembly's rows and bodies, and the first signature among them
/// that did not decode. The walk says what that one means: it refuses the set, or leaves out the one
/// type ([`Rule`]).
#[derive(Default)]
struct Edges {
    types: Vec<TypeArg>,
    undecoded: Option<Refusal>,
}

impl Edges {
    fn take(&mut self, read: Result<TypeArg, Refusal>) {
        self.take_all(read.map(|ty| alloc::vec![ty]));
    }

    fn take_all(&mut self, read: Result<Vec<TypeArg>, Refusal>) {
        match read {
            Ok(types) => self.types.extend(types),
            Err(refusal) => {
                if self.undecoded.is_none() {
                    self.undecoded = Some(refusal);
                }
            }
        }
    }

    /// The roots of a set that refuses a signature it cannot read.
    fn roots(mut self) -> Result<Vec<TypeArg>, Refusal> {
        match self.undecoded.take() {
            Some(refusal) => Err(refusal),
            None => Ok(self.closed()),
        }
    }

    /// Every closed instantiation in the types that did decode, each a root of its own.
    fn closed(&self) -> Vec<TypeArg> {
        let mut roots = Vec::new();
        for ty in &self.types {
            collect_closed(ty, &mut roots);
        }
        roots
    }
}

/// What a walk does at a generic that instantiates itself without end, and at a signature that does not
/// decode.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Rule {
    /// It refuses the set: [`Refusal::GrowthOnCycle`], [`Refusal::Undecodable`].
    Refuse,
    /// It leaves out the one type or method that would go further, and goes on. This is
    /// [`Program::closed`]'s rule: what is left out is refused, or throws, where a call needs it.
    LeaveOut,
}

/// One type or method on the way from a root to where a walk stands.
struct Step {
    definition: Definition,
    /// How deep its type arguments nest.
    nesting: u32,
    /// The type or method whose definition names this one, by its place in [`Ways`]. A root has none.
    above: Option<usize>,
    /// The constructed type that this one is a method of, when a call of a virtual method brings it. The
    /// call, which is above, gives the method its own arguments, and this type gives it the others.
    receiver: Option<usize>,
    /// How deep the arguments of the roots of its ways nest: what code that is not generic wrote.
    written: u32,
    /// How many steps lead to it.
    length: usize,
}

/// The generic type or method that a [`Step`] is an instantiation of.
#[derive(Clone, PartialEq, Eq, PartialOrd, Ord)]
enum Definition {
    /// A type, by its full name.
    Type(Box<str>),
    /// A method, by the position of the assembly that declares it and its `MethodDef` row there.
    Method(usize, u32),
}

/// The steps of a walk. Each names the one above it by its place here, so a way of any length is followed
/// and freed without a call for each of its steps.
#[derive(Default)]
struct Ways(Vec<Step>);

impl Ways {
    /// The step to `definition` below `above`, and below `receiver` where it is an override in a generic class.
    /// It has no place here until it is held.
    fn below(
        &self,
        above: Option<usize>,
        receiver: Option<usize>,
        definition: Definition,
        nesting: u32,
    ) -> Step {
        let written = above.into_iter().chain(receiver).map(|way| self.0[way].written);
        Step {
            definition,
            nesting,
            above,
            receiver,
            written: written.max().unwrap_or(nesting),
            length: above.map_or(0, |above| self.0[above].length + 1),
        }
    }

    /// Gives `step` its place, and says which.
    fn hold(&mut self, step: Step) -> usize {
        self.0.push(step);
        self.0.len() - 1
    }

    /// The shallowest nesting that the definition of `step` already has on the way to it, when it nests
    /// deeper here. A definition that comes back deeper can come back again, deeper each time.
    ///
    /// Two ways lead to an override in a generic class, that of the call and that of the receiver's type. Its
    /// arguments come from both, so either way can be the one that grows.
    fn grown_from(&self, step: &Step) -> Option<u32> {
        let mut shallowest: Option<u32> = None;
        let mut receivers: Vec<usize> = step.receiver.into_iter().collect();
        let (mut at, mut followed) = (step.above, 0);
        loop {
            while let Some(above) = at.map(|at| &self.0[at]) {
                if above.definition == step.definition {
                    shallowest = Some(shallowest.map_or(above.nesting, |seen| seen.min(above.nesting)));
                }
                receivers.extend(above.receiver.filter(|receiver| !receivers.contains(receiver)));
                at = above.above;
            }
            let Some(&next) = receivers.get(followed) else {
                break;
            };
            at = Some(next);
            followed += 1;
        }
        shallowest.filter(|was| step.nesting > *was)
    }
}

/// A call of a generic method that a walk has still to follow.
struct Call {
    /// The assembly that holds the call, by its position.
    assembly: usize,
    /// The `MethodSpec` row that names the method.
    site: Token,
    /// The arguments that the body holding the call is made for, its type's and its own.
    type_arguments: Vec<TypeArg>,
    arguments: Vec<TypeArg>,
    /// The way to that body, when it is a generic one's.
    above: Option<usize>,
}

/// The state of the walk over the constructed types.
struct Walk<'p, 'a> {
    program: &'p Program<'a>,
    rule: Rule,
    /// Canonical names already expanded. Dedup is by NAME because the name is the identity.
    seen: BTreeSet<Box<str>>,
    found: Vec<Instantiation>,
    /// The step to each type in `found`.
    steps_to: Vec<usize>,
    /// Every step so far, those to the generic methods included.
    ways: Ways,
    /// The types that [`Rule::LeaveOut`] left out for having no end, by their canonical names.
    cut: Vec<Box<str>>,
    /// Under [`Rule::LeaveOut`], the calls of generic methods in the bodies of the types found.
    calls: VecDeque<Call>,
    /// Whether each definition that came back too deep is one without an end ([`Program::endless`]).
    endless: RefCell<BTreeMap<Definition, bool>>,
}

impl<'p, 'a> Walk<'p, 'a> {
    fn new(program: &'p Program<'a>, rule: Rule) -> Walk<'p, 'a> {
        Walk {
            program,
            rule,
            seen: BTreeSet::new(),
            found: Vec::new(),
            steps_to: Vec::new(),
            ways: Ways::default(),
            cut: Vec::new(),
            calls: VecDeque::new(),
            endless: RefCell::default(),
        }
    }

    /// How deep `arguments` nest, for [`Ways::grown_from`] to compare.
    fn nesting(&self, arguments: &[TypeArg]) -> u32 {
        let depth: fn(&TypeArg) -> u32 = match self.rule {
            Rule::Refuse => TypeArg::depth,
            Rule::LeaveOut => TypeArg::levels,
        };
        arguments.iter().map(depth).max().unwrap_or(0)
    }

    /// Whether the walk goes no further than `step`, which `name` spells and whose arguments nest too deep
    /// for a cycle when `too_deep` says so.
    ///
    /// Under [`Rule::Refuse`] a definition that comes back deeper refuses the set at once. Under
    /// [`Rule::LeaveOut`] it goes on to [`CYCLE_DEPTH`], and past that where the definition has an end
    /// ([`Program::endless`]): `Describe<T>` that calls `Describe<List<int>>` needs one body more, not one for each.
    ///
    /// **BOTH END AT [`MOST_LEVELS`] WHATEVER LEADS THERE,** so no walk goes on because this did not see what comes
    /// back.
    fn ends_at(
        &self,
        step: &Step,
        name: &str,
        too_deep: impl FnOnce() -> bool,
    ) -> Result<bool, Refusal> {
        let grown_from = self.ways.grown_from(step);
        let far_deeper = step.nesting > step.written + MOST_LEVELS;
        let grown_from = grown_from.or(far_deeper.then_some(step.written));
        match self.rule {
            Rule::Refuse => {
                if let Some(was) = grown_from {
                    return Err(Refusal::GrowthOnCycle {
                        definition: match &step.definition {
                            Definition::Type(definition) => definition.clone(),
                            Definition::Method(..) => Box::from(name),
                        },
                        name: Box::from(name),
                        was,
                        now: step.nesting,
                    });
                }
                if step.length >= PATH_BACKSTOP {
                    return Err(Refusal::PathBackstop);
                }
                Ok(false)
            }
            Rule::LeaveOut => Ok(far_deeper || grown_from.is_some() && too_deep() && self.is_endless(&step.definition)),
        }
    }

    /// [`Program::endless`], asked once for each definition.
    fn is_endless(&self, definition: &Definition) -> bool {
        let known = self.endless.borrow().get(definition).copied();
        known.unwrap_or_else(|| {
            let endless = self.program.endless(definition);
            self.endless.borrow_mut().insert(definition.clone(), endless);
            endless
        })
    }

    /// Adds `ty` to the set if it is a closed instantiation that is not in it. `above` is the way to what
    /// names it.
    ///
    /// Under [`Rule::Refuse`] it goes on at once to every instantiation that the definition reaches under
    /// the same substitution. Under [`Rule::LeaveOut`] those wait for [`expand_found`](Self::expand_found):
    /// a type that a short way leads to is then not met first at the end of a long one, and a long way
    /// takes no stack.
    fn visit(&mut self, ty: &TypeArg, above: Option<usize>) -> Result<(), Refusal> {
        self.visit_written(ty, above, None)
    }

    /// [`visit`](Self::visit) for a root that a consumer derives from the type found at `index`. It is no deeper
    /// than what the code wrote when that type is not, so a consumer cannot go on deriving without end either.
    fn visit_derived(&mut self, ty: &TypeArg, index: usize) -> Result<(), Refusal> {
        let written = self.ways.0[self.steps_to[index]].written;
        self.visit_written(ty, None, Some(written))
    }

    /// [`visit`](Self::visit), with how deep the roots' arguments nest where `above` does not say it.
    fn visit_written(
        &mut self,
        ty: &TypeArg,
        above: Option<usize>,
        written: Option<u32>,
    ) -> Result<(), Refusal> {
        let TypeArg::Instance {
            definition,
            value_type,
            arguments,
        } = ty
        else {
            return Ok(());
        };
        if !ty.is_closed() {
            return Ok(());
        }
        let name = ty.name().into_boxed_str();
        if self.seen.contains(&name) {
            return Ok(());
        }
        let nesting = self.nesting(arguments);
        let mut step = self
            .ways
            .below(above, None, Definition::Type(definition.clone()), nesting);
        step.written = written.unwrap_or(step.written);
        if self.ends_at(&step, &name, || nests_too_deep(ty, &mut Vec::new()))? {
            if !self.cut.contains(&name) {
                self.cut.push(name);
            }
            return Ok(());
        }
        self.seen.insert(name);
        let spelled = self.program.canonical(ty).into_boxed_str();
        self.found.push(Instantiation {
            definition: definition.clone(),
            arguments: arguments.clone(),
            value_type: *value_type,
            tag: exception_tag_for_name("", &spelled),
            handle: instantiation_handle(&spelled),
            name: spelled,
        });
        let way = self.ways.hold(step);
        self.steps_to.push(way);
        match self.rule {
            Rule::Refuse => self.expand(definition, arguments, way),
            Rule::LeaveOut => Ok(()),
        }
    }

    /// Adds what the definition of the type found at `index` reaches under its arguments.
    fn expand_found(&mut self, index: usize) -> Result<(), Refusal> {
        let ty = self.found[index].clone();
        self.expand(&ty.definition, &ty.arguments, self.steps_to[index])
    }

    /// Every instantiation reachable from `definition` once its type parameters are `arguments`, in
    /// every declaration that the name can mean ([`Program::declarations`]). `way` leads to it.
    ///
    /// A definition in an assembly that the program was not given has none. It is named and not walked,
    /// which is the stated boundary of the set (see [`Program`]) and no silent skip.
    fn expand(
        &mut self,
        definition: &str,
        arguments: &[TypeArg],
        way: usize,
    ) -> Result<(), Refusal> {
        for (index, row) in self.program.declarations(definition) {
            self.expand_declaration(index, row, arguments, way)?;
        }
        Ok(())
    }

    /// Every instantiation reachable from one declaration once its type parameters are `arguments`:
    /// its base type and interfaces, its fields, and what its methods name ([`Program::body_edges`]).
    fn expand_declaration(
        &mut self,
        index: usize,
        row: u32,
        arguments: &[TypeArg],
        way: usize,
    ) -> Result<(), Refusal> {
        let (edges, calls) = self.program.named_in_type(index, row);
        if self.rule == Rule::LeaveOut {
            self.calls.extend(calls.into_iter().map(|site| Call {
                assembly: index,
                site,
                type_arguments: arguments.to_vec(),
                arguments: Vec::new(),
                above: Some(way),
            }));
        }
        self.visit_edges(&edges, arguments, &[], way)
    }

    /// Visits every instantiation in `edges` once `!n` and `!!n` in them are `type_arguments` and
    /// `arguments`. An edge that mentions a parameter with no argument stays open and is passed over.
    fn visit_edges(
        &mut self,
        edges: &Edges,
        type_arguments: &[TypeArg],
        arguments: &[TypeArg],
        way: usize,
    ) -> Result<(), Refusal> {
        if self.rule == Rule::Refuse
            && let Some(refusal) = &edges.undecoded
        {
            return Err(refusal.clone());
        }
        for edge in &edges.types {
            let Some(closed) = edge.substitute(type_arguments, arguments) else {
                continue;
            };
            let mut nested = Vec::new();
            collect_closed(&closed, &mut nested);
            for instantiation in &nested {
                self.visit(instantiation, Some(way))?;
            }
        }
        Ok(())
    }
}

/// Refuses a set in which two instantiations have one handle ([`Refusal::HandleCollision`]).
fn refuse_collisions(found: &[Instantiation]) -> Result<(), Refusal> {
    let mut minted: BTreeMap<u32, &str> = BTreeMap::new();
    for entry in found {
        if let Some(first) = minted.insert(entry.handle.0, &entry.name)
            && *first != *entry.name
        {
            return Err(Refusal::HandleCollision {
                first: Box::from(first),
                second: entry.name.clone(),
                handle: entry.handle.0,
            });
        }
    }
    Ok(())
}

/// Refuses `other` beside `known`, two constructed types of one canonical spelling, when they are not one type
/// ([`Refusal::OneFullName`]): a type in the one is another assembly's than in the other.
///
/// An image has one table, one set of bodies and one set of static fields for a spelling. Where a build tells the types apart that only one
/// assembly can name ([`Assembly::telling_apart`]), these have two spellings, and two types that two libraries show are left.
fn refuse_two_types(program: &Program<'_>, known: &TypeArg, other: &TypeArg) -> Result<(), Refusal> {
    if known.name() == other.name() {
        return Ok(());
    }
    Err(Refusal::one_full_name(&program.with_assemblies(known), &program.with_assemblies(other)))
}

/// Refuses two argument lists of one virtual generic method that have one canonical spelling and name different
/// types, `Same<A::Item>` and `Same<B::Item>` ([`Refusal::OneFullName`]).
///
/// A dispatch table has one slot, and an interface's table one tag, for each argument list by its canonical
/// spelling, so both calls would run the body of one.
///
/// **WHICH TYPES DECLARE THE TWO METHODS DOES NOT MATTER.** Every type with a method of that name, number of type
/// parameters and parameters has a slot for each argument list that any such method is called at
/// ([`MonoPlan::virtual_method_instantiations`]).
fn refuse_two_bodies_for_one_slot(
    program: &Program<'_>,
    pairs: &[MethodPair],
) -> Result<(), Refusal> {
    let Some(module) = program.assemblies.first() else {
        return Ok(());
    };
    // A call of a slot, with its type arguments as a program that tells names apart spells them.
    type Told<'a> = (&'a MethodPair, String);
    let arguments_of = |pair: &MethodPair| {
        let arguments = pair.arguments.iter().map(|argument| program.from_sig(module, argument));
        arguments.collect::<Result<Vec<_>, _>>()
    };
    let mut slots: BTreeMap<(&str, u32, String), Vec<Told<'_>>> = BTreeMap::new();
    for pair in pairs {
        let arguments = arguments_of(pair)?;
        let spelled = |spelling: &dyn Fn(&TypeArg) -> String| -> String {
            arguments.iter().map(spelling).collect::<Vec<_>>().join(",")
        };
        let apart = spelled(&TypeArg::name);
        let slot = slots
            .entry((&*pair.method, pair.arity, spelled(&|argument| program.canonical(argument))))
            .or_default();
        if let Some((other, _)) = slot
            .iter()
            .find(|(other, arguments)| can_be_one_method(&other.parameters, &pair.parameters) && *arguments != apart)
        {
            let method = |pair: &MethodPair, arguments: &[TypeArg]| {
                let name = method_name(&pair.declaring, &pair.method, pair.arguments.len());
                let arguments: Vec<String> = arguments.iter().map(|argument| program.with_assemblies(argument)).collect();
                format!("{name}[{}]", arguments.join(","))
            };
            return Err(Refusal::one_full_name(&method(other, &arguments_of(other)?), &method(pair, &arguments)));
        }
        slot.push((pair, apart));
    }
    Ok(())
}

/// Whether two methods of one name and number of type parameters, whose parameters have these types, can be one virtual method and its override, or
/// an interface's method and its implementation, in some class. A type parameter of the type that declares a method (`!0`) stands there for any
/// type but one with a type parameter of the method in it (ECMA-335 6th ed II.9.9 and II.12.2).
fn can_be_one_method(one: &[SigType], other: &[SigType]) -> bool {
    fn of_the_method(ty: &SigType) -> bool {
        match ty {
            SigType::MVar(_) => true,
            SigType::GenericInst { arguments, .. } => arguments.iter().any(of_the_method),
            SigType::SzArray(inner) | SigType::Array { element: inner, .. } | SigType::Pointer(inner) | SigType::ByRef(inner) => of_the_method(inner),
            _ => false,
        }
    }
    fn can_be_one(one: &SigType, other: &SigType) -> bool {
        match (one, other) {
            (SigType::Var(_), ty) | (ty, SigType::Var(_)) => !of_the_method(ty),
            (
                SigType::GenericInst { definition: one, arguments: given },
                SigType::GenericInst { definition: other, arguments: also },
            ) => one == other && can_be_one_method(given, also),
            (SigType::Array { element: one, rank }, SigType::Array { element: other, rank: also }) => rank == also && can_be_one(one, other),
            (SigType::SzArray(one), SigType::SzArray(other))
            | (SigType::Pointer(one), SigType::Pointer(other))
            | (SigType::ByRef(one), SigType::ByRef(other)) => can_be_one(one, other),
            _ => one == other,
        }
    }
    one.len() == other.len() && one.iter().zip(other).all(|(one, other)| can_be_one(one, other))
}

/// One (generic method, call-site type arguments) pair -- the unit a tier emits a body for.
///
/// It names the DECLARING TYPE rather than carrying a metadata row, because a row is an index into
/// one assembly's tables and this set crosses assemblies. A name is the identity both tiers already
/// share.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MethodPair {
    /// The full name of the type declaring the body this pair runs.
    pub declaring: Box<str>,
    /// The method's name.
    pub method: Box<str>,
    /// Its declared parameter signature, still open where it mentions `!n` / `!!n`.
    pub parameters: Vec<SigType>,
    /// How many type parameters the method itself declares.
    pub arity: u32,
    /// The type arguments the CALL SITE supplied.
    pub arguments: Vec<SigType>,
}

impl Program<'_> {
    /// The name of `definition`'s base type, or `None` when it has none or `definition` is not one of
    /// ours to see.
    ///
    /// A constructed generic base answers its DEFINITION's name: `class C<T> : Base<T>` derives from
    /// `Base` whatever `T` is, because the override relation is between declarations. The type
    /// arguments matter to the tier that emits the bodies, not to whether the edge exists.
    fn base_of(&self, definition: &str) -> Option<String> {
        let &(index, row) = self.definitions.get(definition)?;
        let assembly = &self.assemblies[index];
        let extends = assembly.type_def(row)?.extends();
        if extends.0 == 0 {
            return None;
        }
        if extends.table() == table::TYPE_SPEC {
            instantiation_of(assembly, extends).map(|(name, _)| name)
        } else {
            type_def_full_name(assembly, extends)
        }
    }

    /// The vtable slot `pair`'s declaration occupies when its declaring type is a class: the type
    /// whose declaration introduced the slot, and whether that declaration hides an inherited virtual
    /// method of the same signature. `None` when the declaring type declares no virtual method with
    /// `pair`'s name, arity and parameters, or cannot be walked.
    ///
    /// A virtual method declared `newslot` introduces a slot of its own (ECMA-335 II.15.4.2.2),
    /// hiding any inherited virtual method with the same signature. One declared without `newslot`
    /// overrides the nearest inherited virtual method with that signature and occupies its slot. Two
    /// declarations share a slot exactly when this answers the same introducing type for both, and
    /// only then does a call naming one reach the other's body on a receiver that declares it.
    #[must_use]
    pub fn virtual_slot(&self, pair: &MethodPair) -> Option<VirtualSlot> {
        self.virtual_slot_at(&pair.declaring, pair)
    }

    /// [`Program::virtual_slot`] for the method with `pair`'s name, arity and parameters that
    /// `declaring` declares.
    fn virtual_slot_at(&self, declaring: &str, pair: &MethodPair) -> Option<VirtualSlot> {
        let mut owner: String = declaring.into();
        let mut newslot = self.declared_virtual(&owner, pair)?;
        for _ in 0..PATH_BACKSTOP {
            let inherited = self.inherited_virtual(&owner, pair);
            match inherited {
                Some((ancestor, ancestor_newslot)) if !newslot => {
                    owner = ancestor;
                    newslot = ancestor_newslot;
                }
                _ => {
                    return Some(VirtualSlot {
                        introduced_by: owner.into_boxed_str(),
                        hides_inherited: inherited.is_some(),
                    });
                }
            }
        }
        None
    }

    /// Whether `definition` itself declares a virtual method with `pair`'s name, arity and
    /// parameters: `Some(true)` when that declaration is `newslot`, `Some(false)` when it overrides.
    fn declared_virtual(&self, definition: &str, pair: &MethodPair) -> Option<bool> {
        let &(index, row) = self.definitions.get(definition)?;
        let type_def = self.assemblies[index].type_def(row)?;
        type_def.methods().find_map(|method| {
            let signature = method.signature()?;
            let same = method.is_virtual()
                && method.name() == Some(pair.method.as_ref())
                && signature.generic_param_count == pair.arity
                && signature.parameters == pair.parameters;
            same.then(|| method.flags() & METHOD_NEWSLOT != 0)
        })
    }

    /// The nearest proper ancestor of `definition` declaring a virtual method with `pair`'s name,
    /// arity and parameters, with whether that declaration is `newslot`.
    fn inherited_virtual(&self, definition: &str, pair: &MethodPair) -> Option<(String, bool)> {
        let mut at = self.base_of(definition)?;
        for _ in 0..PATH_BACKSTOP {
            if let Some(newslot) = self.declared_virtual(&at, pair) {
                return Some((at, newslot));
            }
            at = self.base_of(&at)?;
        }
        None
    }
}

/// The vtable slot a class's virtual method occupies, as [`Program::virtual_slot`] answers it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VirtualSlot {
    /// The type whose declaration introduced the slot: a `newslot` declaration, or the root of an
    /// override chain with no inherited declaration in view.
    pub introduced_by: Box<str>,
    /// Whether the introducing declaration hides an inherited virtual method of the same signature,
    /// so that the hierarchy holds two slots answering to one name and signature.
    pub hides_inherited: bool,
}

/// `mdNewSlot` (II.23.1.10) -- the method starts a new vtable slot rather than overriding one.
const METHOD_NEWSLOT: u32 = 0x0100;

/// The type definition whose full name is `full`, as [`type_def_full_name`] spells it, and which of
/// `references` declares it: `None` for `assembly` itself, which is asked first, or the first of them that
/// does. A consumer of a plan finds a type that no row of the module spells this way, for its bodies, its
/// descriptor and its static fields alike.
///
/// A nested type is found by its enclosing types and its own name together. Its row has only its own name
/// and an empty namespace, and records the type that encloses it elsewhere (ECMA-335 6th ed II.22.32).
///
/// A name with an assembly before it ([`Program::telling_names_apart`]) means the type of that reference and no
/// other.
#[must_use]
pub fn definition_named<'a>(
    assembly: &Assembly<'a>,
    references: &[&Assembly<'a>],
    full: &str,
) -> Option<(Option<usize>, TypeDef<'a>)> {
    let declared = |assembly: &Assembly<'a>, full: &str| {
        assembly.type_defs().find(|type_def| {
            type_def.name().is_some_and(|own| full.ends_with(own.name))
                && type_def_full_name(assembly, type_def.token()).as_deref() == Some(full)
        })
    };
    if let Some(type_def) = declared(assembly, full) {
        return Some((None, type_def));
    }
    let of_a_reference = references
        .iter()
        .enumerate()
        .find_map(|(ordinal, reference)| Some((Some(ordinal), declared(reference, full)?)));
    of_a_reference.or_else(|| {
        let (of, name) = full.split_once(OF_ASSEMBLY)?;
        let ordinal = references.iter().position(|each| each.assembly_name() == Some(of))?;
        Some((Some(ordinal), declared(references[ordinal], name)?))
    })
}

/// A type token's full name: the enclosing chain joined with `+`, prefixed by the OUTERMOST type's
/// namespace, exactly as .NET spells a nested type.
///
/// It works for a `TypeRef` as well as a `TypeDef`, and that is load-bearing: a reference carries
/// its own namespace and name, so the spelling never needs the defining assembly to be present.
///
/// Where the build tells the type from another assembly's of its name, the assembly's name comes first, `Lib::N.Item`
/// ([`Assembly::qualifier`]).
///
/// **PUBLIC BECAUSE A CONSUMER OF THE PLAN HAS TO ASK THE SAME QUESTION AND MUST NOT RE-SPELL IT.**
/// [`MonoBody::definition`] and [`MonoMethodBody::declaring`] are written by this function, and a
/// consumer that compares a type with one of them spells it here too, so the two sides cannot
/// drift. A second spelling of a nested chain is exactly where they would.
#[must_use]
pub fn type_def_full_name(assembly: &Assembly<'_>, token: Token) -> Option<String> {
    let out = assembly.type_full_name(token)?;
    Some(match assembly.qualifier(token) {
        Some(assembly) => format!("{assembly}{OF_ASSEMBLY}{out}"),
        None => out,
    })
}

/// `spelling` as .NET's `Type.ToString()` writes the type: without the assembly's name that a build of compiled code puts before some
/// types' names ([`Assembly::qualifier`]).
#[must_use]
pub fn without_assemblies(spelling: &str) -> String {
    let mut out = String::with_capacity(spelling.len());
    for part in spelling.split_inclusive(['[', ',', ']', '*', '&']) {
        out.push_str(part.split_once(OF_ASSEMBLY).map_or(part, |(_, name)| name));
    }
    out
}

/// One MONOMORPHIZED BODY a build emits: which definition's CIL supplies it, which instantiation it
/// is lowered under, and the function index it occupies.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MonoBody {
    /// The function index this body occupies -- past `max_rid`, in the SAME index space
    /// `Inst::Call { callee }` already names.
    ///
    /// **IT IS NOT A MethodDef RID AND THERE IS DELIBERATELY NO SYNTHETIC ONE.** The reachability
    /// walk's worklist is a `Vec<u32>` of FUNCTION INDICES; it calls its variable `rid` only because
    /// nothing has ever occupied an index above `max_rid`. So the index space EXTENDS and the
    /// boundary is DERIVED (`max_rid` is computed from the metadata) rather than maintained, which is
    /// the whole reason a synthetic rid -- a hand-maintained twin of a metadata row -- is not needed.
    pub index: u32,
    /// The instantiation's canonical spelling -- the identity half of the call-site key, and the
    /// only identity that survives an assembly boundary.
    pub instantiation: Box<str>,
    /// The definition's name, carried beside [`Self::arguments`] and `None` on the same terms: its full name,
    /// with its assembly's before it where another assembly comes first with a type of that full name
    /// ([`Program::telling_names_apart`]). [`definition_named`] reads it.
    /// Kept rather than split back out of the instantiation's spelling, because this crate has one
    /// speller and re-deriving a definition from a spelled name would be a second reading of it.
    pub definition: Option<Box<str>>,
    /// The CLOSED type arguments, carried rather than derived, for an instantiation the module
    /// spells through NO `TypeSpec` row of its own.
    ///
    /// **`None` IS THE ORDINARY CASE AND KEEPS EVERY EXISTING BODY BYTE-IDENTICAL:** the module
    /// named the instantiation, [`Self::spec`] is its row, and the arguments are decoded from it as
    /// they always were. `Some` is a body the CLOSURE found -- `ListEnumerator<int>` reached only
    /// through `List<int>.GetEnumerator`'s own CIL -- for which no row exists to decode, so the
    /// arguments the walk resolved travel with the body instead.
    pub arguments: Option<Vec<SigType>>,
    /// The `TypeSpec` token, in the module's OWN assembly, that spells this instantiation.
    ///
    /// **The token is kept rather than the arguments' names because the ARGUMENTS are what
    /// substitution needs, and they are `SigType`s whose `Class`/`ValueType` tokens are meaningful
    /// only in this assembly.** [`substitute_sig`]'s own documentation records why the name-keyed
    /// [`TypeArg`] cannot be converted back: doing so would have to invent tokens.
    pub spec: Token,
    /// The `MethodDef` rid of the definition method whose CIL body is lowered under the
    /// instantiation.
    ///
    /// **SEVERAL BODIES SHARE ONE RID -- that is what monomorphization IS**, and it is exactly why
    /// they cannot be rid-indexed: a second body written to one rid REPLACES the first, silently,
    /// which is what `lamella_aot::build::BuildError::DuplicateMethodBody` refuses.
    pub rid: u32,
    /// The method's name.
    pub name: Box<str>,
    /// The definition's own signature, still open where it mentions `!n`: what tells the method from the
    /// others of its name.
    ///
    /// A `MemberRef` whose parent is a `TypeSpec` carries the definition's signature (ECMA-335 6th ed II.9.8), so a
    /// call site's and this one compare with no substitution on either side.
    pub signature: SpelledSignature,
    /// WHICH ASSEMBLY'S METADATA `rid` INDEXES. See [`BodyOwner`].
    pub owner: BodyOwner,
    /// An abstract class method or an unsupported asynchronous delegate method reserves a
    /// virtual slot (ECMA-335 6th ed II.10.3, II.14.6), and so does a method that is generic itself: a call of
    /// one runs a body that is made for its own arguments ([`MonoMethodBody`]). The
    /// emitter places a trap at that index to preserve slot numbering.
    pub declaration_only: bool,
}

/// A planned method either has an implementation or reserves a dispatch slot (ECMA-335 6th ed
/// II.10.3). Interface declarations use the interface table and need no class slot (II.12.2).
fn planned_declaration_only(
    method: &Method<'_>,
    is_interface: bool,
    is_delegate: bool,
) -> Option<bool> {
    if method.body().is_some() {
        let generic = method
            .signature()
            .is_some_and(|signature| signature.generic_param_count > 0);
        return Some(generic);
    }
    if is_delegate && method.is_virtual() && method.is_runtime_impl() {
        return match method.name()? {
            "Invoke" => Some(false),
            "BeginInvoke" | "EndInvoke" => Some(true),
            _ => None,
        };
    }
    (method.is_abstract() && !is_interface).then_some(true)
}

/// Which assembly declares the definition whose CIL a [`MonoBody`] lowers.
///
/// # Why this is carried rather than re-derived
///
/// **THE COLLECTOR ALREADY KNOWS, AND ASKING AGAIN IS A RECURRING BUG CLASS.** Deciding
/// "which assembly is this rid in" a second time, at the emitter, means two answers that agree
/// until one of them meets a case the other does not -- and the disagreement is silent, because
/// `assembly.method(rid)` returns a perfectly good method from the WRONG assembly. So the owner is
/// decided once, where the name was resolved, and handed out.
///
/// **AN ORDINAL IS ONLY MEANINGFUL AGAINST THE REFERENCE LIST THE PLAN WAS BUILT WITH.** It is
/// the same ordinal a descriptor symbol, a statics region and a reference-owned `TypeHandle` all
/// encode, and they are identity -- so a plan built against one reference order and consumed
/// against another is a wrong bind, not a lookup failure. Build and consume with one list.
/// **DELIBERATELY NOT `Default`.** The safe-looking default is `Own`, which is exactly the value
/// a forgotten assignment would take and exactly the one that reads a rid out of the wrong
/// assembly without complaint. Constructing a body must state where its CIL lives.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BodyOwner {
    /// The assembly being built declares the definition: `rid` is its own `MethodDef` row.
    Own,
    /// A REFERENCED assembly declares it, at this ordinal in the reference list the plan was built
    /// with; `rid` is a `MethodDef` row of THAT assembly.
    Reference(u8),
}

impl BodyOwner {
    /// The assembly at `position` in a [`Program`] of the module and its references, in that order.
    /// `None` for a reference whose ordinal does not fit a byte: cut short, it would name another
    /// assembly.
    fn at(position: usize) -> Option<BodyOwner> {
        match position.checked_sub(1) {
            None => Some(BodyOwner::Own),
            Some(ordinal) => u8::try_from(ordinal).ok().map(BodyOwner::Reference),
        }
    }
}

/// One monomorphized body of a generic METHOD: the definition's CIL lowered under the type
/// arguments a single call site supplied.
///
/// # Why this is not a [`MonoBody`] with an extra field
///
/// **THE TWO AXES ARE KEYED DIFFERENTLY, AND THAT IS THE ONLY REASON THE TYPE AXIS COULD NOT BE
/// REUSED.** A type instantiation is found by `(spelling, method name, parameters)`, because a call
/// site names it through a `MemberRef` parented by a `TypeSpec` and the overload has to be told from
/// its siblings. A generic METHOD's call site names a `MethodSpec` row, and that row IS the
/// `(method, arguments)` pair, in the body that it stands in -- so the call site is the key, exactly,
/// with no spelling comparison and no overload question. Folding both into one struct would mean one
/// field meaning two things depending on a second field, which is how a wrong bind gets written.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MonoMethodBody {
    /// The function index this body occupies -- past `max_rid`, in the same space
    /// [`MonoBody::index`] uses and `Inst::Call { callee }` already names.
    pub index: u32,
    /// The `MethodDef` rid of the generic definition whose CIL is lowered under `arguments`.
    ///
    /// **SEVERAL BODIES SHARE ONE RID**, exactly as on the type axis -- `Pick<int>` and
    /// `Pick<string>` are one row and two bodies.
    pub rid: u32,
    /// The method's name.
    pub name: Box<str>,
    /// The call site's type arguments, closed, in `!!n` order -- what `!!0` substitutes to.
    pub arguments: Vec<SigType>,
    /// The arguments of the constructed type that declares the method, closed, in `!n` order -- what `!0`
    /// substitutes to: `Box<int>.With<string>` has `int` here. Empty for a method of any other type.
    pub type_arguments: Vec<SigType>,
    /// The canonical spelling of that constructed type, `` Box`1[System.Int32] ``, or `None` where
    /// [`type_arguments`](Self::type_arguments) is empty.
    pub constructed: Option<Box<str>>,
    /// The full name of the type DECLARING this body.
    ///
    /// It is for a reader: `Base::Tag<int>` and `Derived::Tag<int>` are two bodies of one name, one
    /// parameter list and one argument list, and only their rids tell them apart otherwise. What places
    /// a body in a dispatch table asks for the rid ([`MonoPlan::own_method_body`]).
    pub declaring: Box<str>,
    /// The method's name and its arguments, `Pick[System.Int32]`, for diagnostics. Not the lookup key:
    /// the call site is.
    pub instantiation: Box<str>,
    /// The canonical spelling of the pair, `` Program+Pick``1[System.Int32] ``
    /// ([`MethodInstantiation::name`]), which [`csharp_spelling`] reads as `Program.Pick<int>`.
    pub spelling: Box<str>,
    /// WHICH ASSEMBLY'S METADATA `rid` INDEXES -- the same field [`MonoBody`] carries, for the same
    /// reason. See [`BodyOwner`].
    pub owner: BodyOwner,
}

/// Every monomorphized body a module emits, and the map from a CALL SITE to the index its body
/// occupies.
///
/// # THE ORDERING IS FORCED, AND THIS TYPE IS WHAT MAKES IT EXPRESSIBLE
///
/// A reachability walk discovers a monomorphized body **the ordinary way, through `Inst::Call`** --
/// which it can only do if the resolver already answered a call with that body's index. So the plan
/// is built from METADATA ALONE, before anything is lowered: **collect, assign indices, THEN walk.**
/// On the RISC-V object path a body the walk never reached is a `stub()` that RETURNS -- a silent
/// wrong answer rather than a link error -- so getting this order wrong is not a build failure.
///
/// # A body can be another assembly's
///
/// A definition that a REFERENCED assembly declares is planned when the references are supplied
/// ([`for_assembly_with_references`](Self::for_assembly_with_references)). Its body carries a rid into
/// the OWNER's tables and CIL full of the owner's tokens, so a consumer reads [`MonoBody::owner`] before
/// it lowers one: read against the module, that rid is a real method of the wrong assembly.
///
/// # What it does not cover yet
///
/// - A call of a generic method in code that is copied out of a reference. Its `MethodSpec` row is the
///   reference's, and the calls bound here are named by the module's rows.
/// - An instantiation over a type that no row of the module names.
/// - A generic method of a constructed interface, where an object implements the interface at other arguments and is taken for this one
///   by variance ([`Unanswered::ByVariance`]).
///
/// Each of these leaves the call without a body, and the build refuses it. It never falls back to the
/// definition's own body, which would be one body serving every instantiation.
#[derive(Debug, Clone, Default)]
pub struct MonoPlan {
    bodies: Vec<MonoBody>,
    method_bodies: Vec<MonoMethodBody>,
    /// Every call of a generic method in the module's code that the plan LOWERS, with the index of the
    /// body it binds to. Several sites may share one index -- two rows naming the same
    /// `(method, arguments)` pair are one body -- and one row may stand at several, one for each planned
    /// body that closes it.
    ///
    /// A site ABSENT here is one the plan does not lower, and it then finds no binding at all and
    /// refuses `UnresolvedCall`. **That absence is load-bearing and is why nothing here falls back to
    /// the definition's own body**: binding a `MethodSpec` to the `MethodDef` it names produces a
    /// program that links, runs, and answers with `!!0` never substituted.
    ///
    /// **A VIRTUAL PAIR IS NOT IN HERE.** See [`Self::virtual_sites`].
    method_sites: BTreeMap<CallSite, u32>,
    /// The same map for a call that names a VIRTUAL generic method: the site, and the index of the
    /// body ITS OWN `MethodDef` contributes -- the base's declaration, which is the right answer for a
    /// base receiver and the WRONG one for every derived receiver. A method without code, an abstract one or an interface's, has no
    /// such body, and its site is here all the same: a call that is not here has no dispatch ([`Self::is_dispatched_in`]).
    ///
    /// **IT IS A SECOND FIELD RATHER THAN A FLAG, AND THAT IS THE WHOLE SAFETY PROPERTY.** A caller
    /// reading [`Self::method_index_of`] gets exactly what it always got: a body it may bind
    /// directly. Reaching a virtual pair takes [`Self::virtual_method_index_of`], which cannot be
    /// arrived at by accident and whose every caller must have decided what to do about dispatch.
    /// Folding the two into one map with a boolean beside it would make the safe read the DEFAULT
    /// read, and a caller that forgot to consult the boolean would emit a direct call to the base --
    /// a program that builds, links, runs and answers 5 where 42 is correct.
    virtual_sites: BTreeMap<CallSite, Option<u32>>,
    /// Every distinct VIRTUAL generic pair that a call in the module's code means: those that its
    /// `MethodSpec` table spells, in table order, and then those of the rows that a planned body closes.
    ///
    /// **A DISPATCH TABLE'S SLOTS ARE A PROGRAM-GLOBAL QUESTION AND THIS IS WHERE IT IS ANSWERED.**
    /// Which argument lists a virtual generic method expands into must be the same for EVERY type in
    /// a hierarchy: a `callvirt` through a `Base`-typed receiver computes its slot in `Base`'s
    /// numbering and indexes `Derived`'s table, so a per-type answer -- "the arguments THIS type has
    /// bodies for" -- would number the two differently the moment one of them failed to override.
    virtual_pairs: Vec<MethodPair>,
    /// For each planned body with a call that no body is made for, because the method it names
    /// instantiates itself without end: the first such method, by its canonical spelling.
    endless_calls: BTreeMap<u32, Box<str>>,
    /// The types that [`stopped_before`](Self::stopped_before) answers for.
    endless_types: BTreeSet<Box<str>>,
    /// The virtual generic methods of the module's own that its code calls: what an assembly that uses the module answers for its own types.
    called: Vec<CalledMethod>,
    /// The plans that [`library`](Self::library) gives.
    libraries: Vec<Option<Rc<MonoPlan>>>,
    /// The bodies that [`only_for_a_library`](Self::only_for_a_library) answers for.
    only_for_a_library: BTreeSet<u32>,
    /// What [`unwritten_answers`](Self::unwritten_answers) gives.
    unwritten: Vec<UnwrittenAnswer>,
}

/// A virtual generic method of the module's own that a library's call would run, where the plan has no body for the call: the module cannot write
/// its type arguments.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnwrittenAnswer {
    /// The method's `MethodDef` row.
    pub rid: u32,
    /// The method, by its type: `Mine.Tag`.
    pub method: Box<str>,
    /// What the library calls, with its arguments: `` Node+Accept``1[Lib.Result] ``.
    pub called: Box<str>,
    /// The library's name.
    pub library: Box<str>,
}

/// A virtual generic method that the module declares and calls, with the arguments as the module's rows write them.
#[derive(Debug, Clone, PartialEq, Eq)]
struct CalledMethod {
    /// Its `MethodDef` row.
    rid: u32,
    /// The arguments of the type that declares it, none for an ordinary type.
    type_arguments: Vec<SigType>,
    /// The method's own.
    arguments: Vec<SigType>,
}

/// A call of a generic method in the module's code: the `MethodSpec` row that names it, and, when the row
/// mentions a type parameter, the function index of the planned body that the call stands in, whose
/// arguments close it. A row that is closed by itself means one method wherever it stands, and has `None`.
type CallSite = (Option<u32>, Token);

/// What `sites` has for the call at `spec` in the planned body `within`.
fn at_site<T: Copy>(sites: &BTreeMap<CallSite, T>, within: Option<u32>, spec: Token) -> Option<T> {
    sites
        .get(&(within, spec))
        .or_else(|| sites.get(&(None, spec)))
        .copied()
}

/// `arguments` as the module could have written them, or `None` when it has no row for a type in them.
fn expressed(arguments: &[TypeArg], tokens: &BTreeMap<String, Token>) -> Option<Vec<SigType>> {
    arguments
        .iter()
        .map(|argument| type_arg_to_sig(argument, tokens))
        .collect()
}

/// The generic-METHOD half of a [`MonoPlan`], before it is joined with the type half.
///
/// It is a named struct rather than a tuple because the two maps of call sites in it are the two halves
/// of the virtual-generic guard, and they are the same TYPE -- so a tuple would put the safe map and
/// the unsafe one one position apart with nothing to catch a swap.
#[derive(Default)]
struct MethodAxis {
    method_bodies: Vec<MonoMethodBody>,
    /// The class library's runtime-provided generic constructor helper.
    activator: Option<(usize, u32)>,
    /// The body of each call that a caller may bind DIRECTLY.
    method_sites: BTreeMap<CallSite, u32>,
    /// The base's body, when it has one, for each call that must DISPATCH.
    virtual_sites: BTreeMap<CallSite, Option<u32>>,
    virtual_pairs: Vec<MethodPair>,
    called: Vec<CalledMethod>,
    endless_calls: BTreeMap<u32, Box<str>>,
    /// The body of each planned method, by the assembly that declares it, its row there, the arguments of
    /// the type that declares it and its own arguments.
    planned: BTreeMap<(usize, u32, Vec<TypeArg>, Vec<TypeArg>), u32>,
    /// The bodies whose code is the module's own: the index, the row and the two argument lists of each.
    own: Vec<(u32, u32, Vec<TypeArg>, Vec<TypeArg>)>,
}

impl MethodAxis {
    /// One body for each method of `closed` that the module can spell, numbered from `next`, and the body
    /// that each call of a generic method in the module's code binds to. `bodies` is the type half, whose
    /// types `planned` has by their spellings, and `tokens` what the module's rows name.
    ///
    /// **[`Program::callee`] SAYS WHAT EACH CALL MEANS, AS IT SAID IT TO THE WALK THAT MADE `closed`**, so
    /// a call binds to a body that the walk found or to none. A row that is closed by itself is asked about
    /// once. A row that mentions a type parameter (`Inner<!!0>` in `Outer<T>`) is asked about in each
    /// planned body that holds it, at that body's arguments.
    ///
    /// **A VIRTUAL GENERIC METHOD'S OWN PAIR IS PLANNED, AND ITS CALL SITE IS PUT SOMEWHERE AN ORDINARY
    /// BIND CANNOT REACH.** A `callvirt` at a `MethodSpec` names ONE `MethodDef` -- the declaration,
    /// not the override -- so the body lowered from that token is the BASE's, and binding it is a
    /// program that links, runs and calls the wrong method on a derived receiver.
    ///
    /// **THE GUARD IS NOT "DO NOT PLAN IT", BECAUSE THAT FORBIDS THE CORRECT PROGRAM TOO** -- a base
    /// receiver holding a base object has to reach that very body. It is instead that the base's body is
    /// planned and its call site lands in a map no ordinary caller reads, and that every OVERRIDE at the
    /// same arguments is planned too: `closed` holds them, though no call names one. A tier that reaches
    /// these through a dispatch table answers correctly, and one that does not reach them at all refuses.
    ///
    /// Everything declined here is declined by ABSENCE, which is safe on this tier: a call site with no
    /// body has no binding, and `resolve` then answers `UnresolvedCall` rather than falling back to the
    /// open definition.
    fn of(
        program: &Program<'_>,
        closed: &Closed,
        (bodies, planned): (&[MonoBody], &BTreeMap<Box<str>, TypeArg>),
        tokens: &BTreeMap<String, Token>,
        next: &mut u32,
    ) -> MethodAxis {
        let mut axis = MethodAxis::default();
        for method in &closed.methods {
            axis.plan(program, method, tokens, next);
        }
        // A constructor call needs a distinct body for each T. Number it like
        // a direct generic call so both the eager and reachability builds see it.
        if closed.seams.iter().any(|(seam, _)| *seam == Seam::CreateInstance)
            && let Some((owner, rid)) = Self::activator_definition(program)
        {
            axis.activator = Some((owner, rid));
            let (declaring, name, _) = Seam::CreateInstance.method();
            for (seam, arguments) in &closed.seams {
                if *seam == Seam::CreateInstance && arguments.len() == 1 {
                    let helper = MethodInstantiation::new(owner, rid, declaring, name, Vec::new(), arguments.clone());
                    axis.plan(program, &helper, tokens, next);
                }
            }
        }
        let Some(module) = program.assemblies.first() else {
            return axis;
        };
        let mut open: BTreeSet<Token> = BTreeSet::new();
        for row in 1..=module.tables().row_count(table::METHOD_SPEC) {
            let spec = Token::new(table::METHOD_SPEC, row);
            match program.callee(0, spec, &[], &[]) {
                Err(Refusal::OpenCall { .. }) => {
                    open.insert(spec);
                }
                callee => axis.bind(program, closed, tokens, (None, spec), callee),
            }
        }
        if open.is_empty() {
            return axis;
        }
        let of_types = bodies
            .iter()
            .filter(|body| body.owner == BodyOwner::Own && !body.declaration_only)
            .filter_map(|body| {
                let TypeArg::Instance { arguments, .. } = planned.get(&body.instantiation)? else {
                    return None;
                };
                Some((
                    body.index,
                    body.rid,
                    arguments.to_vec(),
                    Vec::<TypeArg>::new(),
                ))
            });
        let of_methods = core::mem::take(&mut axis.own);
        for (index, rid, type_arguments, arguments) in of_types.chain(of_methods) {
            let Some(body) = module.method(rid).and_then(|method| method.body()) else {
                continue;
            };
            for instruction in body.code.iter() {
                if let Operand::Token(spec) = instruction.operand
                    && open.contains(&spec)
                {
                    let callee = program.callee(0, spec, &type_arguments, &arguments);
                    axis.bind(program, closed, tokens, (Some(index), spec), callee);
                }
            }
        }
        axis
    }

    /// Only the core library's runtime-provided declaration supplies templates.
    fn activator_definition(program: &Program<'_>) -> Option<(usize, u32)> {
        let (declaring, name, _) = Seam::CreateInstance.method();
        let (namespace, ty) = declaring.rsplit_once('.')?;
        let (owner, core) = program.assemblies.iter().enumerate().find(|(_, a)| a.is_core_library())?;
        let helper = core.find_type(namespace, ty)?.methods().find(|m| {
            m.name() == Some(name) && m.is_static() && core.is_runtime_provided(m.token())
                && m.signature().is_some_and(|s| {
                    s.generic_param_count == 1 && s.parameters.is_empty() && s.return_type == SigType::MVar(0)
                })
        })?;
        Some((owner, helper.rid()))
    }

    /// Plans the body of `method`, once, when the module can spell its arguments.
    ///
    /// A method of a constructed type has no body where another assembly declares the type's full name first, and its call is refused then. An object of
    /// the type is laid out by the first type of the name, so the body would write the fields of another.
    fn plan(
        &mut self,
        program: &Program<'_>,
        method: &MethodInstantiation,
        tokens: &BTreeMap<String, Token>,
        next: &mut u32,
    ) {
        let Some(definition) = program.definition(method) else {
            return;
        };
        let type_arguments = method.type_arguments.clone();
        let first = program.definitions.get(&method.declaring).map(|&(owner, _)| owner);
        if !type_arguments.is_empty() && first != Some(method.owner) {
            return;
        }
        let key = (method.owner, method.rid, type_arguments.clone(), method.arguments.clone());
        if self.planned.contains_key(&key) {
            return;
        }
        let (Some(name), Some(owner), Some(of_the_type), Some(arguments)) = (
            definition.name(),
            BodyOwner::at(method.owner),
            expressed(&type_arguments, tokens),
            expressed(&method.arguments, tokens),
        ) else {
            return;
        };
        let constructed = (!type_arguments.is_empty()).then(|| {
            let ty = TypeArg::Instance {
                definition: method.declaring.clone(),
                value_type: false,
                arguments: type_arguments.clone(),
            };
            program.canonical(&ty).into_boxed_str()
        });
        let spelled: Vec<String> = method.arguments.iter().map(TypeArg::name).collect();
        let index = *next;
        *next += 1;
        if owner == BodyOwner::Own {
            self.own.push((index, method.rid, type_arguments, method.arguments.clone()));
        }
        self.planned.insert(key, index);
        self.method_bodies.push(MonoMethodBody {
            index,
            rid: method.rid,
            name: Box::from(name),
            arguments,
            type_arguments: of_the_type,
            constructed,
            declaring: method.declaring.clone(),
            instantiation: format!("{name}[{}]", spelled.join(",")).into_boxed_str(),
            spelling: method.name.clone(),
            owner,
        });
    }

    /// Binds the call at `site` to the body of what it means, or notes that it has none because the method
    /// has no end.
    fn bind(
        &mut self,
        program: &Program<'_>,
        closed: &Closed,
        tokens: &BTreeMap<String, Token>,
        site: CallSite,
        callee: Result<Callee, Refusal>,
    ) {
        let (method, dispatched) = match callee {
            Ok(Callee::Method(method)) => (method, false),
            Ok(Callee::Dispatched(method)) => (method, true),
            Ok(Callee::Seam(Seam::CreateInstance, arguments)) => {
                if let Some((owner, rid)) = self.activator
                    && let Some(&index) = self.planned.get(&(owner, rid, Vec::new(), arguments))
                {
                    self.method_sites.insert(site, index);
                }
                return;
            }
            Ok(Callee::Seam(..)) | Err(_) => return,
        };
        match closed.why_unanswered(&method) {
            None | Some(Unanswered::Explicit) => {}
            Some(Unanswered::Endless) => {
                if let (Some(body), _) = site {
                    self.endless_calls.entry(body).or_insert(method.name);
                }
                return;
            }
            Some(Unanswered::ByVariance) => return,
        }
        if dispatched {
            let Some(pair) = Self::virtual_pair(program, &method, tokens) else {
                return;
            };
            if method.owner == 0
                && let Some(type_arguments) = expressed(&method.type_arguments, tokens)
            {
                let called = CalledMethod { rid: method.rid, type_arguments, arguments: pair.arguments.clone() };
                if !self.called.contains(&called) {
                    self.called.push(called);
                }
            }
            if !self.virtual_pairs.contains(&pair) {
                self.virtual_pairs.push(pair);
            }
        }
        let planned = self
            .planned
            .get(&(method.owner, method.rid, method.type_arguments, method.arguments))
            .copied();
        if dispatched {
            self.virtual_sites.insert(site, planned);
        } else if let Some(index) = planned {
            self.method_sites.insert(site, index);
        }
    }

    /// The virtual method `declaration` as a dispatch table keys it, or `None` when its signature does not
    /// decode or the module cannot spell its arguments.
    fn virtual_pair(
        program: &Program<'_>,
        declaration: &MethodInstantiation,
        tokens: &BTreeMap<String, Token>,
    ) -> Option<MethodPair> {
        let definition = program.definition(declaration)?;
        let signature = definition.signature()?;
        let parameters = if declaration.owner == 0 {
            signature.parameters
        } else {
            let written = |ty| program.from_sig(&program.assemblies[declaration.owner], ty).ok();
            signature.parameters.iter().map(|ty| restated(&written(ty)?, tokens)).collect::<Option<_>>()?
        };
        Some(MethodPair {
            declaring: declaration.declaring.clone(),
            method: Box::from(definition.name()?),
            parameters,
            arity: signature.generic_param_count,
            arguments: expressed(&declaration.arguments, tokens)?,
        })
    }

    /// The method that a library calls, `called`, as the module's tables key it. `None` where the module cannot write the arguments of the call:
    /// no row of it names a type among them, or it calls another type by that name. The module's classes have no body for such a call, and their
    /// tables a trap in its place.
    fn pair_of_a_library(
        program: &Program<'_>,
        called: &MethodInstantiation,
        written: &[SigType],
        tokens: &BTreeMap<String, Token>,
    ) -> Option<MethodPair> {
        let pair = Self::virtual_pair(program, called, tokens)?;
        let (module, library) = (&program.assemblies[0], &program.assemblies[called.owner]);
        let alike = |(here, there): (&SigType, &SigType)| spell_sig(module, here).is_some_and(|name| Some(name) == spell_sig(library, there));
        pair.arguments.iter().zip(written).all(alike).then_some(pair)
    }
}

/// `ty`, which can mention type parameters, as the module's rows write it, or `None` when the module has no row for a type in it.
fn restated(ty: &TypeArg, tokens: &BTreeMap<String, Token>) -> Option<SigType> {
    let within = |inner: &TypeArg| restated(inner, tokens).map(Box::new);
    Some(match ty {
        TypeArg::Var(number) => SigType::Var(*number),
        TypeArg::MVar(number) => SigType::MVar(*number),
        TypeArg::Pointer(inner) => SigType::Pointer(within(inner)?),
        TypeArg::ByRef(inner) => SigType::ByRef(within(inner)?),
        TypeArg::SzArray(element) => SigType::SzArray(within(element)?),
        TypeArg::Array { element, rank } => SigType::Array { element: within(element)?, rank: *rank },
        TypeArg::Instance { definition, value_type, arguments } => {
            let token = *tokens.get(&**definition)?;
            let definition = if *value_type { SigType::ValueType(token) } else { SigType::Class(token) };
            let arguments = arguments.iter().map(|argument| restated(argument, tokens)).collect::<Option<_>>()?;
            SigType::GenericInst { definition: Box::new(definition), arguments }
        }
        TypeArg::Primitive(_) | TypeArg::Named { .. } => type_arg_to_sig(ty, tokens)?,
    })
}

/// Whether `assembly` declares a virtual generic method, or overrides or implements one.
fn has_virtual_generic_methods(assembly: &Assembly<'_>) -> bool {
    let of_a_method = (1..=assembly.tables().row_count(table::GENERIC_PARAM))
        .filter_map(|row| assembly.tables().row(table::GENERIC_PARAM, row))
        .map(|row| row.raw(2))
        .filter(|owner| owner & 1 == 1)
        .map(|owner| owner >> 1);
    let mut of_a_method: Vec<u32> = of_a_method.collect();
    of_a_method.dedup();
    of_a_method.into_iter().any(|rid| assembly.method(rid).is_some_and(|method| method.is_virtual()))
}

/// The places in `references` of the assemblies that the build of `library` is given: the class library, and what that assembly
/// references, in the order of the list. Its plan is made with those and no other. A class of another library that overrides a method of it brings
/// bodies into a plan, and those behind them would have other numbers than in the object.
pub fn references_of_its_own_build(references: &[&Assembly<'_>], library: &Assembly<'_>) -> Vec<usize> {
    let available: Vec<Assembly<'_>> = references.iter().map(|reference| **reference).collect();
    let referenced = Assembly::referenced_assemblies(library, &available);
    let is_given = |at: &usize| !core::ptr::eq(references[*at], library) && (references[*at].is_core_library() || referenced.contains(at));
    (0..references.len()).filter(is_given).collect()
}

impl MonoPlan {
    /// The plan for `assembly`'s own instantiations, numbering bodies from `first_index`.
    ///
    /// `first_index` is `max_rid + 1` for the module being built: every rid up to `max_rid` is a
    /// method's slot, so the first free index is the one after it.
    ///
    /// Each closed type contributes its managed methods and the virtual slots its class
    /// descriptor needs, including the runtime implementation of a delegate's `Invoke`
    /// (ECMA-335 6th ed II.14.6).
    ///
    /// **An UNDECODABLE method signature REFUSES the whole plan rather than skipping the method.**
    /// A skipped method cannot be keyed, so a call to it would bind to a same-named sibling -- the
    /// wrong-bind shape, not a missing-bind one. It is the same rule `decodable_params` follows.
    pub fn for_assembly(assembly: &Assembly<'_>, first_index: u32) -> Result<MonoPlan, Refusal> {
        Self::for_assembly_with_references(assembly, &[], first_index)
    }

    /// Plans the instantiations the CLOSURE finds that this module's own `TypeSpec` table does not
    /// name -- the transitive half of the type axis.
    ///
    /// The closure, `closed`, is rooted in this module alone ([`Roots::Program`]): the references supply
    /// the definitions it walks into, never roots of their own.
    ///
    /// The arguments are carried on the body rather than decoded from a row, because there is no row:
    /// the walk resolves them by NAME and [`type_arg_to_sig`] turns that back into a signature the
    /// module could have written, by looking each name up in `tokens`, the module's OWN
    /// ([`Self::named_tokens`]).
    ///
    /// **AN INSTANTIATION WHOSE ARGUMENTS CANNOT BE EXPRESSED IS SKIPPED, NOT GUESSED AT.** The call
    /// site is then refused, which is the direction that cannot put a wrong type in an image.
    ///
    /// So is a nested type whose full name two assemblies declare. Code that names a type of another assembly finds it by
    /// its name alone, and would get the first of the two.
    fn extend_with_instantiations<'a>(
        program: &Program<'a>,
        tokens: &BTreeMap<String, Token>,
        bodies: &mut Vec<MonoBody>,
        planned: &mut BTreeMap<Box<str>, TypeArg>,
        next: &mut u32,
        closed: &[Instantiation],
    ) -> Result<(), Refusal> {
        for instantiation in closed {
            let ty = TypeArg::Instance {
                definition: instantiation.definition.clone(),
                value_type: instantiation.value_type,
                arguments: instantiation.arguments.clone(),
            };
            if let Some(known) = planned.get(&instantiation.name) {
                refuse_two_types(program, known, &ty)?;
                continue;
            }
            let Some(arguments) = expressed(&instantiation.arguments, tokens) else {
                continue;
            };
            let (named, definition) = program.parts_of(&instantiation.definition);
            if definition.contains('+') && program.later_declarations.contains_key(definition) {
                continue;
            }
            let mut candidates = match named {
                Some(position) => position..position + 1,
                None => 0..program.assemblies.len(),
            };
            let found = candidates.find_map(|position| {
                let assembly = program.assemblies.get(position)?;
                let (_, declared) = definition_named(assembly, &[], definition)?;
                Some((position, declared))
            });
            let Some((position, type_def)) = found else {
                continue;
            };
            let Some(owner) = BodyOwner::at(position) else {
                continue;
            };
            planned.insert(instantiation.name.clone(), ty);
            let is_delegate = type_def.is_delegate();
            for method in type_def.methods() {
                let Some(declaration_only) =
                    planned_declaration_only(&method, type_def.is_interface(), is_delegate)
                else {
                    continue;
                };
                let Some(method_name) = method.name() else {
                    continue;
                };
                let signature = method
                    .signature()
                    .and_then(|signature| SpelledSignature::of(&program.assemblies[position], &signature));
                let Some(signature) = signature else {
                    continue;
                };
                bodies.push(MonoBody {
                    index: *next,
                    instantiation: instantiation.name.clone(),
                    definition: Some(instantiation.definition.clone()),
                    arguments: Some(arguments.clone()),
                    spec: Token::new(table::TYPE_SPEC, 0),
                    rid: method.rid(),
                    name: Box::from(method_name),
                    signature,
                    owner,
                    declaration_only,
                });
                *next += 1;
            }
        }
        Ok(())
    }

    /// [`for_assembly`](Self::for_assembly), with the REFERENCES available so an instantiation of a
    /// definition declared next door can be planned too.
    ///
    /// **AN EMPTY REFERENCE LIST REPRODUCES `for_assembly` EXACTLY, AND THAT IS THE SAFETY
    /// PROPERTY.** A `TypeRef` definition cannot resolve against no references, so every
    /// instantiation whose definition is imported is declined by the same path as before -- which
    /// is why the existing callers can keep calling `for_assembly` and emit byte-identical images
    /// while this grows underneath them.
    ///
    /// **PLANNING A CROSS-ASSEMBLY BODY IS NOT THE SAME AS BEING ABLE TO EMIT ONE.** The
    /// definition's CIL is in the OWNER's token space: every field, call and string literal in it
    /// is an owner token, while the emitted body lands in the CALLER's function table. A consumer
    /// that lowers one of these bodies with a resolver over the CALLER produces a body that links,
    /// boots and answers wrong. [`MonoBody::owner`] is what a consumer must read before it lowers.
    ///
    /// **THE REFERENCES SUPPLY DEFINITIONS, NOT ROOTS.** Every instantiation planned is one the
    /// assembly being built reaches: one its own rows name, or one named, under its arguments, by
    /// the body of a definition it instantiates. A reference's own methods are built with that
    /// reference, so an instantiation only they name is that build's to plan, not this one's.
    pub fn for_assembly_with_references<'a>(
        assembly: &Assembly<'a>,
        references: &[&Assembly<'a>],
        first_index: u32,
    ) -> Result<MonoPlan, Refusal> {
        Self::beside_libraries(assembly, references, first_index, Self::of_libraries(references))
    }

    /// The plan of each of `references` that [`library`](Self::library) gives of a plan that is made with them.
    #[must_use]
    pub fn of_libraries(references: &[&Assembly<'_>]) -> Vec<Option<Rc<MonoPlan>>> {
        let mut made = alloc::vec![None; references.len()];
        for position in 0..references.len() {
            Self::of_library(position, references, &mut made);
        }
        made.into_iter().map(Option::flatten).collect()
    }

    /// Makes the plan of the assembly at `position` of `references`, behind those of what it references, unless `made` has them.
    fn of_library(position: usize, references: &[&Assembly<'_>], made: &mut Vec<Option<Option<Rc<MonoPlan>>>>) {
        if made[position].is_some() {
            return;
        }
        made[position] = Some(None);
        let own = references_of_its_own_build(references, references[position]);
        for &at in &own {
            Self::of_library(at, references, made);
        }
        let library = references[position];
        let libraries: Vec<_> = own.iter().map(|&at| made[at].clone().flatten()).collect();
        if !has_virtual_generic_methods(library) && libraries.iter().all(Option::is_none) {
            return;
        }
        let own: Vec<_> = own.into_iter().map(|at| references[at]).collect();
        let first = library.tables().row_count(table::METHOD_DEF) + 1;
        let plan = Self::beside_libraries(library, &own, first, libraries);
        made[position] = Some(plan.ok().map(Rc::new));
    }

    /// The plan of the referenced assembly at `position` of the list that this plan was made with, as that assembly's own build makes it.
    /// `None` for one without a virtual generic method in it and in what it references, whose tables do not depend on its plan.
    ///
    /// It says what an assembly that uses the library has to know: which argument lists the library calls its virtual generic methods with,
    /// because each of them is a slot of the library's tables, and the number of the body in each.
    #[must_use]
    pub fn library(&self, position: usize) -> Option<&MonoPlan> {
        self.libraries.get(position)?.as_deref()
    }

    /// Whether the plan has the body at `index` for a library's calls alone: a library calls a virtual generic method that it declares, and an
    /// object of one of the module's types would run this body. The module's own code does not reach it.
    ///
    /// Whether an image does depends on what the program uses of the library, which this plan does not say. So a body that cannot be compiled
    /// may stand as a trap where this is true, and nowhere else.
    #[must_use]
    pub fn only_for_a_library(&self, index: u32) -> bool {
        self.only_for_a_library.contains(&index)
    }

    /// The module's methods that a library's calls would run and that have no body for them. A table has the method's own row in such a place, and a
    /// build has to put a trap there. An image that keeps one makes a call that this module cannot answer.
    #[must_use]
    pub fn unwritten_answers(&self) -> &[UnwrittenAnswer] {
        &self.unwritten
    }

    /// [`for_assembly_with_references`](Self::for_assembly_with_references), with the plans of the references.
    fn beside_libraries<'a>(
        assembly: &Assembly<'a>,
        references: &[&Assembly<'a>],
        first_index: u32,
        libraries: Vec<Option<Rc<MonoPlan>>>,
    ) -> Result<MonoPlan, Refusal> {
        let mut assemblies = Vec::with_capacity(1 + references.len());
        assemblies.push(*assembly);
        assemblies.extend(references.iter().map(|reference| **reference));
        let program = Program::new(&assemblies).telling_names_apart();
        program.refuse_one_table_entry()?;
        let mut bodies = Vec::new();
        let mut planned: BTreeMap<Box<str>, TypeArg> = BTreeMap::new();
        let mut next = first_index;
        for row in 1..=assembly.tables().row_count(table::TYPE_SPEC) {
            let spec = Token::new(table::TYPE_SPEC, row);
            let Some(signature) = assembly.type_spec_signature(spec) else {
                continue;
            };
            let SigType::GenericInst { definition, .. } = &signature else {
                continue;
            };
            let type_arg = program.from_sig(&assemblies[0], &signature)?;
            if !type_arg.is_closed() {
                continue;
            }
            let name = program.canonical(&type_arg).into_boxed_str();
            if let Some(known) = planned.get(&name) {
                refuse_two_types(&program, known, &type_arg)?;
                continue;
            }
            planned.insert(name.clone(), type_arg);
            let (SigType::Class(token) | SigType::ValueType(token)) = definition.as_ref() else {
                continue;
            };
            let owned = *token;
            let (owner, declaring, type_def) = if owned.table() == table::TYPE_DEF {
                match assembly.type_def(owned.row()) {
                    Some(type_def) => (BodyOwner::Own, assembly, type_def),
                    None => continue,
                }
            } else if owned.table() == table::TYPE_REF {
                match assembly.referenced_type(owned, references) {
                    Some((ordinal, type_def)) => {
                        let Ok(ordinal) = u8::try_from(ordinal) else {
                            continue;
                        };
                        (BodyOwner::Reference(ordinal), references[usize::from(ordinal)], type_def)
                    }
                    None => continue,
                }
            } else {
                continue;
            };
            let is_delegate = type_def.is_delegate();
            for method in type_def.methods() {
                let Some(declaration_only) =
                    planned_declaration_only(&method, type_def.is_interface(), is_delegate)
                else {
                    continue;
                };
                let method_name = method
                    .name()
                    .ok_or_else(|| undecodable("monomorphized method name"))?;
                let signature = method
                    .signature()
                    .and_then(|signature| SpelledSignature::of(declaring, &signature))
                    .ok_or_else(|| undecodable("monomorphized method signature"))?;
                bodies.push(MonoBody {
                    index: next,
                    instantiation: name.clone(),
                    definition: None,
                    arguments: None,
                    spec,
                    rid: method.rid(),
                    name: Box::from(method_name),
                    signature,
                    owner,
                    declaration_only,
                });
                next += 1;
            }
        }
        let called = Self::called_by_libraries(&program, &libraries)?;
        let declarations: Vec<MethodInstantiation> = called.iter().map(|(method, _)| method.clone()).collect();
        let vector_helpers = |found: &Instantiation| {
            vectors::INTERFACES.iter().filter_map(|&(interface, server)| {
                if found.definition.as_ref() != interface || found.arguments.len() != 1 {
                    return None;
                }
                // Restrict the special behavior to interfaces and helpers of the
                // core library. An application can declare the same simple names.
                let &(owner, _) = program.definitions.get(interface)?;
                let library = &assemblies[owner];
                if !library.is_core_library() {
                    return None;
                }
                // Internal types carry their defining assembly's qualifier in a linked build.
                let (namespace, name) = server.rsplit_once('.')?;
                let helper = library.find_type(namespace, name)?;
                let qualified = type_def_full_name(library, helper.token())?;
                Some(vectors::server(found, &qualified))
            }).collect()
        };
        let closed = program.closed_with(Roots::Program, &declarations, &vector_helpers)?;
        refuse_collisions(&closed.types)?;
        let tokens = Self::named_tokens(&program);
        let first_of_the_set = next;
        Self::extend_with_instantiations(
            &program,
            &tokens,
            &mut bodies,
            &mut planned,
            &mut next,
            &closed.types,
        )?;
        let mut axis = MethodAxis::of(&program, &closed, (&bodies, &planned), &tokens, &mut next);
        let mut unwritten = Vec::new();
        for (place, (method, written)) in called.iter().enumerate() {
            if !closed.answers_beside.iter().any(|(called, answer)| *called == place && answer.owner == 0) {
                continue;
            }
            if let Some(pair) = MethodAxis::pair_of_a_library(&program, method, written, &tokens) {
                if !axis.virtual_pairs.contains(&pair) {
                    axis.virtual_pairs.push(pair);
                }
                continue;
            }
            for (_, answer) in closed.answers_beside.iter().filter(|(called, answer)| *called == place && answer.owner == 0) {
                let name = program.definition(answer).and_then(|definition| definition.name()).unwrap_or_default();
                unwritten.push(UnwrittenAnswer {
                    rid: answer.rid,
                    method: format!("{}.{name}", answer.declaring).into(),
                    called: method.name.clone(),
                    library: assemblies[method.owner].assembly_name().unwrap_or_default().into(),
                });
            }
        }
        refuse_two_bodies_for_one_slot(&program, &axis.virtual_pairs)?;
        let mut only_for_a_library = BTreeSet::new();
        if !closed.answers_beside.is_empty() {
            // A vector helper used by the program must have a body even when
            // a library also calls a virtual generic method on one of its types.
            let own = program.closed_deriving(Roots::Program, &vector_helpers)?;
            let types: BTreeSet<&str> = own.types.iter().map(|ty| &*ty.name).collect();
            let of_a_type = bodies.iter().filter(|body| body.index >= first_of_the_set && !types.contains(&*body.instantiation));
            only_for_a_library.extend(of_a_type.map(|body| body.index));
            for method in closed.methods.iter().filter(|method| !own.methods.contains(method)) {
                let key = (method.owner, method.rid, method.type_arguments.clone(), method.arguments.clone());
                only_for_a_library.extend(axis.planned.get(&key));
            }
        }
        Ok(MonoPlan {
            bodies,
            method_bodies: axis.method_bodies,
            method_sites: axis.method_sites,
            virtual_sites: axis.virtual_sites,
            virtual_pairs: axis.virtual_pairs,
            endless_calls: axis.endless_calls,
            endless_types: closed.cut_types.into_iter().collect(),
            called: axis.called,
            libraries,
            only_for_a_library,
            unwritten,
        })
    }

    /// Each virtual generic method that a library declares and calls, as `program` names it, with its own arguments as the library writes them.
    /// `libraries` has the plans of `program`'s assemblies behind the first.
    fn called_by_libraries(
        program: &Program<'_>,
        libraries: &[Option<Rc<MonoPlan>>],
    ) -> Result<Vec<(MethodInstantiation, Vec<SigType>)>, Refusal> {
        let mut found = Vec::new();
        for (position, plan) in libraries.iter().enumerate() {
            let owner = position + 1;
            let library = &program.assemblies[owner];
            for called in plan.iter().flat_map(|plan| &plan.called) {
                let read = |types: &[SigType]| types.iter().map(|ty| program.from_sig(library, ty)).collect::<Result<Vec<_>, _>>();
                let row = Token::new(table::METHOD_DEF, called.rid);
                let declaring = library.method_def_owner(row).and_then(|ty| type_def_full_name(library, ty.token()));
                let name = library.method(called.rid).and_then(|method| method.name());
                let (Some(declaring), Some(name)) = (declaring, name) else {
                    return Err(undecodable("called virtual method"));
                };
                let arguments = (read(&called.type_arguments)?, read(&called.arguments)?);
                let method = MethodInstantiation::new(owner, called.rid, &declaring, name, arguments.0, arguments.1);
                found.push((method, called.arguments.clone()));
            }
        }
        Ok(found)
    }

    /// What `program` calls a type -> the MODULE's own token for it, over its `TypeDef` and `TypeRef` rows:
    /// what [`type_arg_to_sig`] turns a name back into. A type that the module declares keeps its plain name,
    /// and one of the same full name that it refers to has another ([`Program::telling_names_apart`]).
    fn named_tokens(program: &Program<'_>) -> BTreeMap<String, Token> {
        let mut tokens: BTreeMap<String, Token> = BTreeMap::new();
        let Some(assembly) = program.assemblies.first() else {
            return tokens;
        };
        for type_ref in assembly.type_refs() {
            if let Some(name) = program.name_of(assembly, type_ref.token()) {
                tokens.entry(name).or_insert(type_ref.token());
            }
        }
        for type_def in assembly.type_defs() {
            if let Some(name) = program.name_of(assembly, type_def.token()) {
                tokens.insert(name, type_def.token());
            }
        }
        tokens
    }

    /// The function index the call site at `spec` (a `MethodSpec` token that is closed by itself) binds
    /// to, or `None` when this plan does not lower that pair -- in which case the call site refuses
    /// rather than binding to the open definition.
    #[must_use]
    pub fn method_index_of(&self, spec: Token) -> Option<u32> {
        self.method_index_in(None, spec)
    }

    /// [`Self::method_index_of`] for a call site in the planned body whose function index is `within`.
    /// Its `MethodSpec` can mention the type parameters of that body, and then it means a pair of its own
    /// in each body it stands in: `Inner<!!0>` in `Outer<int>` is `Inner<int>`.
    #[must_use]
    pub fn method_index_in(&self, within: Option<u32>, spec: Token) -> Option<u32> {
        at_site(&self.method_sites, within, spec)
    }

    /// The index of the body the `MethodSpec` at `spec` names when that pair is VIRTUAL -- the
    /// BASE's declaration, which is the right body only for a receiver of the declaring type itself.
    ///
    /// **A CALLER THAT BINDS THIS DIRECTLY FROM A `callvirt` HAS WRITTEN THE DEFECT THE WHOLE
    /// SPLIT EXISTS TO PREVENT**, and it is a quiet one: the program builds, links, runs and answers
    /// with the base's implementation. Use it for a non-virtual `call` -- `base.Tag<int>(x)`, where
    /// binding exactly what the token names IS the semantics -- and otherwise only to type the call,
    /// with [`Self::virtual_method_instantiations`] supplying the dispatch.
    #[must_use]
    pub fn virtual_method_index_of(&self, spec: Token) -> Option<u32> {
        self.virtual_method_index_in(None, spec)
    }

    /// [`Self::virtual_method_index_of`] for a call site in the planned body whose function index is
    /// `within`, as [`Self::method_index_in`] is for a direct call.
    #[must_use]
    pub fn virtual_method_index_in(&self, within: Option<u32>, spec: Token) -> Option<u32> {
        at_site(&self.virtual_sites, within, spec).flatten()
    }

    /// Whether the call of a virtual generic method at the `MethodSpec` at `spec`, in the planned body `within`, has a dispatch: the plan has a body
    /// for every object that it can be made on. A call that has none is refused, because the receiver's table has no entry for it.
    #[must_use]
    pub fn is_dispatched_in(&self, within: Option<u32>, spec: Token) -> bool {
        at_site(&self.virtual_sites, within, spec).is_some()
    }

    /// The generic method that the planned body at function index `body` calls and that no body is made
    /// for, because the method instantiates itself without end ([`Unanswered::Endless`]), by its canonical
    /// spelling. `None` for a body whose calls all have one.
    #[must_use]
    pub fn endless_call(&self, body: u32) -> Option<&str> {
        self.endless_calls.get(&body).map(|name| &**name)
    }

    /// Whether the plan stopped before the constructed type spelled `name`, because the type instantiates itself without end
    /// ([`Closed::cut_types`]). Code that needs one of its bodies or its layout has none.
    #[must_use]
    pub fn stopped_before(&self, name: &str) -> bool {
        self.endless_types.contains(name)
    }

    /// The distinct argument lists a virtual generic method is called at anywhere in the module: one
    /// dispatch slot each, for every type in its hierarchy.
    ///
    /// **PROGRAM-GLOBAL BY CONSTRUCTION, WHICH IS THE PROPERTY A VTABLE NEEDS.** The order and the
    /// membership come from the module's own calls, so `Base` and `Derived` expand one declaration
    /// into the same slots in the same order -- and a `callvirt` computing its slot in `Base`'s
    /// numbering indexes the right entry of `Derived`'s table. Answering "the arguments this type
    /// has a body for" instead would renumber the moment a type in the middle failed to override.
    ///
    /// The key is the declaration's identity as ECMA-335 II.9.9 defines it for overriding -- name,
    /// generic ARITY and declared parameters -- and not the declaring type, because the whole point
    /// is that several types share these slots.
    ///
    /// **A TYPE PARAMETER OF THE DECLARING CLASS STANDS FOR ANY TYPE THERE,** because overriding is decided with the class's arguments in
    /// the place of its parameters: `Tag<T>(int, T)` in a class below `Box<int>` overrides `Tag<T>(B, T)` of `Box<B>`, and has every slot
    /// that a call of either one names.
    ///
    /// **THE PRICE IS PAID IN SLOTS AND NEVER IN CORRECTNESS.** Two UNRELATED hierarchies declaring
    /// the same signature share this list, so each expands into the union of both their argument
    /// lists and the surplus slots hold the open definition's rid -- a `stub()` nothing dispatches
    /// to, since a call site can only name an argument list that seeded the list in the first place.
    /// Narrowing the key to the hierarchy would save those slots and reintroduce exactly the
    /// disagreement the paragraph above describes, which is a bad trade at ~58 B a slot.
    #[must_use]
    pub fn virtual_method_instantiations(
        &self,
        method: &str,
        arity: u32,
        parameters: &[SigType],
    ) -> Vec<&[SigType]> {
        let mut found: Vec<&[SigType]> = Vec::new();
        for pair in &self.virtual_pairs {
            if pair.method.as_ref() != method
                || pair.arity != arity
                || !can_be_one_method(&pair.parameters, parameters)
            {
                continue;
            }
            if !found.iter().any(|seen| *seen == pair.arguments.as_slice()) {
                found.push(&pair.arguments);
            }
        }
        found
    }

    /// The index of the body of the module's own method at `MethodDef` row `rid`, at `arguments`, or `None`
    /// when it has none: an abstract declaration, or a method that no call reaches at these arguments.
    /// `constructed` is the canonical spelling of the constructed type whose method it is, `None` for a type
    /// that is not generic: `Lined<string>.Check<int>` and `Lined<long>.Check<int>` have a body each.
    ///
    /// This is what fills a slot of a dispatch table. Which slots there are is a property of the program
    /// ([`Self::virtual_method_instantiations`]), and which body sits in one is a property of the method
    /// that the type declares for it. **THE ROW IS THE KEY, BECAUSE A NAME IS NOT ONE:** a type can declare
    /// two methods of one name that are called at the same type arguments.
    #[must_use]
    pub fn own_method_body(
        &self,
        rid: u32,
        constructed: Option<&str>,
        arguments: &[SigType],
    ) -> Option<u32> {
        self.own_method_body_meant(rid, constructed, &|given| given == arguments)
    }

    /// [`own_method_body`](Self::own_method_body), where `meant` says which arguments are the ones: another assembly has them by their names.
    #[must_use]
    pub fn own_method_body_meant(
        &self,
        rid: u32,
        constructed: Option<&str>,
        meant: &dyn Fn(&[SigType]) -> bool,
    ) -> Option<u32> {
        let is_it = |body: &&MonoMethodBody| {
            body.owner == BodyOwner::Own && body.rid == rid && body.constructed.as_deref() == constructed && meant(&body.arguments)
        };
        self.method_bodies.iter().find(is_it).map(|body| body.index)
    }

    /// The index of the body of a generic method that a constructed type has, whoever declares the type: `declaring` is the full name of its
    /// definition, `constructed` its canonical spelling, and `rid` the method's row in the assembly that declares it. `meant` says whether a list
    /// of arguments, which the module's rows write, is the one that is meant.
    #[must_use]
    pub fn constructed_method_body(
        &self,
        (declaring, constructed): (&str, &str),
        rid: u32,
        meant: &dyn Fn(&[SigType]) -> bool,
    ) -> Option<u32> {
        let is_it = |body: &&MonoMethodBody| {
            body.rid == rid && *body.declaring == *declaring && body.constructed.as_deref() == Some(constructed) && meant(&body.arguments)
        };
        self.method_bodies.iter().find(is_it).map(|body| body.index)
    }

    /// Every generic-METHOD body to emit, in index order.
    #[must_use]
    pub fn method_bodies(&self) -> &[MonoMethodBody] {
        &self.method_bodies
    }

    /// The function index of the body that the constructed type spelled `instantiation` has for its method
    /// `name` with `signature`, or `None` when this plan does not carry that body.
    ///
    /// **THE WHOLE SIGNATURE IS THE KEY.** Two conversions of one type differ in the result alone, and
    /// `Tag(L x)` and `Tag<T>(L x)` in the number of their type parameters.
    ///
    /// `meant` says whether a body is the one, and is asked only where the type has several methods whose signatures are spelled alike
    /// ([`same_types`]).
    #[must_use]
    pub fn index_of(
        &self,
        instantiation: &str,
        name: &str,
        signature: &SpelledSignature,
        meant: &dyn Fn(&MonoBody) -> bool,
    ) -> Option<u32> {
        let mut alike = self.bodies.iter().filter(|body| {
            &*body.instantiation == instantiation
                && &*body.name == name
                && body.signature == *signature
        });
        let first = alike.next()?;
        let Some(second) = alike.next() else {
            return Some(first.index);
        };
        let mut all = [first, second].into_iter().chain(alike);
        all.find(|body| meant(body)).map(|body| body.index)
    }

    /// The `(definition full name, closed arguments)` a CLOSURE-FOUND instantiation carries, or
    /// `None` for one the module spells through a `TypeSpec` row of its own.
    ///
    /// **THE DESCRIPTOR PATH NEEDS THIS AND CANNOT GET IT FROM THE ROW**, because there is no row:
    /// an instantiation reached only through another body's CIL is named nowhere in the module's
    /// tables. A consumer that decodes [`MonoBody::spec`] alone gives such a type BODIES AND NO
    /// DESCRIPTOR -- it builds, links, and then dispatches through a vtable that was never laid.
    #[must_use]
    pub fn carried(&self, instantiation: &str) -> Option<(&str, &[SigType])> {
        self.bodies.iter().find_map(|body| {
            (&*body.instantiation == instantiation)
                .then(|| {
                    Some((
                        &**body.definition.as_ref()?,
                        &**body.arguments.as_ref()?,
                    ))
                })
                .flatten()
        })
    }

    /// Every body to emit, in index order.
    #[must_use]
    pub fn bodies(&self) -> &[MonoBody] {
        &self.bodies
    }

    /// The distinct INSTANTIATIONS this plan covers -- `(canonical spelling, the TypeSpec naming
    /// it)` -- in first-appearance order, one entry per type rather than one per body.
    ///
    /// This is the population a DESCRIPTOR is owed for: a body is per method, a descriptor is per
    /// TYPE, and emitting one per body would lay the same descriptor several times.
    #[must_use]
    pub fn instantiations(&self) -> Vec<(&str, Token)> {
        let mut out: Vec<(&str, Token)> = Vec::new();
        for body in &self.bodies {
            if !out.iter().any(|(name, _)| *name == &*body.instantiation) {
                out.push((&body.instantiation, body.spec));
            }
        }
        out
    }

    /// How many bodies this plan emits, both axes.
    #[must_use]
    pub fn len(&self) -> usize {
        self.bodies.len() + self.method_bodies.len()
    }

    /// Whether this plan emits nothing -- which is the case for every non-generic program, and is
    /// what keeps the ordinary path untouched.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.bodies.is_empty() && self.method_bodies.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use lamella_metadata::signature::calling;

    #[test]
    fn a_canonical_spelling_reads_as_csharp_writes_it() {
        for (canonical, csharp) in [
            ("System.Int32", "int"),
            ("System.IntPtr", "IntPtr"),
            ("Program", "Program"),
            ("Box`1[System.Int32]", "Box<int>"),
            (
                "System.Collections.Generic.List`1[System.String]",
                "List<string>",
            ),
            (
                "System.Collections.Generic.Dictionary`2[System.String,System.Collections.Generic.List`1[Program+Job]]",
                "Dictionary<string, List<Program.Job>>",
            ),
            ("Shelf`1+Enumerator[System.Int32]", "Shelf<int>.Enumerator"),
            (
                "Shelf`1+Slot`2[System.Int32,System.Char,Point]",
                "Shelf<int>.Slot<char, Point>",
            ),
            ("System.Nullable`1[System.Int32]", "int?"),
            ("Box`1[System.Nullable`1[Point]]", "Box<Point?>"),
            ("Box`1[System.Int32[]]", "Box<int[]>"),
            ("System.Int32[,][]", "int[][,]"),
            ("Box`1[System.Byte][,,]", "Box<byte>[,,]"),
            ("System.Byte*[]", "byte*[]"),
            ("Program+Pick``1[System.Int32]", "Program.Pick<int>"),
        ] {
            assert_eq!(csharp_spelling(canonical), csharp, "{canonical}");
        }
        // What is no canonical spelling comes back as it was given.
        for other in ["", "Box`1[System.Int32", "Box`1[System.Int32]]", "a,b"] {
            assert_eq!(csharp_spelling(other), other);
        }
    }

    fn class(name: &str) -> TypeArg {
        TypeArg::Named {
            name: name.to_owned().into_boxed_str(),
            value_type: false,
        }
    }

    /// A plan entry, so the LOOKUP can be tested without a generic-bearing assembly. Building the
    /// plan needs one; deciding which entry a call site binds to does not, and that decision is
    /// where a wrong answer would be silent.
    fn body(index: u32, instantiation: &str, name: &str, signature: SpelledSignature) -> MonoBody {
        MonoBody {
            index,
            instantiation: instantiation.to_owned().into_boxed_str(),
            definition: None,
            arguments: None,
            spec: Token::new(table::TYPE_SPEC, 1),
            rid: 4,
            name: name.to_owned().into_boxed_str(),
            signature,
            owner: BodyOwner::Own,
            declaration_only: false,
        }
    }

    /// [`MonoPlan::index_of`] in a plan whose bodies all have signatures of their own, so that nobody is asked which one is meant.
    fn index_of(plan: &MonoPlan, instantiation: &str, name: &str, signature: &SpelledSignature) -> Option<u32> {
        plan.index_of(instantiation, name, signature, &|body| panic!("`{}` is the only one: {}", body.name, body.index))
    }

    /// The signature of an instance method that gives `result` and takes `parameters`.
    fn signature(result: &str, parameters: &[&str]) -> SpelledSignature {
        SpelledSignature {
            arity: 0,
            has_this: true,
            is_vararg: false,
            types: core::iter::once(result)
                .chain(parameters.iter().copied())
                .map(ToOwned::to_owned)
                .collect(),
        }
    }

    /// THE CONTROL IS THE PAIR, NOT EITHER ROW. Two instantiations of ONE definition share a
    /// method name, a parameter signature AND a MethodDef rid -- everything except the type
    /// argument. A lookup keyed on anything less than the instantiation's canonical spelling
    /// answers the same index for both, which is one body serving two types: the wrong GC trace map
    /// for one of them, and no size anywhere can see it.
    #[test]
    fn two_instantiations_of_one_definition_bind_to_different_bodies() {
        let plan = MonoPlan {
            bodies: alloc::vec![
                body(11, "Box`1[System.Int32]", "Get", signature("!0", &[])),
                body(12, "Box`1[System.String]", "Get", signature("!0", &[])),
            ],
            ..MonoPlan::default()
        };
        let get = signature("!0", &[]);
        assert_eq!(index_of(&plan, "Box`1[System.Int32]", "Get", &get), Some(11));
        assert_eq!(index_of(&plan, "Box`1[System.String]", "Get", &get), Some(12));
        assert_eq!(index_of(&plan, "Box`1[System.Int64]", "Get", &get), None);
    }

    /// A name alone binds a method to another one of its name. All of these belong to ONE instantiation, and each differs from the
    /// first in one part of its signature: a parameter, the result, the number of its own type parameters, whether it is static, whether it takes a list
    /// of arguments of any number.
    #[test]
    fn a_method_binds_by_its_whole_signature_and_not_by_its_name() {
        let first = signature("System.Void", &["!0"]);
        let another_parameter = signature("System.Void", &["!0", "System.Int32"]);
        let another_result = signature("System.Int32", &["!0"]);
        let generic = SpelledSignature { arity: 1, ..first.clone() };
        let fixed = SpelledSignature { has_this: false, ..first.clone() };
        let of_any_number = SpelledSignature { is_vararg: true, ..first.clone() };
        let declared = [first, another_parameter, another_result, generic, fixed, of_any_number];
        let plan = MonoPlan {
            bodies: (11..)
                .zip(&declared)
                .map(|(index, each)| body(index, "Box`1[System.Int32]", "Set", each.clone()))
                .collect(),
            ..MonoPlan::default()
        };
        for (index, each) in (11..).zip(&declared) {
            assert_eq!(index_of(&plan, "Box`1[System.Int32]", "Set", each), Some(index), "{each:?}");
        }
        let undeclared = signature("System.Void", &[]);
        assert_eq!(index_of(&plan, "Box`1[System.Int32]", "Set", &undeclared), None);
    }

    /// The property that keeps every non-generic program byte-identical: an empty plan answers
    /// nothing, so the resolver's monomorphized arm cannot fire and the call falls through to the
    /// path it always took.
    #[test]
    fn an_empty_plan_answers_nothing() {
        let plan = MonoPlan::default();
        assert!(plan.is_empty());
        assert_eq!(plan.len(), 0);
        assert_eq!(index_of(&plan, "Box`1[System.Int32]", "Get", &signature("!0", &[])), None);
    }

    fn list_of(argument: TypeArg) -> TypeArg {
        TypeArg::Instance {
            definition: "System.Collections.Generic.List`1"
                .to_owned()
                .into_boxed_str(),
            value_type: false,
            arguments: alloc::vec![argument],
        }
    }

    /// The spelling is .NET's own `Type.ToString()`. Each expectation here was READ OFF a running
    /// .NET rather than recalled -- `typeof(T).ToString()` for the same type.
    #[test]
    fn spelling_matches_the_dotnet_oracle() {
        assert_eq!(
            list_of(TypeArg::Primitive(element::I4)).name(),
            "System.Collections.Generic.List`1[System.Int32]"
        );
        assert_eq!(
            list_of(list_of(TypeArg::Primitive(element::I4))).name(),
            "System.Collections.Generic.List`1[System.Collections.Generic.List`1[System.Int32]]"
        );
        assert_eq!(
            TypeArg::Instance {
                definition: "System.Collections.Generic.Dictionary`2"
                    .to_owned()
                    .into_boxed_str(),
                value_type: false,
                arguments: alloc::vec![
                    TypeArg::Primitive(element::STRING),
                    TypeArg::Primitive(element::I4)
                ],
            }
            .name(),
            "System.Collections.Generic.Dictionary`2[System.String,System.Int32]"
        );
        assert_eq!(
            list_of(TypeArg::SzArray(Box::new(TypeArg::Primitive(element::I4)))).name(),
            "System.Collections.Generic.List`1[System.Int32[]]"
        );
        assert_eq!(
            list_of(TypeArg::Array {
                element: Box::new(TypeArg::Primitive(element::I4)),
                rank: 3
            })
            .name(),
            "System.Collections.Generic.List`1[System.Int32[,,]]"
        );
        assert_eq!(
            list_of(TypeArg::Pointer(Box::new(TypeArg::Primitive(element::I4)))).name(),
            "System.Collections.Generic.List`1[System.Int32*]"
        );
        assert_eq!(
            TypeArg::ByRef(Box::new(TypeArg::Primitive(element::I4))).name(),
            "System.Int32&"
        );
    }

    /// Every built-in spells under its BCL name, never its C# keyword.
    #[test]
    fn primitives_spell_as_the_bcl_names() {
        for (byte, name) in [
            (element::VOID, "System.Void"),
            (element::BOOLEAN, "System.Boolean"),
            (element::CHAR, "System.Char"),
            (element::I1, "System.SByte"),
            (element::U1, "System.Byte"),
            (element::I2, "System.Int16"),
            (element::U2, "System.UInt16"),
            (element::I4, "System.Int32"),
            (element::U4, "System.UInt32"),
            (element::I8, "System.Int64"),
            (element::U8, "System.UInt64"),
            (element::R4, "System.Single"),
            (element::R8, "System.Double"),
            (element::STRING, "System.String"),
            (element::OBJECT, "System.Object"),
            (element::I, "System.IntPtr"),
            (element::U, "System.UIntPtr"),
            (element::TYPEDBYREF, "System.TypedReference"),
        ] {
            assert_eq!(TypeArg::Primitive(byte).name(), name);
            assert_eq!(TypeArg::primitive(name), Some(TypeArg::Primitive(byte)));
        }
    }

    /// THE FREEZE ITEM, AS A CONTROL RATHER THAN AN EXERCISE. The collapsed spelling and the
    /// by-name spelling are separated here: under a shared reference marker the two names below
    /// would be EQUAL, and `o is IList<string>` would answer true for a type implementing only
    /// `IList<Foo>`. A test that only checked `IList<int>` against `IList<string>` would pass under
    /// BOTH candidates, since a value argument is not what the shortcut collapses.
    ///
    /// **The half that asserts the INTERFACE TAG consumes this spelling lives in `lamella-aot`**
    /// (`resolver::fixture_tests::an_instantiations_interface_tag_takes_the_canonical_spelling`), because
    /// `interface_method_tag` is that crate's. The claim spans two crates, so it takes two tests,
    /// and each names the other.
    #[test]
    fn instantiations_are_distinct_interfaces() {
        let of_string = TypeArg::Instance {
            definition: "System.Collections.Generic.IList`1"
                .to_owned()
                .into_boxed_str(),
            value_type: false,
            arguments: alloc::vec![TypeArg::Primitive(element::STRING)],
        };
        let of_foo = TypeArg::Instance {
            definition: "System.Collections.Generic.IList`1"
                .to_owned()
                .into_boxed_str(),
            value_type: false,
            arguments: alloc::vec![class("Sample.Foo")],
        };
        let string_name = of_string.name();
        let foo_name = of_foo.name();
        assert_ne!(string_name, foo_name);
        assert_ne!(
            exception_tag_for_name("", &string_name),
            exception_tag_for_name("", &foo_name)
        );
        assert!(!"System.Collections.ArrayList".contains('['));
    }

    /// THE SPELLING RULE'S FINGERPRINT, PINNED. It is a wire contract between a baked image and a
    /// separately-loaded PE: one character of disagreement is two types where there should be one.
    ///
    /// **A moved value is not automatically a failure -- it is a prompt.** If the rule changed on
    /// purpose, update the literal AND say so where consumers can see it, because the artifacts that
    /// carry the old spelling do not update themselves.
    ///
    /// **THE LITERAL WAS READ OFF THIS IMPLEMENTATION, SO IT PROVES NOTHING ON ITS OWN** -- a
    /// value pinned to whatever the code already did is the shape this project rules against. What
    /// makes it meaningful is the pair of tests either side of it, and they are independent of it:
    /// [`spelling_matches_the_dotnet_oracle`] checks the rule against an EXTERNAL authority (a
    /// running .NET), and [`the_fingerprint_moves_for_every_clause_of_the_rule`] checks that this
    /// number can SEE each clause. The literal only carries that verified state forward in time.
    #[test]
    fn the_spelling_rule_fingerprint_is_pinned() {
        assert_eq!(
            spelling_rule_fingerprint(),
            0x8647_0575,
            "the canonical instantiation spelling CHANGED -- this is a cross-artifact contract"
        );
    }

    /// A PINNED CONSTANT PROVES NOTHING UNLESS IT MOVES WHEN THE RULE DOES, and the failure mode
    /// of a fingerprint is that it is blind to the clause someone actually changes. So each clause
    /// is perturbed here and the fingerprint must move for every one.
    ///
    /// This is the control the pin above cannot be. A corpus that happened to omit, say, the array
    /// rank would leave `[,,]` free to become `[3]` with the pin still green -- which is exactly how
    /// a contract stops being one.
    #[test]
    fn the_fingerprint_moves_for_every_clause_of_the_rule() {
        let base = spelling_rule_fingerprint();
        let int = TypeArg::Primitive(element::I4);
        let list = |arguments: Vec<TypeArg>| TypeArg::Instance {
            definition: "N.List`1".to_owned().into_boxed_str(),
            value_type: false,
            arguments,
        };
        let clauses: alloc::vec::Vec<(String, &str)> = alloc::vec![
            (list(alloc::vec![int.clone()]).name(), "N.List`1<System.Int32>"),
            (
                TypeArg::Instance {
                    definition: "N.Pair`2".to_owned().into_boxed_str(),
                    value_type: false,
                    arguments: alloc::vec![int.clone(), TypeArg::Primitive(element::STRING)],
                }
                .name(),
                "N.Pair`2[System.String,System.Int32]"
            ),
            (
                list(alloc::vec![TypeArg::Array {
                    element: Box::new(int.clone()),
                    rank: 3
                }])
                .name(),
                "N.List`1[System.Int32[3]]"
            ),
            (
                list(alloc::vec![TypeArg::SzArray(Box::new(int.clone()))]).name(),
                "N.List`1[System.Int32[0..]]"
            ),
            (
                list(alloc::vec![TypeArg::ByRef(Box::new(int.clone()))]).name(),
                "N.List`1[ref System.Int32]"
            ),
            (
                TypeArg::Instance {
                    definition: "N.Outer`1+Inner`1".to_owned().into_boxed_str(),
                    value_type: false,
                    arguments: alloc::vec![int.clone(), int.clone()],
                }
                .name(),
                "N.Outer`1.Inner`1[System.Int32,System.Int32]"
            ),
            (
                list(alloc::vec![TypeArg::Var(0)]).name(),
                "N.List`1[T]"
            ),
            (int.name(), "int"),
        ];
        for (produced, alternative) in &clauses {
            assert_ne!(
                produced.as_str(),
                *alternative,
                "the rule already produces the alternative -- this clause is not being tested"
            );
            assert!(
                !produced.is_empty(),
                "a clause that spells to nothing cannot be pinned"
            );
        }
        let mut shortened = 0x811c_9dc5u32;
        shortened = fnv1a32(shortened, list(alloc::vec![int.clone()]).name().as_bytes());
        shortened = fnv1a32(shortened, b"\n");
        assert_ne!(base, shortened, "the fingerprint must depend on its corpus");
    }

    /// A `MethodSpec`'s arguments are CONSECUTIVE in one blob, so the decoder must stop each type at
    /// its own end and not run into the next. This module depends on that and does not implement
    /// it, so the pin is on the CONTRACT rather than on the code.
    ///
    /// **`C<int>` followed by `string` is the row that matters.** A `GenericInst` is the only
    /// shape whose length depends on a COUNT read from inside the blob, so a decoder that guessed
    /// would land mid-signature and every argument after it would be wrong -- a plausible wrong walk
    /// rather than an error. A blob of ONE argument cannot catch that; the second argument is what
    /// proves the first one ended where it should.
    #[test]
    fn a_method_specs_arguments_do_not_run_into_each_other() {
        let token = 13u8;
        let arguments = parse_method_spec(&[
            calling::GENERICINST,
            3,
            element::GENERICINST,
            element::CLASS,
            token,
            1,
            element::I4,
            element::STRING,
            element::SZARRAY,
            element::I4,
        ])
        .expect("a well-formed MethodSpec blob");
        assert_eq!(arguments.len(), 3);
        assert!(matches!(arguments[0], SigType::GenericInst { .. }));
        assert_eq!(arguments[1], SigType::String);
        assert_eq!(arguments[2], SigType::SzArray(Box::new(SigType::I4)));
        assert!(parse_method_spec(&[calling::GENERICINST, 2, element::I4]).is_err());
        assert_eq!(calling::GENERICINST, element::I8);
        assert!(parse_method_spec(&[element::I4, 1, element::I4]).is_err());
    }

    /// Depth is the quantity growth-on-a-cycle compares, so it must separate `C<C<int>>` from
    /// `C<int>` while leaving `C<int>` and `C<string>` equal.
    #[test]
    fn depth_measures_argument_nesting_not_recursion() {
        assert_eq!(list_of(TypeArg::Primitive(element::I4)).depth(), 1);
        assert_eq!(list_of(list_of(TypeArg::Primitive(element::I4))).depth(), 2);
        assert_eq!(
            list_of(TypeArg::Primitive(element::I4)).depth(),
            list_of(TypeArg::Primitive(element::STRING)).depth()
        );
        assert_eq!(
            TypeArg::SzArray(Box::new(list_of(TypeArg::Primitive(element::I4)))).depth(),
            1
        );
    }

    /// Substitution replaces `!n` and refuses a parameter it has no argument for, rather than
    /// defaulting -- the same rule the undecodable-signature guard follows.
    #[test]
    fn substitution_refuses_a_parameter_it_cannot_close() {
        let open = list_of(TypeArg::Var(0));
        assert!(!open.is_closed());
        let closed = open
            .substitute(&[TypeArg::Primitive(element::I4)], &[])
            .expect("!0 has an argument");
        assert!(closed.is_closed());
        assert_eq!(closed.name(), "System.Collections.Generic.List`1[System.Int32]");
        assert!(list_of(TypeArg::Var(1)).substitute(&[TypeArg::Primitive(element::I4)], &[]).is_none());
        assert!(list_of(TypeArg::MVar(0)).substitute(&[TypeArg::Primitive(element::I4)], &[]).is_none());
    }
}
