//! Bake-time monomorphization: the SUBSTITUTION AND EMISSION half.

pub(crate) mod construct;
mod inherit;
mod reflect;

use alloc::boxed::Box;
use alloc::collections::{BTreeMap, BTreeSet};
use alloc::string::String;
use alloc::vec::Vec;
use core::cell::RefCell;
use core::fmt;

use lamella_cil::Opcode;
use lamella_cil_runtime::module::{IntrinsicType, RawCil};
use lamella_cil_runtime::{MethodId, Module, TypeId, Value};
use lamella_metadata::{Assembly, SigType};
use lamella_token::Token;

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
/// `lamella_generics::Program::instantiations_from_program_deriving` -- the closure walk that carries
/// the growth-on-a-cycle refusal -- and every name comes from that crate's canonical spelling. All
/// this does is read the decoded ARGUMENTS back off the `TypeSpec` row the walk's name identifies,
/// because the walk's own arguments are name-keyed (deliberately: a token means nothing outside its
/// assembly) while substitution here needs the assembly-local signatures the row carries.
///
/// An instantiation the walk found that the program names through no `TypeSpec` row is SKIPPED
/// rather than guessed at, and the caller sees it as a call site that stays marked. Silently
/// inventing a signature for it is the one thing that would put a wrong type in the image.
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
    collect(program, references, Roots::Program)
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
    collect(program, references, Roots::References)
}

