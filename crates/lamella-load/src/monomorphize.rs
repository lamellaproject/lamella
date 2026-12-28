//! Bake-time monomorphization: the SUBSTITUTION AND EMISSION half.

pub(crate) mod construct;
mod inherit;
#[cfg(feature = "generics")]
mod method_axis;
#[cfg(feature = "generics")]
pub(crate) mod names;
mod reflect;

use alloc::boxed::Box;
use alloc::collections::{BTreeMap, BTreeSet};
use alloc::string::String;
use alloc::vec::Vec;
#[cfg(feature = "generics")]
use core::cell::OnceCell;
use core::cell::RefCell;
use core::fmt;

use lamella_cil::Opcode;
use lamella_cil_runtime::module::{IntrinsicType, RawCil};
use lamella_cil_runtime::{CastElem, MethodId, Module, TypeId, Value};
use lamella_metadata::{Assembly, SigType};
use lamella_token::Token;

use super::variance::Variance;

use super::{
    FIELD, FieldNameIndex, MEMBER_REF, METHOD_DEF, METHOD_SPEC, TYPE_DEF, TYPE_REF, TYPE_SPEC,
    TypeNameIndex,
    arg_count, cast_elem_of_sig, default_field_value, is_special_reference_base,
    type_index_key, type_key,
};

/// The metadata table id the rewritten tokens live in.
///
/// ECMA-335 assigns table ids up to `0x2C` and the heap-token ids `0x70`..`0x72`, so `0x7E` names
/// nothing a reader can produce. That matters: a synthetic token must be one no real row could
/// collide with, since the tables it keys are shared with the assembly's own tokens.
const SYNTHETIC_TABLE: u8 = 0x7E;

/// The table of the tokens in [`static_virtual_body`], by the member's own row. No metadata has it, like [`SYNTHETIC_TABLE`].
const STATIC_VIRTUAL_TABLE: u8 = 0x7D;

/// The `AssemblyRef` table (II.22.5), a `TypeRef`'s resolution scope when it names another assembly.
const ASSEMBLY_REF: u8 = 0x23;

/// Which [`DefinitionSource`] is the program's own. The caller's contract is that it is first, and
/// two things depend on it: a name a reference also declares resolves to the program's, and an
/// instantiation of the program's own definition needs no check on its arguments -- there is one
/// assembly there and nothing to rebase.
const PROGRAM_SOURCE: usize = 0;

/// The name a DEFINITION is keyed by in this pass -- asked of the shared crate's speller rather
/// than spelled a second time here.
///
/// # Why this is not [`super::full_type_name`]
///
/// Every name this pass matches a definition against was written by
/// `lamella_generics::type_def_full_name`: an [`Instantiation`]'s `definition`, a
/// `lamella_generics::MethodPair`'s `declaring`, and the names the closure walk answers to. That
/// function spells a NESTED type as its enclosing chain joined with `+`, prefixed by the OUTERMOST
/// type's namespace. [`super::full_type_name`] spells the row's OWN namespace and name, and a
/// nested `TypeDef`'s namespace is empty (II.22.32) -- so it answers a bare `Cursor` where the
/// set holds `` Box`1+Cursor ``. **The two agree for every top-level type and disagree for
/// every nested one.**
///
/// **AND THE DISAGREEMENT IS SILENT.** A lookup that misses leaves the call site marked, the load
/// succeeds, and the program traps at run time on a call nothing reported. Measured on a
/// `class Box<T>` with four nested types: 4 `DefinitionNotHere` + 11 `InstantiationNotInSet`
/// refusals for a program whose every instantiation WAS in the set, and a
/// `UnresolvedCall(0x0A000012)` on `` Box`1[System.Int32] ``'s own `Drive` -- a method that is not
/// nested in anything.
///
/// # Why the capability-off build answers `None`
///
/// Without `generics` the instantiation set is always EMPTY -- every `load_with_corlib*` entry
/// point passes one -- so no definition is ever looked up and there is no key to spell. Answering
/// `None` keeps ONE speller in the tree rather than growing a second one for the build that cannot
/// consult it.
#[cfg(feature = "generics")]
fn definition_key(assembly: &Assembly<'_>, token: Token) -> Option<String> {
    lamella_generics::type_def_full_name(assembly, token)
}

/// The capability-off answer: there is no instantiation set to key against. See the enabled arm.
#[cfg(not(feature = "generics"))]
fn definition_key(_assembly: &Assembly<'_>, _token: Token) -> Option<String> {
    None
}

/// The closed instantiation set `program` reaches, collected and spelled by the SHARED collector
/// both tiers consume: what the program's own rows name, and what the generic definitions it
/// instantiates name in turn under its arguments.
///
/// **THIS FUNCTION IS A BRIDGE, NOT A COLLECTOR.** Membership comes from
/// `lamella_generics::Program::closed_deriving` -- the closure walk over types and generic methods
/// together -- and every name comes from that crate's canonical spelling. All
/// this does is read the decoded ARGUMENTS back off the `TypeSpec` row the walk's name identifies,
/// because the walk's own arguments are name-keyed (deliberately: a token means nothing outside its
/// assembly) while substitution here needs the assembly-local signatures the row carries.
///
/// An instantiation the walk found that the program names through no `TypeSpec` row is SKIPPED
/// rather than guessed at, and the caller sees it as a call site that stays marked. Silently
/// inventing a signature for it is the one thing that would put a wrong type in the image.
///
/// **A generic that instantiates itself without end is followed to a depth** (`lamella_generics::CYCLE_DEPTH`)
/// and the type past it is left out. The code that names that type raises where it runs.
///
/// **WHAT A REFERENCE'S OWN CODE NAMES IS NOT HERE.** A corlib method that takes a
/// `ReadOnlySpan<byte>` names that instantiation for itself; a program that never calls it does not
/// reach it, and its set does not hold it. The loader still lowers it, because the module holds the
/// corlib's code -- as that reference's PLAN, [`collect_reference_plans`], beside this set and
/// reported apart from it.
///
/// `references` in the order the loader will hold them: an [`Instantiation::world`] is a position in
/// that list, so a loader that sorts its libraries sorts them before collecting.
#[cfg(feature = "generics")]
pub fn collect_instantiations<'pe>(
    program: &Assembly<'pe>,
    references: &[Assembly<'pe>],
) -> Vec<Instantiation> {
    collect(program, references, Roots::Program, None).types
}

/// What some code reaches that is made for its type arguments: closed generic types, and generic methods.
#[derive(Default)]
#[cfg_attr(not(feature = "generics"), allow(dead_code))]
pub(crate) struct Reached {
    /// The types, as [`collect_instantiations`] writes them.
    pub(crate) types: Vec<Instantiation>,
    /// The methods. The lowering finds them itself, from call to call. A loader that brings a class library in member by member
    /// needs to know beforehand which of the library's bodies will be copied, because a copy calls what its original calls.
    pub(crate) methods: Vec<lamella_generics::MethodInstantiation>,
}

/// What [`collect_instantiations`] walks, with the generic methods. A type that no assembly can write is written in `names`, which the
/// load reads as the last of its sources.
#[cfg(feature = "generics")]
pub(crate) fn reached_by_program<'pe>(
    program: &Assembly<'pe>,
    references: &[Assembly<'pe>],
    names: &mut names::Names,
) -> Reached {
    collect(program, references, Roots::Program, Some(names))
}

/// The PLAN `references` bring with their code: every closed instantiation their own rows name,
/// closed and spelled as [`collect_instantiations`] closes and spells the program's set, each
/// written in the first world that can express it: `program` -- the assembly the module is lowered
/// for -- when it can, else the first reference that can ([`Instantiation::world`]).
///
/// A loader that holds a reference's code beside the program's lowers this set too, because any
/// of those methods can run: a library method that builds a `Span<byte>` internally is called by
/// programs that never spell `Span<byte>`. It is not the PROGRAM's set, and the two are kept apart
/// so that the program's set answers what the program reaches.
#[cfg(feature = "generics")]
pub fn collect_reference_plans<'pe>(
    program: &Assembly<'pe>,
    references: &[Assembly<'pe>],
) -> Vec<Instantiation> {
    collect(program, references, Roots::References, None).types
}

/// What [`collect_reference_plans`] walks, as [`reached_by_program`] writes it.
#[cfg(feature = "generics")]
pub(crate) fn reached_by_references<'pe>(
    program: &Assembly<'pe>,
    references: &[Assembly<'pe>],
    names: &mut names::Names,
) -> Reached {
    collect(program, references, Roots::References, Some(names))
}

/// [`collect_reference_plans`] for every reference after the FIRST: the plans of references a loader
/// holds whole beside one it holds member by member. The lazy corlib tier asks this for its
/// libraries, and [`reached_by_reference_rows`] for its corlib.
#[cfg(feature = "generics")]
pub(crate) fn reached_by_later_references<'pe>(
    program: &Assembly<'pe>,
    references: &[Assembly<'pe>],
    names: &mut names::Names,
) -> Reached {
    collect(program, references, Roots::LaterReferences, Some(names))
}

/// The PLAN of some members of the FIRST reference: every closed instantiation that the methods
/// `methods` (`MethodDef` rows) and the types `types` (`TypeDef` rows) of `references[0]` name,
/// closed and spelled as [`collect_reference_plans`] closes and spells a whole reference's plan.
///
/// The lazy corlib tier holds the corlib member by member, so only what the members it materialized
/// name has to be lowered beside the program's set. A corlib method that builds a `Span<byte>` puts
/// `Span<byte>` in this plan when it is one of `methods`, and in none when it is not.
#[cfg(feature = "generics")]
pub fn collect_reference_rows_plan<'pe>(
    program: &Assembly<'pe>,
    references: &[Assembly<'pe>],
    methods: &[u32],
    types: &[u32],
) -> Vec<Instantiation> {
    collect(program, references, Roots::FirstReferenceRows { methods, types }, None).types
}

/// What [`collect_reference_rows_plan`] walks, with the generic methods.
#[cfg(feature = "generics")]
pub(crate) fn reached_by_reference_rows<'pe>(
    program: &Assembly<'pe>,
    references: &[Assembly<'pe>],
    methods: &[u32],
    types: &[u32],
    names: &mut names::Names,
) -> Reached {
    collect(program, references, Roots::FirstReferenceRows { methods, types }, Some(names))
}

/// Which rows a collection roots in: the program's, its references', the references' after the
/// first, or some rows of the first.
#[cfg(feature = "generics")]
#[derive(Clone, Copy)]
enum Roots<'r> {
    Program,
    References,
    LaterReferences,
    FirstReferenceRows { methods: &'r [u32], types: &'r [u32] },
}

/// The one body behind [`collect_instantiations`] and [`collect_reference_plans`], which differ
/// only in where the walk's roots come from.
#[cfg(feature = "generics")]
fn collect<'pe>(
    program: &Assembly<'pe>,
    references: &[Assembly<'pe>],
    roots: Roots<'_>,
    mut names: Option<&mut names::Names>,
) -> Reached {
    let mut assemblies = Vec::with_capacity(1 + references.len());
    assemblies.push(program.clone());
    assemblies.extend(references.iter().cloned());
    let walk = lamella_generics::Program::new(&assemblies).with_caught_types();
    let servers: Vec<(&str, &str)> = VECTOR_INTERFACES
        .iter()
        .copied()
        .filter(|&(_, server)| references_define(&assemblies, server))
        .collect();
    let derive = |found: &lamella_generics::Instantiation| -> Vec<lamella_generics::TypeArg> {
        servers
            .iter()
            .filter(|&&(interface, _)| found.definition.as_ref() == interface)
            .map(|&(_, server)| lamella_generics::TypeArg::Instance {
                definition: server.into(),
                value_type: false,
                arguments: found.arguments.clone(),
            })
            .collect()
    };
    let walked = match roots {
        Roots::Program => walk.closed_deriving(lamella_generics::Roots::Program, &derive),
        Roots::References => walk.closed_deriving(lamella_generics::Roots::From(1), &derive),
        Roots::LaterReferences => walk.closed_deriving(lamella_generics::Roots::From(2), &derive),
        Roots::FirstReferenceRows { methods, types } => {
            walk.closed_deriving(lamella_generics::Roots::Rows { assembly: 1, methods, types }, &derive)
        }
    };
    let Ok(closed) = walked else {
        return Reached::default();
    };

    let (declared, same_names) = read_declarations(assemblies.iter().collect());
    let mut worlds: Vec<Option<World>> = assemblies.iter().map(|_| None).collect();
    let found = closed
        .types
        .into_iter()
        .flat_map(|found| {
            let same_named = same_names.spells_a_same_name(&found);
            let mut written: Vec<Instantiation> = Vec::new();
            for position in 0..assemblies.len() {
                let world = worlds[position].get_or_insert_with(|| World::of(&assemblies[position]));
                let Some((definition, arguments)) = world.express(&found) else {
                    continue;
                };
                let want = Instantiation {
                    definition,
                    arguments,
                    world: position,
                    name: String::from(found.name.as_ref()),
                };
                let new_meaning = !written.iter().any(|other| same_names.same_type(other, &want));
                if new_meaning {
                    written.push(want);
                }
                if !same_named {
                    break;
                }
            }
            if written.is_empty()
                && !same_named
                && let Some(names) = names.as_deref_mut()
                && let Some(arguments) = names.write(&assemblies, &declared, &found.arguments)
            {
                written.push(Instantiation {
                    definition: found.definition.into_string(),
                    arguments,
                    world: assemblies.len(),
                    name: found.name.into_string(),
                });
            }
            written
        })
        .collect::<Vec<_>>();
    if let Some(names) = names {
        for method in &closed.methods {
            let together: Vec<_> = method.type_arguments.iter().chain(&method.arguments).cloned().collect();
            let writes = |(position, world): (usize, &mut Option<World>)| {
                world.get_or_insert_with(|| World::of(&assemblies[position])).arguments(&together).is_some()
            };
            if !worlds.iter_mut().enumerate().any(writes) {
                let _ = names.write(&assemblies, &declared, &together);
            }
        }
    }
    Reached { types: with_vector_servers(found, &servers, &same_names), methods: closed.methods }
}

/// What one assembly can write in its own tokens: the instantiations its `TypeSpec` rows spell,
/// and the token it holds for each type it has a row for.
#[cfg(feature = "generics")]
struct World {
    /// Canonical name -> (definition, arguments), read off the rows rather than reconstructed.
    rows: BTreeMap<String, (String, Vec<SigType>)>,
    /// Full name -> the assembly's own token for that type, over its `TypeDef` and `TypeRef` rows.
    tokens: BTreeMap<String, Token>,
    /// Which of its `TypeDef` rows are value types.
    value_types: BTreeSet<Token>,
}

#[cfg(feature = "generics")]
impl World {
    /// Reads `assembly`'s `TypeSpec`, `TypeRef` and `TypeDef` rows.
    fn of(assembly: &Assembly<'_>) -> Self {
        let mut tokens: BTreeMap<String, Token> = BTreeMap::new();
        for type_ref in assembly.type_refs() {
            let token = type_ref.token();
            if let Some(name) = lamella_generics::type_def_full_name(assembly, token) {
                tokens.entry(name).or_insert(token);
            }
        }
        let mut value_types: BTreeSet<Token> = BTreeSet::new();
        for type_def in assembly.type_defs() {
            let token = type_def.token();
            if let Some(name) = lamella_generics::type_def_full_name(assembly, token) {
                tokens.insert(name, token);
            }
            // The core `System.Enum` extends `System.ValueType` but is an abstract class (ECMA-335 6th ed
            // II.10.1.3); a value type is sealed (I.8.9.10), so a type of that name that is sealed, such as
            // a program's own enum or struct named `System.Enum`, is a value type in this walk like any other.
            if type_def.is_value_type() && !(is_special_reference_base(type_def.name()) && !type_def.is_sealed()) {
                value_types.insert(token);
            }
        }
        let mut rows: BTreeMap<String, (String, Vec<SigType>)> = BTreeMap::new();
        for row in 1..u32::from(u16::MAX) {
            let token = Token::new(TYPE_SPEC, row);
            let Some(signature) = assembly.type_spec_signature(token) else {
                break;
            };
            let (Some(name), Some(parts)) = (
                lamella_generics::spell_sig(assembly, &signature),
                lamella_generics::instantiation_of(assembly, token),
            ) else {
                continue;
            };
            rows.entry(name).or_insert(parts);
        }
        Self { rows, tokens, value_types }
    }

    /// `found`'s definition and arguments in this assembly's tokens: off a `TypeSpec` row that
    /// spells it, else rebuilt from the walk's decoded arguments, else `None`.
    fn express(&self, found: &lamella_generics::Instantiation) -> Option<(String, Vec<SigType>)> {
        if let Some(parts) = self.rows.get(found.name.as_ref()) {
            return Some(parts.clone());
        }
        Some((found.definition.clone().into_string(), self.arguments(&found.arguments)?))
    }

    /// `arguments` in this assembly's tokens. `None` where one of them names a type that the assembly has no row for.
    fn arguments(&self, arguments: &[lamella_generics::TypeArg]) -> Option<Vec<SigType>> {
        let written = expressible_arguments(arguments, &self.tokens)?;
        Some(written.into_iter().map(|argument| self.with_own_kinds(argument)).collect())
    }

    /// `sig` with each type this assembly declares marked class or value type as it declares it.
    ///
    /// The walk visits a canonical name once, so what it says of a name's kind is what the first assembly
    /// it read means by that name. Another assembly can declare the name as the other kind: a struct
    /// taken for a class has a null for its zero, and its dispatch keys spell another type.
    fn with_own_kinds(&self, sig: SigType) -> SigType {
        let kind = |token: Token, value_type: bool| {
            let own = token.table() == TYPE_DEF;
            if (own && self.value_types.contains(&token)) || (!own && value_type) {
                SigType::ValueType(token)
            } else {
                SigType::Class(token)
            }
        };
        match sig {
            SigType::Class(token) => kind(token, false),
            SigType::ValueType(token) => kind(token, true),
            SigType::GenericInst { definition, arguments } => SigType::GenericInst {
                definition: Box::new(self.with_own_kinds(*definition)),
                arguments: arguments.into_iter().map(|argument| self.with_own_kinds(argument)).collect(),
            },
            SigType::SzArray(element) => SigType::SzArray(Box::new(self.with_own_kinds(*element))),
            other => other,
        }
    }
}

/// What each source of a lowering can write in its own tokens, read when it is first asked.
#[cfg_attr(not(feature = "generics"), allow(dead_code))]
struct Worlds<'a, 'pe> {
    sources: &'a [DefinitionSource<'pe>],
    #[cfg(feature = "generics")]
    read: Vec<OnceCell<World>>,
}

impl<'a, 'pe> Worlds<'a, 'pe> {
    fn of(sources: &'a [DefinitionSource<'pe>]) -> Self {
        Self {
            sources,
            #[cfg(feature = "generics")]
            read: sources.iter().map(|_| OnceCell::new()).collect(),
        }
    }

    /// `arguments` in the tokens of the first source that can write them all and means `meaning` by them, and that source.
    ///
    /// A call in a copied body has arguments of two assemblies when the body's assembly wrote a type around a type parameter:
    /// `Pack<Crate<T>>` in a library's method that the program calls at a type of its own. `None` where no assembly has a row for
    /// each of the types that they name.
    #[cfg(feature = "generics")]
    fn written(
        &self,
        same_names: &SameNames<'_, '_>,
        arguments: &[lamella_generics::TypeArg],
        meaning: &[DeclaredType],
    ) -> Option<(usize, Vec<SigType>)> {
        (0..self.sources.len()).find_map(|position| {
            let types = self.read[position].get_or_init(|| World::of(&self.sources[position].assembly)).arguments(arguments)?;
            (same_names.of_arguments(position, &types) == meaning).then_some((position, types))
        })
    }
}

/// The generic interfaces a vector implements at its element type (ECMA-335 I.8.9.1) that the
/// loader routes, and the corlib types whose statics serve their members.
pub(crate) const VECTOR_ENUMERABLE: &str = "System.Collections.Generic.IEnumerable`1";
pub(crate) const VECTOR_COLLECTION: &str = "System.Collections.Generic.ICollection`1";
pub(crate) const VECTOR_READ_ONLY_COLLECTION: &str = "System.Collections.Generic.IReadOnlyCollection`1";
pub(crate) const VECTOR_READ_ONLY_LIST: &str = "System.Collections.Generic.IReadOnlyList`1";
pub(crate) const VECTOR_ENUMERATOR: &str = "System.SZGenericArrayEnumerator`1";
pub(crate) const VECTOR_HELPER: &str = "System.SZArrayHelper`1";

/// Each routed vector interface, with the corlib type that serves its members at the same element
/// type: the enumerator for `IEnumerable<X>`, whose `Of` hands one out, and the helper for the
/// collection interfaces, whose statics are named after the members they serve.
pub(crate) const VECTOR_INTERFACES: &[(&str, &str)] = &[
    (VECTOR_ENUMERABLE, VECTOR_ENUMERATOR),
    (VECTOR_COLLECTION, VECTOR_HELPER),
    (VECTOR_READ_ONLY_COLLECTION, VECTOR_HELPER),
    (VECTOR_READ_ONLY_LIST, VECTOR_HELPER),
];

/// Whether `definition` is a vector interface of [`VECTOR_INTERFACES`].
pub(crate) fn is_vector_interface(definition: &str) -> bool {
    VECTOR_INTERFACES.iter().any(|&(interface, _)| interface == definition)
}

/// The static of `server` that serves the interface member `member`: the enumerator serves its one
/// member, `GetEnumerator`, with `Of`; the helper's statics carry the members' own names.
fn serving_static<'a>(server: &str, member: &'a str) -> &'a str {
    if server == VECTOR_ENUMERATOR { "Of" } else { member }
}

/// Whether a reference assembly defines the type named `name`.
#[cfg(feature = "generics")]
fn references_define(references: &[Assembly<'_>], name: &str) -> bool {
    references.iter().any(|assembly| {
        assembly.type_defs().any(|type_def| {
            lamella_generics::type_def_full_name(assembly, type_def.token()).as_deref() == Some(name)
        })
    })
}

/// `found` and, for each vector interface at X in it, the corlib type that serves its members at X
/// (`servers`, the pairs of [`VECTOR_INTERFACES`] whose server a reference defines). The walk finds
/// them as derived roots; this is where each gets its row when no `TypeSpec` names it and the walk's
/// own arguments did not express, built from the interface's row, whose arguments it shares.
#[cfg(feature = "generics")]
fn with_vector_servers(
    mut found: Vec<Instantiation>,
    servers: &[(&str, &str)],
    same_names: &SameNames<'_, '_>,
) -> Vec<Instantiation> {
    let derived: Vec<Instantiation> = found
        .iter()
        .flat_map(|instantiation| {
            servers
                .iter()
                .filter(move |&&(interface, _)| instantiation.definition == interface)
                .filter_map(move |&(interface, server)| {
                    let rest = instantiation.name.strip_prefix(interface)?;
                    Some(Instantiation {
                        definition: String::from(server),
                        arguments: instantiation.arguments.clone(),
                        world: instantiation.world,
                        name: alloc::format!("{server}{rest}"),
                    })
                })
        })
        .collect();
    for server in derived {
        if !found.iter().any(|instantiation| same_names.same_type(instantiation, &server)) {
            found.push(server);
        }
    }
    found
}

/// The walk's decoded arguments as THIS assembly's signatures: a payload-free element byte carries
/// itself, and a NAMED or CONSTRUCTED argument is resolved through `program_tokens` to the token the
/// assembly being lowered already holds for that name.
///
/// `None` the moment one cannot be expressed -- a type parameter, or a name this assembly has no row
/// for -- because the alternative is a signature naming something the program cannot mean.
///
/// # Why resolving a name here is not inventing a token
///
/// Inventing a token is taking a number from one assembly and reading it against another's tables.
/// This does the opposite: it starts from a NAME, which has no world, and asks the assembly being
/// lowered for its OWN row. A name it has no row for is refused, not guessed.
///
/// The DERIVED set is what this reaches. `List<Alpha>` closes over `ListEnumerator<Alpha>`,
/// `IEnumerable<Alpha>` and `IEnumerator<Alpha>`, and a program spells none of them -- so under a
/// payload-free-only rule each was dropped and the instantiation emitted with a hole exactly where
/// `GetEnumerator` pointed.
#[cfg(feature = "generics")]
fn expressible_arguments(
    arguments: &[lamella_generics::TypeArg],
    program_tokens: &BTreeMap<String, Token>,
) -> Option<Vec<SigType>> {
    arguments
        .iter()
        .map(|argument| expressible_argument(argument, program_tokens))
        .collect()
}

/// One argument, per [`expressible_arguments`].
#[cfg(feature = "generics")]
fn expressible_argument(
    argument: &lamella_generics::TypeArg,
    program_tokens: &BTreeMap<String, Token>,
) -> Option<SigType> {
    match argument {
        lamella_generics::TypeArg::Named { name, value_type } => {
            let token = *program_tokens.get(name.as_ref())?;
            Some(if *value_type {
                SigType::ValueType(token)
            } else {
                SigType::Class(token)
            })
        }
        lamella_generics::TypeArg::Instance {
            definition,
            value_type,
            arguments,
        } => {
            let token = *program_tokens.get(definition.as_ref())?;
            let inner = arguments
                .iter()
                .map(|argument| expressible_argument(argument, program_tokens))
                .collect::<Option<Vec<_>>>()?;
            Some(SigType::GenericInst {
                definition: Box::new(if *value_type {
                    SigType::ValueType(token)
                } else {
                    SigType::Class(token)
                }),
                arguments: inner,
            })
        }
        lamella_generics::TypeArg::SzArray(element) => Some(SigType::SzArray(Box::new(
            expressible_argument(element, program_tokens)?,
        ))),
        other => payload_free_argument(other),
    }
}

/// One of the walk's decoded arguments as this assembly's signature, when its element type is the
/// whole type, as for a primitive, `string` or `object`: one byte and no token in a signature
/// (ECMA-335 6th ed II.23.1.16). `None` when it is not.
///
/// The leaf [`expressible_argument`] falls through to, so the element-byte rule has one home rather
/// than two. A one-dimensional array never reaches it, because [`expressible_argument`] takes that
/// itself, element and all; a multi-dimensional one does, and is answered `None`.
#[cfg(feature = "generics")]
fn payload_free_argument(argument: &lamella_generics::TypeArg) -> Option<SigType> {
    match argument {
        lamella_generics::TypeArg::Primitive(byte) => {
            lamella_metadata::signature::payload_free_sig(*byte)
        }
        _ => None,
    }
}

/// One closed instantiation to lower.
///
/// Every field is INPUT. In particular [`name`](Self::name) is supplied rather than computed --
/// see the module documentation for why this pass spells nothing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Instantiation {
    /// The generic definition's full name, backtick arity included (`` Pair`2 ``).
    pub definition: String,
    /// The type arguments, in declaration order, as decoded signatures of the assembly
    /// [`world`](Self::world) names. Tokens inside them are that assembly's.
    pub arguments: Vec<SigType>,
    /// The assembly whose tokens [`arguments`](Self::arguments) are written in: 0 for the program,
    /// and `n + 1` for the `n`th reference the collection was given. A loader's list of definition
    /// sources holds the program first and then those references in the same order, so this is
    /// also an index into it.
    ///
    /// The program when it can write every argument; otherwise the first reference that can. An
    /// instantiation made inside a library's body over a type the program never names --
    /// `EqualityComparer<System.Type>` in a record's `GetHashCode` -- is written in that library's
    /// tokens or the corlib's.
    pub world: usize,
    /// The canonical spelling -- the instantiation's identity, and what
    /// [`Module::bind_type_full_name`] records. Where more than one assembly declares a type it names,
    /// one spelling can be two instantiations, told apart by the world each is written in.
    pub name: String,
}

/// One assembly a generic DEFINITION may live in, and the token space a body copied out of it
/// resolves against.
///
/// # Why this exists, and why it is not a rebase
///
/// A definition and the call sites that instantiate it are TWO assemblies the moment the definition
/// lives in a reference -- `List<int>` is written by the program and declared by the corlib. The
/// pass was written against one `assembly` playing both roles, so a definition that was not one of
/// the program's own `TypeDef`s was refused outright ([`Refusal::DefinitionNotHere`]).
///
/// The brief for this said the copied body's CORLIB tokens would have to be REBASED into the
/// program's module. They do not. [`Module::method_asm`] states what an assembly id is for: *"the
/// assembly id that owns `method` (the token space its CIL resolves against)"*. So a body copied out
/// of the corlib is emitted under the CORLIB's id, and every token the substitution does not
/// touch -- `ldstr "index"` into the corlib's user-string heap, the `MemberRef` to
/// `ArgumentOutOfRangeException::.ctor`, a `Field` naming the definition's own backing array -- keeps
/// exactly the binding the ordinary load already gave it. Nothing is rewritten. The tokens that DO
/// vary per instantiation were already being rewritten into [`SYNTHETIC_TABLE`] and bound
/// explicitly, and that mechanism does not care which assembly it mints rows in.
///
/// `MethodId` and `TypeId` are module-global, so a call site in the PROGRAM binding to a body
/// emitted under the corlib's id is well formed: phase 5 binds the program's tokens to ids, and an
/// id carries its own token space with it.
///
/// **A TOKEN INSIDE A TYPE ARGUMENT IS CARRIED TOO.** An instantiation's identity is a canonical
/// NAME, and a name has no world, so the two sides never have to be comparable in one.
#[derive(Clone)]
pub(crate) struct DefinitionSource<'pe> {
    /// The assembly itself: read for the definition's `TypeDef`, its fields, its interfaces and its
    /// method bodies.
    pub assembly: Assembly<'pe>,
    /// Its assembly id -- the token space a body copied out of it is emitted under.
    pub asm: u8,
    /// The module type index this assembly's `TypeDef` row 1 landed at, where its types were loaded
    /// contiguously. `None` on a tier that materializes types on demand, where no such offset
    /// exists and a `TypeDef` token has to be resolved through the module's own map instead.
    pub type_offset: Option<usize>,
}

/// The name every assembly's module type carries (II.22.30), which no signature can mention.
const MODULE_TYPE_NAME: &str = "<Module>";

/// A type a signature means: the [`DefinitionSource`] that declares it, and its `TypeDef` row there.
type DeclaredType = (usize, u32);

/// Reads every type each of `assemblies` declares: the first declaration of each name, and the names
/// more than one declares. The order is the caller's, and it is the order a [`DeclaredType`]'s position
/// and an [`Instantiation::world`] are positions in.
fn read_declarations<'a, 'pe>(
    assemblies: Vec<&'a Assembly<'pe>>,
) -> (BTreeMap<String, DeclaredType>, SameNames<'a, 'pe>) {
    let mut first: BTreeMap<String, DeclaredType> = BTreeMap::new();
    let mut declared: BTreeMap<String, Vec<DeclaredType>> = BTreeMap::new();
    for (position, assembly) in assemblies.iter().enumerate() {
        let mut row = 0u32;
        for type_def in assembly.type_defs() {
            row += 1;
            let Some(name) = definition_key(assembly, type_def.token()) else {
                continue;
            };
            match first.get(&name) {
                Some(&earlier) if name != MODULE_TYPE_NAME => {
                    declared
                        .entry(name)
                        .or_insert_with(|| alloc::vec![earlier])
                        .push((position, row));
                }
                Some(_) => {}
                None => {
                    first.insert(name, (position, row));
                }
            }
        }
    }
    (first, SameNames { assemblies, declared })
}

/// The type names more than one assembly declares, and which type a signature means by each.
///
/// An instantiation's canonical name carries no assembly: it is .NET's own `Type.ToString()`, and it is
/// what the walk keys on, one spelling once. Two assemblies that declare `N.Item` each mean a type of
/// their own by it, so `Counter<N.Item>` spells two types, and .NET has two, with two static cells.
/// This pass lowers one instantiation per MEANING, and a site binds to the one that means what it means.
///
/// Every signature means the empty list when it names no such type, so a set of assemblies that shares
/// no name lowers one instantiation per spelling and binds every site by its name alone.
struct SameNames<'a, 'pe> {
    assemblies: Vec<&'a Assembly<'pe>>,
    declared: BTreeMap<String, Vec<DeclaredType>>,
}

impl SameNames<'_, '_> {
    /// Whether `found` spells any name more than one assembly declares.
    #[cfg(feature = "generics")]
    fn spells_a_same_name(&self, found: &lamella_generics::Instantiation) -> bool {
        !self.declared.is_empty()
            && (self.declared.contains_key(found.definition.as_ref())
                || found.arguments.iter().any(|argument| self.names_a_same_name(argument)))
    }

    /// Whether `argument` names any name more than one assembly declares, anywhere inside it.
    #[cfg(feature = "generics")]
    fn names_a_same_name(&self, argument: &lamella_generics::TypeArg) -> bool {
        use lamella_generics::TypeArg;
        match argument {
            TypeArg::Named { name, .. } => self.declared.contains_key(name.as_ref()),
            TypeArg::Instance {
                definition,
                arguments,
                ..
            } => {
                self.declared.contains_key(definition.as_ref())
                    || arguments.iter().any(|argument| self.names_a_same_name(argument))
            }
            TypeArg::SzArray(inner) | TypeArg::Pointer(inner) | TypeArg::ByRef(inner) => {
                self.names_a_same_name(inner)
            }
            TypeArg::Array { element, .. } => self.names_a_same_name(element),
            _ => false,
        }
    }

    /// Whether two instantiations are one type: one spelling, and one meaning of it.
    fn same_type(&self, left: &Instantiation, right: &Instantiation) -> bool {
        left.name == right.name && self.meaning_of(left) == self.meaning_of(right)
    }

    /// What an instantiation means by the same-named types it names, whichever declaration of its
    /// definition that is.
    fn meaning_of(&self, want: &Instantiation) -> Vec<DeclaredType> {
        if self.declared.is_empty() {
            return Vec::new();
        }
        let declared_first = self
            .declared
            .get(&want.definition)
            .and_then(|declarers| declarers.first().copied())
            .unwrap_or((want.world, 0));
        self.of_instantiation(want, self.definition_in_world(want, declared_first))
    }

    /// The definition an instantiation means: the one its [`world`](Instantiation::world) names.
    /// `first` is the first declaration of its name, which is the answer for a name one assembly
    /// declares, and for a world that neither declares the name nor refers to it.
    fn definition_in_world(&self, want: &Instantiation, first: DeclaredType) -> DeclaredType {
        let Some(declarers) = self.declared.get(&want.definition) else {
            return first;
        };
        if let Some(own) = declarers.iter().find(|(source, _)| *source == want.world) {
            return *own;
        }
        let assembly = self.assemblies[want.world];
        assembly
            .type_refs()
            .find(|type_ref| {
                definition_key(assembly, type_ref.token()).as_deref() == Some(&want.definition)
            })
            .map_or(first, |type_ref| {
                self.declared_by(want.world, type_ref.token(), declarers)
            })
    }

    /// Which of `declarers` the token `token`, written in `written_in`, means: its own `TypeDef`, or
    /// what its `TypeRef` names. A `TypeRef` names an assembly by name; a name no assembly here answers
    /// is a reference assembly whose types the loader resolves into the corlib and the libraries, so
    /// the first of those that declares the type is the one meant.
    fn declared_by(&self, written_in: usize, token: Token, declarers: &[DeclaredType]) -> DeclaredType {
        if token.table() == TYPE_DEF {
            return (written_in, token.row());
        }
        let scope = resolution_assembly(self.assemblies[written_in], token);
        scope
            .and_then(|scope| {
                declarers
                    .iter()
                    .find(|(source, _)| self.assemblies[*source].assembly_name() == Some(scope))
            })
            .or_else(|| {
                declarers
                    .iter()
                    .find(|(source, _)| *source != written_in && *source != PROGRAM_SOURCE)
            })
            .or(declarers.first())
            .copied()
            .unwrap_or((written_in, token.row()))
    }

    /// Appends the type `sig` means by each same-named type it names, in the order a canonical name
    /// spells them. `sig`'s tokens are `written_in`'s; a type parameter stands for an argument, whose
    /// tokens are `arguments_in`'s.
    fn read(
        &self,
        written_in: usize,
        arguments_in: usize,
        sig: &SigType,
        type_arguments: &[SigType],
        method_arguments: &[SigType],
        out: &mut Vec<DeclaredType>,
    ) {
        match sig {
            SigType::Class(token) | SigType::ValueType(token) => {
                if let Some(declarers) = self
                    .assemblies
                    .get(written_in)
                    .and_then(|assembly| definition_key(assembly, *token))
                    .and_then(|name| self.declared.get(&name))
                {
                    out.push(self.declared_by(written_in, *token, declarers));
                }
            }
            SigType::GenericInst {
                definition,
                arguments,
            } => {
                self.read(written_in, arguments_in, definition, type_arguments, method_arguments, out);
                for argument in arguments {
                    self.read(written_in, arguments_in, argument, type_arguments, method_arguments, out);
                }
            }
            SigType::SzArray(inner) | SigType::Pointer(inner) | SigType::ByRef(inner) => {
                self.read(written_in, arguments_in, inner, type_arguments, method_arguments, out);
            }
            SigType::Array { element, .. } => {
                self.read(written_in, arguments_in, element, type_arguments, method_arguments, out);
            }
            SigType::Var(index) => {
                if let Some(argument) = type_arguments.get(*index as usize) {
                    self.read(arguments_in, arguments_in, argument, &[], &[], out);
                }
            }
            SigType::MVar(index) => {
                if let Some(argument) = method_arguments.get(*index as usize) {
                    self.read(arguments_in, arguments_in, argument, &[], &[], out);
                }
            }
            _ => {}
        }
    }

    /// What a site means by the same-named types of `sig`, closed under the two argument lists.
    fn of_site(
        &self,
        written_in: usize,
        arguments_in: usize,
        sig: &SigType,
        type_arguments: &[SigType],
        method_arguments: &[SigType],
    ) -> Vec<DeclaredType> {
        let mut meaning = Vec::new();
        if !self.declared.is_empty() {
            self.read(written_in, arguments_in, sig, type_arguments, method_arguments, &mut meaning);
        }
        meaning
    }

    /// What closed type arguments that the source at `world` wrote mean by the same-named types they name.
    #[cfg_attr(not(feature = "generics"), allow(dead_code))]
    fn of_arguments(&self, world: usize, arguments: &[SigType]) -> Vec<DeclaredType> {
        let mut meaning = Vec::new();
        if !self.declared.is_empty() {
            for argument in arguments {
                self.read(world, world, argument, &[], &[], &mut meaning);
            }
        }
        meaning
    }

    /// What an instantiation of `definition` means by the same-named types it names, in the order
    /// [`of_site`](Self::of_site) answers for a site that spells it.
    fn of_instantiation(&self, want: &Instantiation, definition: DeclaredType) -> Vec<DeclaredType> {
        let mut meaning = Vec::new();
        if self.declared.is_empty() {
            return meaning;
        }
        if self.declared.contains_key(&want.definition) {
            meaning.push(definition);
        }
        for argument in &want.arguments {
            self.read(want.world, want.world, argument, &[], &[], &mut meaning);
        }
        meaning
    }

}

/// The assembly a `TypeRef` names as its resolution scope, through its enclosing `TypeRef`s.
fn resolution_assembly<'pe>(assembly: &Assembly<'pe>, token: Token) -> Option<&'pe str> {
    let mut current = token;
    for _ in 0..64 {
        let scope = assembly.type_ref(current.row())?.resolution_scope();
        match scope.table() {
            TYPE_REF => current = scope,
            ASSEMBLY_REF => return assembly.assembly_ref(scope.row())?.name(),
            _ => return None,
        }
    }
    None
}

/// Why one instantiation, or one token inside one, could not be lowered.
///
/// **A REFUSAL LEAVES THE `UnloweredGeneric` MARK IN PLACE**, so the bake still refuses the
/// program by name. Lowering PART of a program and clearing the marks anyway is the one outcome
/// this whole mechanism exists to prevent: an image that bakes, runs, and is wrong.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Refusal {
    /// The definition named by the set is not a `TypeDef` of ANY assembly this load can see. The
    /// set is built from one assembly's roots and walked across all of them, so this is a real
    /// possibility and not a malformed input -- but a body cannot be duplicated out of metadata
    /// that is not here.
    ///
    /// Which assemblies "here" means is [`DefinitionSource`]'s job: the program and every reference
    /// it was loaded against, so a definition in the corlib is found rather than refused.
    DefinitionNotHere {
        /// The definition's full name.
        definition: String,
    },
    /// The definition declares a STATIC field. Each instantiation owns its own copy of a generic
    /// type's statics (ECMA-335 II.9.7 -- `Counter<int>.Total` and `Counter<string>.Total` are two
    /// storage cells), and this pass emits one shared static slot set. Refused rather than
    /// silently sharing, because sharing is observable and wrong.
    StaticFieldNotSeparated {
        /// The instantiation that wanted it.
        instantiation: String,
        /// The field's name.
        field: String,
    },
    /// A body names `!!n` -- a METHOD type parameter. Its argument comes from a `MethodSpec` at the
    /// CALL SITE rather than from the enclosing type's instantiation, so substituting the type's
    /// arguments into it would leave a type that LOOKS closed and is not.
    MethodTypeParameter {
        /// The instantiation whose body named it.
        instantiation: String,
        /// The token that carried it.
        token: u32,
    },
    /// A body names an instantiation that is not in the set it was given. The set is the
    /// collector's output, so this is the collector reporting less than the bodies require --
    /// refused rather than lowered-around, because the call would otherwise point at nothing.
    InstantiationNotInSet {
        /// The instantiation whose body named it.
        instantiation: String,
        /// The definition that was named.
        wanted: String,
    },
    /// A site names an instantiation through a type name more than one assembly declares, and no
    /// instantiation lowered here means what the site means by it. Binding the site to one that spells
    /// the same name would hand it a type it does not mean: one static cell for two types, or one
    /// type's layout for another's.
    ///
    /// Each meaning of a spelling gets its own instantiation, so this names the ones that cannot have
    /// one: an argument this pass would read as another assembly's type, and a second exception type of
    /// one spelling, whose exception tag would be the first's.
    SameNamedTypes {
        /// The instantiation whose body names it, or the instantiation itself at a closed site.
        instantiation: String,
        /// The canonical name both meanings spell.
        wanted: String,
    },
    /// An open token substituted to something this pass cannot bind: a member that the definition
    /// does not declare, a type argument with no resolvable identity, or a shape not handled yet.
    UnboundAfterSubstitution {
        /// The instantiation whose body named it.
        instantiation: String,
        /// The original token, before rewriting.
        token: u32,
    },
    /// Two of the definition's methods that are not virtual spell the SAME dispatch key once the
    /// arguments are substituted in: `void M(K)` and `void M(int)` are distinct on `Pair<K,V>` and
    /// identical on `Pair<int,string>`. A call names one of them and binds to it directly; only the
    /// map of a type's methods that are not virtual cannot hold both.
    SubstitutedKeyCollision {
        /// The instantiation whose map they collided in.
        instantiation: String,
        /// The key they both spell.
        key: String,
    },
    /// A method body did not read. Reported rather than skipped: a body that silently ceases to
    /// exist is worse than one that loudly fails to load.
    BodyUnreadable {
        /// The instantiation whose method it was.
        instantiation: String,
        /// The method's name.
        method: String,
    },
    /// A `MethodSpec`'s own type arguments still mention a type parameter, so the
    /// (method, arguments) pair is not closed.
    ///
    /// **THIS IS THE SEQUENCING CONSTRAINT, AS A REFUSAL.** A generic call inside a generic body
    /// names arguments like `!0`, which only a copy of that body can close. One that is still open
    /// there has no body that could be right, and lowering one would emit a body for an instantiation
    /// that does not exist. An argument that does not decode is refused by this name too.
    OpenMethodInstantiation {
        /// The `MethodSpec` token.
        token: u32,
    },
    /// A `MethodSpec` names a generic method that no assembly of the load declares, or one whose body the runtime provides
    /// and this build does not. There is no body to copy.
    ///
    /// The call site keeps its `UnloweredGeneric` mark, so the bake refuses it by name. **It is NOT
    /// bound to the definition instead.** Falling back from a generic call site to the definition's
    /// own token produces a call that BINDS -- to the open method, with `!!0` never substituted --
    /// and raises nothing, which is a wrong program rather than a degraded one. The emitter refuses
    /// the mirror of this by construction on its own side.
    GenericMethodNotHere {
        /// The `MethodSpec` token.
        token: u32,
    },
    /// The same for a generic call inside a COPIED body.
    ///
    /// It names the enclosing pair as well as the token, because a generic call site's own text
    /// appears once in the source and can be reached from several instantiations -- "which body was
    /// being copied" is the half that says which one failed.
    NestedGenericMethodCall {
        /// The pair whose body named it.
        owner: String,
        /// The nested `MethodSpec` token.
        token: u32,
    },
    /// A body names a generic METHOD at type arguments that no one assembly has rows for: a library's own class around a type of the
    /// program, `List<Grouping<K, V>>`. The arguments of a body are written in one assembly's tokens.
    ArgumentsOfSeveralAssemblies {
        /// The instantiation or the method whose copied body named it.
        owner: String,
        /// The `MethodSpec` token, as the definition's assembly wrote it.
        token: u32,
    },
    /// Two DISTINCT instantiations hash to the same EXCEPTION TAG, so a `catch` of one would catch
    /// the other.
    ///
    /// **The AOT tier refuses the same shape and the rule is taken from there**
    /// (`lamella_generics::Refusal::HandleCollision`): two types under one tag is the precise
    /// failure the by-name identity exists to prevent, and a build that cannot name a type uniquely
    /// must stop rather than pick one. **That check does not cover this one**, which is why this
    /// variant exists at all: its handle is 24 bits of the hash, this tier's exception tag is 32
    /// with the high bit forced, so the two collide on different inputs. The criterion transfers;
    /// the computation does not.
    ///
    /// Rarer than theirs and NOT absent -- which is the more dangerous of the two, because a
    /// collision nobody's fixture reproduces is one nobody believes in.
    ExceptionTagCollision {
        /// One instantiation's canonical name.
        first: String,
        /// The other's.
        second: String,
        /// The tag they both mint.
        tag: u32,
    },
    /// The generic method is VIRTUAL -- which body runs is a property of the receiver at run time
    /// and not of the token -- and this pass could not give the site a receiver-chosen body.
    ///
    /// **THIS IS THE ONE REFUSAL HERE WHOSE ABSENCE WOULD BE SILENT.** Every other shape this pass
    /// declines leaves a call site unbound and the bake names it. Binding a virtual generic call to
    /// the body its TOKEN names is a bind that SUCCEEDS: the program loads, bakes clean and runs,
    /// and calls the base's `M<int>` on an object whose type overrides it. Measured by removing the
    /// check -- zero violations and the wrong answer, with nothing to look for at bake time.
    ///
    /// # One mechanism per name
    ///
    /// The variants below are that refusal, separated. A refusal name is read as the CAUSE by
    /// everyone downstream, so a single name spanning several causes teaches each reader the wrong
    /// one and hides the day any one of them is fixed. Each of them moves independently when its
    /// own mechanism lands.
    ///
    /// This variant is the first of them: the declaring type's name, the method's signature, or the pair
    /// label did not decode, so there is nothing to plan a body against. A metadata-shape refusal rather
    /// than a capability one: it says the rows could not be read, not that the shape is unsupported.
    VirtualGenericDeclarationUnreadable {
        /// The `MethodSpec` token.
        token: u32,
        /// The method's name.
        method: String,
    },
    /// Every override was planned but at least one body did not come back from emission, so the site
    /// would dispatch a derived receiver to a base body. **A partial success is worse than none**,
    /// which is why the whole site is refused rather than the missing arm alone.
    VirtualGenericBodyNotEmitted {
        /// The `MethodSpec` token.
        token: u32,
        /// The method's name.
        method: String,
    },
    /// A type of the program implements the interface and has no method of its own for the call, so a body that an
    /// interface declares would run (C# 8.0, Default interface methods). This pass lowers the bodies of classes and
    /// structures alone.
    VirtualGenericLeftToAnInterface {
        /// The `MethodSpec` token.
        token: u32,
        /// The method's name.
        method: String,
    },
    /// The call is of an interface that some type implements at several other arguments, each of which can stand for those of the call by
    /// variance (ECMA-335 6th ed II.9.5). Which of them .NET takes depends on the types among them, and nothing here compares those.
    VirtualGenericByVariance {
        /// The `MethodSpec` token.
        token: u32,
        /// The method's name.
        method: String,
    },
    /// The generic method is a static virtual member of an interface (C# 11). Which body a call of it runs is for the type argument
    /// to say, and nothing here asks it.
    StaticVirtual {
        /// The `MethodSpec` token.
        token: u32,
        /// The method's name.
        method: String,
    },
    /// The generic method instantiates itself without end, as `Depth<T>` does that calls `Depth<T[]>`, and this is the
    /// first of its bodies that is left out (`lamella_generics::CYCLE_DEPTH`).
    MethodWithoutEnd {
        /// The method at the type arguments that the call names.
        instantiation: String,
    },
    /// The code makes a `float` or a `double`, by `new T()` or `Activator.CreateInstance<T>()`, and this runtime is built
    /// without floating point, so it has no value to give.
    NoFloatingPoint {
        /// What holds the call.
        instantiation: String,
        /// The type it makes.
        wanted: String,
    },
    /// An interface member the instantiation implements neither EXPLICITLY nor with a VIRTUAL
    /// method, while the instantiation declares a NON-virtual method under the member's name and
    /// parameters. A call through the interface would reach that method by its key, and ECMA-335
    /// II.12.2 lets only a virtual method implement an interface member, so it is never the right
    /// answer: `Dictionary<int,string>`'s public `GetEnumerator` returns the enumerator STRUCT where
    /// `IEnumerable.GetEnumerator` returns it boxed. The binding is made anyway; this names it.
    InterfaceMemberFallsToNonVirtual {
        /// The instantiation's canonical name.
        instantiation: String,
        /// The interface member, as `Interface::Name`.
        member: String,
    },
}