/// [`collect_reference_plans`] for every reference after the FIRST: the plans of references a loader
/// holds whole beside one it holds member by member. The lazy corlib tier asks this for its
/// libraries, and [`collect_reference_rows_plan`] for its corlib.
#[cfg(feature = "generics")]
pub fn collect_later_reference_plans<'pe>(
    program: &Assembly<'pe>,
    references: &[Assembly<'pe>],
) -> Vec<Instantiation> {
    collect(program, references, Roots::LaterReferences)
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
    collect(program, references, Roots::FirstReferenceRows { methods, types })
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
) -> Vec<Instantiation> {
    let mut assemblies = Vec::with_capacity(1 + references.len());
    assemblies.push(program.clone());
    assemblies.extend(references.iter().cloned());
    let walk = lamella_generics::Program::new(&assemblies);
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
        Roots::Program => walk.instantiations_from_program_deriving(&derive),
        Roots::References => walk.instantiations_from_references_deriving(&derive),
        Roots::LaterReferences => walk.instantiations_from_assemblies_deriving(2, &derive),
        Roots::FirstReferenceRows { methods, types } => {
            walk.instantiations_from_rows_deriving(1, methods, types, &derive)
        }
    };
    let Ok(closed) = walked else {
        return Vec::new();
    };

    let (_, same_names) = read_declarations(assemblies.iter().collect());
    let mut worlds: Vec<Option<World>> = assemblies.iter().map(|_| None).collect();
    let found = closed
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
            written
        })
        .collect::<Vec<_>>();
    with_vector_servers(found, &servers, &same_names)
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
        let arguments = expressible_arguments(&found.arguments, &self.tokens)?;
        Some((
            found.definition.clone().into_string(),
            arguments.into_iter().map(|argument| self.with_own_kinds(argument)).collect(),
        ))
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
                if let Some(declarers) = definition_key(self.assemblies[written_in], *token)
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
    /// Two of the definition's methods spell the SAME dispatch key once the arguments are
    /// substituted in: `void M(K)` and `void M(int)` are distinct on `Pair<K,V>` and identical on
    /// `Pair<int,string>`.
    ///
    /// Substitution is still the right side to be on -- an INTERFACE call's key is closed by
    /// construction, so an unsubstituted map cannot dispatch one at all. This is the residue, and
    /// it is refused rather than resolved by insertion order, which would silently pick whichever
    /// method the metadata happened to declare second.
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
    /// **THIS IS THE SEQUENCING CONSTRAINT, AS A REFUSAL.** A generic call inside a generic type's
    /// body names arguments like `!0`, which only the enclosing instantiation can close. The method
    /// axis runs after the type axis for exactly that reason -- but a pair can still arrive open
    /// (the enclosing type was refused, or the call sits in an ordinary body the type axis never
    /// visits), and lowering one would emit a body for an instantiation that does not exist.
    OpenMethodInstantiation {
        /// The `MethodSpec` token.
        token: u32,
    },
    /// A `MethodSpec` names a generic method with no `MethodDef` in this assembly -- an IMPORTED
    /// one, or one reached through a `TypeSpec` parent (a generic method on an instantiated generic
    /// type). There is no body here to duplicate.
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
    /// A generic call inside a COPIED body that this pass could not turn into a pair.
    ///
    /// The common case is handled: a generic call inside a generic TYPE's body has its arguments
    /// closed by the enclosing instantiation and becomes an ordinary pair. This is the residue --
    /// a call whose method has no `MethodDef` here to duplicate, or one inside a lowered METHOD's
    /// body, where the enclosing PAIR's own arguments would have to be threaded in as well.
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
    /// A body copied out of a REFERENCE names a generic METHOD.
    ///
    /// Distinct from [`NestedGenericMethodCall`](Self::NestedGenericMethodCall), which is about the
    /// pass being unable to CLOSE a nested call's arguments. This one is closed and still refused,
    /// for a reason about tables rather than about types: the site is recorded for the method axis,
    /// and the method axis walks the PROGRAM's `MethodSpec` table. A token written in the corlib's
    /// table is not a row of the program's, so looking it up there does not miss -- it names
    /// whichever row of that number the program happens to have.
    MethodSpecFromAnotherAssembly {
        /// The instantiation whose copied body named it.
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
    /// This variant is the first of them: a virtual generic call reached from INSIDE a duplicated
    /// body (a deferred method site), which would need the enclosing pair's type arguments threaded
    /// through the receiver as well as through the call.
    VirtualGenericInDuplicatedBody {
        /// The `MethodSpec` token.
        token: u32,
        /// The method's name.
        method: String,
    },
    /// The declaring type's name, the method's signature, or the pair label did not decode, so there
    /// is nothing to plan a body against. A metadata-shape refusal rather than a capability one: it
    /// says the rows could not be read, not that the shape is unsupported.
    VirtualGenericDeclarationUnreadable {
        /// The `MethodSpec` token.
        token: u32,
        /// The method's name.
        method: String,
    },
    /// The override closure reached a type this program does not itself declare -- either the walk
    /// cannot enter its assembly, or no program-side pair could be located for it. Its body would
    /// have to be copied out of that assembly and dispatched from here, which this pass does not do.
    VirtualGenericOverrideNotInThisProgram {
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
                write!(formatter, "the generic call at token 0x{token:08X} names a method this assembly does not define, so there is no body to duplicate for it")
            }
            Refusal::NestedGenericMethodCall { owner, token } => {
                write!(formatter, "`{owner}`'s body calls another generic method at token 0x{token:08X}, which needs its own lowered pair")
            }
            Refusal::MethodSpecFromAnotherAssembly { owner, token } => {
                write!(formatter, "`{owner}`'s body was copied out of a reference and calls a generic method at token 0x{token:08X}, which is a row of that assembly's table and not of the program's")
            }
            Refusal::ExceptionTagCollision { first, second, tag } => {
                write!(formatter, "`{first}` and `{second}` both mint exception tag 0x{tag:08X}, so a `catch` of either would catch the other")
            }
            Refusal::VirtualGenericInDuplicatedBody { token, method } => {
                write!(formatter, "the generic call at token 0x{token:08X} names the VIRTUAL method `{method}` from inside a duplicated body, so the enclosing pair's type arguments would have to be threaded through the receiver as well")
            }
            Refusal::VirtualGenericDeclarationUnreadable { token, method } => {
                write!(formatter, "the VIRTUAL generic method `{method}` at token 0x{token:08X} has a declaring type, signature or pair label that did not decode, so there is nothing to plan a body against")
            }
            Refusal::VirtualGenericOverrideNotInThisProgram { token, method } => {
                write!(formatter, "the VIRTUAL generic method `{method}` at token 0x{token:08X} is overridden in an assembly this program does not declare, so its body cannot be copied out and dispatched from here")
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
    /// (or the generic definition behind it), or -- where `token` is a `MethodSpec` row of the
    /// assembly the method axis walked -- one carrying that row's token.
    fn concerns(&self, label: &str, token: Option<u32>) -> bool {
        let names = |instantiation: &str| {
            label
                .strip_prefix(instantiation)
                .is_some_and(|rest| rest.is_empty() || rest.starts_with(['.', '[', '<']))
        };
        let carries = |own: u32| token == Some(own);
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
            | Refusal::BodyUnreadable { instantiation, .. } => names(instantiation),
            Refusal::NestedGenericMethodCall { owner, .. }
            | Refusal::MethodSpecFromAnotherAssembly { owner, .. } => names(owner),
            Refusal::ExceptionTagCollision { first, second, .. } => names(first) || names(second),
            Refusal::OpenMethodInstantiation { token }
            | Refusal::GenericMethodNotHere { token }
            | Refusal::VirtualGenericInDuplicatedBody { token, .. }
            | Refusal::VirtualGenericDeclarationUnreadable { token, .. }
            | Refusal::VirtualGenericOverrideNotInThisProgram { token, .. }
            | Refusal::VirtualGenericBodyNotEmitted { token, .. }
            | Refusal::VirtualGenericLeftToAnInterface { token, .. } => carries(*token),
            Refusal::InterfaceMemberFallsToNonVirtual { .. } => false,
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
/// rather than a bare token. `walked` is the assembly whose `MethodSpec` table the method axis
/// walked, the only one a refusal's bare token is a row of.
pub(crate) fn name_unlowered_sites(
    module: &mut Module,
    sources: &[DefinitionSource<'_>],
    walked: u8,
    lowering: &Lowering,
) {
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
        let own_row = (asm == walked && token.table() == METHOD_SPEC).then_some(token.0);
        let refusal = lowering
            .refusals
            .iter()
            .find(|refusal| refusal.concerns(&label, own_row));
        let is_field = token.table() == MEMBER_REF
            && source
                .assembly
                .member_ref(token.row())
                .is_some_and(|member| member.is_field());
        let what = if is_field { "Field" } else { "Method" };
        let message = match refusal {
            Some(refusal) => alloc::format!(
                "{what} not found: '{label}'. Lamella did not lower this generic instantiation: \
                 {refusal}."
            ),
            None => alloc::format!(
                "{what} not found: '{label}'. Lamella did not lower this generic instantiation."
            ),
        };
        module.name_unlowered_generic(asm, token, &message);
    }
}

/// What a marked call site names: a generic method's instantiation as the method axis labels its
/// pairs (`G.Max<System.Int32>`), a member reached through an instantiated type
/// (`Box`1[System.Int32].Get`), or the instantiated type itself. `None` when the token does not
/// decode, which leaves the site the message that names its token.
#[cfg(feature = "generics")]
fn marked_site_label(assembly: &Assembly<'_>, token: Token) -> Option<String> {
    let type_name = |parent: Token| -> Option<String> {
        if parent.table() == TYPE_SPEC {
            return lamella_generics::spell_sig(assembly, &assembly.type_spec_signature(parent)?);
        }
        let (namespace, name) = assembly.type_token_full_name(parent)?;
        Some(if namespace.is_empty() {
            name
        } else {
            alloc::format!("{namespace}.{name}")
        })
    };
    match token.table() {
        METHOD_SPEC => {
            let definition = assembly.method_spec_method(token)?;
            let arguments = assembly.method_spec_instantiation(token)?;
            let (declaring, name) = match definition.table() {
                METHOD_DEF => {
                    let type_row = assembly.type_defs().position(|type_def| {
                        type_def.methods().any(|method| method.rid() == definition.row())
                    })? + 1;
                    (
                        definition_key(assembly, Token::new(TYPE_DEF, type_row as u32))?,
                        String::from(assembly.method(definition.row())?.name()?),
                    )
                }
                MEMBER_REF => {
                    let member = assembly.member_ref(definition.row())?;
                    (type_name(member.parent())?, String::from(member.name()?))
                }
                _ => return None,
            };
            method_pair_label(assembly, &declaring, &name, &arguments)
        }
        MEMBER_REF => {
            let member = assembly.member_ref(token.row())?;
            Some(alloc::format!("{}.{}", type_name(member.parent())?, member.name()?))
        }
        TYPE_SPEC => type_name(token),
        _ => None,
    }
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
    /// Each `TypeSpec` base that names a type more than one assembly declares, as (its assembly's id,
    /// the token, the instantiation that means what it means, if one was lowered). Such a base cannot
    /// be found by its spelling alone ([`SameNames`]).
    same_named_bases: Vec<(u8, Token, Option<TypeId>)>,
    /// What the calls of virtual generic methods put in the types' dispatch maps: each call's key, with
    /// the types and the body that each of them runs ([`Lowering::answer_generic_calls`]).
    #[cfg(feature = "generics")]
    generic_answers: Vec<(String, Vec<(TypeId, MethodId)>)>,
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
    program: &Assembly<'pe>,
    program_asm: u8,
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
        program,
        program_asm,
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
    made: BTreeMap<String, MadeInstantiation>,
    /// The last synthetic row the session's copied bodies use. The tokens they are written with are keyed by the assembly
    /// that declares the definition, which is the same class library for every submission.
    last_synthetic_row: u32,
    /// The types that implement a generic interface's member explicitly, and the call sites that name it, by the closed
    /// interface and the member's position. One submission can declare the class and another hold the call, in either
    /// order, and a body copied for one submission calls what a later one declares.
    explicit: BTreeMap<(TypeId, usize), Vec<(TypeId, MethodId)>>,
    sites: BTreeMap<(TypeId, usize), Vec<(u8, Token)>>,
    /// The instantiations made since [`SessionInstantiations::take_fresh`] was last asked.
    fresh: Vec<String>,
}

/// What a later submission needs of an instantiation the session made: where its definition is, and the identities and
/// slots its members were given.
struct MadeInstantiation {
    /// The id of the assembly that declares the definition, and the definition's `TypeDef` row there.
    definition: (u8, u32),
    type_id: TypeId,
    own_field_slots: Vec<u32>,
    own_static_slots: Vec<usize>,
    methods: Vec<Option<MethodId>>,
}

impl SessionInstantiations {
    /// The type the session made for the instantiation spelled `name`, if it made one.
    #[must_use]
    pub fn type_named(&self, name: &str) -> Option<TypeId> {
        self.made.get(name).map(|made| made.type_id)
    }

    /// Forgets every instantiation that names a type `submission` declares. A submission can declare a class by the name
    /// of an earlier one, and from then on the name means the new class: `List<Dog>` is then another type, and the lists
    /// of the earlier `Dog` keep theirs.
    pub fn forget_redeclared(&mut self, submission: &Assembly<'_>) {
        if self.made.is_empty() {
            return;
        }
        for type_def in submission.type_defs() {
            let Some(declared) = definition_key(submission, type_def.token()) else {
                continue;
            };
            self.made
                .retain(|name, _| !name.split(['[', ']', ',', '*', '&']).any(|part| part == declared));
        }
    }

    /// Each instantiation made since this was last asked: its type, where its definition is, and the method made for each
    /// of the definition's, in order.
    #[cfg(feature = "generics")]
    pub(crate) fn take_fresh(&mut self) -> Vec<(TypeId, (u8, u32), Vec<Option<MethodId>>)> {
        let fresh = core::mem::take(&mut self.fresh);
        let made = fresh.iter().filter_map(|name| self.made.get(name));
        made.map(|made| (made.type_id, made.definition, made.methods.clone())).collect()
    }

    /// A new token for a body that the session needs beside those that the lowering of a submission makes.
    #[cfg(feature = "generics")]
    pub(crate) fn new_token(&mut self) -> Token {
        self.last_synthetic_row += 1;
        Token::new(SYNTHETIC_TABLE, self.last_synthetic_row)
    }

    /// Joins `explicit`, what the types of one submission and the class library implement explicitly, with what the
    /// session holds from the submissions before: a new body answers the earlier call sites of its member, and the
    /// earlier bodies answer the sites bound from here on.
    fn join_explicit(&mut self, module: &mut Module, explicit: &mut ExplicitIndex) {
        explicit.noted = Some(RefCell::default());
        for (member, bodies) in &explicit.members {
            let ImplementedMember::Instantiated(interface, position) = *member else {
                continue;
            };
            let known = self.explicit.entry((interface, position)).or_default();
            for &(implementer, body) in bodies {
                if known.contains(&(implementer, body)) {
                    continue;
                }
                known.push((implementer, body));
                for &(asm, site) in self.sites.get(&(interface, position)).into_iter().flatten() {
                    module.add_explicit_override(asm, implementer, site, body);
                }
            }
        }
        for (&(interface, position), bodies) in &self.explicit {
            let joined = explicit.members.entry(ImplementedMember::Instantiated(interface, position)).or_default();
            for body in bodies {
                if !joined.contains(body) {
                    joined.push(*body);
                }
            }
        }
    }

    /// Keeps the call sites of generic interfaces' members that a lowering bound.
    fn keep_sites(&mut self, explicit: ExplicitIndex) {
        for (member, site) in explicit.noted.map(RefCell::into_inner).unwrap_or_default() {
            let sites = self.sites.entry(member).or_default();
            if !sites.contains(&site) {
                sites.push(site);
            }
        }
    }

    /// The RAM this record holds, for [`super::DeltaContext::heap_report`].
    pub(crate) fn heap_bytes(&self) -> usize {
        self.made
            .iter()
            .map(|(name, made)| {
                name.len()
                    + 64
                    + made.own_field_slots.len() * 4
                    + (made.own_static_slots.len() + made.methods.len()) * core::mem::size_of::<usize>()
            })
            .chain(self.explicit.values().map(|bodies| 32 + bodies.len() * 8))
            .chain(self.sites.values().map(|sites| 32 + sites.len() * 8))
            .sum()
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
    program: &Assembly<'pe>,
    program_asm: u8,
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
        same_named_bases: Vec::new(),
        #[cfg(feature = "generics")]
        generic_answers: Vec::new(),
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
            .and_then(|session| session.made.get(&want.name))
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

    let mut deferred: Vec<DeferredMethodSite> = Vec::new();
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

    let mut explicit = index_explicit_implementations(
        module,
        sources,
        instantiations,
        &emitted,
        &definition_methods,
        &same_names,
    );
    inherit::Hierarchy {
        sources,
        type_index,
        instantiations,
        emitted: &emitted,
        definition_methods: &definition_methods,
        same_names: &same_names,
        bases: &constructed_bases,
    }
    .map_interfaces(module, &mut explicit, session.as_ref().map(|session| &session.explicit));
    if let Some(session) = session.as_mut() {
        session.join_explicit(module, &mut explicit);
    }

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
    let mut refused_bodies: BTreeMap<(usize, usize), MethodId> = BTreeMap::new();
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
        let mut own_keys: BTreeSet<String> = BTreeSet::new();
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
                if overridden.is_none() && own_keys.contains(&key) {
                    lowering.refusals.push(Refusal::SubstitutedKeyCollision {
                        instantiation: want.name.clone(),
                        key: key.clone(),
                    });
                    continue;
                }
                own_keys.insert(key.clone());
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

    lower_method_pairs(
        module,
        program,
        program_asm,
        sources,
        type_index,
        field_index,
        materialize,
        instantiations,
        &emitted,
        &definition_methods,
        &deferred,
        &mut next_synthetic_row,
        &mut lowering,
        &explicit,
        &same_names,
        &constructed_bases,
    );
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

    register_named_interface_sites(module, sources, &explicit);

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

    if let Some(session) = session.as_mut() {
        session.last_synthetic_row = next_synthetic_row;
        session.keep_sites(explicit);
        for (index, entry) in emitted {
            if entry.made {
                continue;
            }
            session.fresh.push(instantiations[index].name.clone());
            session.made.insert(
                instantiations[index].name.clone(),
                MadeInstantiation {
                    definition: (sources[entry.source].asm, entry.def_row),
                    type_id: entry.type_id,
                    own_field_slots: entry.own_field_slots,
                    own_static_slots: entry.own_static_slots,
                    methods: entry.methods,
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

/// One (generic method, CALL-SITE type arguments) pair -- the unit the method axis emits a body for.
///
/// The type axis keys on a TYPE's instantiation and emits one identity per instantiation. This
/// cannot: a `MethodSpec`'s arguments come from the call site, so ONE enclosing type can call ONE
/// definition at several of them, and the pair is the smallest thing that has its own body.
#[cfg(feature = "generics")]
struct MethodPair {
    /// The definition's `MethodDef` row (1-based).
    def_row: u32,
    /// The constructed type that the body is for, by its place among the emitted ones, where a generic
    /// type declares the method: `Derived<int>` and `Derived<string>` each run a copy of their own.
    owner: Option<usize>,
    /// The call-site type arguments, decoded from the `MethodSpec`'s instantiation blob.
    arguments: Vec<SigType>,
    /// The display label -- `Cell.Zero<System.Int32>`. See [`method_pair_label`].
    label: String,
    /// Every `MethodSpec` token that names this pair. csc normally writes one row per shape, but
    /// two rows spelling the same pair must reach one body rather than two.
    tokens: Vec<Token>,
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

/// Without the `generics` capability the method axis does not run at all, so every call site keeps
/// the `UnloweredGeneric` mark `bind_generic_calls` wrote and the bake refuses the program by name.
/// That is the state this whole mechanism degrades to, and it is the one the feature promises.
#[cfg(not(feature = "generics"))]
#[allow(clippy::too_many_arguments)]
fn lower_method_pairs<'pe>(
    _module: &mut Module,
    _assembly: &Assembly<'pe>,
    _asm: u8,
    _sources: &[DefinitionSource<'pe>],
    _type_index: &TypeNameIndex,
    _field_index: &FieldNameIndex,
    _materialize: super::CilMaterializer<'pe>,
    _instantiations: &[Instantiation],
    _emitted: &[(usize, Emitted)],
    _definition_methods: &BTreeMap<(usize, u32), Vec<DefMethod<'pe>>>,
    _deferred: &[DeferredMethodSite],
    _next_synthetic_row: &mut u32,
    _lowering: &mut Lowering,
    _explicit: &ExplicitIndex,
    _same_names: &SameNames<'_, '_>,
    _constructed_bases: &BTreeMap<TypeId, TypeId>,
) {
}

/// Emits one body per (generic method, call-site type arguments) pair and binds the `MethodSpec`
/// token that names each, withdrawing its `UnloweredGeneric` mark only after the bind.
///
/// # What it walks, and why it is not a second collector
///
/// The `MethodSpec` TABLE, row by row. There is no closure to walk: a row exists because a call
/// site named it, the table is finite, and a generic method that calls itself at a growing
/// instantiation cannot enlarge it -- so the growth-on-a-cycle refusal the TYPE set needs has
/// nothing to refuse here. Both halves of each row come from `lamella_metadata::reader`'s existing
/// decoders (`method_spec_method` and `method_spec_instantiation`), whose own documentation names
/// the trap this pass would otherwise fall into: a consumer with only the first binds to the open
/// definition and leaves `!!0` unresolved.
///
/// # A virtual row takes the other arm, and its token is never bound
///
/// For every non-virtual pair the shape is one site, one body, one `bind_token`. A VIRTUAL generic
/// method is one site and N bodies, with which one runs decided by the RECEIVER -- III.4.2 says a
/// `callvirt` whose token is a `methodspec` chooses its body by the receiver's exact type and not by
/// the token. Binding it would be a bind that SUCCEEDS and answers the base's declaration.
///
/// So those rows are collected and handed to [`expand_virtual_rows`], which closes the set over the
/// OVERRIDE relation and plans one body per member of it. They reach the same emission loop below --
/// the bodies are ordinary duplicated bodies -- and differ in what happens after: no token bind, no
/// vtable slot, and instead a per-instantiation entry in the dispatch map of every type that must
/// reach each one ([`dispatch_virtual_sites`]).
///
/// **A vtable slot is not available to this, and that is structural rather than a preference.** A
/// frozen table cannot grow (`Module::vtable_entry` answers `None` past the frozen count, with no
/// fallback) and the REPL mutates a live `Module`, so a scheme that adds one slot per argument list
/// cannot be spelled here at all. The signature map can take entries at any time, which is why the
/// arm is the signature-keyed one.
///
/// # What it deliberately leaves alone
///
/// A `MethodSpec` that already RESOLVES was bound by `bind_generic_calls` to a BCL intrinsic that
/// never sees `T` (`Array.Empty<T>`), and re-binding it to a duplicated body would be wrong twice
/// over -- there is no body, and the intrinsic is the right answer. Asking the module whether the
/// token resolves is what keeps this pass from having to know which names those are.
///
/// # Off without the `generics` capability, and that has to be here rather than upstream
///
/// `monomorphize` is called UNCONDITIONALLY; what the `generics` feature gates is the instantiation
/// SET, which becomes empty. That is enough to switch the TYPE axis off, because an empty set is a
/// pass with nothing to do -- but the method axis reads the `MethodSpec` table directly and would
/// carry on lowering, which is precisely the "a build without this capability REFUSES a generic
/// program rather than mis-running one" contract that feature's own documentation states.
#[cfg(feature = "generics")]
#[allow(clippy::too_many_arguments)]
fn lower_method_pairs<'pe>(
    module: &mut Module,
    assembly: &Assembly<'pe>,
    asm: u8,
    sources: &[DefinitionSource<'pe>],
    type_index: &TypeNameIndex,
    field_index: &FieldNameIndex,
    materialize: super::CilMaterializer<'pe>,
    instantiations: &[Instantiation],
    emitted: &[(usize, Emitted)],
    definition_methods: &BTreeMap<(usize, u32), Vec<DefMethod<'pe>>>,
    deferred: &[DeferredMethodSite],
    next_synthetic_row: &mut u32,
    lowering: &mut Lowering,
    explicit: &ExplicitIndex,
    same_names: &SameNames<'_, '_>,
    constructed_bases: &BTreeMap<TypeId, TypeId>,
) {
    let mut declaring_rows: Option<BTreeMap<u32, u32>> = None;

    let mut pairs: Vec<MethodPair> = Vec::new();
    let mut virtual_rows: Vec<(Token, u32, Vec<SigType>)> = Vec::new();
    let mut virtual_sites: Vec<VirtualSite> = Vec::new();
    for row in 1..=u32::from(u16::MAX) {
        let token = Token::new(METHOD_SPEC, row);
        let Some(definition) = assembly.method_spec_method(token) else {
            break;
        };
        if module.resolve(asm, token).is_some() {
            continue;
        }
        if construct::constructed(assembly, token).is_some() {
            continue;
        }
        if definition.table() != METHOD_DEF {
            lowering
                .refusals
                .push(Refusal::GenericMethodNotHere { token: token.0 });
            continue;
        }
        let Some(method) = assembly.method(definition.row()) else {
            lowering
                .refusals
                .push(Refusal::GenericMethodNotHere { token: token.0 });
            continue;
        };
        let Some(arguments) = assembly.method_spec_instantiation(token) else {
            lowering
                .refusals
                .push(Refusal::GenericMethodNotHere { token: token.0 });
            continue;
        };
        if arguments.iter().any(mentions_parameter) {
            lowering
                .refusals
                .push(Refusal::OpenMethodInstantiation { token: token.0 });
            continue;
        }
        if method.flags() & super::METHOD_VIRTUAL != 0 {
            virtual_rows.push((token, definition.row(), arguments));
            continue;
        }
        if let Some(existing) = pairs
            .iter_mut()
            .find(|pair| pair.def_row == definition.row() && pair.arguments == arguments)
        {
            existing.tokens.push(token);
            continue;
        }
        let rows = declaring_rows.get_or_insert_with(|| declaring_row_map(assembly));
        let declaring = rows
            .get(&definition.row())
            .and_then(|&type_row| definition_key(assembly, Token::new(TYPE_DEF, type_row)));
        let (Some(declaring), Some(name)) = (declaring, method.name()) else {
            lowering
                .refusals
                .push(Refusal::GenericMethodNotHere { token: token.0 });
            continue;
        };
        let Some(label) = method_pair_label(assembly, &declaring, name, &arguments) else {
            lowering
                .refusals
                .push(Refusal::OpenMethodInstantiation { token: token.0 });
            continue;
        };
        pairs.push(MethodPair {
            def_row: definition.row(),
            owner: None,
            arguments,
            label,
            tokens: alloc::vec![token],
        });
    }

    let mut deferred_targets: Vec<(Token, usize)> = Vec::new();
    for site in deferred {
        let Some(def_row) = site.def_row else {
            lowering.refusals.push(Refusal::NestedGenericMethodCall {
                owner: site.owner.clone(),
                token: site.token,
            });
            continue;
        };
        if let Some(position) = pairs
            .iter()
            .position(|pair| pair.def_row == def_row && pair.arguments == site.arguments)
        {
            deferred_targets.push((site.synthetic, position));
            continue;
        }
        let Some(method) = assembly.method(def_row) else {
            lowering.refusals.push(Refusal::NestedGenericMethodCall {
                owner: site.owner.clone(),
                token: site.token,
            });
            continue;
        };
        if method.flags() & super::METHOD_VIRTUAL != 0 {
            lowering.refusals.push(Refusal::VirtualGenericInDuplicatedBody {
                token: site.token,
                method: method.name().unwrap_or("").into(),
            });
            continue;
        }
        let rows = declaring_rows.get_or_insert_with(|| declaring_row_map(assembly));
        let label = rows
            .get(&def_row)
            .and_then(|&type_row| definition_key(assembly, Token::new(TYPE_DEF, type_row)))
            .zip(method.name())
            .and_then(|(declaring, name)| {
                method_pair_label(assembly, &declaring, name, &site.arguments)
            });
        let Some(label) = label else {
            lowering.refusals.push(Refusal::NestedGenericMethodCall {
                owner: site.owner.clone(),
                token: site.token,
            });
            continue;
        };
        deferred_targets.push((site.synthetic, pairs.len()));
        pairs.push(MethodPair {
            def_row,
            owner: None,
            arguments: site.arguments.clone(),
            label,
            tokens: Vec::new(),
        });
    }

    expand_virtual_rows(
        module,
        assembly,
        asm,
        sources,
        instantiations,
        emitted,
        constructed_bases,
        &virtual_rows,
        &mut declaring_rows,
        &mut pairs,
        &mut virtual_sites,
        lowering,
    );

    if pairs.is_empty() && virtual_sites.is_empty() {
        return;
    }

    let mut emitted_ids: Vec<Option<MethodId>> = alloc::vec![None; pairs.len()];

    let rows = declaring_rows.unwrap_or_default();
    for (position, pair) in pairs.iter().enumerate() {
        let Some(method) = assembly.method(pair.def_row) else {
            if let Some(token) = pair.tokens.first() {
                lowering
                    .refusals
                    .push(Refusal::GenericMethodNotHere { token: token.0 });
            }
            continue;
        };
        let Some(raw) = method.body_and_bytes().map(|(_, raw)| raw) else {
            lowering.refusals.push(Refusal::BodyUnreadable {
                instantiation: pair.label.clone(),
                method: method.name().unwrap_or("").into(),
            });
            continue;
        };
        let owner = pair.owner.map(|position| {
            let (index, entry) = &emitted[position];
            (instantiations[*index].arguments.as_slice(), entry)
        });
        let type_arguments: &[SigType] = owner.map_or(&[], |(arguments, _)| arguments);
        let layout = owner.map(|(_, entry)| OwnerLayout {
            def_row: entry.def_row,
            statics: &entry.own_static_slots,
            instance: &entry.own_field_slots,
            type_id: entry.type_id,
        });
        let Ok(plan) = plan_rewrite(assembly, raw, owner.map(|(_, entry)| entry.def_row)) else {
            lowering.refusals.push(Refusal::BodyUnreadable {
                instantiation: pair.label.clone(),
                method: method.name().unwrap_or("").into(),
            });
            continue;
        };
        let mut refused = false;
        let cil = if plan.is_empty() {
            materialize(raw)
        } else {
            let mut bytes = raw.to_vec();
            for site in &plan {
                let synthetic = Token::new(SYNTHETIC_TABLE, *next_synthetic_row);
                *next_synthetic_row += 1;
                match bind_open_token(
                    module,
                    assembly,
                    asm,
                    sources,
                    PROGRAM_SOURCE,
                    PROGRAM_SOURCE,
                    type_index,
                    field_index,
                    instantiations,
                    emitted,
                    definition_methods,
                    &pair.label,
                    type_arguments,
                    &pair.arguments,
                    layout,
                    site,
                    synthetic,
                    next_synthetic_row,
                    &mut Vec::new(),
                    explicit,
                    same_names,
                ) {
                    Ok(()) => {
                        let at = site.operand_at;
                        bytes[at..at + 4].copy_from_slice(&synthetic.0.to_le_bytes());
                    }
                    Err(refusal) => {
                        lowering.refusals.push(refusal);
                        refused = true;
                    }
                }
            }
            owned_cil(bytes)
        };
        if refused {
            continue;
        }
        let id = module.add_method(asm, cil, arg_count(&method));
        if !method.is_static() {
            module.mark_takes_this(id);
        }
        let generics = super::SlotGenerics {
            type_arguments,
            type_asm: asm,
            method_arguments: &pair.arguments,
            method_asm: asm,
        };
        let this_by_ref = rows
            .get(&pair.def_row)
            .and_then(|row| assembly.type_def(*row))
            .is_some_and(|type_def| super::this_is_managed_pointer(&type_def));
        let types = super::TypeSource { assembly, asm, type_offset: None, type_index: Some(type_index), references: &[] };
        super::record_slot_kinds(module, id, asm, &method, this_by_ref, generics, Some(types));
        emitted_ids[position] = Some(id);
        let declaring = owner.map(|(_, entry)| entry.type_id).or_else(|| {
            rows.get(&pair.def_row)
                .and_then(|&type_row| type_index_key(assembly, Token::new(TYPE_DEF, type_row)))
                .and_then(|key| type_index.get(&key).copied())
        });
        if let Some(type_id) = declaring {
            module.set_method_type(id, type_id);
        }
        #[cfg(feature = "debug-names")]
        module.set_method_debug(id, pair.label.clone(), Vec::new());
        for token in &pair.tokens {
            module.bind_token(asm, *token, id);
            module.clear_unlowered_generic(asm, *token);
        }
        for (synthetic, target) in &deferred_targets {
            if *target == position {
                module.bind_token(asm, *synthetic, id);
            }
        }
    }

    dispatch_virtual_sites(module, asm, &virtual_sites, &emitted_ids, lowering);
}

/// `MethodDef` rid -> the `TypeDef` row that declares it, over one assembly's whole method table.
///
/// One builder for both callers. It was written out twice, identically, which is the shape a new
/// case gets added to in one of them.
#[cfg(feature = "generics")]
fn declaring_row_map(assembly: &Assembly<'_>) -> BTreeMap<u32, u32> {
    let mut map = BTreeMap::new();
    let mut type_row = 0u32;
    for type_def in assembly.type_defs() {
        type_row += 1;
        for method in type_def.methods() {
            map.insert(method.rid(), type_row);
        }
    }
    map
}

/// One virtual generic call site, and the set of bodies a receiver may choose between at it.
///
/// # Why a site rather than a pair
///
/// Every other row this pass handles is one call site, one body, one bind. A virtual one is one call
/// site and N bodies -- the declaration's and every override's -- with which one runs decided by the
/// receiver. So the unit that has to succeed or fail TOGETHER is the site: binding a site whose
/// override failed to emit would dispatch a derived receiver to the base's body, which is the wrong
/// answer this axis exists to prevent, arriving through a partial success.
#[cfg(feature = "generics")]
struct VirtualSite {
    /// The `MethodSpec` token the call site names.
    ///
    /// **IT IS NEVER BOUND TO A BODY, AND THAT IS LOAD-BEARING RATHER THAN AN OMISSION.**
    /// `resolve_callvirt` tries the static target's vtable slot FIRST and falls back to the static
    /// target LAST, so a token bound to anything at all makes both of those reachable -- and the
    /// thing it would be bound to is the base's declaration, which is precisely the mis-bind. Left
    /// unbound, a dispatch that finds no key answers `None` and the interpreter traps
    /// `UnresolvedCall`. **The helpful fallback IS the failure mode.**
    token: Token,
    /// The method's name, for the refusal message.
    method: String,
    /// Each type that an object can be of, with the body that runs on one of it, by its place in the pair
    /// list ([`plan_receivers`]).
    receivers: Vec<(TypeId, usize)>,
    /// The key the call site and the lowered bodies share -- the declaration plus THIS site's type
    /// arguments, so `Tag<int>` and `Tag<string>` do not overwrite each other.
    ///
    /// When the named declaration's slot was introduced by a `new virtual` hiding an inherited
    /// method of the same signature, the key also names the type that introduced the slot. A call
    /// naming the hidden method and a call naming the hiding one are then two keys, because a type
    /// below both answers them with different bodies. For an interface's method it names the interface, for
    /// the same reason: a class can answer it with another body than its own method of that name, and two
    /// interfaces can declare one name and signature.
    key: String,
    /// `callvirt` is always on an instance: the parameters plus `this`.
    arg_count: u16,
}

/// The program's types that objects are of, and the constructed type that one of them is or inherits from.
#[cfg(feature = "generics")]
struct ObjectTypes<'a> {
    module: &'a Module,
    asm: u8,
    instantiations: &'a [Instantiation],
    emitted: &'a [(usize, Emitted)],
    /// The `TypeDef` rows of the program's generic types.
    generic: BTreeSet<u32>,
    /// The constructed base of each class that has one ([`inherit::constructed_bases`]).
    bases: &'a BTreeMap<TypeId, TypeId>,
}

#[cfg(feature = "generics")]
impl ObjectTypes<'_> {
    /// The types of the objects that the `TypeDef` row `row` stands for: the type itself, and for a generic
    /// one those that are constructed from it, because no object is of the open type.
    fn of(&self, row: u32) -> Vec<TypeId> {
        if self.generic.contains(&row) {
            let constructed = self.emitted.iter().filter(|(_, entry)| self.is_from(entry, row));
            return constructed.map(|(_, entry)| entry.type_id).collect();
        }
        self.module.type_id_of(self.asm, Token::new(TYPE_DEF, row)).into_iter().collect()
    }

    fn is_from(&self, entry: &Emitted, row: u32) -> bool {
        entry.source == PROGRAM_SOURCE && entry.def_row == row
    }

    /// The type constructed from the generic type at `row` that `type_id` is or inherits from, by its place
    /// among the emitted ones. `None` where there is none whose arguments this pass can read beside a call's.
    fn owner(&self, type_id: TypeId, row: u32) -> Option<usize> {
        let mut at = type_id;
        for _ in 0..self.module.type_count() {
            let found = self.emitted.iter().position(|(_, entry)| entry.type_id == at && self.is_from(entry, row));
            if let Some(position) = found {
                let want = &self.instantiations[self.emitted[position].0];
                let readable = want.world == PROGRAM_SOURCE || !want.arguments.iter().any(names_a_token);
                return readable.then_some(position);
            }
            at = self.bases.get(&at).copied().or_else(|| self.module.type_base(at))?;
        }
        None
    }
}

/// Plans the body that a call at `arguments` runs on an object of each type that `answers` tells of, and says
/// which: each type, with the place of its body in `pairs`. A body that no earlier call planned is added there.
///
/// **AN ANSWER IS ABOUT A DECLARATION, AND AN OBJECT IS OF A CONSTRUCTED TYPE.** What it says of `Derived<L>`
/// holds for `Derived<int>` and for `Derived<string>`, and each runs a body of its own, because the body can
/// name `L`.
#[cfg(feature = "generics")]
#[allow(clippy::too_many_arguments)]
fn plan_receivers(
    assembly: &Assembly<'_>,
    types: &ObjectTypes<'_>,
    declaring_rows: &BTreeMap<u32, u32>,
    answers: &[lamella_generics::Answer],
    arguments: &[SigType],
    pairs: &mut Vec<MethodPair>,
    token: Token,
    method: &str,
) -> Result<Vec<(TypeId, usize)>, Refusal> {
    let unreadable = || Refusal::VirtualGenericDeclarationUnreadable { token: token.0, method: method.into() };
    let not_planned = || Refusal::VirtualGenericBodyNotEmitted { token: token.0, method: method.into() };
    let mut receivers: Vec<(TypeId, usize)> = Vec::new();
    for answer in answers {
        let row = answer.method.1;
        let holder = declaring_rows.get(&row).copied().ok_or_else(unreadable)?;
        for type_id in types.of(answer.receiver.1) {
            let owner = if types.generic.contains(&holder) {
                Some(types.owner(type_id, holder).ok_or_else(not_planned)?)
            } else {
                None
            };
            let planned = pairs
                .iter()
                .position(|pair| pair.def_row == row && pair.owner == owner && pair.arguments == *arguments);
            let position = match planned {
                Some(position) => position,
                None => {
                    let declaring = match owner {
                        Some(owner) => Some(types.instantiations[types.emitted[owner].0].name.clone()),
                        None => definition_key(assembly, Token::new(TYPE_DEF, holder)),
                    };
                    let name = assembly.method(row).and_then(|declared| declared.name());
                    let label = declaring
                        .zip(name)
                        .and_then(|(declaring, name)| method_pair_label(assembly, &declaring, name, arguments))
                        .ok_or_else(unreadable)?;
                    pairs.push(MethodPair {
                        def_row: row,
                        owner,
                        arguments: arguments.to_vec(),
                        label,
                        tokens: Vec::new(),
                    });
                    pairs.len() - 1
                }
            };
            receivers.push((type_id, position));
        }
    }
    Ok(receivers)
}

/// Turns each virtual `MethodSpec` row into a set of bodies to emit and one [`VirtualSite`].
///
/// # The set is ASKED FOR, not read
///
/// `b.Tag<int>()` on a `Base b` emits ONE `MethodSpec` row, naming `Base::Tag`. The body that must
/// actually run when `b` holds a `Derived` is `Derived::Tag<int>`, and **nothing in the metadata
/// names it**. So the row is a seed, and [`lamella_generics::Program::answers`] says which method a
/// receiver of each type runs: the named one, an override of it, or what implements an interface's.
/// The bodies and what runs on each type come from that one answer, so no body is lowered that no type runs.
///
/// A method that runs in the place of the named one and stands in another assembly refuses the site: this
/// pass has the program's own code alone.
#[cfg(feature = "generics")]
#[allow(clippy::too_many_arguments)]
fn expand_virtual_rows<'pe>(
    module: &Module,
    assembly: &Assembly<'pe>,
    asm: u8,
    sources: &[DefinitionSource<'pe>],
    instantiations: &[Instantiation],
    emitted: &[(usize, Emitted)],
    constructed_bases: &BTreeMap<TypeId, TypeId>,
    virtual_rows: &[(Token, u32, Vec<SigType>)],
    declaring_rows: &mut Option<BTreeMap<u32, u32>>,
    pairs: &mut Vec<MethodPair>,
    virtual_sites: &mut Vec<VirtualSite>,
    lowering: &mut Lowering,
) {
    if virtual_rows.is_empty() {
        return;
    }
    let assemblies: Vec<Assembly<'pe>> = sources
        .iter()
        .map(|source| source.assembly.clone())
        .collect();
    let walk = lamella_generics::Program::new(&assemblies);
    let rows = declaring_rows.get_or_insert_with(|| declaring_row_map(assembly));
    let types = ObjectTypes {
        module,
        asm,
        instantiations,
        emitted,
        generic: super::generic_definition_rows(assembly),
        bases: constructed_bases,
    };

    for (token, def_row, arguments) in virtual_rows {
        let Some(method) = assembly.method(*def_row) else {
            lowering
                .refusals
                .push(Refusal::GenericMethodNotHere { token: token.0 });
            continue;
        };
        let name: String = method.name().unwrap_or("").into();
        let declaring = rows
            .get(def_row)
            .and_then(|&type_row| definition_key(assembly, Token::new(TYPE_DEF, type_row)));
        let (Some(declaring), Some(signature)) = (declaring, method.signature()) else {
            lowering.refusals.push(Refusal::VirtualGenericDeclarationUnreadable {
                token: token.0,
                method: name,
            });
            continue;
        };
        let seed = lamella_generics::MethodPair {
            declaring: declaring.as_str().into(),
            method: name.as_str().into(),
            parameters: signature.parameters.clone(),
            arity: signature.generic_param_count,
            arguments: arguments.clone(),
        };
        let mut answers = walk.answers((PROGRAM_SOURCE, *def_row));
        if answers.iter().any(|answer| answer.method.0 != PROGRAM_SOURCE) {
            lowering.refusals.push(Refusal::VirtualGenericOverrideNotInThisProgram {
                token: token.0,
                method: name,
            });
            continue;
        }
        let has_body = |row: u32| {
            assembly.method(row).is_some_and(|declared| declared.body_and_bytes().is_some())
        };
        answers.retain(|answer| answer.receiver.0 == PROGRAM_SOURCE && has_body(answer.method.1));
        let on_interface = walk.is_interface(&declaring).unwrap_or(false);
        if on_interface && walk.is_left_to_an_interface((PROGRAM_SOURCE, *def_row)) {
            lowering.refusals.push(Refusal::VirtualGenericLeftToAnInterface { token: token.0, method: name });
            continue;
        }
        let receivers = match plan_receivers(assembly, &types, rows, &answers, arguments, pairs, *token, &name) {
            Ok(receivers) => receivers,
            Err(refusal) => {
                lowering.refusals.push(refusal);
                continue;
            }
        };
        let mut key = super::sig_encode(
            assembly,
            &name,
            &signature.parameters,
            signature.generic_param_count,
            arguments,
        );
        if on_interface {
            key.push('@');
            key.push_str(&declaring);
        } else if let Some(slot) = walk.virtual_slot(&seed)
            && slot.hides_inherited
        {
            key.push('@');
            key.push_str(&slot.introduced_by);
        }
        virtual_sites.push(VirtualSite {
            token: *token,
            key,
            arg_count: arg_count(&method),
            method: name,
            receivers,
        });
    }
}

/// Puts each site's lowered bodies in the dispatch maps of the types that must reach them, and binds
/// the call site to the key they share.
///
/// # The three things it must NOT do, each of which succeeds and is wrong
///
/// - **Bind the `MethodSpec` token.** See [`VirtualSite::token`].
/// - **Give a lowered body a vtable slot.** `resolve_callvirt` checks `method_slot` before it
///   reaches the key, so a slot would restore token-order dispatch over the top of this.
/// - **Replace a type's map.** `set_sig_methods` writes the whole map; these entries go BESIDE what
///   the load put there, which is what [`Module::add_sig_method`] is for. Where the loader writes a
///   map anew afterwards, it puts them back ([`Lowering::answer_generic_calls`]).
///
/// # What a gap looks like
///
/// A type that should dispatch here and that no answer tells of is NOT detectable from this side -- it
/// surfaces as `UnresolvedCall` at the call site, which is loud and late. The one outcome that cannot
/// occur is the silent one: with the token unbound there is no body for a miss to fall back to.
///
/// **MEASURED, NOT ARGUED.** With the overrides' bodies left out of the set and nothing
/// else touched, `generic-method-virtual-program` traps `UnresolvedCall` on the `MethodSpec` --
/// **it does not answer 10.** That is the whole claim: the mis-bind this axis exists to prevent is
/// not merely absent, it is unreachable, because the route to it (the token's own binding) does not
/// exist for a virtual site.
#[cfg(feature = "generics")]
fn dispatch_virtual_sites(
    module: &mut Module,
    asm: u8,
    sites: &[VirtualSite],
    emitted_ids: &[Option<MethodId>],
    lowering: &mut Lowering,
) {
    for site in sites {
        let bodies: Option<Vec<(TypeId, MethodId)>> = site
            .receivers
            .iter()
            .map(|&(type_id, position)| Some((type_id, emitted_ids.get(position).copied().flatten()?)))
            .collect();
        let Some(bodies) = bodies else {
            lowering.refusals.push(Refusal::VirtualGenericBodyNotEmitted {
                token: site.token.0,
                method: site.method.clone(),
            });
            continue;
        };
        for &(type_id, body) in &bodies {
            module.add_sig_method(type_id, &site.key, body);
        }
        lowering.generic_answers.push((site.key.clone(), bodies));
        module.bind_call_target(asm, site.token, site.key.clone(), site.arg_count);
        module.clear_unlowered_generic(asm, site.token);
    }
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
        });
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

/// A generic CALL found inside a duplicated body, whose arguments the ENCLOSING instantiation has
/// just closed -- recorded in phase 3 and bound in phase 6.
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
/// The token in the copied body is already rewritten to `synthetic`; all that is outstanding is what
/// `synthetic` resolves to. **A site recorded here and never bound is a body naming a token that
/// resolves to nothing**, which the bake refuses -- so the failure mode of a missed one is loud.
///
/// Without the `generics` capability the instantiation set is empty, so no body is ever copied, so
/// nothing is ever recorded here and `lower_method_pairs` is a no-op -- every field is written by
/// code that cannot run and read by code that is compiled out.
#[cfg_attr(not(feature = "generics"), allow(dead_code))]
struct DeferredMethodSite {
    /// The synthetic token the copied body now names.
    synthetic: Token,
    /// The `MethodSpec` token as the definition wrote it, for refusals.
    token: u32,
    /// The pair whose body named it.
    owner: String,
    /// The generic method's `MethodDef` row, if it is one of this assembly's.
    def_row: Option<u32>,
    /// The call-site arguments with the enclosing instantiation's substituted in -- CLOSED, or the
    /// site would not have been recorded.
    arguments: Vec<SigType>,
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
    instantiation_of_signature(written_in, sources, world, &open, arguments, instantiations, emitted, same_names)
        .map(|target| emitted[target].1.type_id)
}

/// The emitted instantiation that the signature `open`, written in the source `written_in`, names once
/// `arguments`, written in the source `world`, are in place, as its position in `emitted`.
#[cfg(feature = "generics")]
#[allow(clippy::too_many_arguments)]
fn instantiation_of_signature<'pe>(
    written_in: usize,
    sources: &[DefinitionSource<'pe>],
    world: usize,
    open: &SigType,
    arguments: &[SigType],
    instantiations: &[Instantiation],
    emitted: &[(usize, Emitted)],
    same_names: &SameNames<'_, '_>,
) -> Option<usize> {
    let assembly = &sources[written_in].assembly;
    let meaning = same_names.of_site(written_in, world, open, arguments, &[]);
    let spelled = spell_instantiation(assembly, &sources[world].assembly, open, arguments);
    let SigType::GenericInst {
        definition,
        arguments: closed,
    } = substitute(open, arguments)?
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
#[cfg(all(not(feature = "generics"), feature = "reflection"))]
#[allow(clippy::too_many_arguments)]
fn instantiation_of_signature<'pe>(
    _written_in: usize,
    _sources: &[DefinitionSource<'pe>],
    _world: usize,
    _open: &SigType,
    _arguments: &[SigType],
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
    if let Some(noted) = &explicit.noted {
        noted.borrow_mut().push(((entry.type_id, position), (asm, token)));
    }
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

/// Which bodies EXPLICITLY implement each interface member, for the types whose explicit
/// implementations the load walk's `bind_explicit_overrides` cannot register: every instantiation
/// this pass emitted, whose `MethodImpl` rows the walk recorded against the generic DEFINITION
/// only, and every non-generic type that implements a CONSTRUCTED generic interface, which a site
/// inside a duplicated generic body names through a token the walk never saw.
///
/// It is read at each site that names an interface member -- [`bind_member_call`] for a generic
/// interface's member, [`register_named_interface_sites`] for a non-generic one -- and each site
/// becomes an ordinary `Module::add_explicit_override` row under the site's own token, so dispatch
/// stays the single token probe the interpreter makes.
#[derive(Default)]
struct ExplicitIndex {
    members: BTreeMap<ImplementedMember, Vec<(TypeId, MethodId)>>,
    /// In a session, the sites bound to a generic interface's member, which a later submission's type can implement
    /// explicitly ([`SessionInstantiations`]). `None` for a whole program, whose types are all here.
    noted: Option<RefCell<Vec<MemberSite>>>,
}

/// A call site, by its assembly and token, of the member at a position of a closed generic interface.
type MemberSite = ((TypeId, usize), (u8, Token));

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

/// Registers each instantiation's explicit implementation of a NON-generic interface member under
/// every row, in every assembly, that names that member: each `MemberRef` whose parent is not a
/// `TypeSpec`, and the member's own `MethodDef` in the assembly that declares the interface.
///
/// The same rule `bind_explicit_overrides` applies within one assembly, extended across them,
/// because a program's `((IEnumerable)dictionary).GetEnumerator()` names the member through its own
/// `TypeRef` row while the corlib names it by `MethodDef`.
fn register_named_interface_sites<'pe>(
    module: &mut Module,
    sources: &[DefinitionSource<'pe>],
    explicit: &ExplicitIndex,
) {
    let names: BTreeSet<&str> = explicit
        .members
        .keys()
        .filter_map(|member| match member {
            ImplementedMember::Named(identity) => identity.split('|').nth(1),
            ImplementedMember::Instantiated(..) => None,
        })
        .collect();
    if names.is_empty() {
        return;
    }
    for source in sources {
        let assembly = &source.assembly;
        for row in 1..=u32::from(u16::MAX) {
            let Some(member) = assembly.member_ref(row) else {
                break;
            };
            if member.parent().table() == TYPE_SPEC
                || !member.name().is_some_and(|name| names.contains(name))
            {
                continue;
            }
            let Some(identity) = super::member_ref_row_identity(assembly, &member) else {
                continue;
            };
            for &(implementer, body) in explicit.implementers(&ImplementedMember::Named(identity)) {
                module.add_explicit_override(source.asm, implementer, Token::new(MEMBER_REF, row), body);
            }
        }
        for type_def in assembly.type_defs().filter(|type_def| type_def.is_interface()) {
            for method in type_def.methods() {
                if !method.name().is_some_and(|name| names.contains(name)) {
                    continue;
                }
                let identity = super::method_identity_on(assembly, type_def.token(), method.token());
                let Some(identity) = identity else {
                    continue;
                };
                for &(implementer, body) in explicit.implementers(&ImplementedMember::Named(identity)) {
                    module.add_explicit_override(source.asm, implementer, method.token(), body);
                }
            }
        }
    }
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

/// The canonical name of `open` instantiated with `arguments`, with the two sides read against the
/// assemblies they were actually written in -- the definition against `definition_assembly`, every
/// argument against `argument_assembly`. `None` without the `generics` capability, or when either
/// side does not decode (a method type parameter, most often).
#[cfg(feature = "generics")]
fn spell_instantiation<'pe>(
    definition_assembly: &Assembly<'pe>,
    argument_assembly: &Assembly<'pe>,
    open: &SigType,
    arguments: &[SigType],
) -> Option<String> {
    lamella_generics::spell_sig_across(definition_assembly, argument_assembly, open, arguments)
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
    deferred: &mut Vec<DeferredMethodSite>,
    explicit: &ExplicitIndex,
    same_names: &SameNames<'_, '_>,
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
        METHOD_SPEC if !method_arguments.is_empty() => Err(Refusal::NestedGenericMethodCall {
            owner: owner.into(),
            token: site.token.0,
        }),
        METHOD_SPEC if owner_source != PROGRAM_SOURCE || world != PROGRAM_SOURCE => {
            Err(Refusal::MethodSpecFromAnotherAssembly {
                owner: owner.into(),
                token: site.token.0,
            })
        }
        METHOD_SPEC => {
            let arguments = assembly
                .method_spec_instantiation(site.token)
                .ok_or_else(unbound)?
                .iter()
                .map(|argument| substitute_with(argument, type_arguments, method_arguments))
                .collect::<Option<Vec<_>>>()
                .ok_or_else(|| Refusal::MethodTypeParameter {
                    instantiation: owner.into(),
                    token: site.token.0,
                })?;
            if arguments.iter().any(mentions_parameter) {
                return Err(Refusal::OpenMethodInstantiation { token: site.token.0 });
            }
            let definition = assembly.method_spec_method(site.token).ok_or_else(unbound)?;
            deferred.push(DeferredMethodSite {
                synthetic,
                token: site.token.0,
                owner: owner.into(),
                def_row: (definition.table() == METHOD_DEF).then(|| definition.row()),
                arguments,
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
            let spelled = spell_instantiation(
                assembly,
                &sources[world].assembly,
                &parent_sig,
                type_arguments,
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

    module.bind_cast_elem(site_asm, synthetic, cast_elem_of_sig(asm, substituted));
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
            let target = &instantiations[*target_index];
            let target_asm = sources[target.world].asm;
            if let Some(shape) = vector_interface_shape(target_asm, &target.definition, &target.arguments) {
                for argument in &target.arguments {
                    super::bind_signature_elements(
                        &sources[target.world].assembly,
                        module,
                        target_asm,
                        type_index,
                        argument,
                    );
                }
                module.bind_cast_elem(site_asm, synthetic, shape);
            }
            Ok(())
        }
        SigType::Class(token) | SigType::ValueType(token) => {
            let name = assembly.type_token_name(*token).ok_or_else(unbound)?;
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

/// The cast shape of a type test whose target is a routed vector interface at one element type --
/// [`VECTOR_INTERFACES`] -- as `CastElem::VectorInterface` over the element's shape, the tokens in
/// `arguments` read in assembly `asm`; `None` for any other instantiation, which a test compares by
/// its type.
fn vector_interface_shape(asm: u8, definition: &str, arguments: &[SigType]) -> Option<lamella_cil_runtime::CastElem> {
    match arguments {
        [element] if is_vector_interface(definition) => Some(lamella_cil_runtime::CastElem::VectorInterface(
            Box::new(cast_elem_of_sig(asm, element)),
        )),
        _ => None,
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
/// `castclass` / `isinst` / `ldtoken` / `box` of `Pair<int,string>` reaches the type this pass made.
#[allow(clippy::too_many_arguments)]
fn bind_closed_type_specs<'pe>(
    module: &mut Module,
    assembly: &Assembly<'pe>,
    asm: u8,
    world: usize,
    instantiations: &[Instantiation],
    emitted: &[(usize, Emitted)],
    same_names: &SameNames<'_, '_>,
    lowering: &mut Lowering,
) {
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
        let shape = match vector_interface_shape(asm, &instantiations[*index].definition, arguments) {
            Some(shape) => shape,
            None => lamella_cil_runtime::CastElem::Named(lamella_cil_runtime::module::asm_key(asm, token.0)),
        };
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