impl fmt::Display for Refusal {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Refusal::DefinitionNotHere { definition } => {
                write!(formatter, "generic definition `{definition}` is not defined in this assembly, so no body can be duplicated from it")
            }
            Refusal::StaticFieldNotSeparated { instantiation, field } => {
                write!(formatter, "`{instantiation}` declares the static field `{field}`, and each instantiation owns its own copy of a generic type's statics -- not separated yet")
            }
            Refusal::MethodTypeParameter { instantiation, token } => {
                write!(formatter, "`{instantiation}` names a method type parameter at token 0x{token:08X}; its argument comes from the call site, not from this instantiation")
            }
            Refusal::InstantiationNotInSet { instantiation, wanted } => {
                write!(formatter, "`{instantiation}` names an instantiation of `{wanted}` that the instantiation set does not contain")
            }
            Refusal::SameNamedTypes { instantiation, wanted } => {
                if instantiation != wanted {
                    write!(formatter, "`{instantiation}` names `{wanted}`, and ")?;
                }
                write!(formatter, "`{wanted}` spells a type name more than one assembly declares, and this pass could not lower the type this site means by it")
            }
            Refusal::UnboundAfterSubstitution { instantiation, token } => {
                write!(formatter, "`{instantiation}` names token 0x{token:08X}, which substitution did not resolve to anything bindable")
            }
            Refusal::SubstitutedKeyCollision { instantiation, key } => {
                write!(formatter, "two of `{instantiation}`'s methods spell the same dispatch key `{key}` once its type arguments are substituted in")
            }
            Refusal::BodyUnreadable { instantiation, method } => {
                write!(formatter, "`{instantiation}`'s method `{method}` has a body that did not read")
            }
            Refusal::OpenMethodInstantiation { token } => {
                write!(formatter, "the generic call at token 0x{token:08X} names type arguments that still mention a type parameter, so the (method, arguments) pair is not closed")
            }
            Refusal::GenericMethodNotHere { token } => {
                write!(formatter, "the generic call at token 0x{token:08X} names a method that no assembly of the program has a body for")
            }
            Refusal::NestedGenericMethodCall { owner, token } => {
                write!(formatter, "`{owner}`'s body calls the generic method at token 0x{token:08X}, which no assembly of the program has a body for")
            }
            Refusal::ArgumentsOfSeveralAssemblies { owner, token } => {
                write!(formatter, "`{owner}`'s body calls the generic method at token 0x{token:08X} at type arguments that no one assembly of the program has a name for")
            }
            Refusal::ExceptionTagCollision { first, second, tag } => {
                write!(formatter, "`{first}` and `{second}` both mint exception tag 0x{tag:08X}, so a `catch` of either would catch the other")
            }
            Refusal::VirtualGenericByVariance { token, method } => {
                write!(formatter, "the VIRTUAL generic method `{method}` at token 0x{token:08X} is called on an interface that some type implements at several other type arguments, and more than one of them may be meant by variance")
            }
            Refusal::StaticVirtual { token, method } => {
                write!(formatter, "the generic method `{method}` at token 0x{token:08X} is a static virtual member of an interface, and Lamella runs no call of such a member yet")
            }
            Refusal::MethodWithoutEnd { instantiation } => {
                write!(formatter, "the generic method instantiates itself without end, and the type arguments of `{instantiation}` nest deeper than those that a body is made for")
            }
            Refusal::VirtualGenericDeclarationUnreadable { token, method } => {
                write!(formatter, "the VIRTUAL generic method `{method}` at token 0x{token:08X} has a declaring type, signature or pair label that did not decode, so there is nothing to plan a body against")
            }
            Refusal::VirtualGenericBodyNotEmitted { token, method } => {
                write!(formatter, "the VIRTUAL generic method `{method}` at token 0x{token:08X} had an override whose body did not emit, and a site that dispatched a derived receiver to a base body would be worse than a refusal")
            }
            Refusal::NoFloatingPoint { instantiation, wanted } => {
                write!(formatter, "`{instantiation}` makes a `{wanted}`, and this runtime has no floating point")
            }
            Refusal::VirtualGenericLeftToAnInterface { token, method } => {
                write!(formatter, "the generic method `{method}` at token 0x{token:08X} is left to a body that an interface declares by a type of this program, and only the bodies of classes and structures are lowered")
            }
            Refusal::InterfaceMemberFallsToNonVirtual { instantiation, member } => {
                write!(formatter, "`{instantiation}` implements the interface member `{member}` neither explicitly nor with a virtual method, and a call through the interface would reach its NON-virtual method of the same name and parameters -- a wrong answer rather than a refusal")
            }
        }
    }
}

impl Refusal {
    /// Whether this refusal is about the call site spelled `label`: one naming its instantiation
    /// (or the generic definition behind it).
    ///
    /// One that carries a call's token alone answers false: such a call gets its message when it is refused.
    fn concerns(&self, label: &str) -> bool {
        let names = |instantiation: &str| {
            label
                .strip_prefix(instantiation)
                .is_some_and(|rest| rest.is_empty() || rest.starts_with(['.', '[', '<']))
        };
        match self {
            Refusal::DefinitionNotHere { definition } => names(definition),
            Refusal::SameNamedTypes { instantiation, wanted } => {
                names(instantiation) || names(wanted)
            }
            Refusal::StaticFieldNotSeparated { instantiation, .. }
            | Refusal::MethodTypeParameter { instantiation, .. }
            | Refusal::InstantiationNotInSet { instantiation, .. }
            | Refusal::UnboundAfterSubstitution { instantiation, .. }
            | Refusal::SubstitutedKeyCollision { instantiation, .. }
            | Refusal::NoFloatingPoint { instantiation, .. }
            | Refusal::MethodWithoutEnd { instantiation }
            | Refusal::BodyUnreadable { instantiation, .. } => names(instantiation),
            Refusal::NestedGenericMethodCall { owner, .. }
            | Refusal::ArgumentsOfSeveralAssemblies { owner, .. } => names(owner),
            Refusal::ExceptionTagCollision { first, second, .. } => names(first) || names(second),
            Refusal::OpenMethodInstantiation { .. }
            | Refusal::GenericMethodNotHere { .. }
            | Refusal::VirtualGenericDeclarationUnreadable { .. }
            | Refusal::VirtualGenericBodyNotEmitted { .. }
            | Refusal::VirtualGenericLeftToAnInterface { .. }
            | Refusal::VirtualGenericByVariance { .. }
            | Refusal::StaticVirtual { .. }
            | Refusal::InterfaceMemberFallsToNonVirtual { .. } => false,
        }
    }
}

/// Records, for each call site still marked unlowered once the pass has run, the message a call
/// through it raises ([`Module::name_unlowered_generic`]): what the site names, spelled as the pass
/// spells what it lowers, and the refusal that kept it unlowered where one is about it.
///
/// A refusal is not a load error: the program loads, and the call that reaches what was not lowered
/// is where it fails. Every load entry point drops the [`Lowering`] once the pass returns, so this is
/// what lets that call name the instantiation, as a `MissingMethodException` the program can catch,
/// rather than a bare token.
pub(crate) fn name_unlowered_sites(module: &mut Module, sources: &[DefinitionSource<'_>], lowering: &Lowering) {
    for (asm, token) in module.unlowered_generic_tokens() {
        let Some(source) = sources.iter().find(|source| source.asm == asm) else {
            continue;
        };
        if module.unlowered_generic_name(asm, token).is_some() {
            continue;
        }
        let Some(label) = marked_site_label(&source.assembly, token) else {
            continue;
        };
        let refusal = lowering
            .refusals
            .iter()
            .find(|refusal| refusal.concerns(&label));
        let is_field = token.table() == MEMBER_REF
            && source
                .assembly
                .member_ref(token.row())
                .is_some_and(|member| member.is_field());
        let what = if is_field { "Field" } else { "Method" };
        module.name_unlowered_generic(asm, token, &not_lowered(what, &label, refusal));
    }
}

/// What a call or a field access through a mark raises: `what`, a method or a field, spelled as `label`, and the refusal
/// that kept it unlowered.
fn not_lowered(what: &str, label: &str, refusal: Option<&Refusal>) -> String {
    let because = refusal.map_or_else(String::new, |refusal| alloc::format!(": {refusal}"));
    alloc::format!("{what} not found: '{label}'. Lamella did not lower this generic instantiation{because}.")
}

/// What a marked call site names: a generic method's instantiation as the method axis labels its
/// pairs (`G.Max<System.Int32>`), a member reached through an instantiated type
/// (`Box`1[System.Int32].Get`), or the instantiated type itself. `None` when the token does not
/// decode, which leaves the site the message that names its token.
#[cfg(feature = "generics")]
fn marked_site_label(assembly: &Assembly<'_>, token: Token) -> Option<String> {
    match token.table() {
        METHOD_SPEC => {
            let definition = assembly.method_spec_method(token)?;
            generic_call_label(assembly, definition, &assembly.method_spec_instantiation(token)?)
        }
        MEMBER_REF => {
            let member = assembly.member_ref(token.row())?;
            Some(alloc::format!("{}.{}", type_token_label(assembly, member.parent())?, member.name()?))
        }
        TYPE_SPEC => type_token_label(assembly, token),
        _ => None,
    }
}

/// The type that `token` names, spelled for a message.
#[cfg(feature = "generics")]
fn type_token_label(assembly: &Assembly<'_>, token: Token) -> Option<String> {
    if token.table() == TYPE_SPEC {
        return lamella_generics::spell_sig(assembly, &assembly.type_spec_signature(token)?);
    }
    let (namespace, name) = assembly.type_token_full_name(token)?;
    Some(if namespace.is_empty() { name } else { alloc::format!("{namespace}.{name}") })
}

/// The generic method that `definition` names, a `MethodDef` or `MemberRef` row, at `arguments`, spelled as the method axis
/// labels its pairs.
#[cfg(feature = "generics")]
fn generic_call_label(assembly: &Assembly<'_>, definition: Token, arguments: &[SigType]) -> Option<String> {
    let (declaring, name) = match definition.table() {
        METHOD_DEF => {
            (
                definition_key(assembly, assembly.method_def_owner(definition)?.token())?,
                String::from(assembly.method(definition.row())?.name()?),
            )
        }
        MEMBER_REF => {
            let member = assembly.member_ref(definition.row())?;
            (type_token_label(assembly, member.parent())?, String::from(member.name()?))
        }
        _ => return None,
    };
    method_pair_label(assembly, &declaring, &name, arguments)
}

/// Without the `generics` capability nothing decodes an instantiation, so a marked site keeps the
/// message that names its token.
#[cfg(not(feature = "generics"))]
fn marked_site_label(_assembly: &Assembly<'_>, _token: Token) -> Option<String> {
    None
}

/// What one run of the pass produced.
pub struct Lowering {
    /// Each instantiation that was lowered, and the type identity it was lowered to. A loader that
    /// lowers its references' plans beside the set it was handed reports this for that set alone;
    /// the plans' identities are in [`reference_types`](Self::reference_types).
    pub types: Vec<(String, TypeId)>,
    /// Each instantiation lowered for a REFERENCE's own plan ([`collect_reference_plans`]) rather
    /// than for the set the caller handed in, and its type identity. An instantiation in both is
    /// lowered once and listed under [`types`](Self::types).
    pub reference_types: Vec<(String, TypeId)>,
    /// Why the load has to be refused, if one spelling of an exception type means two types.
    pub exception_of_two_meanings: Option<String>,
    /// Everything it refused. Empty means every instantiation in the set now has a type identity
    /// and every call site that reaches one is bound.
    pub refusals: Vec<Refusal>,
    /// Each generic definition whose bodies it copied, as (the declaring assembly's id, its
    /// `TypeDef` row), once each. A copy keeps each token its substitution did not rewrite and relies
    /// on that token already being bound, so a caller that resolved the DEFINING assembly lazily has
    /// to materialize what those bodies reach itself.
    pub copied_definitions: Vec<(u8, u32)>,
    /// Each generic method whose body it copied, as (the declaring assembly's id, its `MethodDef` row), once each, for the same
    /// caller.
    pub copied_methods: Vec<(u8, u32)>,
    /// Each `TypeSpec` base that names a type more than one assembly declares, as (its assembly's id,
    /// the token, the instantiation that means what it means, if one was lowered). Such a base cannot
    /// be found by its spelling alone ([`SameNames`]).
    same_named_bases: Vec<(u8, Token, Option<TypeId>)>,
    /// What the calls of virtual generic methods put in the types' dispatch maps: each call's key, with
    /// the types and the body that each of them runs ([`Lowering::answer_generic_calls`]).
    #[cfg(feature = "generics")]
    generic_answers: Vec<(String, Vec<(TypeId, MethodId)>)>,
    /// The constructed types that it made or found made, and the places that call a member without a body of one of them,
    /// for the last step of the load ([`super::settle`]).
    pub(crate) constructed: Vec<super::settle::Constructed>,
    pub(crate) member_sites: Vec<MemberSite>,
}

impl Lowering {
    /// Puts what a call of a virtual generic method runs on each type into that type's dispatch map, again.
    ///
    /// The map of a class that derives from a constructed type is written anew when the lowering is over
    /// ([`super::relink_generic_base_heirs`]): from its base's, and from the methods that the class declares,
    /// by their own keys. It then lacks the class's own answers to these calls, or has its base's.
    #[cfg(feature = "generics")]
    pub(crate) fn answer_generic_calls(&self, module: &mut Module) {
        for (key, bodies) in &self.generic_answers {
            for &(type_id, body) in bodies {
                module.add_sig_method(type_id, key, body);
            }
        }
    }

    /// The type identity the instantiation spelled `name` was lowered to, from either list.
    #[must_use]
    pub fn type_named(&self, name: &str) -> Option<TypeId> {
        self.types
            .iter()
            .chain(self.reference_types.iter())
            .find(|(lowered, _)| lowered == name)
            .map(|(_, type_id)| *type_id)
    }

    /// The instantiation the `TypeSpec` base `token` of `asm` means, where it names a type more than
    /// one assembly declares: `None` for any other base, which its spelling finds, and `Some(None)`
    /// for one that no instantiation lowered here means. Only the `generics` capability relinks a
    /// base, so only it asks: without it nothing is lowered and every base stays where it is.
    #[cfg(feature = "generics")]
    pub(crate) fn same_named_base(&self, asm: u8, token: Token) -> Option<Option<TypeId>> {
        self.same_named_bases
            .iter()
            .find(|(base_asm, base_token, _)| *base_asm == asm && *base_token == token)
            .map(|(_, _, type_id)| *type_id)
    }

    /// Moves each identity that `requested` does not name from [`types`](Self::types) to
    /// [`reference_types`](Self::reference_types).
    fn set_apart_reference_plans(&mut self, requested: &[Instantiation]) {
        let (requested_types, plan_types) = core::mem::take(&mut self.types)
            .into_iter()
            .partition(|(name, _)| requested.iter().any(|want| want.name == *name));
        self.types = requested_types;
        self.reference_types = plan_types;
    }
}

/// Lowers `requested` and, beside it, every instantiation of `plans` it does not already hold --
/// the references' own plans, which a loader that holds their code has to lower too -- and reports
/// the two apart (see [`Lowering::reference_types`]).
///
/// `requested` goes first, so each of its instantiations keeps the place it would have had alone,
/// and the plans follow in their own discovery order.
#[allow(clippy::too_many_arguments)]
pub(crate) fn monomorphize_with_reference_plans<'pe>(
    module: &mut Module,
    sources: &[DefinitionSource<'pe>],
    type_index: &TypeNameIndex,
    field_index: &FieldNameIndex,
    materialize: super::CilMaterializer<'pe>,
    requested: &[Instantiation],
    plans: Vec<Instantiation>,
    heirs: &[super::GenericBaseHeir<'_>],
    session: Option<&mut SessionInstantiations>,
) -> Lowering {
    let (_, same_names) = read_declarations(sources.iter().map(|source| &source.assembly).collect());
    let mut lowered = requested.to_vec();
    for plan in plans {
        if !lowered.iter().any(|want| same_names.same_type(want, &plan)) {
            lowered.push(plan);
        }
    }
    let mut lowering = monomorphize(
        module,
        sources,
        type_index,
        field_index,
        materialize,
        &lowered,
        heirs,
        session,
    );
    lowering.set_apart_reference_plans(requested);
    lowering
}

/// The closed generic types a REPL session has made, by canonical name, kept between its submissions.
///
/// Each submission is an assembly of its own and is lowered when it loads, and what it makes outlives it: a variable
/// holds the `List<string>` that one submission made, and the next one calls `Add` on it. So an instantiation is made
/// once in a session, and every later submission that names it is bound to the same type, with the same methods and the
/// same statics.
#[derive(Default)]
pub struct SessionInstantiations {
    /// Every type that the session has made, in that order.
    types: Vec<MadeInstantiation>,
    /// Which of them a name means now.
    named: BTreeMap<String, usize>,
    /// The last synthetic row the session's copied bodies use. The tokens they are written with are keyed by the assembly
    /// that declares the definition, which is the same class library for every submission.
    last_synthetic_row: u32,
    /// The call sites of members without a body of these types. One submission can declare the class that has the method and
    /// another hold the call, in either order, and a body copied for one submission calls what a later one declares.
    pub(crate) sites: Vec<MemberSite>,
    /// How many of the types [`SessionInstantiations::take_fresh`] has given.
    #[cfg(feature = "generics")]
    taken: usize,
}

/// What a later submission needs of an instantiation the session made: where its definition is, and the identities and
/// slots its members were given.
struct MadeInstantiation {
    /// The id of the assembly that declares the definition, and the definition's `TypeDef` row there.
    definition: (u8, u32),
    /// Its arguments by name, `None` where one has no name that decodes.
    arguments: Option<Vec<lamella_generics::TypeArg>>,
    type_id: TypeId,
    own_field_slots: Vec<u32>,
    own_static_slots: Vec<usize>,
    methods: Vec<Option<MethodId>>,
    /// Its arguments with their variance ([`super::settle::Constructed::varying`]).
    varying: Vec<(Variance, CastElem)>,
}

impl SessionInstantiations {
    /// The type the session made for the instantiation spelled `name`, if it made one.
    #[must_use]
    pub fn type_named(&self, name: &str) -> Option<TypeId> {
        self.made(name).map(|made| made.type_id)
    }

    /// What the instantiation spelled `name` was made to, if the session made one.
    fn made(&self, name: &str) -> Option<&MadeInstantiation> {
        self.named.get(name).map(|&at| &self.types[at])
    }

    fn add(&mut self, name: String, made: MadeInstantiation) {
        self.named.insert(name, self.types.len());
        self.types.push(made);
    }

    /// Forgets every instantiation that names a type `submission` declares. A submission can declare a class by the name
    /// of an earlier one, and from then on the name means the new class: `List<Dog>` is then another type, and the lists
    /// of the earlier `Dog` keep theirs.
    pub fn forget_redeclared(&mut self, submission: &Assembly<'_>) {
        if self.named.is_empty() {
            return;
        }
        for type_def in submission.type_defs() {
            let Some(declared) = definition_key(submission, type_def.token()) else {
                continue;
            };
            self.named
                .retain(|name, _| !name.split(['[', ']', ',', '*', '&']).any(|part| part == declared));
        }
    }

    /// Each instantiation made since this was last asked: its type, and where its definition is.
    #[cfg(feature = "generics")]
    pub(crate) fn take_fresh(&mut self) -> Vec<(TypeId, (u8, u32))> {
        let fresh = &self.types[core::mem::replace(&mut self.taken, self.types.len())..];
        fresh.iter().map(|made| (made.type_id, made.definition)).collect()
    }

    /// Every type that the session has made whose definition is in one of `sources`, for the last step of a load
    /// ([`super::settle`]).
    pub(crate) fn constructed(&self, sources: &[DefinitionSource<'_>]) -> Vec<super::settle::Constructed> {
        let of = |made: &MadeInstantiation| {
            let (declaring, row) = made.definition;
            Some(super::settle::Constructed {
                type_id: made.type_id,
                definition: (sources.iter().position(|source| source.asm == declaring)?, row),
                arguments: super::settle::Arguments::Named(made.arguments.clone()?),
                methods: made.methods.clone(),
                varying: made.varying.clone(),
            })
        };
        self.types.iter().filter_map(of).collect()
    }

    /// A new token for a body that the session needs beside those that the lowering of a submission makes.
    #[cfg(feature = "generics")]
    pub(crate) fn new_token(&mut self) -> Token {
        self.last_synthetic_row += 1;
        Token::new(SYNTHETIC_TABLE, self.last_synthetic_row)
    }

    /// The RAM this record holds, for [`super::DeltaContext::heap_report`].
    pub(crate) fn heap_bytes(&self) -> usize {
        let types = self.types.iter().map(|made| {
            64 + made.own_field_slots.len() * 4
                + (made.own_static_slots.len() + made.methods.len()) * core::mem::size_of::<usize>()
                + made.arguments.iter().flatten().map(|argument| argument.name().len() + 32).sum::<usize>()
        });
        let names = self.named.keys().map(|name| name.len() + 40);
        types.chain(names).sum::<usize>() + self.sites.len() * core::mem::size_of::<MemberSite>()
    }
}

/// One instantiation, after its type identity exists but before its bodies do.
struct Emitted {
    type_id: TypeId,
    /// Whether an earlier submission of the session made it, so that its layout, bodies and dispatch maps stand and only
    /// the sites that name it are bound here.
    made: bool,
    /// Which [`DefinitionSource`] declares the definition -- an index into the caller's list.
    source: usize,
    /// The definition's `TypeDef` row (1-based) within [`source`](Self::source)'s assembly.
    def_row: u32,
    /// The slot each of the definition's own instance fields lands in, by declaration order.
    own_field_slots: Vec<u32>,
    /// The STATIC storage slot each of the definition's own non-literal static fields lands in, by
    /// declaration order. Separate from `own_field_slots` because they index different things: an
    /// instance field's slot is an offset within this type's own value layout, a static's is an
    /// index into the module's one flat static array (II.9.7 -- each instantiation owns its own).
    own_static_slots: Vec<usize>,
    /// The `MethodId` of each of the definition's methods, by declaration order. `None` where the
    /// definition's method has no body to duplicate (abstract, or runtime-supplied).
    methods: Vec<Option<MethodId>>,
    /// Whether the definition is a STRUCT, so this instantiation is a value type.
    ///
    /// # Why it is carried rather than re-derived where it is needed
    ///
    /// Three things downstream ask it -- the type's own flag, and the `newobj` mark at each of the
    /// two call-site binders -- and each of them would otherwise reach back through
    /// `(source, def_row)` to the `TypeDef` and re-apply the rule. **A rule with several
    /// implementations gains a new case in none of them**, and this one has a case already: the two
    /// CLI bases that extend a value type and are themselves references.
    is_value_type: bool,
    /// What this instantiation means by the same-named types it names ([`SameNames::of_instantiation`]).
    meaning: Vec<DeclaredType>,
}

/// A definition's method as this pass needs to see it.
struct DefMethod<'pe> {
    name: String,
    token: Token,
    /// The parameter types AS DECLARED -- still mentioning `!n`, which is also the form the call
    /// site's `MemberRef` carries. Matching happens on this form; the DISPATCH KEY is built from
    /// its substitution.
    params: Vec<SigType>,
    arg_count: u16,
    /// How many type parameters the method itself declares, or 0. Part of the dispatch key
    /// (II.23.2.1 makes it binding-significant), so it has to survive substitution alongside the
    /// parameters -- substituting a TYPE argument does not change a METHOD's own arity.
    generic_arity: u32,
    /// The type a conversion operator converts to, as declared, and `None` for every other method
    /// ([`converts_to`]).
    converts_to: Option<Box<SigType>>,
    /// Whether the signature decoded. One that did not has no parameters above, which is no statement
    /// about the method, so no call names it.
    readable: bool,
    is_static: bool,
    is_virtual: bool,
    newslot: bool,
    /// The raw method body bytes, or `None` for a bodyless method.
    raw: Option<&'pe [u8]>,
}

/// Lowers every instantiation in `instantiations` into its own type identity in `module`.
///
/// Returns what it lowered and what it refused; a refusal leaves the corresponding
/// `UnloweredGeneric` marks in place, so the bake still refuses.
///
/// `heirs` are the plain classes below a constructed type, which are laid out again where an instantiation derives
/// from one of them ([`inherit::PlainHeirs`]).
///
/// `session` is the record of a REPL session, whose submissions are lowered one at a time into one module: an
/// instantiation it holds is not made again, and what is made here is added to it. `None` for a whole program.
#[allow(clippy::too_many_arguments)]
pub(crate) fn monomorphize<'pe>(
    module: &mut Module,
    sources: &[DefinitionSource<'pe>],
    type_index: &TypeNameIndex,
    field_index: &FieldNameIndex,
    materialize: super::CilMaterializer<'pe>,
    instantiations: &[Instantiation],
    heirs: &[super::GenericBaseHeir<'_>],
    mut session: Option<&mut SessionInstantiations>,
) -> Lowering {
    let mut lowering = Lowering {
        exception_of_two_meanings: None,
        types: Vec::new(),
        reference_types: Vec::new(),
        refusals: Vec::new(),
        copied_definitions: Vec::new(),
        copied_methods: Vec::new(),
        same_named_bases: Vec::new(),
        #[cfg(feature = "generics")]
        generic_answers: Vec::new(),
        constructed: Vec::new(),
        member_sites: Vec::new(),
    };

    let (definition_rows, same_names) =
        read_declarations(sources.iter().map(|source| &source.assembly).collect());

    let mut emitted: Vec<(usize, Emitted)> = Vec::new();
    for (index, want) in instantiations.iter().enumerate() {
        let Some(&first_declared) = definition_rows.get(&want.definition) else {
            lowering.refusals.push(Refusal::DefinitionNotHere {
                definition: want.definition.clone(),
            });
            continue;
        };
        if want.world >= sources.len() {
            lowering.refusals.push(Refusal::UnboundAfterSubstitution {
                instantiation: want.name.clone(),
                token: 0,
            });
            continue;
        }
        let (source, def_row) = same_names.definition_in_world(want, first_declared);
        let made = session
            .as_ref()
            .and_then(|session| session.made(&want.name))
            .filter(|made| made.definition == (sources[source].asm, def_row));
        if let Some(made) = made {
            lowering.types.push((want.name.clone(), made.type_id));
            emitted.push((
                index,
                Emitted {
                    type_id: made.type_id,
                    made: true,
                    source,
                    def_row,
                    own_field_slots: made.own_field_slots.clone(),
                    own_static_slots: made.own_static_slots.clone(),
                    methods: made.methods.clone(),
                    is_value_type: module.type_is_value_type(made.type_id),
                    meaning: same_names.of_instantiation(want, (source, def_row)),
                },
            ));
            continue;
        }
        let type_id = module.add_type(Vec::new());
        module.bind_type_full_name(type_id, want.name.clone());
        lowering.types.push((want.name.clone(), type_id));
        let is_value_type = sources[source]
            .assembly
            .type_def(def_row)
            .is_some_and(|type_def| {
                type_def.is_value_type() && !is_special_reference_base(type_def.name())
            });
        module.set_type_is_value_type(type_id, is_value_type);
        let meaning = same_names.of_instantiation(want, (source, def_row));
        bind_nullable_underlying(
            module,
            &sources[want.world],
            type_index,
            want,
            type_id,
            source,
            !meaning.is_empty(),
        );
        emitted.push((
            index,
            Emitted {
                type_id,
                made: false,
                source,
                def_row,
                own_field_slots: Vec::new(),
                own_static_slots: Vec::new(),
                methods: Vec::new(),
                is_value_type,
                meaning,
            },
        ));
    }

    let base_of: Vec<Option<TypeId>> = emitted
        .iter()
        .map(|(index, entry)| {
            let source = &sources[entry.source];
            let extends = source.assembly.type_def(entry.def_row)?.extends();
            instantiation_of_spec(
                entry.source,
                sources,
                instantiations[*index].world,
                extends,
                &instantiations[*index].arguments,
                instantiations,
                &emitted,
                &same_names,
            )
            .or_else(|| {
                base_type_of(
                    module,
                    &source.assembly,
                    source.asm,
                    source.type_offset,
                    type_index,
                    extends,
                )
            })
        })
        .collect();
    for (position, (_, entry)) in emitted.iter().enumerate() {
        if !entry.made {
            module.set_type_base(entry.type_id, base_of[position]);
        }
    }
    lowering.exception_of_two_meanings = exception_of_two_meanings(sources, instantiations, &emitted);
    let constructed_bases = inherit::constructed_bases(sources, instantiations, &emitted, &same_names);
    let plain_heirs = inherit::PlainHeirs { heirs, bases: &constructed_bases };
    let above: Vec<Option<TypeId>> =
        base_of.iter().map(|base| base.map(|base| plain_heirs.above(module, base))).collect();
    let order = inheritance_order(&emitted, &above);

    for position in &order {
        let (index, entry) = &mut emitted[*position];
        if entry.made {
            continue;
        }
        let want = &instantiations[*index];
        let owner_source = entry.source;
        let source = &sources[owner_source];
        let assembly = &source.assembly;
        let Some(type_def) = assembly.type_def(entry.def_row) else {
            continue;
        };
        let base = base_of[*position];
        if let Some(base) = base {
            plain_heirs.lay_out(module, base);
        }
        let mut defaults = base
            .and_then(|base| module.type_field_defaults(base))
            .unwrap_or_default();
        let mut refused = false;
        let static_start = module.static_field_count();
        for field in type_def.fields() {
            if field.is_static() {
                if !field.is_literal() {
                    let Some(declared) = field.signature() else {
                        lowering.refusals.push(Refusal::UnboundAfterSubstitution {
                            instantiation: want.name.clone(),
                            token: 0,
                        });
                        refused = true;
                        continue;
                    };
                    let Some(substituted) = substitute(&declared, &want.arguments) else {
                        lowering.refusals.push(Refusal::UnboundAfterSubstitution {
                            instantiation: want.name.clone(),
                            token: 0,
                        });
                        refused = true;
                        continue;
                    };
                    let zero = default_field_value_substituted(
                        module,
                        sources,
                        owner_source,
                        want.world,
                        type_index,
                        &declared,
                        &substituted,
                        &field_index.enum_zeros,
                    );
                    entry.own_static_slots.push(module.reserve_static_slot(zero));
                }
                continue;
            }
            let Some(declared) = field.signature() else {
                lowering.refusals.push(Refusal::UnboundAfterSubstitution {
                    instantiation: want.name.clone(),
                    token: 0,
                });
                refused = true;
                continue;
            };
            let Some(substituted) = substitute(&declared, &want.arguments) else {
                lowering.refusals.push(Refusal::UnboundAfterSubstitution {
                    instantiation: want.name.clone(),
                    token: 0,
                });
                refused = true;
                continue;
            };
            entry.own_field_slots.push(defaults.len() as u32);
            defaults.push(default_field_value_substituted(
                module,
                sources,
                owner_source,
                want.world,
                type_index,
                &declared,
                &substituted,
                &field_index.enum_zeros,
            ));
        }
        module.bind_static_slot_range(
            u32::try_from(static_start).unwrap_or(u32::MAX),
            u32::try_from(module.static_field_count()).unwrap_or(u32::MAX),
            entry.type_id,
        );
        if refused {
            continue;
        }
        module.set_type_field_defaults(entry.type_id, defaults);
    }

    for (index, entry) in emitted.iter().filter(|(_, entry)| !entry.made) {
        let want = &instantiations[*index];
        let source = &sources[entry.source];
        let assembly = &source.assembly;
        let asm = source.asm;
        let Some(type_def) = assembly.type_def(entry.def_row) else {
            continue;
        };
        let mut resolved = Vec::new();
        for token in type_def.interfaces() {
            let interface_id = if token.table() == TYPE_SPEC {
                instantiation_of_spec(
                    entry.source,
                    sources,
                    want.world,
                    token,
                    &want.arguments,
                    instantiations,
                    &emitted,
                    &same_names,
                )
            } else {
                module.type_id_of(asm, token).or_else(|| {
                    type_index_key(assembly, token).and_then(|key| type_index.get(&key).copied())
                })
            };
            if let Some(interface_id) = interface_id {
                resolved.push(interface_id);
            }
        }
        if !resolved.is_empty() {
            module.set_type_interfaces(entry.type_id, resolved);
        }
    }

    for (position, source) in sources.iter().enumerate() {
        let assembly = &source.assembly;
        let generic_definitions = super::generic_definition_rows(assembly);
        let mut row = 0u32;
        for type_def in assembly.type_defs() {
            row += 1;
            if generic_definitions.contains(&row) {
                continue;
            }
            let constructed: Vec<TypeId> = type_def
                .interfaces()
                .filter(|token| token.table() == TYPE_SPEC)
                .filter_map(|token| {
                    instantiation_of_spec(
                        position,
                        sources,
                        position,
                        token,
                        &[],
                        instantiations,
                        &emitted,
                        &same_names,
                    )
                })
                .collect();
            if constructed.is_empty() {
                continue;
            }
            let type_id = match source.type_offset {
                Some(offset) => Some((offset + row as usize - 1) as TypeId),
                None => module.type_id_of(source.asm, Token::new(TYPE_DEF, row)),
            };
            if let Some(type_id) = type_id {
                module.add_type_interfaces(type_id, &constructed);
            }
        }
    }

    let mut definition_methods: BTreeMap<(usize, u32), Vec<DefMethod<'pe>>> = BTreeMap::new();
    for (_, entry) in &emitted {
        definition_methods
            .entry((entry.source, entry.def_row))
            .or_insert_with(|| {
                read_definition_methods(&sources[entry.source].assembly, entry.def_row)
            });
    }

    let mut deferred: Vec<MethodCall> = Vec::new();
    let mut open_bodies: BTreeMap<(usize, usize), MethodId> = BTreeMap::new();
    let mut never_run: Option<MethodId> = None;
    let worlds = Worlds::of(sources);
    let mut next_synthetic_row: u32 = session.as_ref().map_or(0, |session| session.last_synthetic_row) + 1;

    let mut plans: Vec<Vec<Vec<OpenSite>>> = Vec::with_capacity(emitted.len());
    for position in 0..emitted.len() {
        let (index, source_index, def_row, type_id) = {
            let (index, entry) = &emitted[position];
            if entry.made {
                plans.push(Vec::new());
                continue;
            }
            (*index, entry.source, entry.def_row, entry.type_id)
        };
        let assembly = &sources[source_index].assembly;
        let asm = sources[source_index].asm;
        let want = &instantiations[index];
        let methods = definition_methods
            .get(&(source_index, def_row))
            .map(Vec::as_slice)
            .unwrap_or(&[]);
        bind_arguments(module, sources, type_index, want.world, &want.arguments);
        let mut ids: Vec<Option<MethodId>> = Vec::with_capacity(methods.len());
        let mut method_plans: Vec<Vec<OpenSite>> = Vec::with_capacity(methods.len());
        for method in methods {
            let Some(raw) = method.raw else {
                let id = (method.name == ".cctor").then(|| {
                    if let Some(definition) = assembly.method(method.token.row()) {
                        super::bind_pinvoke_target(assembly, module, asm, method.token, &definition);
                    }
                    super::register_external_static_ctor(module, asm, method.token, type_id)
                });
                ids.push(id);
                method_plans.push(Vec::new());
                continue;
            };
            if method.generic_arity > 0 {
                if method.is_virtual {
                    open_bodies.insert((position, ids.len()), never_run_body(module, asm, &mut never_run));
                }
                ids.push(None);
                method_plans.push(Vec::new());
                continue;
            }
            if method.is_static && method.is_virtual {
                let body = static_virtual_body(module, asm, method.token.row(), &want.definition, &method.name);
                ids.push(Some(module.add_method(asm, owned_cil(body), method.arg_count)));
                method_plans.push(Vec::new());
                continue;
            }
            let plan = match plan_rewrite(assembly, raw, Some(def_row)) {
                Ok(plan) => plan,
                Err(()) => {
                    lowering.refusals.push(Refusal::BodyUnreadable {
                        instantiation: want.name.clone(),
                        method: method.name.clone(),
                    });
                    ids.push(None);
                    method_plans.push(Vec::new());
                    continue;
                }
            };
            let id = module.add_method(asm, materialize(raw), method.arg_count);
            if !method.is_static {
                module.mark_takes_this(id);
            }
            if let Some(definition) = assembly.method(method.token.row()) {
                let generics = super::SlotGenerics {
                    type_arguments: &want.arguments,
                    type_asm: sources.get(want.world).map_or(asm, |source| source.asm),
                    ..super::SlotGenerics::default()
                };
                let this_by_ref = assembly.type_def(def_row).is_some_and(|type_def| super::this_is_managed_pointer(&type_def));
                let types = super::TypeSource { assembly, asm, type_offset: None, type_index: None, references: &[] };
                super::record_slot_kinds(module, id, asm, &definition, this_by_ref, generics, Some(types));
            }
            module.set_method_type(id, type_id);
            if method.name == ".cctor" {
                module.add_static_ctor(id);
            }
            if super::overrides_finalize(&method.name, method.arg_count, method.is_virtual, method.newslot) {
                module.set_finalizer(type_id, id);
            }
            #[cfg(feature = "debug-names")]
            module.set_method_debug(
                id,
                alloc::format!("{}.{}", want.name, method.name),
                Vec::new(),
            );
            ids.push(Some(id));
            method_plans.push(plan);
        }
        emitted[position].1.methods = ids;
        plans.push(method_plans);
    }

    let explicit = index_explicit_implementations(
        module,
        sources,
        instantiations,
        &emitted,
        &definition_methods,
        &same_names,
    );
    let mut withdrawn: Vec<(usize, usize, MethodId)> = Vec::new();
    for position in 0..emitted.len() {
        let (index, source_index, def_row, type_id, own_statics, own_instance) = {
            let (index, entry) = &emitted[position];
            if entry.made {
                continue;
            }
            (
                *index,
                entry.source,
                entry.def_row,
                entry.type_id,
                entry.own_static_slots.clone(),
                entry.own_field_slots.clone(),
            )
        };
        let assembly = &sources[source_index].assembly;
        let asm = sources[source_index].asm;
        let want = &instantiations[index];
        let owner_statics = Some(OwnerLayout {
            def_row,
            statics: own_statics.as_slice(),
            instance: own_instance.as_slice(),
            type_id,
        });
        let methods = definition_methods
            .get(&(source_index, def_row))
            .map(Vec::as_slice)
            .unwrap_or(&[]);
        for (method_position, method) in methods.iter().enumerate() {
            let plan = &plans[position][method_position];
            if plan.is_empty() {
                continue;
            }
            let (Some(id), Some(raw)) = (
                emitted[position].1.methods[method_position],
                method.raw,
            ) else {
                continue;
            };
            let mut bytes = raw.to_vec();
            let mut body_refusal: Option<String> = None;
            for site in plan {
                let synthetic = Token::new(SYNTHETIC_TABLE, next_synthetic_row);
                next_synthetic_row += 1;
                match bind_open_token(
                    module,
                    assembly,
                    asm,
                    sources,
                    source_index,
                    want.world,
                    type_index,
                    field_index,
                    instantiations,
                    &emitted,
                    &definition_methods,
                    &want.name,
                    &want.arguments,
                    &[],
                    owner_statics,
                    site,
                    synthetic,
                    &mut next_synthetic_row,
                    &mut deferred,
                    &explicit,
                    &same_names,
                    &worlds,
                ) {
                    Ok(()) => {
                        let at = site.operand_at;
                        bytes[at..at + 4].copy_from_slice(&synthetic.0.to_le_bytes());
                    }
                    Err(refusal) => {
                        if body_refusal.is_none() {
                            body_refusal = Some(alloc::format!("{refusal}"));
                        }
                        lowering.refusals.push(refusal);
                    }
                }
            }
            if let Some(refusal) = body_refusal {
                let synthetic = Token::new(SYNTHETIC_TABLE, next_synthetic_row);
                next_synthetic_row += 1;
                module.mark_unlowered_generic(asm, synthetic);
                module.name_unlowered_generic(
                    asm,
                    synthetic,
                    &alloc::format!(
                        "Method not found: '{}.{}'. Lamella did not lower this generic \
                         instantiation: {refusal}.",
                        want.name,
                        method.name
                    ),
                );
                module.set_managed_body(id, owned_cil(refused_body(synthetic)), method.arg_count);
                withdrawn.push((position, method_position, id));
                continue;
            }
            module.set_managed_body(id, owned_cil(bytes), method.arg_count);
        }
    }
    let mut refused_bodies: BTreeMap<(usize, usize), MethodId> = open_bodies;
    for (position, method_position, id) in withdrawn {
        emitted[position].1.methods[method_position] = None;
        refused_bodies.insert((position, method_position), id);
    }
    for (_, entry) in emitted.iter().filter(|(_, entry)| !entry.made) {
        let definition = (sources[entry.source].asm, entry.def_row);
        if !lowering.copied_definitions.contains(&definition) {
            lowering.copied_definitions.push(definition);
        }
    }

    for position in &order {
        let entry_position = *position;
        let (index, entry) = &emitted[*position];
        if entry.made {
            continue;
        }
        let want = &instantiations[*index];
        let assembly = &sources[entry.source].assembly;
        let methods = definition_methods
            .get(&(entry.source, entry.def_row))
            .map(Vec::as_slice)
            .unwrap_or(&[]);
        let base = module.type_base(entry.type_id);
        if let Some(base) = base {
            plain_heirs.lay_out(module, base);
        }
        let mut vtable: Vec<(String, MethodId)> =
            base.and_then(|base| module.vtable_slot_keys(base)).unwrap_or_default();
        let mut virtuals: BTreeMap<String, MethodId> = vtable.iter().cloned().collect();
        let mut nonvirtuals: BTreeMap<String, MethodId> = BTreeMap::new();
        let relisted = relisted_dispatch_keys(assembly, entry.def_row);
        let mut slots: Vec<(MethodId, u32)> = Vec::new();
        for (position, method) in methods.iter().enumerate() {
            let Some(Some(id)) = entry.methods.get(position).copied() else {
                let refused = method.is_virtual.then(|| {
                    refused_bodies.get(&(entry_position, position)).copied()
                });
                if let Some(Some(refused)) = refused {
                    let key = substituted_sig_key(
                        assembly,
                        &sources[want.world].assembly,
                        &method.name,
                        &method.params,
                        &want.arguments,
                        method.generic_arity,
                    );
                    if let Some(key) = key {
                        let overridden = (!method.newslot)
                            .then(|| lamella_metadata::overridden_slot(&vtable, |(slot, _)| *slot == key))
                            .flatten();
                        if let Some(slot) = overridden {
                            vtable[slot].1 = refused;
                            slots.push((refused, slot as u32));
                        }
                        super::insert_virtual_dispatch_entry(
                            &mut virtuals,
                            key,
                            refused,
                            method.newslot,
                            &relisted,
                        );
                    }
                }
                continue;
            };
            let Some(key) = substituted_sig_key(
                assembly,
                &sources[want.world].assembly,
                &method.name,
                &method.params,
                &want.arguments,
                method.generic_arity,
            )
            else {
                continue;
            };
            if method.is_virtual {
                let overridden = (!method.newslot)
                    .then(|| lamella_metadata::overridden_slot(&vtable, |(slot, _)| *slot == key))
                    .flatten();
                let slot = match overridden {
                    Some(slot) => {
                        vtable[slot].1 = id;
                        slot as u32
                    }
                    None => {
                        vtable.push((key.clone(), id));
                        (vtable.len() - 1) as u32
                    }
                };
                slots.push((id, slot));
                super::insert_virtual_dispatch_entry(
                    &mut virtuals,
                    key,
                    id,
                    method.newslot,
                    &relisted,
                );
            } else if !method.is_static && method.name != ".ctor" {
                if nonvirtuals.contains_key(&key) {
                    lowering.refusals.push(Refusal::SubstitutedKeyCollision {
                        instantiation: want.name.clone(),
                        key: key.clone(),
                    });
                    continue;
                }
                nonvirtuals.insert(key, id);
            }
        }
        flag_interface_fallbacks(
            entry,
            want,
            sources,
            instantiations,
            &emitted,
            &definition_methods,
            &explicit,
            &virtuals,
            &nonvirtuals,
            &mut lowering,
            &same_names,
        );
        module.set_vtable_slot_keys(entry.type_id, vtable.clone());
        if !vtable.is_empty() {
            module.set_vtable(entry.type_id, vtable.iter().map(|(_, id)| *id).collect());
        }
        if !virtuals.is_empty() {
            module.set_sig_methods(entry.type_id, virtuals);
        }
        if !nonvirtuals.is_empty() {
            module.set_sig_methods_nonvirtual(entry.type_id, nonvirtuals);
        }
        for (id, slot) in slots {
            module.bind_method_slot(id, slot);
        }
    }

    #[cfg(feature = "exceptions")]
    if let Some(refusal) = exception_tag_collision(instantiations, &emitted) {
        lowering.refusals.push(refusal);
        return lowering;
    }
    for (position, source) in sources.iter().enumerate() {
        bind_closed_type_specs(
            module,
            sources,
            &mut next_synthetic_row,
            &source.assembly,
            source.asm,
            position,
            instantiations,
            &emitted,
            &same_names,
            &mut lowering,
        );
        bind_closed_member_refs(
            module,
            &source.assembly,
            source.asm,
            position,
            sources,
            instantiations,
            &emitted,
            &definition_methods,
            &mut lowering,
            &explicit,
            &same_names,
        );
        note_same_named_bases(
            position,
            sources,
            instantiations,
            &emitted,
            &same_names,
            &mut lowering,
        );
    }

    #[cfg(feature = "generics")]
    method_axis::MethodAxis {
        sources,
        type_index,
        field_index,
        materialize,
        instantiations,
        emitted: &emitted,
        definition_methods: &definition_methods,
        explicit: &explicit,
        same_names: &same_names,
        worlds: &worlds,
        constructed_bases: &constructed_bases,
    }
    .lower(module, deferred, &mut next_synthetic_row, &mut never_run, &mut lowering);
    #[cfg(not(feature = "generics"))]
    drop(deferred);
    #[cfg(feature = "generics")]
    for (world, source) in sources.iter().enumerate() {
        let constructions = construct::Constructions {
            sources,
            type_index,
            instantiations,
            emitted: &emitted,
            same_names: &same_names,
        };
        for row in 1..=u32::from(u16::MAX) {
            let token = Token::new(METHOD_SPEC, row);
            if source.assembly.method_spec_method(token).is_none() {
                break;
            }
            let Some(made) = construct::constructed(&source.assembly, token) else {
                continue;
            };
            if module.resolve(source.asm, token).is_some() {
                continue;
            }
            // One that mentions a type parameter stands in a generic body, and each copy of the body binds its own.
            let Some(made) = constructions.made((world, world), &made, &[], &[]) else {
                continue;
            };
            let owner = "System.Activator.CreateInstance";
            if let Err(refusal) = constructions.bind(module, &made, owner, source.asm, token, &mut next_synthetic_row) {
                lowering.refusals.push(refusal);
            }
        }
    }

    let made = MadeTypes { sources, instantiations, emitted: &emitted };
    let mut declared: BTreeMap<(usize, u32), Vec<Variance>> = BTreeMap::new();
    let mut varying: Vec<Vec<(Variance, CastElem)>> = emitted
        .iter()
        .map(|made_type @ (index, entry)| {
            let of = declared.entry((entry.source, entry.def_row)).or_insert_with(|| {
                super::variance::declared(&sources[entry.source].assembly, entry.def_row, &instantiations[*index].definition)
            });
            made.varying(module, &mut next_synthetic_row, type_index, made_type, of)
        })
        .collect();
    next_synthetic_row = reflect::ReflectedTypes {
        sources,
        instantiations,
        emitted: &emitted,
        same_names: &same_names,
        #[cfg(feature = "reflection")]
        type_index,
        #[cfg(feature = "reflection")]
        definition_methods: &definition_methods,
        #[cfg(feature = "reflection")]
        explicit: &explicit,
        next_row: next_synthetic_row,
        recorded: alloc::vec![false; emitted.len()],
        named: Vec::new(),
    }
    .record(module);

    lowering.member_sites = explicit.noted.into_inner();
    lowering.constructed = emitted
        .iter()
        .zip(&varying)
        .map(|((index, entry), varying)| super::settle::Constructed {
            type_id: entry.type_id,
            definition: (entry.source, entry.def_row),
            arguments: super::settle::Arguments::Written {
                world: instantiations[*index].world,
                types: instantiations[*index].arguments.clone(),
            },
            methods: entry.methods.clone(),
            varying: varying.clone(),
        })
        .collect();
    if let Some(session) = session.as_mut() {
        session.last_synthetic_row = next_synthetic_row;
        session.sites.extend_from_slice(&lowering.member_sites);
        let assemblies: Vec<Assembly<'_>> = sources.iter().map(|source| source.assembly.clone()).collect();
        let is_new = |(_, entry): &(usize, Emitted)| !entry.made;
        let program = emitted
            .iter()
            .any(is_new)
            .then(|| lamella_generics::Program::new(&assemblies).naming_each_assembly());
        for ((index, entry), varying) in emitted.into_iter().zip(varying.drain(..)).filter(|(made_type, _)| is_new(made_type)) {
            let want = &instantiations[index];
            let named = |argument| program.as_ref()?.type_named(want.world, argument);
            session.add(
                want.name.clone(),
                MadeInstantiation {
                    definition: (sources[entry.source].asm, entry.def_row),
                    arguments: want.arguments.iter().map(named).collect(),
                    type_id: entry.type_id,
                    own_field_slots: entry.own_field_slots,
                    own_static_slots: entry.own_static_slots,
                    methods: entry.methods,
                    varying,
                },
            );
        }
    }
    lowering
}

/// What refuses the load when one spelling of an exception type means two types, because a tag is the
/// hash of a spelling: a `catch` of either would catch the other, and a thrown one would answer to both.
fn exception_of_two_meanings(
    sources: &[DefinitionSource<'_>],
    instantiations: &[Instantiation],
    emitted: &[(usize, Emitted)],
) -> Option<String> {
    let assemblies: Vec<&Assembly<'_>> = sources.iter().map(|source| &source.assembly).collect();
    for position in 1..emitted.len() {
        let (index, entry) = &emitted[position];
        let want = &instantiations[*index];
        let Some((first, _)) = emitted[..position].iter().find(|(other, _)| instantiations[*other].name == want.name) else {
            continue;
        };
        if !super::definition_is_exception(&assemblies, entry.source, entry.def_row) {
            continue;
        }
        let name_of = |world: usize| sources[world].assembly.assembly_name().unwrap_or("an unnamed assembly");
        return Some(alloc::format!(
            "The exception type `{}` means one type in `{}` and another in `{}`, because its type \
             arguments name different types in each. Lamella matches a catch clause by the exception \
             type's full name, so a catch of one would also catch the other. To run this program, rename \
             one of those types or move it to another namespace.",
            want.name,
            name_of(instantiations[*first].world),
            name_of(want.world),
        ));
    }
    None
}

/// The pair's DISPLAY label.
///
/// **THIS IS NOT AN IDENTITY, AND THE DIFFERENCE IS THE WHOLE REASON THE MODULE SPELLS NOTHING.** A
/// type instantiation's canonical name IS its identity -- the AOT tier mints a frozen tag from
/// it, so two spellings agreeing on `` Pair`2[int,string] `` and diverging on the first nested
/// argument produce one type that exists twice. This label is read by a refusal message and a debug
/// name and by nothing else.
///
/// It still goes through `lamella_generics::spell_sig` rather than a local formatter, so that the
/// day the AOT tier needs a method-pair SYMBOL the arguments are already spelled its way and the
/// only new decision is how to join them. A `None` argument refuses the pair instead of inventing a
/// name for it.
#[cfg(feature = "generics")]
fn method_pair_label(
    assembly: &Assembly<'_>,
    declaring: &str,
    method: &str,
    arguments: &[SigType],
) -> Option<String> {
    let mut label = alloc::format!("{declaring}.{method}<");
    for (index, argument) in arguments.iter().enumerate() {
        if index > 0 {
            label.push(',');
        }
        label.push_str(&lamella_generics::spell_sig(assembly, argument)?);
    }
    label.push('>');
    Some(label)
}

/// A definition's methods, in declaration order.
fn read_definition_methods<'pe>(assembly: &Assembly<'pe>, def_row: u32) -> Vec<DefMethod<'pe>> {
    let Some(type_def) = assembly.type_def(def_row) else {
        return Vec::new();
    };
    type_def
        .methods()
        .map(|method| {
            let signature = method.signature();
            DefMethod {
                name: method.name().unwrap_or("").into(),
                token: method.token(),
                params: signature
                    .as_ref()
                    .map(|sig| sig.parameters.clone())
                    .unwrap_or_default(),
                arg_count: arg_count(&method),
                generic_arity: signature.as_ref().map_or(0, |sig| sig.generic_param_count),
                converts_to: signature.as_ref().and_then(|sig| converts_to(method.name(), sig)),
                readable: signature.is_some(),
                is_static: method.is_static(),
                is_virtual: method.flags() & super::METHOD_VIRTUAL != 0,
                newslot: method.flags() & super::METHOD_NEWSLOT != 0,
                raw: method.body_and_bytes().map(|(_, raw)| raw),
            }
        })
        .collect()
}

/// Where THIS instantiation's own storage went, for the bare `Field` tokens its copied body carries.
///
/// A `Field` token in a definition's own body names one of the definition's fields, and every copy
/// of that body has to reach the copy's storage instead: its own static cell (II.9.7) or its own
/// instance slot. Both lists are indexed by DECLARATION POSITION among fields of that kind, which is
/// what the two `..._position_by_row` helpers return.
#[derive(Clone, Copy)]
struct OwnerLayout<'a> {
    /// The definition's `TypeDef` row, in the assembly the body came from.
    def_row: u32,
    /// [`Emitted::own_static_slots`].
    statics: &'a [usize],
    /// [`Emitted::own_field_slots`].
    instance: &'a [u32],
    /// The instantiation's own type identity, which a bound instance field records as its declaring
    /// type.
    type_id: TypeId,
}

/// One token in a body that must mean something different per instantiation.
struct OpenSite {
    /// The byte offset, within the raw body, of the token operand's four bytes.
    operand_at: usize,
    /// The token as the definition wrote it.
    token: Token,
    /// The opcode that named it -- a type token binds differently for `newarr` than for `castclass`.
    opcode: Opcode,
    /// Whether a `catch` clause names it and no instruction. It then needs the tag that an exception is caught by.
    #[cfg_attr(not(feature = "exceptions"), allow(dead_code))]
    caught: bool,
}

/// Every token in `raw` whose resolution depends on the type arguments.
///
/// A token that mentions no type parameter is NOT a site: it already resolves, and leaving it alone
/// is both correct and free.
fn plan_rewrite<'pe>(assembly: &Assembly<'pe>, raw: &[u8], owner: Option<u32>) -> Result<Vec<OpenSite>, ()> {
    let layout = lamella_cil::body::read_body_layout(raw).map_err(|_| ())?;
    let code = raw
        .get(layout.code_offset..layout.code_offset + layout.code_len)
        .ok_or(())?;
    let (instructions, offsets) = lamella_cil::decode_with_offsets(code).map_err(|_| ())?;
    let mut sites = Vec::new();
    for (index, instruction) in instructions.iter().enumerate() {
        let lamella_cil::Operand::Token(token) = instruction.operand else {
            continue;
        };
        if !token_is_open(assembly, token, owner) {
            continue;
        }
        let end = offsets
            .get(index + 1)
            .map_or(layout.code_len, |next| *next as usize);
        let operand_at = layout.code_offset + end.checked_sub(4).ok_or(())?;
        sites.push(OpenSite {
            operand_at,
            token,
            opcode: instruction.opcode,
            caught: false,
        });
    }
    for (operand_at, token) in lamella_cil::body::caught_types(raw).map_err(|_| ())? {
        if token_is_open(assembly, token, owner) {
            sites.push(OpenSite { operand_at, token, opcode: Opcode::Isinst, caught: true });
        }
    }
    Ok(sites)
}

/// Whether `token`'s meaning depends on the enclosing type's arguments.
///
/// `owner` is the `TypeDef` row of the generic DEFINITION whose body is being copied, when there is
/// one. It is what makes a bare `Field` token answerable -- see that arm.
fn token_is_open<'pe>(assembly: &Assembly<'pe>, token: Token, owner: Option<u32>) -> bool {
    match token.table() {
        FIELD => owner.is_some_and(|owner| {
            definition_static_position_by_row(assembly, owner, token.row()).is_some()
                || definition_field_position_by_row(assembly, owner, token.row()).is_some()
        }),
        TYPE_SPEC => assembly
            .type_spec_signature(token)
            .is_some_and(|sig| mentions_parameter(&sig)),
        MEMBER_REF => assembly
            .member_ref(token.row())
            .map(|member| member.parent())
            .filter(|parent| parent.table() == TYPE_SPEC)
            .and_then(|parent| assembly.type_spec_signature(parent))
            .is_some_and(|sig| mentions_parameter(&sig)),
        METHOD_SPEC => true,
        _ => false,
    }
}

/// Whether a signature names a type BY TOKEN anywhere inside it.
///
/// The question is not "is this a reference type" -- it is "does reading this signature require the
/// tables of the assembly that wrote it". `int`, `string` and `object` are element-type bytes in the
/// encoding and carry nothing; `Class`/`ValueType` carry a `TypeDefOrRef`, and a `GenericInst`
/// carries one for its definition whatever its arguments are.
///
/// MEASURED against the case this exists for: the self-check's two `TypeSpec` rows decode to
/// `15 12 0d 01 08` and `15 12 0d 01 0e` -- `List<int>` and `List<string>`, whose single arguments
/// are the primitive bytes `08` and `0e`. Neither reaches this function's `true` arm, which is why
/// the corlib case needs no rebase.
/// Whether a signature mentions a type parameter of either kind, anywhere inside it.
///
/// `pub(crate)` for the LOADER's benefit as well as this pass's, and sharing it is the point rather
/// than tidiness. The loader has to ask the same question of a `MemberRef`'s `TypeSpec` parent --
/// "is this an instantiation, or a definition naming itself?" -- and [`token_is_open`] already
/// answers it here for the COPY path. Two spellings of one rule is the shape where a new case
/// (another `SigType` that can carry a parameter) reaches one of them and not the other.
pub(crate) fn mentions_parameter(sig: &SigType) -> bool {
    match sig {
        SigType::Var(_) | SigType::MVar(_) => true,
        SigType::GenericInst {
            definition,
            arguments,
        } => mentions_parameter(definition) || arguments.iter().any(mentions_parameter),
        SigType::SzArray(inner) | SigType::Pointer(inner) | SigType::ByRef(inner) => {
            mentions_parameter(inner)
        }
        SigType::Array { element, .. } => mentions_parameter(element),
        _ => false,
    }
}

/// Whether substituting `sig` yields one of the ARGUMENTS rather than something the body wrote --
/// i.e. whether every token in the substituted form belongs to the assembly that spelled the
/// instantiation instead of to the assembly the body was copied out of.
///
/// # Why a predicate, and why it is not [`mentions_parameter`]
///
/// A body copied out of a reference and the arguments it is copied FOR are two assemblies, and a
/// token means nothing outside the one that wrote it. Substitution mixes them: `!0` is replaced
/// wholesale by an argument, while a `TypeSpec` naming `` List`1<!0> `` keeps the definition's own
/// `TypeDefOrRef` for `` List`1 `` and takes an argument only inside. So "does this mention a
/// parameter" (which is what makes a site OPEN) is a different question from "whose tables does the
/// RESULT resolve against", and answering the second with the first is what read a program's row
/// number against the corlib's tables.
///
/// **Getting it wrong is loud or silent by luck, not by kind.** Reading an argument's token
/// against the body's tables answers with whatever that assembly has at that row number: a real
/// and unrelated type where it has one, so a boxed receiver dispatches to the wrong type's method
/// and two equal values answer NOT EQUAL, and nothing at all where it has none, so the call
/// refuses. **One cause, and which of the two you get depends only on whether the other assembly
/// happens to hold a row of that number.**
///
/// Transparent through the wrappers a substitution carries through -- an array, a pointer, a
/// by-ref -- because those introduce no token of their own, so the only token in the result is
/// still the argument's. A `GenericInst` is NOT transparent: its definition token is the body's
/// whatever its arguments are, and [`bind_type_operand`]'s own arm reads exactly that.
fn substituted_is_an_argument(sig: &SigType) -> bool {
    match sig {
        SigType::Var(_) | SigType::MVar(_) => true,
        SigType::SzArray(inner) | SigType::Pointer(inner) | SigType::ByRef(inner) => {
            substituted_is_an_argument(inner)
        }
        SigType::Array { element, .. } => substituted_is_an_argument(element),
        _ => false,
    }
}

/// `sig` with `!n` replaced by `type_arguments[n]` and `!!n` by `method_arguments[n]`.
///
/// # The type axis passes an EMPTY `method_arguments`, and that is how its rule survives
///
/// A method type parameter's argument comes from a `MethodSpec` at the CALL SITE, so a type still
/// carrying `!!0` LOOKS closed and is not -- and a type that is not closed must not be layout-able.
/// **The type axis therefore still refuses every `!!n`, and does so as a CONSEQUENCE rather than as
/// a special case**: it passes an empty `method_arguments`, and `method_arguments.get(n)?` over an
/// empty slice is `None`. The caller that HAS the arguments is the only one that can resolve one.
///
/// Stating the rule as "who holds the arguments" rather than as "`MVar` is forbidden" is what lets
/// the method axis reuse [`plan_rewrite`] and [`bind_type_operand`] rather than grow a second walker
/// beside them.
///
/// `None` also for a parameter number with no argument, which is a malformed signature rather than
/// something to substitute a default into.
///
/// **`lamella_generics::substitute_sig` is the other half of this and is NOT generalized.** It is
/// the shared leaf both tiers consume and it refuses `!!n` unconditionally, which is right while the
/// AOT tier has no method axis and wrong the day it grows one. It is authoritative for the TYPE axis
/// in both tiers; this one is authoritative for the interpreter's method axis. The duplicate exists
/// because this module compiles without the optional `generics` dependency.
fn substitute_with(
    sig: &SigType,
    type_arguments: &[SigType],
    method_arguments: &[SigType],
) -> Option<SigType> {
    Some(match sig {
        SigType::Var(number) => type_arguments.get(*number as usize)?.clone(),
        SigType::MVar(number) => method_arguments.get(*number as usize)?.clone(),
        SigType::GenericInst {
            definition,
            arguments: inner,
        } => SigType::GenericInst {
            definition: Box::new(substitute_with(definition, type_arguments, method_arguments)?),
            arguments: inner
                .iter()
                .map(|argument| substitute_with(argument, type_arguments, method_arguments))
                .collect::<Option<Vec<_>>>()?,
        },
        SigType::Pointer(inner) => {
            SigType::Pointer(Box::new(substitute_with(inner, type_arguments, method_arguments)?))
        }
        SigType::ByRef(inner) => {
            SigType::ByRef(Box::new(substitute_with(inner, type_arguments, method_arguments)?))
        }
        SigType::SzArray(inner) => {
            SigType::SzArray(Box::new(substitute_with(inner, type_arguments, method_arguments)?))
        }
        SigType::Array { element, rank } => SigType::Array {
            element: Box::new(substitute_with(element, type_arguments, method_arguments)?),
            rank: *rank,
        },
        other => other.clone(),
    })
}

/// [`substitute_with`] for the TYPE axis: a type's arguments and no method arguments at all.
fn substitute(sig: &SigType, arguments: &[SigType]) -> Option<SigType> {
    substitute_with(sig, arguments, &[])
}

/// Closed type arguments, as one assembly writes them.
///
/// A token means something in the assembly that wrote it alone, so two lists compare by the names of their types
/// ([`same`](Self::same)), wherever each was written.
#[derive(Clone)]
#[cfg_attr(not(feature = "generics"), allow(dead_code))]
struct ClosedArguments {
    /// The source whose tokens [`types`](Self::types) have, by its place among the sources.
    world: usize,
    types: Vec<SigType>,
    /// The canonical name of each.
    names: Vec<String>,
    /// The type that is meant by each name that more than one assembly declares ([`SameNames`]).
    meaning: Vec<DeclaredType>,
}

impl ClosedArguments {
    /// `types`, which the source at `world` wrote. `None` where one of them has no canonical name.
    #[cfg_attr(not(feature = "generics"), allow(dead_code))]
    fn of(sources: &[DefinitionSource<'_>], same_names: &SameNames<'_, '_>, world: usize, types: Vec<SigType>) -> Option<Self> {
        let assembly = &sources.get(world)?.assembly;
        let names = types.iter().map(|argument| spell_site(assembly, argument)).collect::<Option<Vec<_>>>()?;
        let meaning = same_names.of_arguments(world, &types);
        Some(Self { world, types, names, meaning })
    }

    /// The arguments of a call in a copied body: `open`, as the source `written_in` wrote them, with the arguments that the copy is for
    /// in place, which the source `world` wrote. `None` where one of them stays open or has no name, or where no assembly can write
    /// them all.
    #[cfg(feature = "generics")]
    fn closed(
        worlds: &Worlds<'_, '_>,
        same_names: &SameNames<'_, '_>,
        (written_in, world): (usize, usize),
        open: &[SigType],
        type_arguments: &[SigType],
        method_arguments: &[SigType],
    ) -> Option<Self> {
        let (body, given) = (&worlds.sources[written_in].assembly, &worlds.sources[world].assembly);
        let close = |argument: &SigType| substitute_with(argument, type_arguments, method_arguments);
        let types = open.iter().map(close).collect::<Option<Vec<_>>>()?;
        if types.iter().any(mentions_parameter) {
            return None;
        }
        let by_name = |arguments: &[SigType], assembly: &Assembly<'_>| {
            arguments.iter().map(|argument| lamella_generics::sig_to_type_arg(assembly, argument).ok()).collect::<Option<Vec<_>>>()
        };
        let (of_type, of_method) = (by_name(type_arguments, given)?, by_name(method_arguments, given)?);
        let named = by_name(open, body)?;
        let named = named.iter().map(|argument| argument.substitute(&of_type, &of_method)).collect::<Option<Vec<_>>>()?;
        let names = named.iter().map(lamella_generics::TypeArg::name).collect();
        let mut meaning = Vec::new();
        for argument in open {
            meaning.extend(same_names.of_site(written_in, world, argument, type_arguments, method_arguments));
        }
        let is_from = |source: usize| {
            open.iter().zip(&types).all(|(open, closed)| {
                !names_a_token(closed)
                    || written_in == world && source == world
                    || substituted_is_an_argument(open) && source == world
                    || !mentions_parameter(open) && source == written_in
            })
        };
        if let Some(world) = [world, written_in].into_iter().find(|source| is_from(*source)) {
            return Some(Self { world, types, names, meaning });
        }
        let (world, types) = worlds.written(same_names, &named, &meaning)?;
        Some(Self { world, types, names, meaning })
    }

    /// Without the `generics` capability no body is copied, so no copy has a call.
    #[cfg(not(feature = "generics"))]
    fn closed(
        _worlds: &Worlds<'_, '_>,
        _same_names: &SameNames<'_, '_>,
        _written_in_and_world: (usize, usize),
        _open: &[SigType],
        _type_arguments: &[SigType],
        _method_arguments: &[SigType],
    ) -> Option<Self> {
        None
    }

    #[cfg(feature = "generics")]
    fn same(&self, other: &Self) -> bool {
        self.names == other.names && self.meaning == other.meaning
    }
}

/// What a call of a generic method says of the type that declares the method.
#[cfg_attr(not(feature = "generics"), allow(dead_code))]
enum Declaring {
    /// It is no constructed type.
    Plain,
    /// It is the constructed type at this place among the emitted ones.
    Constructed(usize),
    /// It is a constructed type that was not made, of the definition with this name.
    NotMade(String),
}

impl Declaring {
    /// The type that declares the generic method `definition`, a `MethodDef` or `MemberRef` row of the source `written_in`, with the
    /// arguments of the body that names it in place. They are written in the source `world`.
    #[allow(clippy::too_many_arguments)]
    fn of(
        sources: &[DefinitionSource<'_>],
        instantiations: &[Instantiation],
        emitted: &[(usize, Emitted)],
        same_names: &SameNames<'_, '_>,
        (written_in, world): (usize, usize),
        definition: Token,
        type_arguments: &[SigType],
        method_arguments: &[SigType],
    ) -> Declaring {
        let assembly = &sources[written_in].assembly;
        let Some(open) = Self::signature(assembly, definition) else {
            return Declaring::Plain;
        };
        let place = instantiation_of_signature(
            written_in,
            sources,
            world,
            &open,
            type_arguments,
            method_arguments,
            instantiations,
            emitted,
            same_names,
        );
        place.map_or_else(
            || {
                let named = match &open {
                    SigType::GenericInst { definition, .. } => match definition.as_ref() {
                        SigType::Class(token) | SigType::ValueType(token) => definition_key(assembly, *token),
                        _ => None,
                    },
                    _ => None,
                };
                Declaring::NotMade(named.unwrap_or_default())
            },
            Declaring::Constructed,
        )
    }

    /// Whether that type depends on the type parameters of the body that names the method.
    #[cfg(feature = "generics")]
    fn is_open(assembly: &Assembly<'_>, definition: Token) -> bool {
        Self::signature(assembly, definition).as_ref().is_some_and(mentions_parameter)
    }

    /// The constructed type that declares `definition`, as the assembly writes it. A generic type's own code can name a method of the
    /// type by its row alone, and means the type that it runs in.
    fn signature(assembly: &Assembly<'_>, definition: Token) -> Option<SigType> {
        if definition.table() == MEMBER_REF {
            let parent = assembly.member_ref(definition.row())?.parent();
            return if parent.table() == TYPE_SPEC { assembly.type_spec_signature(parent) } else { None };
        }
        let holder = assembly.method_def_owner(definition)?.token();
        let parameters = type_parameter_count(assembly, holder.row());
        (parameters > 0).then(|| SigType::GenericInst {
            definition: Box::new(SigType::Class(holder)),
            arguments: (0..parameters).map(SigType::Var).collect(),
        })
    }
}

/// How many type parameters the type at the `TypeDef` row `row` has, those of the types around it included (ECMA-335 6th ed
/// II.22.20).
fn type_parameter_count(assembly: &Assembly<'_>, row: u32) -> u32 {
    let owned = assembly.generic_params().filter(|&(_, _, owner, _)| owner & 1 == 0 && owner >> 1 == row);
    u32::try_from(owned.count()).unwrap_or(u32::MAX)
}

/// Binds each type that the arguments of a copy name to its type, in the tokens of the source at `world`, which wrote them. The kinds of
/// the copy's slots are read by those tokens, and a type that a program names in a generic call alone has no other place that binds
/// it: without this, a variable of type `T` at a library's enumeration is taken for a structure.
fn bind_arguments(
    module: &mut Module,
    sources: &[DefinitionSource<'_>],
    type_index: &TypeNameIndex,
    world: usize,
    arguments: &[SigType],
) {
    let source = &sources[world];
    for argument in arguments {
        super::bind_signature_elements(&source.assembly, module, source.asm, type_index, argument);
    }
}

/// The method that stands where a table or an image holds the open body of a generic method, `Tag<T>` itself. No call runs that
/// body: each runs the body made for its arguments.
///
/// `made` holds the one that this lowering has made, if it has.
fn never_run_body(module: &mut Module, asm: u8, made: &mut Option<MethodId>) -> MethodId {
    const BODY: [u8; 3] = if cfg!(feature = "exceptions") { [0x0A, 0x14, 0x7A] } else { [0x0A, 0x2B, 0xFE] };
    *made.get_or_insert_with(|| module.add_method(asm, owned_cil(Vec::from(BODY)), 0))
}

/// A generic CALL found inside a duplicated body, whose arguments the ENCLOSING instantiation has
/// just closed -- recorded in phase 3 and bound in phase 6. And one in code that is not generic, whose
/// arguments are closed as they stand.
///
/// # Why it cannot be bound where it is found
///
/// `class Box<T>` calling `Helper.Zero<T>()` emits ONE `MethodSpec` whose argument is `!0`. It is
/// not a pair until an instantiation supplies the `T`, and then it is a DIFFERENT pair for each:
/// `Box<string>` needs `Helper.Zero<string>` and `Box<int>` needs `Helper.Zero<int>`. So the pair is
/// discovered while copying a body (phase 3) and can only be EMITTED once the method axis runs
/// (phase 6), which is the same shape as phase 1 creating every type identity before any body
/// exists -- a body may name something the pass has not made yet.
///
/// The body of a generic METHOD names such a call too: `Outer<T>` calling `Inner<T>` needs `Inner<int>`
/// beside `Outer<int>`. It is found when the method axis copies `Outer<int>`'s body, and that axis goes
/// on until no body names a pair that has none.
///
/// The token in the copied body is already rewritten to `synthetic`; all that is outstanding is what
/// `synthetic` resolves to. **A site that gets nothing is marked** ([`Module::mark_unlowered_generic`]),
/// so the call raises an exception that names what was not made and why, and a bake that keeps the body
/// refuses it.
///
/// Without the `generics` capability the instantiation set is empty, so no body is ever copied, so
/// nothing is ever recorded here and no axis reads it.
#[cfg_attr(not(feature = "generics"), allow(dead_code))]
struct MethodCall {
    /// The source whose code holds the call, by its place among the sources: the tokens below are its.
    written_in: usize,
    /// The token that the code has: a `MethodSpec` row, or in a copied body the one in its place.
    token: Token,
    /// The `MethodSpec` row's token, for a refusal.
    written: u32,
    /// What a message calls the pair or the constructed type whose copied body holds the call. `None` for code that is not generic.
    within: Option<String>,
    /// The generic method, a `MethodDef` row, or a `MemberRef` one where another assembly or a generic
    /// type declares it.
    definition: Token,
    declaring: Declaring,
    /// The call's arguments, with those of the body that holds it in place.
    arguments: ClosedArguments,
    /// Whether the receiver chooses the body when the method is virtual, as at a `callvirt` (ECMA-335
    /// 6th ed III.4.2). A `call` runs the method that it names: `base.Tag<T>(x)`. In code that is not generic one
    /// row serves both.
    by_receiver: bool,
}

/// The dispatch key a member of an instantiation answers to: its name and its parameter types with
/// the instantiation's arguments substituted in.
/// The signature keys the interfaces a generic DEFINITION lists itself declare -- ECMA-334 20.4.2's
/// re-listing set, for the map [`insert_virtual_dispatch_entry`] builds at each instantiation.
///
/// The loader has the same function for ordinary types (`relisted_interface_keys`); this is the
/// instantiation-side reader, and it deliberately answers about the DEFINITION rather than the
/// closed type. A definition's `InterfaceImpl` rows are what the language reads for the re-listing
/// question, and they do not change when the type arguments do.
///
fn relisted_dispatch_keys(assembly: &Assembly<'_>, def_row: u32) -> BTreeSet<String> {
    let mut keys = BTreeSet::new();
    let Some(type_def) = assembly.type_def(def_row) else {
        return keys;
    };
    for token in type_def.interfaces() {
        if token.table() != TYPE_DEF {
            continue;
        }
        let Some(interface) = assembly.type_def(token.row()) else {
            continue;
        };
        for method in interface.methods() {
            let name: String = method.name().unwrap_or("").into();
            let signature = method.signature();
            let params: Vec<SigType> = signature
                .as_ref()
                .map(|sig| sig.parameters.clone())
                .unwrap_or_default();
            let generic_arity = signature.as_ref().map_or(0, |sig| sig.generic_param_count);
            keys.insert(super::sig_encode(assembly, &name, &params, generic_arity, &[]));
        }
    }
    keys
}

fn substituted_sig_key<'pe>(
    assembly: &Assembly<'pe>,
    arguments_from: &Assembly<'pe>,
    name: &str,
    params: &[SigType],
    arguments: &[SigType],
    generic_arity: u32,
) -> Option<String> {
    let encoded: Vec<String> = params
        .iter()
        .map(|param| encode_across(assembly, arguments_from, param, arguments))
        .collect::<Option<_>>()?;
    Some(super::sig_encode_encoded(assembly, name, generic_arity, &encoded))
}

/// One declared parameter of a generic definition, closed under `arguments` and encoded for a
/// dispatch key with each token named in the assembly that wrote it: the parameter's own types in
/// `definition`, and each type parameter's argument in `arguments_from`.
fn encode_across<'pe>(
    definition: &Assembly<'pe>,
    arguments_from: &Assembly<'pe>,
    param: &SigType,
    arguments: &[SigType],
) -> Option<String> {
    Some(match param {
        SigType::Var(index) => {
            super::encode_sig_type(arguments_from, arguments.get(*index as usize)?)
        }
        SigType::SzArray(element) => alloc::format!(
            "SzArray({})",
            encode_across(definition, arguments_from, element, arguments)?
        ),
        SigType::Array { element, rank } => alloc::format!(
            "Array({},{rank})",
            encode_across(definition, arguments_from, element, arguments)?
        ),
        SigType::Pointer(pointee) => alloc::format!(
            "Pointer({})",
            encode_across(definition, arguments_from, pointee, arguments)?
        ),
        SigType::ByRef(referent) => alloc::format!(
            "ByRef({})",
            encode_across(definition, arguments_from, referent, arguments)?
        ),
        SigType::GenericInst {
            definition: generic,
            arguments: inner,
        } => {
            let mut key =
                alloc::format!("GenericInst({}", super::encode_sig_type(definition, generic));
            for argument in inner {
                key.push(',');
                key.push_str(&encode_across(definition, arguments_from, argument, arguments)?);
            }
            key.push(')');
            key
        }
        other => super::encode_sig_type(definition, &substitute(other, arguments)?),
    })
}

/// The zero value one substituted field signature takes, read in the world that wrote it.
///
/// **`Nullable<T>.GetValueOrDefault()` is where ordinary code reads one.** An instance whose
/// `HasValue` is false has never had its `value` field written, so what it hands back IS this
/// default -- which made the world question observable rather than latent: at a program struct the
/// field defaulted to null and reading a field off it trapped, at a program enum it defaulted to a
/// struct where the underlying integer's zero belongs, and at a primitive it was correct, because a
/// payload-free argument carries no token to resolve.
fn default_field_value_substituted<'pe>(
    module: &Module,
    sources: &[DefinitionSource<'pe>],
    owner_source: usize,
    world: usize,
    type_index: &TypeNameIndex,
    declared: &SigType,
    substituted: &SigType,
    enum_zeros: &BTreeMap<String, Value>,
) -> Value {
    let world = &sources[if substituted_is_an_argument(declared) {
        world
    } else {
        owner_source
    }];
    if let SigType::ValueType(token) = substituted {
        if let Some(zero) = super::enum_zero_of(&world.assembly, *token, enum_zeros) {
            return zero;
        }
    }
    struct_zero_of_sig(
        module,
        &world.assembly,
        world.asm,
        world.type_offset,
        type_index,
        substituted,
    )
    .unwrap_or_else(|| default_field_value(Some(substituted.clone())))
}

/// A zero INSTANCE of a substituted signature naming a STRUCT, or `None` when the signature names
/// something else or the struct cannot be resolved here.
///
/// [`default_field_value`] answers null for every value type that is not a primitive, which is
/// correct for a reference and wrong for a struct: ECMA-335 III.4.21 zero-initializes an instance,
/// so a `decimal` or `DateTime` field of an instantiation starts as a zeroed struct. Left null it
/// traps the moment an intrinsic reads it -- `Holder<int>.Fee == 0m` on a fresh instance.
///
/// Resolvable here because monomorphization runs after the ordinary walk, so an ordinary struct's
/// layout is already final. An instantiation whose field is ANOTHER instantiation still being
/// built in this same pass is not, and keeps the null it had.
fn struct_zero_of_sig<'pe>(
    module: &Module,
    assembly: &Assembly<'pe>,
    asm: u8,
    type_offset: Option<usize>,
    type_index: &TypeNameIndex,
    sig: &SigType,
) -> Option<Value> {
    let SigType::ValueType(token) = sig else {
        return None;
    };
    let type_id = base_type_of(module, assembly, asm, type_offset, type_index, *token)?;
    if !module.type_is_value_type(type_id) {
        return None;
    }
    Some(Value::Struct(
        module.type_field_defaults(type_id)?.into_boxed_slice(),
    ))
}

/// The `TypeId` a definition's `extends` token names, if this load can see it.
///
/// `type_offset` is the module type index the definition's ASSEMBLY starts at, and both arms are
/// about that assembly: a `TypeDef` token is a row in it, a `TypeRef` names a type somewhere else
/// by name. Passing the program's offset for a corlib-declared definition is how `List<T>`'s base
/// would come back as whichever program type sits at the corlib's `System.Object` row.
///
/// `None` means the assembly's types were not loaded contiguously -- a tier that materializes them
/// on demand has no such offset, and the module's own per-assembly token map answers instead.
fn base_type_of<'pe>(
    module: &Module,
    assembly: &Assembly<'pe>,
    asm: u8,
    type_offset: Option<usize>,
    type_index: &TypeNameIndex,
    extends: Token,
) -> Option<TypeId> {
    match extends.table() {
        TYPE_DEF => match type_offset {
            Some(offset) => {
                let index = (extends.row() as usize).checked_sub(1)?;
                Some((offset + index) as TypeId)
            }
            None => module.type_id_of(asm, extends),
        },
        TYPE_REF => type_index_key(assembly, extends).and_then(|key| type_index.get(&key).copied()),
        _ => None,
    }
}

/// The emitted instantiation a `TypeSpec` token names, closed under `arguments` -- the base of
/// `class Derived<T> : Base<T>` at `Derived<int>`, or an interface row that mentions `T`.
///
/// `None` for any other table, for a `TypeSpec` that is not a `GENERICINST` (an array or pointer
/// one is perfectly ordinary and simply not this), for one that does not close under `arguments`
/// (a method type parameter reaches here), and for one naming an instantiation this pass did not
/// emit. **Every one of those is a decline rather than a guess**: the caller then falls back to the
/// ordinary `TypeDefOrRef` resolution, or leaves the link absent, which is where it was.
///
#[cfg(feature = "generics")]
#[allow(clippy::too_many_arguments)]
fn instantiation_of_spec<'pe>(
    written_in: usize,
    sources: &[DefinitionSource<'pe>],
    world: usize,
    token: Token,
    arguments: &[SigType],
    instantiations: &[Instantiation],
    emitted: &[(usize, Emitted)],
    same_names: &SameNames<'_, '_>,
) -> Option<TypeId> {
    if token.table() != TYPE_SPEC {
        return None;
    }
    let open = sources[written_in].assembly.type_spec_signature(token)?;
    instantiation_of_signature(written_in, sources, world, &open, arguments, &[], instantiations, emitted, same_names)
        .map(|target| emitted[target].1.type_id)
}

/// The emitted instantiation that the signature `open`, written in the source `written_in`, names once
/// `arguments` and, in a generic method's body, `method_arguments`, written in the source `world`, are in place, as its
/// position in `emitted`.
#[cfg(feature = "generics")]
#[allow(clippy::too_many_arguments)]
fn instantiation_of_signature<'pe>(
    written_in: usize,
    sources: &[DefinitionSource<'pe>],
    world: usize,
    open: &SigType,
    arguments: &[SigType],
    method_arguments: &[SigType],
    instantiations: &[Instantiation],
    emitted: &[(usize, Emitted)],
    same_names: &SameNames<'_, '_>,
) -> Option<usize> {
    let assembly = &sources[written_in].assembly;
    let meaning = same_names.of_site(written_in, world, open, arguments, method_arguments);
    let spelled = lamella_generics::spell_sig_across_with_methods(
        assembly,
        &sources[world].assembly,
        open,
        arguments,
        method_arguments,
    );
    let SigType::GenericInst {
        definition,
        arguments: closed,
    } = substitute_with(open, arguments, method_arguments)?
    else {
        return None;
    };
    let definition_token = match definition.as_ref() {
        SigType::Class(token) | SigType::ValueType(token) => *token,
        _ => return None,
    };
    let name = definition_key(assembly, definition_token)?;
    find_instantiation_named(
        instantiations,
        emitted,
        &name,
        &closed,
        world,
        spelled.as_deref(),
        &meaning,
    )
    .ok()
}

/// The capability-off answer: there is no instantiation set, so no signature names one.
#[cfg(not(feature = "generics"))]
#[allow(clippy::too_many_arguments)]
fn instantiation_of_signature<'pe>(
    _written_in: usize,
    _sources: &[DefinitionSource<'pe>],
    _world: usize,
    _open: &SigType,
    _arguments: &[SigType],
    _method_arguments: &[SigType],
    _instantiations: &[Instantiation],
    _emitted: &[(usize, Emitted)],
    _same_names: &SameNames<'_, '_>,
) -> Option<usize> {
    None
}

/// The capability-off answer: there is no instantiation set, so no `TypeSpec` names one.
#[cfg(not(feature = "generics"))]
#[allow(clippy::too_many_arguments)]
fn instantiation_of_spec<'pe>(
    _written_in: usize,
    _sources: &[DefinitionSource<'pe>],
    _world: usize,
    _token: Token,
    _arguments: &[SigType],
    _instantiations: &[Instantiation],
    _emitted: &[(usize, Emitted)],
    _same_names: &SameNames<'_, '_>,
) -> Option<TypeId> {
    None
}

/// A permutation of `emitted`'s positions in which a base always precedes the instantiations that
/// inherit from it, so field layout and vtable construction each need one linear pass.
///
fn inheritance_order(emitted: &[(usize, Emitted)], base_of: &[Option<TypeId>]) -> Vec<usize> {
    let position_of: BTreeMap<TypeId, usize> = emitted
        .iter()
        .enumerate()
        .map(|(position, (_, entry))| (entry.type_id, position))
        .collect();
    let mut order: Vec<usize> = Vec::with_capacity(emitted.len());
    let mut placed: Vec<bool> = alloc::vec![false; emitted.len()];
    for _ in 0..emitted.len() {
        let mut progressed = false;
        for position in 0..emitted.len() {
            if placed[position] {
                continue;
            }
            let ready = match base_of[position].and_then(|base| position_of.get(&base)) {
                Some(&base) => placed[base],
                None => true,
            };
            if ready {
                placed[position] = true;
                order.push(position);
                progressed = true;
            }
        }
        if !progressed {
            break;
        }
    }
    order.extend((0..emitted.len()).filter(|position| !placed[*position]));
    order
}

/// The full name, with its arity backtick, of the one generic definition ECMA-335 special-cases in
/// the instruction set.
const NULLABLE_DEFINITION: &str = "System.Nullable`1";

/// Records `Nullable<T>`'s underlying type on the instantiation it just created, so the four
/// instruction-set arms that special-case a nullable can find `T`.
///
/// # Why the whole special case reduces to one recorded handle
///
/// ECMA-335 4th ed gives `System.Nullable<T>` its own clause in `box` (III.4.1), `castclass`
/// (III.4.3), `isinst` (III.4.6), `unbox` (III.4.32) and `unbox.any` (III.4.33), and every one of
/// them turns on the same two questions: is the operand type a nullable, and what is `T`. Recorded
/// here, `Some(handle)` answers both -- and it is recorded where the type IDENTITY is created
/// rather than where a token names it, because a token that names an instantiation is minted in
/// more than one place while the identity is minted exactly once.
///
/// A definition whose name is not `Nullable<T>`, or a type argument no loaded assembly declares,
/// records nothing: the arms then treat the type as the ordinary value type it looks like.
///
/// # Why the PROGRAM's own `System.Nullable<T>` is excluded
///
/// A program may declare a type of that exact name -- csc allows it with CS0436 and binds the
/// program's -- and .NET does NOT give the shadow the runtime's special case, because the CLI
/// identifies the type from the core library rather than by name. Measured, on a program declaring
/// its own `System.Nullable<Point>`: .NET boxes an instance into a boxed
/// `` System.Nullable`1[Point] `` and the following `(Point)` cast throws
/// *"Unable to cast object of type 'System.Nullable`1[Point]' to type 'Point'"* -- so III.4.1's
/// nullable clause did not apply to it. Keying on the name alone would make this tier answer 7654321
/// where .NET throws.
fn bind_nullable_underlying<'pe>(
    module: &mut Module,
    world: &DefinitionSource<'pe>,
    type_index: &TypeNameIndex,
    want: &Instantiation,
    type_id: TypeId,
    source: usize,
    names_a_same_named_type: bool,
) {
    if source == PROGRAM_SOURCE
        || want.definition != NULLABLE_DEFINITION
        || want.arguments.len() != 1
    {
        return;
    }
    let key = match &want.arguments[0] {
        argument @ (SigType::Boolean
        | SigType::Char
        | SigType::I1
        | SigType::U1
        | SigType::I2
        | SigType::U2
        | SigType::I4
        | SigType::U4
        | SigType::I8
        | SigType::U8
        | SigType::R4
        | SigType::R8
        | SigType::IntPtr
        | SigType::UIntPtr) => type_key("System", primitive_display_name(argument)),
        SigType::Class(token) | SigType::ValueType(token) => {
            match type_index_key(&world.assembly, *token) {
                Some(key) => key,
                None => return,
            }
        }
        _ => return,
    };
    let own_row = match &want.arguments[0] {
        SigType::Class(token) | SigType::ValueType(token)
            if names_a_same_named_type && token.table() == TYPE_DEF =>
        {
            module.type_id_of(world.asm, *token)
        }
        _ => None,
    };
    let Some(underlying_id) = own_row.or_else(|| type_index.get(&key).copied()) else {
        return;
    };
    if let Some(handle) = module.type_handle_of(underlying_id) {
        module.bind_nullable_underlying(type_id, handle);
    }
}

/// Marks a bound `.ctor` token as constructing a VALUE TYPE, so `newobj` builds the struct in
/// place instead of allocating a heap instance (III.4.2).
///
/// # Why the ordinary marking pass cannot reach these tokens
///
/// `mark_value_type_ctors` runs while each assembly LOADS, and answers for a `MemberRef` by
/// resolving it and asking what its method declares. An instantiation's `.ctor` is bound by THIS
/// pass, which runs after every assembly has loaded -- so at marking time the token resolves to
/// nothing and is silently left on the reference path. The mark therefore belongs beside the
/// binding, which is the only point where both halves are known.
///
/// A non-`.ctor` member is left alone: the mark is read only by `newobj`, and a `call` to an
/// instance method of a struct addresses a receiver it did not create.
fn mark_value_type_newobj(
    module: &mut Module,
    asm: u8,
    token: Token,
    member_name: &str,
    is_value_type: bool,
) {
    if is_value_type && member_name == ".ctor" {
        module.mark_value_type_ctor(asm, token);
    }
}

/// Binds the call site `token` in `asm` to the method at `position` of instantiation `entry`, and
/// answers whether anything a call through it can use was bound.
///
/// A call needs two halves: the token bound to the instantiation's own method id when that method
/// has a body, and the call target bound to the method's substituted signature key in either case,
/// so a `callvirt` reaches the receiver's implementation through its dispatch map. `definition` is
/// the assembly that declares the definition `methods` were read from, `arguments` are the
/// instantiation's type arguments, and `site_params` is the parameter count the site's signature
/// declares.
///
#[allow(clippy::too_many_arguments)]
fn bind_member_call<'pe>(
    module: &mut Module,
    asm: u8,
    token: Token,
    entry: &Emitted,
    methods: &[DefMethod<'pe>],
    position: usize,
    definition: &Assembly<'pe>,
    arguments_from: &Assembly<'pe>,
    arguments: &[SigType],
    site_params: usize,
    explicit: &ExplicitIndex,
) -> bool {
    let method = &methods[position];
    if matches!(method.name.as_str(), "Invoke" | ".ctor")
        && definition
            .type_def(entry.def_row)
            .is_some_and(|type_def| super::is_delegate_type(definition, type_def.extends()))
    {
        if method.name == "Invoke" {
            let count = u16::try_from(site_params).unwrap_or(u16::MAX);
            module.mark_delegate_invoke(asm, token, count);
        } else {
            module.mark_delegate_ctor(asm, token, Some(entry.type_id));
        }
        return true;
    }
    let id = match entry.methods.get(position).copied().flatten() {
        Some(id) => Some(id),
        None if method.raw.is_none() => None,
        None => return false,
    };
    if let Some(id) = id {
        module.bind_token(asm, token, id);
        mark_value_type_newobj(module, asm, token, &method.name, entry.is_value_type);
    }
    let key = substituted_sig_key(
        definition,
        arguments_from,
        &method.name,
        &method.params,
        arguments,
        method.generic_arity,
    );
    if let Some(key) = &key {
        let count = u16::try_from(site_params + 1).unwrap_or(u16::MAX);
        module.bind_call_target(asm, token, key.clone(), count);
    }
    if id.is_none() {
        bind_explicit_bodies(module, asm, token, entry, position, explicit);
    }
    id.is_some() || key.is_some()
}

/// Records, for the site `token` in `asm` that names the interface member at `position` of the instantiation
/// `entry`, the body of each type that implements that member explicitly, and notes the site for the types a
/// later submission of the session declares.
fn bind_explicit_bodies(
    module: &mut Module,
    asm: u8,
    token: Token,
    entry: &Emitted,
    position: usize,
    explicit: &ExplicitIndex,
) {
    explicit.noted.borrow_mut().push(((entry.type_id, position), (asm, token)));
    let member = ImplementedMember::Instantiated(entry.type_id, position);
    for &(implementer, body) in explicit.implementers(&member) {
        module.add_explicit_override(asm, implementer, token, body);
    }
}

/// The interface member an explicit implementation (II.22.27 `MethodImpl`) implements, spelled so
/// that every call site naming that member arrives at the same value, whichever assembly it is in
/// and whether or not its body was duplicated per instantiation.
#[derive(Clone, PartialEq, Eq, PartialOrd, Ord)]
enum ImplementedMember {
    /// A member of a generic interface's INSTANTIATION: that instantiation's type, and the member's
    /// position among its definition's methods -- the pair [`bind_member_call`] binds a site to.
    Instantiated(TypeId, usize),
    /// A member of a non-generic interface, as `member_ref_row_identity` spells a row that names
    /// it: the interface's qualified name, the member's name and its parameters. Names rather than
    /// tokens, so it compares across assemblies.
    Named(String),
}

/// Which bodies EXPLICITLY implement each interface member: those of every instantiation this pass
/// emitted, those of every non-generic type that implements a CONSTRUCTED generic interface, and for
/// `System.Array` the statics that serve each vector interface, which it does not declare.
///
/// It is read at each site that names a generic interface's member ([`bind_member_call`]), and the site
/// becomes an ordinary `Module::add_explicit_override` row under its own token, so dispatch stays the
/// single token probe the interpreter makes. What a class inherits, and the sites of a non-generic
/// interface's members, are the last step of the load's ([`super::settle`]).
#[derive(Default)]
struct ExplicitIndex {
    members: BTreeMap<ImplementedMember, Vec<(TypeId, MethodId)>>,
    /// The sites bound to a member without a body of an instantiation, for the last step of the load ([`super::settle`])
    /// and, in a session, for a later submission's type that has the method ([`SessionInstantiations`]).
    noted: RefCell<Vec<MemberSite>>,
}

/// A call site, by its assembly and token, of the member at a position of a closed generic type.
pub(crate) type MemberSite = ((TypeId, usize), (u8, Token));

impl ExplicitIndex {
    /// The types that explicitly implement `member`, each with its body.
    fn implementers(&self, member: &ImplementedMember) -> &[(TypeId, MethodId)] {
        self.members.get(member).map_or(&[], Vec::as_slice)
    }

    /// Whether `type_id` explicitly implements `member`.
    fn implements(&self, member: &ImplementedMember, type_id: TypeId) -> bool {
        self.implementers(member)
            .iter()
            .any(|&(implementer, _)| implementer == type_id)
    }
}

/// The position, among a definition's `methods`, of the member a site names by `name` and by what
/// `named` says of its signature (decoded against `site`), under the instantiation `arguments` (decoded
/// against `arguments_from`): the parameters as declared first, then the spelling each side closes to.
///
/// A type may declare two methods of one name and the same parameters: `Tag<T>(L x)` beside
/// `Tag(L x)`, and two conversion operators that convert to different types (ECMA-335 6th ed II.9.8 and
/// I.10.2). So the number of type parameters is compared too, and the result of a conversion operator.
///
/// A `MemberRef` through an instantiation carries the signature AS DECLARED on the definition, so the
/// declared form is exact. Closed, `M(T)` and `M(Item)` spell one thing at `Box<Item>`, and the first
/// declared would answer for both where the compiler chose between them. See
/// [`bind_closed_member_refs`] for what the closed test is for.
fn member_position<'pe>(
    site: &Assembly<'pe>,
    name: &str,
    named: &NamedMethod,
    definition: &Assembly<'pe>,
    methods: &[DefMethod<'pe>],
    arguments_from: &Assembly<'pe>,
    arguments: &[SigType],
) -> Option<usize> {
    let may_be = |method: &DefMethod<'pe>| {
        method.readable
            && method.name == name
            && method.generic_arity == named.generic_arity
            && method.params.len() == named.params.len()
            && method.converts_to.is_some() == named.converts_to.is_some()
    };
    let declared_as = methods.iter().position(|method| {
        may_be(method)
            && compared(&method.converts_to, &method.params)
                .zip(compared(&named.converts_to, &named.params))
                .all(|(declared, named)| same_declared_type(definition, declared, site, named))
    });
    if declared_as.is_some() {
        return declared_as;
    }
    let spelled_site: Option<Vec<String>> = compared(&named.converts_to, &named.params)
        .map(|param| spell_closed_param(site, arguments_from, param, arguments))
        .collect();
    let spelled = spelled_site.as_ref()?;
    methods.iter().position(|method| {
        may_be(method)
            && compared(&method.converts_to, &method.params).zip(spelled).all(|(declared, spelled)| {
                spell_closed_param(definition, arguments_from, declared, arguments)
                    .is_some_and(|name| &name == spelled)
            })
    })
}

/// The types of a signature that [`member_position`] compares. What a conversion operator converts to comes first,
/// because all operators of a type may take the one parameter.
fn compared<'s>(converts_to: &'s Option<Box<SigType>>, params: &'s [SigType]) -> impl Iterator<Item = &'s SigType> {
    converts_to.as_deref().into_iter().chain(params)
}

/// What a `MemberRef`'s signature says of the method it names.
struct NamedMethod {
    /// How many type parameters the method has.
    generic_arity: u32,
    /// Its parameter types, as declared.
    params: Vec<SigType>,
    /// [`converts_to`].
    converts_to: Option<Box<SigType>>,
}

impl NamedMethod {
    /// `None` for a signature that does not decode, which names nothing: a call through it is refused.
    fn of(member: &lamella_metadata::MemberRef<'_>) -> Option<Self> {
        let sig = member.method_signature()?;
        let converts_to = converts_to(member.name(), &sig);
        Some(Self { generic_arity: sig.generic_param_count, params: sig.parameters, converts_to })
    }
}

/// The type that a conversion operator converts to, which is its result ([`super::differs_by_result`]). `None` for
/// any other method, and boxed, because nearly every method is one.
fn converts_to(name: Option<&str>, sig: &lamella_metadata::MethodSig) -> Option<Box<SigType>> {
    name.is_some_and(super::differs_by_result).then(|| Box::new(sig.return_type.clone()))
}

/// Whether two signatures, each read in its own assembly, are one type as written: a type parameter
/// stays a parameter, and a token compares by the type it names, because its row number means nothing
/// in the other assembly.
fn same_declared_type(
    left_assembly: &Assembly<'_>,
    left: &SigType,
    right_assembly: &Assembly<'_>,
    right: &SigType,
) -> bool {
    let same = |left: &SigType, right: &SigType| {
        same_declared_type(left_assembly, left, right_assembly, right)
    };
    match (left, right) {
        (SigType::Class(left), SigType::Class(right))
        | (SigType::ValueType(left), SigType::ValueType(right)) => {
            definition_key(left_assembly, *left)
                .is_some_and(|name| definition_key(right_assembly, *right) == Some(name))
        }
        (
            SigType::GenericInst {
                definition: left_definition,
                arguments: left_arguments,
            },
            SigType::GenericInst {
                definition: right_definition,
                arguments: right_arguments,
            },
        ) => {
            same(left_definition, right_definition)
                && left_arguments.len() == right_arguments.len()
                && left_arguments.iter().zip(right_arguments).all(|(left, right)| same(left, right))
        }
        (SigType::SzArray(left), SigType::SzArray(right))
        | (SigType::Pointer(left), SigType::Pointer(right))
        | (SigType::ByRef(left), SigType::ByRef(right)) => same(left, right),
        (
            SigType::Array {
                element: left_element,
                rank: left_rank,
                ..
            },
            SigType::Array {
                element: right_element,
                rank: right_rank,
                ..
            },
        ) => left_rank == right_rank && same(left_element, right_element),
        _ => left == right,
    }
}

/// The interface member a `MethodImpl` row's `declaration` names, for a type declared in
/// `assembly` and instantiated at `arguments` (none for a non-generic type): a generic interface's
/// member through the instantiation its `TypeSpec` closes to, or a non-generic one by name. `None`
/// for an instantiation this pass did not emit.
#[allow(clippy::too_many_arguments)]
fn implemented_member<'pe>(
    written_in: usize,
    declaration: Token,
    arguments: &[SigType],
    world: usize,
    sources: &[DefinitionSource<'pe>],
    instantiations: &[Instantiation],
    emitted: &[(usize, Emitted)],
    definition_methods: &BTreeMap<(usize, u32), Vec<DefMethod<'pe>>>,
    same_names: &SameNames<'_, '_>,
) -> Option<ImplementedMember> {
    let assembly = &sources[written_in].assembly;
    if declaration.table() == METHOD_DEF {
        return super::method_def_identity(assembly, declaration).map(ImplementedMember::Named);
    }
    if declaration.table() != MEMBER_REF {
        return None;
    }
    let member = assembly.member_ref(declaration.row())?;
    let parent = member.parent();
    if parent.table() != TYPE_SPEC {
        return super::member_ref_row_identity(assembly, &member).map(ImplementedMember::Named);
    }
    let interface = instantiation_of_spec(
        written_in,
        sources,
        world,
        parent,
        arguments,
        instantiations,
        emitted,
        same_names,
    )?;
    let (index, entry) = emitted.iter().find(|(_, entry)| entry.type_id == interface)?;
    let methods = definition_methods.get(&(entry.source, entry.def_row))?;
    let position = member_position(
        assembly,
        member.name()?,
        &NamedMethod::of(&member)?,
        &sources[entry.source].assembly,
        methods,
        &sources[instantiations[*index].world].assembly,
        &instantiations[*index].arguments,
    )?;
    Some(ImplementedMember::Instantiated(interface, position))
}

/// Builds the [`ExplicitIndex`]: every emitted instantiation's `MethodImpl` rows, each body its
/// own copy, and every non-generic type's rows that name a constructed generic interface. Runs once
/// every method identity exists and before any call site is bound.
fn index_explicit_implementations<'pe>(
    module: &Module,
    sources: &[DefinitionSource<'pe>],
    instantiations: &[Instantiation],
    emitted: &[(usize, Emitted)],
    definition_methods: &BTreeMap<(usize, u32), Vec<DefMethod<'pe>>>,
    same_names: &SameNames<'_, '_>,
) -> ExplicitIndex {
    let mut index = ExplicitIndex::default();
    for (instantiation, entry) in emitted {
        let assembly = &sources[entry.source].assembly;
        let Some(type_def) = assembly.type_def(entry.def_row) else {
            continue;
        };
        let method_tokens: Vec<Token> = type_def.methods().map(|method| method.token()).collect();
        for (body_token, declaration) in type_def.method_impls() {
            let Some(Some(body)) = method_tokens
                .iter()
                .position(|token| *token == body_token)
                .and_then(|position| entry.methods.get(position).copied())
            else {
                continue;
            };
            if let Some(member) = implemented_member(
                entry.source,
                declaration,
                &instantiations[*instantiation].arguments,
                instantiations[*instantiation].world,
                sources,
                instantiations,
                emitted,
                definition_methods,
                same_names,
            ) {
                index.members.entry(member).or_default().push((entry.type_id, body));
            }
        }
    }
    if let Some(array_type) = module.intrinsic_type_id(IntrinsicType::Array) {
        for (server_instantiation, server_entry) in emitted {
            let server = instantiations[*server_instantiation].definition.as_str();
            if !VECTOR_INTERFACES.iter().any(|&(_, serves)| serves == server) {
                continue;
            }
            let Some(server_methods) = definition_methods.get(&(server_entry.source, server_entry.def_row))
            else {
                continue;
            };
            let arguments = &instantiations[*server_instantiation].arguments;
            let world = instantiations[*server_instantiation].world;
            for (interface_instantiation, interface_entry) in emitted {
                let interface = &instantiations[*interface_instantiation];
                let routed = VECTOR_INTERFACES
                    .iter()
                    .any(|&(routes, serves)| routes == interface.definition && serves == server);
                if !routed || interface.world != world || &interface.arguments != arguments {
                    continue;
                }
                let Some(members) = definition_methods.get(&(interface_entry.source, interface_entry.def_row))
                else {
                    continue;
                };
                for (position, member) in members.iter().enumerate() {
                    let wanted = serving_static(server, &member.name);
                    let Some(body) = server_methods
                        .iter()
                        .position(|method| method.name == wanted)
                        .and_then(|at| server_entry.methods.get(at).copied().flatten())
                    else {
                        continue;
                    };
                    index
                        .members
                        .entry(ImplementedMember::Instantiated(interface_entry.type_id, position))
                        .or_default()
                        .push((array_type, body));
                }
            }
        }
    }
    for (position, source) in sources.iter().enumerate() {
        let assembly = &source.assembly;
        let generic_definitions = super::generic_definition_rows(assembly);
        let mut row = 0u32;
        for type_def in assembly.type_defs() {
            row += 1;
            if generic_definitions.contains(&row) {
                continue;
            }
            for (body_token, declaration) in type_def.method_impls() {
                let names_constructed_interface = declaration.table() == MEMBER_REF
                    && assembly
                        .member_ref(declaration.row())
                        .is_some_and(|member| member.parent().table() == TYPE_SPEC);
                if !names_constructed_interface {
                    continue;
                }
                let Some(member @ ImplementedMember::Instantiated(..)) = implemented_member(
                    position,
                    declaration,
                    &[],
                    position,
                    sources,
                    instantiations,
                    emitted,
                    definition_methods,
                    same_names,
                ) else {
                    continue;
                };
                let type_id = match source.type_offset {
                    Some(offset) => Some((offset + row as usize - 1) as TypeId),
                    None => module.type_id_of(source.asm, Token::new(TYPE_DEF, row)),
                };
                if let (Some(type_id), Some(body)) = (type_id, module.resolve(source.asm, body_token)) {
                    index.members.entry(member).or_default().push((type_id, body));
                }
            }
        }
    }
    index
}

/// Pushes [`Refusal::InterfaceMemberFallsToNonVirtual`] for each member of an interface the
/// instantiation `entry`'s definition lists that it implements neither explicitly (`explicit`) nor
/// with a virtual method (`virtuals`, its own and inherited), when `nonvirtuals` holds a method
/// under the member's key: the method a call through the interface would otherwise reach.
#[allow(clippy::too_many_arguments)]
fn flag_interface_fallbacks<'pe>(
    entry: &Emitted,
    want: &Instantiation,
    sources: &[DefinitionSource<'pe>],
    instantiations: &[Instantiation],
    emitted: &[(usize, Emitted)],
    definition_methods: &BTreeMap<(usize, u32), Vec<DefMethod<'pe>>>,
    explicit: &ExplicitIndex,
    virtuals: &BTreeMap<String, MethodId>,
    nonvirtuals: &BTreeMap<String, MethodId>,
    lowering: &mut Lowering,
    same_names: &SameNames<'_, '_>,
) {
    if nonvirtuals.is_empty() {
        return;
    }
    let assembly = &sources[entry.source].assembly;
    let Some(type_def) = assembly.type_def(entry.def_row) else {
        return;
    };
    let falls = |key: &str| nonvirtuals.contains_key(key) && !virtuals.contains_key(key);
    let mut flag = |member: &ImplementedMember, interface: &str, name: &str| {
        if !explicit.implements(member, entry.type_id) {
            lowering.refusals.push(Refusal::InterfaceMemberFallsToNonVirtual {
                instantiation: want.name.clone(),
                member: alloc::format!("{interface}::{name}"),
            });
        }
    };
    for token in type_def.interfaces() {
        if token.table() == TYPE_SPEC {
            let Some(interface) =
                instantiation_of_spec(
                    entry.source,
                    sources,
                    want.world,
                    token,
                    &want.arguments,
                    instantiations,
                    emitted,
                    same_names,
                )
            else {
                continue;
            };
            let Some((index, interface_entry)) =
                emitted.iter().find(|(_, candidate)| candidate.type_id == interface)
            else {
                continue;
            };
            let interface_assembly = &sources[interface_entry.source].assembly;
            let label = &instantiations[*index];
            let methods = definition_methods
                .get(&(interface_entry.source, interface_entry.def_row))
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            for (position, method) in methods.iter().enumerate() {
                if method.is_static {
                    continue;
                }
                let Some(key) = substituted_sig_key(
                    interface_assembly,
                    &sources[label.world].assembly,
                    &method.name,
                    &method.params,
                    &label.arguments,
                    method.generic_arity,
                ) else {
                    continue;
                };
                if !falls(&key) {
                    continue;
                }
                flag(
                    &ImplementedMember::Instantiated(interface, position),
                    &label.name,
                    &method.name,
                );
            }
            continue;
        }
        let Some((interface_source, row)) = interface_definition(sources, entry.source, token) else {
            continue;
        };
        let interface_assembly = &sources[interface_source].assembly;
        let Some(interface_def) = interface_assembly.type_def(row) else {
            continue;
        };
        let label = interface_assembly
            .type_token_full_name(interface_def.token())
            .map(|(namespace, name)| type_key(&namespace, &name))
            .unwrap_or_default();
        for method in interface_def.methods() {
            if method.is_static() {
                continue;
            }
            let Some(name) = method.name() else {
                continue;
            };
            let signature = method.signature();
            let arity = signature.as_ref().map_or(0, |sig| sig.generic_param_count);
            let params = signature.map(|sig| sig.parameters).unwrap_or_default();
            let Some(key) = substituted_sig_key(
                interface_assembly,
                interface_assembly,
                name,
                &params,
                &[],
                arity,
            ) else {
                continue;
            };
            if !falls(&key) {
                continue;
            }
            let Some(identity) =
                super::method_identity_on(interface_assembly, interface_def.token(), method.token())
            else {
                continue;
            };
            flag(&ImplementedMember::Named(identity), &label, name);
        }
    }
}

/// The definition of the NON-generic interface `token` names in `sources[source]`'s assembly, as
/// (source index, `TypeDef` row): a `TypeDef` of that assembly as it is, a `TypeRef` found by its
/// qualified name among the sources.
fn interface_definition<'pe>(
    sources: &[DefinitionSource<'pe>],
    source: usize,
    token: Token,
) -> Option<(usize, u32)> {
    if token.table() == TYPE_DEF {
        return Some((source, token.row()));
    }
    let wanted = sources[source].assembly.type_token_full_name(token)?;
    sources.iter().enumerate().find_map(|(index, candidate)| {
        let mut row = 0u32;
        for type_def in candidate.assembly.type_defs() {
            row += 1;
            if candidate.assembly.type_token_full_name(type_def.token()).as_ref() == Some(&wanted) {
                return Some((index, row));
            }
        }
        None
    })
}

/// What `Type.Name` answers for a type made from the definition `definition`, a full name: the definition's own
/// name with its arity, `` List`1 ``, without its namespace, the types that enclose it and the type arguments.
fn simple_name(definition: &str) -> String {
    String::from(definition.rsplit(['.', '+']).next().unwrap_or(definition))
}

/// Finds the instantiation of `definition` with exactly `arguments`, written in `world`.
///
/// The ARGUMENTS are matched STRUCTURALLY, on their decoded signatures, rather than through a name
/// this pass would have had to spell. A comparison is the one form of identity that cannot drift
/// from someone else's spelling rule.
///
/// **A structural match holds only within one world.** A token is a row number of the assembly that
/// wrote it, so two instantiations' arguments compare only when both are written in the same
/// assembly ([`Instantiation::world`]); across two, equal tokens can name two unrelated types.
/// Arguments that carry no token at all mean the same in every assembly, so those compare across
/// worlds as they always did.
///
/// **THE DEFINITION HALF IS STILL A NAME, AND IT IS NOT THIS PASS'S TO SPELL.** `definition` must
/// come from [`definition_key`], which is the speller that wrote every
/// [`Instantiation::definition`] this searches.
fn find_instantiation(
    instantiations: &[Instantiation],
    emitted: &[(usize, Emitted)],
    definition: &str,
    arguments: &[SigType],
    world: usize,
    meaning: &[DeclaredType],
) -> Option<usize> {
    let token_free = !arguments.iter().any(names_a_token);
    emitted.iter().position(|(index, entry)| {
        let want = &instantiations[*index];
        want.definition == definition
            && (token_free || want.world == world)
            && want.arguments == arguments
            && entry.meaning == meaning
    })
}

/// Whether `sig` holds a `TypeDef` or `TypeRef` token anywhere -- the part of a signature whose
/// meaning depends on the assembly that wrote it.
fn names_a_token(sig: &SigType) -> bool {
    match sig {
        SigType::Class(_) | SigType::ValueType(_) => true,
        SigType::GenericInst {
            definition,
            arguments,
        } => names_a_token(definition) || arguments.iter().any(names_a_token),
        SigType::SzArray(inner) | SigType::Pointer(inner) | SigType::ByRef(inner) => {
            names_a_token(inner)
        }
        SigType::Array { element, .. } => names_a_token(element),
        _ => false,
    }
}

/// [`find_instantiation`] by CANONICAL NAME first, falling back to the token-equality match.
///
/// # Why a name, and why the token match still stands behind it
///
/// The token match compares `SigType`s, and **a token means nothing outside the assembly that wrote
/// it** -- so it can only ever find an instantiation whose arguments were spelled in the SAME world
/// as the call site's -- the arguments are the program's and the definition is somebody else's, and
/// there is no one world to compare in.
///
/// A canonical NAME has no world. `lamella_generics::spell_sig_across` decodes each side against
/// its own assembly and composes after, which is the same thing the AOT tier's resolver does at its
/// own two-world site -- so the two tiers agree on a spelling by construction rather than by
/// coincidence.
///
/// **The token path is kept as the fallback rather than replaced**, because a name cannot always be
/// spelled: a site carrying a METHOD type parameter substitutes from an argument list the speller
/// does not take, and answers `None`. Those sites match exactly as they did before, against the
/// instantiations written in `world`, the assembly `arguments` were decoded in.
///
/// **A NAME THAT MATCHES IS NOT YET A BIND.** `meaning` is what the site means by any same-named type
/// it names ([`SameNames`]), and an instantiation that means another assembly's type by that spelling
/// is another type. A site with no instantiation of its own meaning is refused by name:
/// [`Refusal::SameNamedTypes`].
fn find_instantiation_named(
    instantiations: &[Instantiation],
    emitted: &[(usize, Emitted)],
    definition: &str,
    arguments: &[SigType],
    world: usize,
    spelled: Option<&str>,
    meaning: &[DeclaredType],
) -> Result<usize, Miss> {
    let mut another_meaning = None;
    if let Some(name) = spelled {
        for (position, (index, entry)) in emitted.iter().enumerate() {
            if instantiations[*index].name == name {
                if entry.meaning == meaning {
                    return Ok(position);
                }
                another_meaning = Some(position);
            }
        }
    }
    if let Some(found) = find_instantiation(instantiations, emitted, definition, arguments, world, meaning) {
        return Ok(found);
    }
    Err(another_meaning.map_or(Miss::NotInSet, Miss::AnotherMeaning))
}

/// Why [`find_instantiation_named`] found nothing for a site to bind to.
enum Miss {
    /// No instantiation of that name or those arguments was lowered.
    NotInSet,
    /// The instantiation at this position of `emitted` spells the name, and none means what the site
    /// means.
    AnotherMeaning(usize),
}

impl Miss {
    /// The refusal of a body, `owner`, whose site named `definition` and missed.
    fn refusal(
        self,
        owner: &str,
        definition: String,
        instantiations: &[Instantiation],
        emitted: &[(usize, Emitted)],
    ) -> Refusal {
        match self {
            Miss::NotInSet => Refusal::InstantiationNotInSet {
                instantiation: owner.into(),
                wanted: definition,
            },
            Miss::AnotherMeaning(found) => Refusal::SameNamedTypes {
                instantiation: owner.into(),
                wanted: instantiations[emitted[found].0].name.clone(),
            },
        }
    }
}

/// One parameter of a member signature, closed under `arguments` and spelled canonically -- the
/// form in which a call SITE's parameter and a DEFINITION's parameter can be compared across an
/// assembly boundary. `None` without the `generics` capability, or when the parameter does not
/// close (a method type parameter) or does not spell.
///
#[cfg(feature = "generics")]
fn spell_closed_param(
    assembly: &Assembly<'_>,
    arguments_from: &Assembly<'_>,
    param: &SigType,
    arguments: &[SigType],
) -> Option<String> {
    lamella_generics::spell_sig_across(assembly, arguments_from, param, arguments)
}

/// The capability-off answer: no instantiation set, so nothing to spell against.
#[cfg(not(feature = "generics"))]
fn spell_closed_param(
    _assembly: &Assembly<'_>,
    _arguments_from: &Assembly<'_>,
    _param: &SigType,
    _arguments: &[SigType],
) -> Option<String> {
    None
}

/// The canonical name of a closed signature written in `assembly` -- a call site's own `TypeSpec`.
/// `None` without the `generics` capability, or when it does not spell (a type parameter, most
/// often, which no instantiation carries).
#[cfg(feature = "generics")]
pub(crate) fn spell_site(assembly: &Assembly<'_>, sig: &SigType) -> Option<String> {
    lamella_generics::spell_sig(assembly, sig)
}

/// The capability-off answer: no instantiation set, so nothing to spell against.
#[cfg(not(feature = "generics"))]
pub(crate) fn spell_site(_assembly: &Assembly<'_>, _sig: &SigType) -> Option<String> {
    None
}

/// Binds one rewritten token to what it means for THIS instantiation or pair.
///
/// **BOTH AXES CALL THIS, AND THE ONLY DIFFERENCE IS WHICH ARGUMENT LIST IS EMPTY.** The type axis
/// passes its instantiation's arguments and no method arguments; the method axis passes the call
/// site's arguments as the method half. Everything else -- the `TypeSpec` arm, the `MemberRef` arm,
/// the operand binding -- is one implementation, which is what keeps a `newarr` of a method type
/// parameter getting the same element-zero treatment a `newarr` of a type parameter already got.
#[allow(clippy::too_many_arguments)]
fn bind_open_token<'pe>(
    module: &mut Module,
    assembly: &Assembly<'pe>,
    asm: u8,
    sources: &[DefinitionSource<'pe>],
    owner_source: usize,
    world: usize,
    type_index: &TypeNameIndex,
    field_index: &FieldNameIndex,
    instantiations: &[Instantiation],
    emitted: &[(usize, Emitted)],
    definition_methods: &BTreeMap<(usize, u32), Vec<DefMethod<'pe>>>,
    owner: &str,
    type_arguments: &[SigType],
    method_arguments: &[SigType],
    owner_statics: Option<OwnerLayout<'_>>,
    site: &OpenSite,
    synthetic: Token,
    next_synthetic_row: &mut u32,
    deferred: &mut Vec<MethodCall>,
    explicit: &ExplicitIndex,
    same_names: &SameNames<'_, '_>,
    worlds: &Worlds<'_, 'pe>,
) -> Result<(), Refusal> {
    let unbound = || Refusal::UnboundAfterSubstitution {
        instantiation: owner.into(),
        token: site.token.0,
    };
    match site.token.table() {
        FIELD => {
            let layout = owner_statics.ok_or_else(unbound)?;
            if let Some(position) =
                definition_static_position_by_row(assembly, layout.def_row, site.token.row())
            {
                let slot = layout.statics.get(position).copied().ok_or_else(unbound)?;
                module.bind_static_field_ref(asm, synthetic, slot);
                return Ok(());
            }
            let slot = definition_field_position_by_row(assembly, layout.def_row, site.token.row())
                .and_then(|position| layout.instance.get(position).copied())
                .ok_or_else(unbound)?;
            module.bind_field(asm, synthetic, slot);
            module.bind_field_type(asm, synthetic, layout.type_id);
            Ok(())
        }
        METHOD_SPEC if construct::constructed(assembly, site.token).is_some() => {
            let made = construct::constructed(assembly, site.token).ok_or_else(unbound)?;
            let constructions = construct::Constructions { sources, type_index, instantiations, emitted, same_names };
            let made = constructions
                .made((owner_source, world), &made, type_arguments, method_arguments)
                .ok_or(Refusal::MethodTypeParameter { instantiation: owner.into(), token: site.token.0 })?;
            constructions.bind(module, &made, owner, asm, synthetic, next_synthetic_row)
        }
        METHOD_SPEC => {
            if let Some(served) = super::served_for_every_argument(module, assembly, asm, site.token) {
                module.bind_token(asm, synthetic, served);
                return Ok(());
            }
            let open = assembly.method_spec_instantiation(site.token).ok_or_else(unbound)?;
            if open.iter().any(|argument| substitute_with(argument, type_arguments, method_arguments).is_none()) {
                return Err(Refusal::MethodTypeParameter { instantiation: owner.into(), token: site.token.0 });
            }
            let written = (owner_source, world);
            let arguments = ClosedArguments::closed(worlds, same_names, written, &open, type_arguments, method_arguments)
                .ok_or_else(|| Refusal::ArgumentsOfSeveralAssemblies { owner: owner.into(), token: site.token.0 })?;
            let definition = assembly.method_spec_method(site.token).ok_or_else(unbound)?;
            let declaring = Declaring::of(
                sources,
                instantiations,
                emitted,
                same_names,
                (owner_source, world),
                definition,
                type_arguments,
                method_arguments,
            );
            deferred.push(MethodCall {
                written_in: owner_source,
                token: synthetic,
                written: site.token.0,
                within: Some(owner.into()),
                definition,
                declaring,
                arguments,
                by_receiver: matches!(site.opcode, Opcode::Callvirt | Opcode::Ldvirtftn),
            });
            Ok(())
        }
        TYPE_SPEC => {
            let sig = assembly
                .type_spec_signature(site.token)
                .ok_or_else(unbound)?;
            let substituted = substitute_with(&sig, type_arguments, method_arguments)
                .ok_or_else(|| Refusal::MethodTypeParameter {
                    instantiation: owner.into(),
                    token: site.token.0,
                })?;
            let operand = &sources[if substituted_is_an_argument(&sig) {
                world
            } else {
                owner_source
            }];
            #[cfg(feature = "generics")]
            let spelled = lamella_generics::spell_sig_across_with_methods(
                assembly,
                &sources[world].assembly,
                &sig,
                type_arguments,
                method_arguments,
            );
            #[cfg(not(feature = "generics"))]
            let spelled: Option<String> = None;
            let meaning =
                same_names.of_site(owner_source, world, &sig, type_arguments, method_arguments);
            bind_type_operand(
                module,
                next_synthetic_row,
                operand,
                asm,
                sources,
                world,
                spelled.as_deref(),
                &meaning,
                type_index,
                instantiations,
                emitted,
                owner,
                site,
                synthetic,
                &substituted,
            )
        }
        MEMBER_REF => {
            let member = assembly.member_ref(site.token.row()).ok_or_else(unbound)?;
            let parent_sig = assembly
                .type_spec_signature(member.parent())
                .ok_or_else(unbound)?;
            #[cfg(feature = "generics")]
            let spelled = lamella_generics::spell_sig_across_with_methods(
                assembly,
                &sources[world].assembly,
                &parent_sig,
                type_arguments,
                method_arguments,
            );
            let meaning = same_names.of_site(
                owner_source,
                world,
                &parent_sig,
                type_arguments,
                method_arguments,
            );
            let SigType::GenericInst {
                definition,
                arguments,
            } = parent_sig
            else {
                return Err(unbound());
            };
            let definition_token = match definition.as_ref() {
                SigType::Class(token) | SigType::ValueType(token) => *token,
                _ => return Err(unbound()),
            };
            let definition_name = definition_key(assembly, definition_token).ok_or_else(unbound)?;
            let substituted: Vec<SigType> = arguments
                .iter()
                .map(|argument| substitute_with(argument, type_arguments, method_arguments))
                .collect::<Option<Vec<_>>>()
                .ok_or_else(|| Refusal::MethodTypeParameter {
                    instantiation: owner.into(),
                    token: site.token.0,
                })?;
            #[cfg(not(feature = "generics"))]
            let spelled: Option<String> = None;
            let target = find_instantiation_named(
                instantiations,
                emitted,
                &definition_name,
                &substituted,
                world,
                spelled.as_deref(),
                &meaning,
            )
            .map_err(|miss| miss.refusal(owner, definition_name.clone(), instantiations, emitted))?;
            let (target_index, target_entry) = &emitted[target];
            let target_want = &instantiations[*target_index];
            let target_assembly = &sources[target_entry.source].assembly;
            let name = member.name().unwrap_or("");
            if member.is_field() {
                if let Some(position) =
                    definition_static_position(target_assembly, target_entry.def_row, name)
                {
                    let slot = target_entry
                        .own_static_slots
                        .get(position)
                        .copied()
                        .ok_or_else(unbound)?;
                    module.bind_static_field_ref(asm, synthetic, slot);
                    return Ok(());
                }
                let slot = definition_field_position(target_assembly, target_entry.def_row, name)
                    .and_then(|position| target_entry.own_field_slots.get(position).copied())
                    .ok_or_else(unbound)?;
                let _ = field_index;
                module.bind_field(asm, synthetic, slot);
                module.bind_field_type(asm, synthetic, target_entry.type_id);
                return Ok(());
            }
            let named = NamedMethod::of(&member).ok_or_else(unbound)?;
            let methods = definition_methods
                .get(&(target_entry.source, target_entry.def_row))
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            let position = member_position(
                assembly,
                name,
                &named,
                target_assembly,
                methods,
                &sources[target_want.world].assembly,
                &target_want.arguments,
            )
            .ok_or_else(unbound)?;
            if !bind_member_call(
                module,
                asm,
                synthetic,
                target_entry,
                methods,
                position,
                target_assembly,
                &sources[target_want.world].assembly,
                &target_want.arguments,
                named.params.len(),
                explicit,
            ) {
                return Err(unbound());
            }
            Ok(())
        }
        _ => Err(unbound()),
    }
}

/// Binds a rewritten TYPE token -- the operand of `newobj`'s type, `castclass`, `isinst`, `box`,
/// `newarr`, `ldtoken`, `initobj`, `constrained.`.
///
/// **TWO ASSEMBLY IDS, AND THEY ANSWER DIFFERENT QUESTIONS.** `site_asm` is WHERE the synthetic
/// token is registered -- the token space the rewritten body resolves against, which is the
/// assembly the body was copied out of and nothing else. `operand` is the world the SUBSTITUTED
/// SIGNATURE was written in, which is the assembly that spelled the instantiation whenever `!n` was
/// what got substituted. Everything that READS a token takes `operand`; everything that REGISTERS
/// one takes `site_asm`.
///
/// **Collapsing the two fails in both directions and neither failure is loud.** Reading the operand
/// in the body's world resolves a program row number against the definition's tables, which names a
/// real and unrelated type or nothing at all. Registering under the operand's world binds the
/// synthetic token in a space the copied CIL never consults, so the site resolves to nothing --
/// including for a payload-free argument that carries no token anywhere in it.
///
/// The caller picks the operand's world once ([`substituted_is_an_argument`]) so the three
/// consumers here share one answer, rather than each getting the choice right separately: three
/// careful calls is the arrangement where the fourth is added without one.
#[allow(clippy::too_many_arguments)]
fn bind_type_operand<'pe>(
    module: &mut Module,
    next_row: &mut u32,
    operand: &DefinitionSource<'pe>,
    site_asm: u8,
    sources: &[DefinitionSource<'pe>],
    world: usize,
    spelled: Option<&str>,
    meaning: &[DeclaredType],
    type_index: &TypeNameIndex,
    instantiations: &[Instantiation],
    emitted: &[(usize, Emitted)],
    owner: &str,
    site: &OpenSite,
    synthetic: Token,
    substituted: &SigType,
) -> Result<(), Refusal> {
    let DefinitionSource {
        assembly,
        asm,
        type_offset,
    } = operand;
    let (asm, type_offset) = (*asm, *type_offset);
    let unbound = || Refusal::UnboundAfterSubstitution {
        instantiation: owner.into(),
        token: site.token.0,
    };

    let made = MadeTypes { sources, instantiations, emitted };
    let shape = match spelled.filter(|_| is_array_of_a_constructed_type(substituted)) {
        Some(name) => made.shape(module, next_row, asm, substituted, name),
        None => cast_elem_of_sig(asm, substituted),
    };
    module.bind_cast_elem(site_asm, synthetic, shape);
    if matches!(substituted, SigType::SzArray(_) | SigType::Array { .. } | SigType::Pointer(_)) {
        // Structural arguments can name element types that no direct operand references.
        // Bind them in the argument's assembly, including ownership marks for array bases.
        super::bind_signature_elements(assembly, module, asm, type_index, substituted);
    }
    if matches!(site.opcode, Opcode::Newarr) {
        let zero = struct_zero_of_sig(module, assembly, asm, type_offset, type_index, substituted)
            .unwrap_or_else(|| default_field_value(Some(substituted.clone())));
        module.bind_array_default(site_asm, synthetic, zero);
    }
    match substituted {
        SigType::GenericInst {
            definition,
            arguments,
        } => {
            let definition_token = match definition.as_ref() {
                SigType::Class(token) | SigType::ValueType(token) => *token,
                _ => return Err(unbound()),
            };
            let definition_name = definition_key(assembly, definition_token).ok_or_else(unbound)?;
            let target = find_instantiation_named(
                instantiations,
                emitted,
                &definition_name,
                arguments,
                world,
                spelled,
                meaning,
            )
            .map_err(|miss| miss.refusal(owner, definition_name.clone(), instantiations, emitted))?;
            let (target_index, target_entry) = &emitted[target];
            module.bind_type_token(site_asm, synthetic, target_entry.type_id);
            module.bind_type_name(site_asm, synthetic, simple_name(&instantiations[*target_index].definition));
            #[cfg(feature = "exceptions")]
            if site.caught {
                let tag = lamella_cil_runtime::exception::exception_tag(&instantiations[*target_index].name);
                module.bind_catch_type_tag(site_asm, synthetic, tag);
            }
            let target = &instantiations[*target_index];
            let target_asm = sources[target.world].asm;
            let handle = lamella_cil_runtime::module::asm_key(site_asm, synthetic.0);
            let shape = made.shape_of_token(module, next_row, target, handle);
            if matches!(shape, CastElem::VectorInterface(_)) {
                for argument in &target.arguments {
                    super::bind_signature_elements(
                        &sources[target.world].assembly,
                        module,
                        target_asm,
                        type_index,
                        argument,
                    );
                }
            }
            module.bind_cast_elem(site_asm, synthetic, shape);
            Ok(())
        }
        SigType::Class(token) | SigType::ValueType(token) => {
            let name = assembly.type_token_name(*token).ok_or_else(unbound)?;
            #[cfg(feature = "exceptions")]
            if site.caught {
                let tag = assembly.exception_tag(*token);
                module.bind_catch_type_tag(site_asm, synthetic, tag);
            }
            // A named argument may occur only in a MethodSpec. Give its payload handle the
            // same classification as a direct type operand, including unresolved array bases.
            super::classify_type_test_tokens(
                assembly, module, asm, type_index, &[*token].into_iter().collect(),
            );
            let own_row = (!meaning.is_empty() && token.table() == TYPE_DEF)
                .then(|| module.type_id_of(asm, *token))
                .flatten();
            let type_id = own_row.or_else(|| {
                type_index_key(assembly, *token).and_then(|key| type_index.get(&key).copied())
            });
            if let Some(type_id) = type_id {
                module.bind_type_token(site_asm, synthetic, type_id);
            }
            module.bind_type_name(site_asm, synthetic, name.name.into());
            Ok(())
        }
        other => {
            let display = primitive_display_name(other);
            if !display.is_empty() {
                if let Some(&type_id) = type_index.get(&type_key("System", display)) {
                    module.bind_type_token(site_asm, synthetic, type_id);
                }
            }
            module.bind_type_name(site_asm, synthetic, display.into());
            Ok(())
        }
    }
}

/// The declaration position of one of a definition's own INSTANCE fields.
fn definition_field_position<'pe>(assembly: &Assembly<'pe>, def_row: u32, name: &str) -> Option<usize> {
    let type_def = assembly.type_def(def_row)?;
    type_def
        .fields()
        .filter(|field| !field.is_static())
        .position(|field| field.name() == Some(name))
}

/// The same position as [`definition_static_position`], found by the field's own `Field` ROW rather
/// than by name -- for a bare `Field` token in the definition's own body, which carries a row and no
/// name to match on.
///
/// Walks `def_row`'s own field list and counts, so a token belonging to some OTHER type answers
/// `None` and is left alone. That is the whole guard: a body may name any field in the assembly, and
/// only its own declaring type's statics move per instantiation.
fn definition_static_position_by_row<'pe>(
    assembly: &Assembly<'pe>,
    def_row: u32,
    field_row: u32,
) -> Option<usize> {
    assembly
        .type_def(def_row)?
        .fields()
        .filter(|field| field.is_static() && !field.is_literal())
        .position(|field| field.token().row() == field_row)
}

/// The declaration position of one of a definition's own INSTANCE fields, found by the field's
/// metadata ROW rather than by its name -- indexing [`Emitted::own_field_slots`].
///
/// The row form is what a bare `Field` token in the definition's own body carries. The name form
/// beside it is what a `MemberRef` from OUTSIDE carries, and they cannot be one function: a token
/// row is meaningless across assemblies and a name is meaningless without one.
fn definition_field_position_by_row<'pe>(
    assembly: &Assembly<'pe>,
    def_row: u32,
    field_row: u32,
) -> Option<usize> {
    assembly
        .type_def(def_row)?
        .fields()
        .filter(|field| !field.is_static())
        .position(|field| field.token().row() == field_row)
}

/// The declaration position of one of a definition's own non-literal STATIC fields, indexing
/// [`Emitted::own_static_slots`].
///
/// The two filters are the mirror of each other and both are load-bearing: this one skips instance
/// fields AND literals, exactly as the reservation loop in phase 2 does, so position `n` here is the
/// slot reserved `n`th there. A literal has no storage (II.16.1 -- its value is in the metadata and
/// every read is folded), so counting one would shift every slot after it by one.
fn definition_static_position<'pe>(
    assembly: &Assembly<'pe>,
    def_row: u32,
    name: &str,
) -> Option<usize> {
    let type_def = assembly.type_def(def_row)?;
    type_def
        .fields()
        .filter(|field| field.is_static() && !field.is_literal())
        .position(|field| field.name() == Some(name))
}

/// The simple name a primitive `SigType` displays under, for `typeof(T).Name`.
/// `pub(crate)` because the LAZY corlib tier needs the same mapping: a primitive type argument may be
/// BOXED by the definition's body, and a box whose corlib type was never materialized has no id for a
/// `callvirt` to resolve its receiver through.
pub(crate) fn primitive_display_name(sig: &SigType) -> &'static str {
    match sig {
        SigType::Boolean => "Boolean",
        SigType::Char => "Char",
        SigType::I1 => "SByte",
        SigType::U1 => "Byte",
        SigType::I2 => "Int16",
        SigType::U2 => "UInt16",
        SigType::I4 => "Int32",
        SigType::U4 => "UInt32",
        SigType::I8 => "Int64",
        SigType::U8 => "UInt64",
        SigType::R4 => "Single",
        SigType::R8 => "Double",
        SigType::IntPtr => "IntPtr",
        SigType::UIntPtr => "UIntPtr",
        SigType::String => "String",
        SigType::Object => "Object",
        _ => "",
    }
}

/// The types that a lowering made of constructed types, for the cast shapes of what is built from them.
///
/// An array is compatible with another array's type by its elements' type (ECMA-335 6th ed I.8.7.1,
/// array-element-compatible-with), and the tokens of a signature do not say which constructed type an element is. So a shape has
/// such an element by the handle of the type that was made of it, as it has a plain class: a `Crate<int>[]` is no `Crate<string>[]`.
#[derive(Clone, Copy)]
struct MadeTypes<'a, 'pe> {
    sources: &'a [DefinitionSource<'pe>],
    instantiations: &'a [Instantiation],
    emitted: &'a [(usize, Emitted)],
}

impl MadeTypes<'_, '_> {
    /// The cast shape of `sig`, written in assembly `asm`, whose canonical name is `name`: [`cast_elem_of_sig`]'s, with each
    /// constructed type in it named by its type.
    fn shape(&self, module: &mut Module, next_row: &mut u32, asm: u8, sig: &SigType, name: &str) -> CastElem {
        let made = match sig {
            SigType::SzArray(element) => name
                .strip_suffix("[]")
                .map(|name| CastElem::Array(Box::new(self.shape(module, next_row, asm, element, name)))),
            SigType::Array { element, rank } => name
                .strip_suffix(']')
                .and_then(|name| name.trim_end_matches(',').strip_suffix('['))
                .map(|name| CastElem::MdArray {
                    element: Box::new(self.shape(module, next_row, asm, element, name)),
                    rank: *rank,
                }),
            SigType::GenericInst { .. } => self.handle(module, next_row, name).map(CastElem::Named),
            _ => None,
        };
        made.unwrap_or_else(|| cast_elem_of_sig(asm, sig))
    }

    /// The cast shape of a token bound to the instantiation `want`, `handle`: the type itself, or for a routed vector interface at
    /// one element type ([`VECTOR_INTERFACES`]) `CastElem::VectorInterface` over the element's shape.
    fn shape_of_token(&self, module: &mut Module, next_row: &mut u32, want: &Instantiation, handle: u64) -> CastElem {
        match (&want.arguments[..], &argument_names(want)[..]) {
            ([element], [name]) if is_vector_interface(&want.definition) => {
                let asm = self.sources[want.world].asm;
                CastElem::VectorInterface(Box::new(self.shape(module, next_row, asm, element, name)))
            }
            _ => CastElem::Named(handle),
        }
    }

    /// The cast shapes of the type arguments of one of `emitted`, each with the variance of its type parameter, which `declared` has.
    /// Empty where none varies.
    fn varying(
        &self,
        module: &mut Module,
        next_row: &mut u32,
        type_index: &TypeNameIndex,
        (index, _): &(usize, Emitted),
        declared: &[Variance],
    ) -> Vec<(Variance, CastElem)> {
        if declared.is_empty() {
            return Vec::new();
        }
        let want = &self.instantiations[*index];
        let world = &self.sources[want.world];
        let arguments = want.arguments.iter().zip(argument_names(want));
        let shapes = arguments.map(|(argument, name)| {
            // An argument can be the only place that names a type, whose token nothing else binds.
            super::bind_signature_elements(&world.assembly, module, world.asm, type_index, argument);
            self.shape(module, next_row, world.asm, argument, name)
        });
        declared.iter().copied().zip(shapes).collect()
    }

    /// The handle of the type that was made of the constructed type called `name`: the one it has, or a new one where no token names
    /// it. `None` where none was made, and where two were: the types of one name of two assemblies ([`SameNames`]) are not told apart
    /// by it.
    fn handle(&self, module: &mut Module, next_row: &mut u32, name: &str) -> Option<u64> {
        let mut called = self.emitted.iter().filter(|(index, _)| self.instantiations[*index].name == name);
        let (index, entry) = called.next()?;
        if called.next().is_some() {
            return None;
        }
        if let Some(handle) = module.type_handle_of(entry.type_id) {
            return Some(handle);
        }
        let want = &self.instantiations[*index];
        let asm = self.sources[entry.source].asm;
        let token = Token::new(SYNTHETIC_TABLE, *next_row);
        *next_row += 1;
        module.bind_type_token(asm, token, entry.type_id);
        module.bind_type_name(asm, token, simple_name(&want.definition));
        let handle = lamella_cil_runtime::module::asm_key(asm, token.0);
        let shape = self.shape_of_token(module, next_row, want, handle);
        module.bind_cast_elem(asm, token, shape);
        Some(handle)
    }
}

/// The canonical names of the type arguments in the name of `want`: `X` and `Y[,]` of ``Pair`2[X,Y[,]]``.
fn argument_names(want: &Instantiation) -> Vec<&str> {
    let list = want.name.strip_prefix(want.definition.as_str()).and_then(|rest| rest.strip_prefix('[')?.strip_suffix(']'));
    let mut brackets = 0usize;
    let mut ends_a_name = |character| {
        match character {
            '[' => brackets += 1,
            ']' => brackets = brackets.saturating_sub(1),
            _ => {}
        }
        character == ',' && brackets == 0
    };
    list.map(|list| list.split(&mut ends_a_name).collect()).unwrap_or_default()
}

/// Whether `sig` is an array, of arrays or not, of a constructed type.
fn is_array_of_a_constructed_type(sig: &SigType) -> bool {
    match sig {
        SigType::SzArray(element) | SigType::Array { element, .. } => {
            matches!(element.as_ref(), SigType::GenericInst { .. }) || is_array_of_a_constructed_type(element)
        }
        _ => false,
    }
}

/// Records, once, why a closed site that spelled an instantiation's name stays unlowered. A site that
/// simply is not in the set has no refusal: it keeps its mark, and the mark names it.
fn note_closed_site_miss(
    miss: Miss,
    instantiations: &[Instantiation],
    emitted: &[(usize, Emitted)],
    lowering: &mut Lowering,
) {
    if let Miss::AnotherMeaning(found) = miss {
        let name = &instantiations[emitted[found].0].name;
        let refusal = Refusal::SameNamedTypes {
            instantiation: name.clone(),
            wanted: name.clone(),
        };
        if !lowering.refusals.contains(&refusal) {
            lowering.refusals.push(refusal);
        }
    }
}

/// Binds every CLOSED `TypeSpec` row naming one of these instantiations to its type identity, so a
/// `castclass` / `isinst` / `ldtoken` / `box` of `Pair<int,string>` reaches the type this pass made. A row
/// that names an array of one gets that type into its cast shape, and so does the row by which a rectangular
/// array of one is made.
#[allow(clippy::too_many_arguments)]
fn bind_closed_type_specs<'pe>(
    module: &mut Module,
    sources: &[DefinitionSource<'pe>],
    next_row: &mut u32,
    assembly: &Assembly<'pe>,
    asm: u8,
    world: usize,
    instantiations: &[Instantiation],
    emitted: &[(usize, Emitted)],
    same_names: &SameNames<'_, '_>,
    lowering: &mut Lowering,
) {
    let made = MadeTypes { sources, instantiations, emitted };
    let name_the_element = |module: &mut Module, next_row: &mut u32, token: Token, sig: &SigType| {
        let is_tested = module.cast_elem(lamella_cil_runtime::module::asm_key(asm, token.0)).is_some();
        if let Some(name) = spell_site(assembly, sig).filter(|_| is_tested) {
            let shape = made.shape(module, next_row, asm, sig, &name);
            module.bind_cast_elem(asm, token, shape);
        }
    };
    for (row, member) in (1u32..).map_while(|row| Some((row, assembly.member_ref(row)?))) {
        if let Some(sig) = assembly.type_spec_signature(member.parent()).filter(is_array_of_a_constructed_type) {
            name_the_element(module, next_row, Token::new(MEMBER_REF, row), &sig);
        }
    }
    for row in 1..=u32::from(u16::MAX) {
        let token = Token::new(TYPE_SPEC, row);
        let Some(sig) = assembly.type_spec_signature(token) else {
            break;
        };
        let SigType::GenericInst {
            definition,
            arguments,
        } = &sig
        else {
            if is_array_of_a_constructed_type(&sig) {
                name_the_element(module, next_row, token, &sig);
            }
            continue;
        };
        let definition_token = match definition.as_ref() {
            SigType::Class(token) | SigType::ValueType(token) => *token,
            _ => continue,
        };
        let Some(name) = definition_key(assembly, definition_token) else {
            continue;
        };
        let spelled = spell_site(assembly, &sig);
        let meaning = same_names.of_site(world, world, &sig, &[], &[]);
        let target = match find_instantiation_named(
            instantiations,
            emitted,
            &name,
            arguments,
            world,
            spelled.as_deref(),
            &meaning,
        ) {
            Ok(target) => target,
            Err(miss) => {
                note_closed_site_miss(miss, instantiations, emitted, lowering);
                continue;
            }
        };
        let (index, entry) = &emitted[target];
        module.bind_type_token(asm, token, entry.type_id);
        module.bind_type_name(asm, token, simple_name(&instantiations[*index].definition));
        let handle = lamella_cil_runtime::module::asm_key(asm, token.0);
        let shape = made.shape_of_token(module, next_row, &instantiations[*index], handle);
        module.bind_cast_elem(asm, token, shape);
        #[cfg(feature = "exceptions")]
        {
            let tag = lamella_cil_runtime::exception::exception_tag(&instantiations[*index].name);
            module.bind_catch_type_tag(asm, token, tag);
            module.clear_unlowered_generic(asm, token);
        }
    }
}

/// The first pair of instantiations in this set that mint the SAME exception tag, if any.
///
/// Checked over the set that is actually being LOWERED, which is the set whose names can reach a
/// `catch`. Two of them under one tag means a `catch (A<int>)` accepts a `B<string>`, silently --
/// there is no cast to fail and no trap to raise, only a handler that runs.
///
/// **Quadratic on purpose.** The set is the closed instantiations of one program, and the honest
/// comparison is name-against-name; a hash-set of tags would find a collision but could not name
/// the SECOND participant, and a refusal that cannot say what it collided with is one nobody can
/// act on. Sorted-first so the pair reported is stable run to run rather than dependent on
/// collection order.
///
/// **WHAT THE RED-PROOF COVERS, AND WHAT IT CANNOT.** Forcing the comparison true made the pair
/// fixture refuse with BOTH participants named, nothing lowered, and the bake stopping -- so
/// detection, the refusal, the early return and the marks standing are all exercised. **It says
/// nothing about whether FNV-32 collides on any real pair.** Nothing short of an actual collision
/// can, which is precisely why this is a check rather than an argument that 31 bits is enough.
#[cfg(feature = "exceptions")]
fn exception_tag_collision(
    instantiations: &[Instantiation],
    emitted: &[(usize, Emitted)],
) -> Option<Refusal> {
    let mut named: Vec<&str> = emitted
        .iter()
        .map(|(index, _)| instantiations[*index].name.as_str())
        .collect();
    named.sort_unstable();
    named.dedup();
    for (position, first) in named.iter().enumerate() {
        let tag = lamella_cil_runtime::exception::exception_tag(first);
        for second in &named[position + 1..] {
            if lamella_cil_runtime::exception::exception_tag(second) == tag {
                return Some(Refusal::ExceptionTagCollision {
                    first: (*first).into(),
                    second: (*second).into(),
                    tag,
                });
            }
        }
    }
    None
}

/// Records, for each type of the assembly at `position` whose constructed base names a type more than
/// one assembly declares, the instantiation that base means, for the loader's relink of that type
/// ([`Lowering::same_named_base`]): its spelling alone cannot say which.
fn note_same_named_bases<'pe>(
    position: usize,
    sources: &[DefinitionSource<'pe>],
    instantiations: &[Instantiation],
    emitted: &[(usize, Emitted)],
    same_names: &SameNames<'_, '_>,
    lowering: &mut Lowering,
) {
    if same_names.declared.is_empty() {
        return;
    }
    let assembly = &sources[position].assembly;
    for type_def in assembly.type_defs() {
        let extends = type_def.extends();
        if extends.table() != TYPE_SPEC {
            continue;
        }
        let Some(sig) = assembly.type_spec_signature(extends) else {
            continue;
        };
        if mentions_parameter(&sig) {
            continue;
        }
        let meaning = same_names.of_site(position, position, &sig, &[], &[]);
        if meaning.is_empty() {
            continue;
        }
        let Some(name) = spell_site(assembly, &sig) else {
            continue;
        };
        let type_id = emitted
            .iter()
            .find(|(index, entry)| instantiations[*index].name == name && entry.meaning == meaning)
            .map(|(_, entry)| entry.type_id);
        lowering.same_named_bases.push((sources[position].asm, extends, type_id));
    }
}

/// Binds every `MemberRef` reached through a CLOSED instantiation to the member of the type this
/// pass made, and withdraws that token's `UnloweredGeneric` mark -- but ONLY once it is bound.
fn bind_closed_member_refs<'pe>(
    module: &mut Module,
    assembly: &Assembly<'pe>,
    asm: u8,
    world: usize,
    sources: &[DefinitionSource<'pe>],
    instantiations: &[Instantiation],
    emitted: &[(usize, Emitted)],
    definition_methods: &BTreeMap<(usize, u32), Vec<DefMethod<'pe>>>,
    lowering: &mut Lowering,
    explicit: &ExplicitIndex,
    same_names: &SameNames<'_, '_>,
) {
    for row in 1..=u32::from(u16::MAX) {
        let token = Token::new(MEMBER_REF, row);
        let Some(member) = assembly.member_ref(row) else {
            break;
        };
        let parent = member.parent();
        if parent.table() != TYPE_SPEC {
            continue;
        }
        let Some(parent_sig) = assembly.type_spec_signature(parent) else {
            continue;
        };
        let spelled = spell_site(assembly, &parent_sig);
        let meaning = same_names.of_site(world, world, &parent_sig, &[], &[]);
        let SigType::GenericInst {
            definition,
            arguments,
        } = parent_sig
        else {
            continue;
        };
        let definition_token = match definition.as_ref() {
            SigType::Class(token) | SigType::ValueType(token) => *token,
            _ => continue,
        };
        let Some(definition_name) = definition_key(assembly, definition_token) else {
            continue;
        };
        let target = match find_instantiation_named(
            instantiations,
            emitted,
            &definition_name,
            &arguments,
            world,
            spelled.as_deref(),
            &meaning,
        ) {
            Ok(target) => target,
            Err(miss) => {
                note_closed_site_miss(miss, instantiations, emitted, lowering);
                continue;
            }
        };
        let (index, entry) = &emitted[target];
        let want = &instantiations[*index];
        let definition_assembly = &sources[entry.source].assembly;
        let name = member.name().unwrap_or("");
        if member.is_field() {
            if let Some(position) =
                definition_static_position(definition_assembly, entry.def_row, name)
            {
                let Some(slot) = entry.own_static_slots.get(position).copied() else {
                    lowering.refusals.push(Refusal::UnboundAfterSubstitution {
                        instantiation: want.name.clone(),
                        token: token.0,
                    });
                    continue;
                };
                module.bind_static_field_ref(asm, token, slot);
                module.clear_unlowered_generic(asm, token);
                continue;
            }
            let Some(slot) = definition_field_position(definition_assembly, entry.def_row, name)
                .and_then(|position| entry.own_field_slots.get(position).copied())
            else {
                lowering.refusals.push(Refusal::UnboundAfterSubstitution {
                    instantiation: want.name.clone(),
                    token: token.0,
                });
                continue;
            };
            module.bind_field(asm, token, slot);
            module.bind_field_type(asm, token, entry.type_id);
            module.clear_unlowered_generic(asm, token);
            continue;
        }
        let named = NamedMethod::of(&member);
        if named.as_ref().is_some_and(|named| named.generic_arity > 0) {
            continue;
        }
        let methods = definition_methods
            .get(&(entry.source, entry.def_row))
            .map(Vec::as_slice)
            .unwrap_or(&[]);
        let arguments_from = &sources[want.world].assembly;
        let found = named.as_ref().and_then(|named| {
            member_position(assembly, name, named, definition_assembly, methods, arguments_from, &want.arguments)
                .map(|position| (position, named.params.len()))
        });
        let Some((position, site_params)) = found else {
            lowering.refusals.push(Refusal::UnboundAfterSubstitution {
                instantiation: want.name.clone(),
                token: token.0,
            });
            continue;
        };
        if !bind_member_call(
            module,
            asm,
            token,
            entry,
            methods,
            position,
            definition_assembly,
            arguments_from,
            &want.arguments,
            site_params,
            explicit,
        ) {
            lowering.refusals.push(Refusal::UnboundAfterSubstitution {
                instantiation: want.name.clone(),
                token: token.0,
            });
            continue;
        }
        module.clear_unlowered_generic(asm, token);
    }
}

/// The body that a static virtual member of an interface gets in the place of its own (C# 11, Static abstract and virtual members in
/// interfaces): one that raises a `MissingMethodException` with the member's name. `row` is the member's `MethodDef` row in the
/// assembly loaded as `asm`.
///
/// Its own body is the answer only for a type that has no member for it. Which one a call runs, `T.Decode(7)`, is for the type
/// argument to say, and nothing here asks it.
pub(crate) fn static_virtual_body(module: &mut Module, asm: u8, row: u32, declaring: &str, method: &str) -> Vec<u8> {
    let marked = Token::new(STATIC_VIRTUAL_TABLE, row);
    module.mark_unlowered_generic(asm, marked);
    module.name_unlowered_generic(
        asm,
        marked,
        &alloc::format!(
            "Method not found: '{declaring}.{method}'. It is a static virtual member of an interface, and Lamella runs no call of \
             such a member yet."
        ),
    );
    refused_body(marked)
}

/// The whole body of a method whose lowering was refused: a call through `marked`, whose mark raises
/// the `MissingMethodException` naming the refusal (`Module::name_unlowered_generic`), and which a
/// bake that keeps this body refuses by name (`Module::validate_profile`).
pub(crate) fn refused_body(marked: Token) -> Vec<u8> {
    const TINY_SIX_BYTES: u8 = (6 << 2) | 0x02;
    const CALL: u8 = 0x28;
    const RET: u8 = 0x2A;
    let mut body = Vec::with_capacity(7);
    body.push(TINY_SIX_BYTES);
    body.push(CALL);
    body.extend_from_slice(&marked.0.to_le_bytes());
    body.push(RET);
    body
}

/// A body whose bytes were REWRITTEN: it must be owned, because it no longer matches anything in
/// the PE and there is nothing left to borrow.
///
/// Under XIP this is [`RawCil::Ram`] rather than a leaked `&'static`, which matters: residence is
/// a property of the VALUE here, so a rewritten body is freed with the module that holds it instead
/// of outliving it. Only bodies with NO open token stay flash-borrowed -- and this pass leaves those
/// to the loader's own materializer, so the residence decision stays in one place.
#[cfg(not(feature = "flash-image"))]
fn owned_cil(bytes: Vec<u8>) -> RawCil {
    bytes.into_boxed_slice()
}

/// See the non-XIP form above.
#[cfg(feature = "flash-image")]
fn owned_cil(bytes: Vec<u8>) -> RawCil {
    RawCil::Ram(bytes.into_boxed_slice())
}
