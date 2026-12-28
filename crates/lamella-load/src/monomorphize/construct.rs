//! What a call of `System.Activator.CreateInstance<T>()` runs, which is also what `new T()` compiles to
//! (ECMA-334 4th ed 14.5.10.1). The class library of ECMA-335 6th ed has no `Activator`, so what the call answers for each
//! kind of `T` is .NET's answer.
//!
//! What the call does depends on `T` alone, so each closed call is bound to a method made for its `T`:
//! - for a class with a public constructor without parameters, and for a value type that declares one, a copy
//!   of the class library's `Activator.Construct`, with `T`'s constructor in the place of `Object`'s. What
//!   surrounds the construction, such as .NET's `TargetInvocationException` around an exception that the
//!   constructor throws, is therefore written once, in C#;
//! - for every other value type, a body that returns the type's zero;
//! - for a type that nothing can make, such as an interface, a copy of `Activator.Refuse`, which throws, or of
//!   `Activator.RefuseDelegate`, with .NET's message for `T` in the place of the template's.

use alloc::string::String;
use alloc::vec::Vec;

use lamella_cil::Opcode;
use lamella_cil_runtime::module::SlotKind;
use lamella_cil_runtime::{MethodId, Module};
use lamella_metadata::{Assembly, Method, SigType, TypeName};
use lamella_token::Token;

use super::super::{
    slot_kind, SlotGenerics, TypeSource, MEMBER_REF, METHOD_DEF, METHOD_SPEC, TYPE_DEF,
};
use super::{
    bind_type_operand, definition_key, find_instantiation_named, mentions_parameter, owned_cil,
    substitute_with, substituted_is_an_argument, DeclaredType, DefinitionSource, Emitted, Instantiation,
    OpenSite, Refusal, SameNames, TypeNameIndex, SYNTHETIC_TABLE,
};

/// The class library's type that declares `CreateInstance<T>` and the templates of what its calls run.
const ACTIVATOR: TypeName<'static> = TypeName { namespace: "System", name: "Activator" };

/// The templates: what makes a `T` by its constructor, what refuses one that nothing can make, and what refuses a
/// delegate type, for which .NET throws another exception.
const CONSTRUCT: &str = "Construct";
const REFUSE: &str = "Refuse";
const REFUSE_DELEGATE: &str = "RefuseDelegate";

/// Where a type's members say who may use them (ECMA-335 6th ed II.23.1.10), and the value for everyone.
const MEMBER_ACCESS: u32 = 0x0007;
const PUBLIC: u32 = 0x0006;

/// The `T` that the `MethodSpec` row `token` of `assembly` makes, when the row is a call of
/// `Activator.CreateInstance<T>()`; it can still mention a type parameter of the body it stands in.
pub(crate) fn constructed(assembly: &Assembly<'_>, token: Token) -> Option<SigType> {
    let method = assembly.method_spec_method(token)?;
    let is_the_call = match method.table() {
        MEMBER_REF => {
            let member = assembly.member_ref(method.row())?;
            member.name() == Some("CreateInstance")
                && assembly.type_token_name(member.parent()) == Some(ACTIVATOR)
                && member.method_signature().is_some_and(|signature| signature.parameters.is_empty())
        }
        METHOD_DEF => {
            let named = assembly.method(method.row()).filter(|named| named.name() == Some("CreateInstance"))?;
            let declaring = assembly.method_def_owner(method)?.name()?;
            is_the_member(declaring, &named) && assembly.is_runtime_provided(method)
        }
        _ => false,
    };
    let mut arguments = is_the_call.then(|| assembly.method_spec_instantiation(token))??;
    if arguments.len() == 1 { arguments.pop() } else { None }
}

/// Whether `method`, which `declaring` declares, is `Activator.CreateInstance<T>()` itself. It is marked as the runtime's
/// own and has no intrinsic, and none is missing: a call of it runs the body made for its `T`, and a call that got none
/// raises, so no call answers with the placeholder.
pub(crate) fn is_the_member(declaring: TypeName<'_>, method: &Method<'_>) -> bool {
    declaring == ACTIVATOR
        && method.name() == Some("CreateInstance")
        && method
            .signature()
            .is_some_and(|signature| signature.generic_param_count == 1 && signature.parameters.is_empty())
}

/// Whether any code of `assembly` can call `Activator.CreateInstance<T>()`. A build without the `generics` capability
/// lowers no generic call, so it has no use for the answer.
pub(crate) fn constructs(assembly: &Assembly<'_>) -> bool {
    cfg!(feature = "generics")
        && (1..=u32::from(u16::MAX))
            .map(|row| Token::new(METHOD_SPEC, row))
            .take_while(|token| assembly.method_spec_method(*token).is_some())
            .any(|token| constructed(assembly, token).is_some())
}

/// The public constructor without parameters of the type that row `def_row` of `assembly` declares: its position
/// among the type's methods, and the method. `None` for an abstract type, an interface among them, which has no
/// instance of its own.
pub(crate) fn public_constructor<'pe>(assembly: &Assembly<'pe>, def_row: u32) -> Option<(usize, Method<'pe>)> {
    let declaring = assembly.type_def(def_row).filter(|declaring| !declaring.is_abstract())?;
    declaring
        .methods()
        .enumerate()
        .find(|(_, method)| method.flags() & MEMBER_ACCESS == PUBLIC && constructs_without_parameters(method))
}

/// Whether `method` is a constructor without parameters, whoever may use it.
fn constructs_without_parameters(method: &Method<'_>) -> bool {
    method.name() == Some(".ctor")
        && !method.is_static()
        && method.signature().is_some_and(|signature| signature.parameters.is_empty())
}

/// The class library's templates in `assembly`, the methods that a body made here is a copy of.
pub(crate) fn templates<'pe>(assembly: &Assembly<'pe>) -> Vec<Method<'pe>> {
    let is_one = |method: &Method<'pe>| {
        method.is_static() && matches!(method.name(), Some(CONSTRUCT | REFUSE | REFUSE_DELEGATE))
    };
    let activator = assembly.type_defs().find(|declared| declared.name() == Some(ACTIVATOR));
    activator.map_or_else(Vec::new, |activator| activator.methods().filter(is_one).collect())
}

/// What the lowering holds that a construction reads.
pub(super) struct Constructions<'a, 'pe> {
    pub(super) sources: &'a [DefinitionSource<'pe>],
    pub(super) type_index: &'a TypeNameIndex,
    pub(super) instantiations: &'a [Instantiation],
    pub(super) emitted: &'a [(usize, Emitted)],
    pub(super) same_names: &'a SameNames<'a, 'pe>,
}

/// The `T` of one call, closed.
pub(super) struct Made {
    /// The type.
    closed: SigType,
    /// The source whose tokens `closed` is written in; those of its type arguments are of `world`.
    written_in: usize,
    /// The source that wrote the type arguments of the body that the call stands in.
    world: usize,
    /// Its canonical name.
    name: Option<String>,
    /// Which declarations it means, where more than one assembly declares a name that it spells.
    meaning: Vec<DeclaredType>,
}

impl Made {
    /// Its canonical name, for a message.
    fn name(&self) -> &str {
        self.name.as_deref().unwrap_or("a type")
    }
}

/// What `T` is made by.
enum MadeBy {
    /// Its public constructor without parameters.
    Constructor { id: MethodId, value_type: bool },
    /// Nothing: a value type's zero.
    Zero,
    /// It cannot be made, for the reason that .NET gives.
    Nothing(Unmakeable),
}

/// Why nothing can make a `T`. Each has a message of its own, as .NET's call has.
enum Unmakeable {
    /// It has a constructor without parameters, which is not public.
    NotPublic,
    /// Another reason, in .NET's words.
    Because(&'static str),
    /// It is a delegate type, for which .NET throws an `ArgumentException`.
    Delegate,
}

impl Unmakeable {
    /// The template that throws for this reason, and the message for the type `name`.
    fn throws(&self, name: &str) -> (&'static str, String) {
        let because = |reason: &str| {
            alloc::format!("Cannot dynamically create an instance of type '{name}'. Reason: {reason}")
        };
        match self {
            Unmakeable::NotPublic => {
                (REFUSE, alloc::format!("No parameterless constructor defined for type '{name}'."))
            }
            Unmakeable::Because(reason) => (REFUSE, because(reason)),
            Unmakeable::Delegate => (REFUSE_DELEGATE, because(NOT_SUPPORTED)),
        }
    }
}

const NOT_SUPPORTED: &str = "Type is not supported.";

/// What the choice reads of a type that is declared somewhere.
struct Declared {
    interface: bool,
    abstract_type: bool,
    value_type: bool,
    delegate: bool,
    /// Its constructor without parameters.
    constructor: Constructor,
}

enum Constructor {
    Public(MethodId),
    NotPublic,
    None,
}

impl Declared {
    fn made_by(self) -> MadeBy {
        MadeBy::Nothing(match self.constructor {
            _ if self.interface => Unmakeable::Because("Cannot create an instance of an interface."),
            _ if self.abstract_type => Unmakeable::Because("Cannot create an abstract class."),
            Constructor::Public(id) => return MadeBy::Constructor { id, value_type: self.value_type },
            _ if self.value_type => return MadeBy::Zero,
            _ if self.delegate => Unmakeable::Delegate,
            Constructor::NotPublic => Unmakeable::NotPublic,
            Constructor::None => Unmakeable::Because("No parameterless constructor defined."),
        })
    }
}

impl<'pe> Constructions<'_, 'pe> {
    /// The `T` of a call that stands in a body which `sources[owner]` declares, where it is written `made`. The body is
    /// copied for `type_arguments` and `method_arguments`, which `sources[world]` wrote; for a call outside a generic
    /// body, both are empty. `None` where a type parameter is left.
    pub(super) fn made(
        &self,
        (owner, world): (usize, usize),
        made: &SigType,
        type_arguments: &[SigType],
        method_arguments: &[SigType],
    ) -> Option<Made> {
        let closed = substitute_with(made, type_arguments, method_arguments)
            .filter(|closed| !mentions_parameter(closed))?;
        #[cfg(feature = "generics")]
        let name = lamella_generics::spell_sig_across_with_methods(
            &self.sources[owner].assembly,
            &self.sources[world].assembly,
            made,
            type_arguments,
            method_arguments,
        );
        #[cfg(not(feature = "generics"))]
        let name = None;
        Some(Made {
            closed,
            written_in: if substituted_is_an_argument(made) { world } else { owner },
            world,
            name,
            meaning: self.same_names.of_site(owner, world, made, type_arguments, method_arguments),
        })
    }

    /// Binds `call`, the token of a call of `Activator.CreateInstance<T>()` in the token space `asm`, to a method
    /// that makes a `T`, or that throws where nothing can make one. `made` is that `T`, and `owner` names the code
    /// that holds the call. A token this needs is a new row from `next_row` on.
    pub(super) fn bind(
        &self,
        module: &mut Module,
        made: &Made,
        owner: &str,
        asm: u8,
        call: Token,
        next_row: &mut u32,
    ) -> Result<(), Refusal> {
        let no_template = || Refusal::UnboundAfterSubstitution { instantiation: owner.into(), token: call.0 };
        let id = match self.made_by(module, made, owner, call)? {
            MadeBy::Constructor { id, value_type } => {
                self.construction(module, made, id, value_type, next_row).ok_or_else(no_template)?
            }
            MadeBy::Zero => self.zero(module, made, owner, asm, call, next_row)?,
            MadeBy::Nothing(why) => self.refusal(module, &why, made.name(), next_row).ok_or_else(no_template)?,
        };
        #[cfg(feature = "debug-names")]
        module.set_method_debug(id, alloc::format!("System.Activator.CreateInstance<{}>", made.name()), Vec::new());
        module.bind_token(asm, call, id);
        module.clear_unlowered_generic(asm, call);
        Ok(())
    }

    fn made_by(&self, module: &Module, made: &Made, owner: &str, call: Token) -> Result<MadeBy, Refusal> {
        let unbound = || Refusal::UnboundAfterSubstitution { instantiation: owner.into(), token: call.0 };
        let assembly = &self.sources[made.written_in].assembly;
        match &made.closed {
            SigType::Class(token) | SigType::ValueType(token) => match self.declaration_of(made.written_in, *token) {
                Some((source, def_row)) => self
                    .made_by_declaration(source, def_row, |_, constructor| {
                        module.resolve(self.sources[source].asm, constructor.token())
                    })
                    .ok_or_else(unbound),
                None => self.made_by_record(module, assembly, *token).ok_or_else(unbound),
            },
            SigType::Object => {
                let (source, def_row) =
                    self.declared(TypeName { namespace: "System", name: "Object" }).ok_or_else(unbound)?;
                self.made_by_declaration(source, def_row, |_, constructor| {
                    module.resolve(self.sources[source].asm, constructor.token())
                })
                .ok_or_else(unbound)
            }
            SigType::GenericInst { definition, arguments } => {
                let (SigType::Class(token) | SigType::ValueType(token)) = definition.as_ref() else {
                    return Err(unbound());
                };
                let name = definition_key(assembly, *token).ok_or_else(unbound)?;
                let position = find_instantiation_named(
                    self.instantiations,
                    self.emitted,
                    &name,
                    arguments,
                    made.world,
                    made.name.as_deref(),
                    &made.meaning,
                )
                .map_err(|miss| miss.refusal(owner, name.clone(), self.instantiations, self.emitted))?;
                let entry = &self.emitted[position].1;
                self.made_by_declaration(entry.source, entry.def_row, |position, _| {
                    entry.methods.get(position).copied().flatten()
                })
                .ok_or_else(unbound)
            }
            SigType::R4 | SigType::R8 if !cfg!(feature = "float") => {
                Err(Refusal::NoFloatingPoint { instantiation: owner.into(), wanted: made.name().into() })
            }
            SigType::Boolean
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
            | SigType::UIntPtr => Ok(MadeBy::Zero),
            SigType::String => {
                Ok(MadeBy::Nothing(Unmakeable::Because("Uninitialized Strings cannot be created.")))
            }
            // An array.
            _ => Ok(MadeBy::Nothing(Unmakeable::Because(NOT_SUPPORTED))),
        }
    }

    /// What makes the type declared at row `def_row` of `sources[source]`. `id_of` answers the method that the
    /// module holds for the constructor, given its position in the declaration; `None` where the module holds none.
    fn made_by_declaration(
        &self,
        source: usize,
        def_row: u32,
        id_of: impl FnOnce(usize, &Method<'pe>) -> Option<MethodId>,
    ) -> Option<MadeBy> {
        let assembly = &self.sources[source].assembly;
        let declared = assembly.type_def(def_row)?;
        let constructor = match public_constructor(assembly, def_row) {
            Some((position, constructor)) => Constructor::Public(id_of(position, &constructor)?),
            None if declared.methods().any(|method| constructs_without_parameters(&method)) => Constructor::NotPublic,
            None => Constructor::None,
        };
        let made_by = Declared {
            interface: declared.is_interface(),
            abstract_type: declared.is_abstract(),
            value_type: declared.is_value_type() && !super::is_special_reference_base(declared.name()),
            delegate: declared.is_delegate(),
            constructor,
        };
        Some(made_by.made_by())
    }

    /// What makes the type that `token` of `assembly` names and no source declares: a type that an earlier submission of
    /// a REPL session declared, which the session holds loaded and not as metadata. What reflection reads of it answers.
    #[cfg(feature = "reflection")]
    fn made_by_record(&self, module: &Module, assembly: &Assembly<'pe>, token: Token) -> Option<MadeBy> {
        let type_id = *self.type_index.get(&super::type_index_key(assembly, token)?)?;
        let handle = module.type_handle_of(type_id)?;
        let kind = module.reflect_type(handle)?;
        let has_one = || module.type_ctors_list(handle).iter().any(|&(_, parameters)| parameters == 0);
        let base = module.reflect_type(kind.base_handle);
        let made_by = Declared {
            interface: kind.is_interface,
            abstract_type: kind.is_abstract,
            value_type: kind.is_value_type,
            delegate: base.is_some_and(|base| base.full_name == "System.MulticastDelegate"),
            constructor: match module.type_ctor(handle) {
                Some(id) => Constructor::Public(id),
                None if has_one() => Constructor::NotPublic,
                None => Constructor::None,
            },
        };
        Some(made_by.made_by())
    }

    /// Without the reflection tables nothing says what makes such a type, and the call stays refused by its name.
    #[cfg(not(feature = "reflection"))]
    fn made_by_record(&self, _module: &Module, _assembly: &Assembly<'pe>, _token: Token) -> Option<MadeBy> {
        None
    }

    /// The declaration of the type that `token`, written in `sources[world]`, names.
    fn declaration_of(&self, world: usize, token: Token) -> Option<DeclaredType> {
        if token.table() == TYPE_DEF {
            return Some((world, token.row()));
        }
        let assembly = &self.sources[world].assembly;
        let name = definition_key(assembly, token)?;
        if let Some(declarers) = self.same_names.declared.get(&name) {
            return Some(self.same_names.declared_by(world, token, declarers));
        }
        let simple = assembly.type_token_name(token)?.name;
        self.sources.iter().enumerate().find_map(|(position, source)| {
            let mut declared = source.assembly.type_defs();
            let row = declared.position(|declared| {
                declared.name().is_some_and(|own| own.name == simple)
                    && definition_key(&source.assembly, declared.token()).as_deref() == Some(name.as_str())
            })?;
            Some((position, u32::try_from(row).ok()? + 1))
        })
    }

    /// The declaration of the top-level type `name`, in the first reference that has one, or else in the program: a
    /// class library loaded alone is its own program.
    fn declared(&self, name: TypeName<'_>) -> Option<DeclaredType> {
        let sources = || self.sources.iter().enumerate();
        sources().skip(1).chain(sources().take(1)).find_map(|(position, source)| {
            let row = source.assembly.type_defs().position(|declared| declared.name() == Some(name))?;
            Some((position, u32::try_from(row).ok()? + 1))
        })
    }

    /// The class library's template `name`, with the source that declares it.
    fn template(&self, name: &str) -> Option<(&DefinitionSource<'pe>, Method<'pe>)> {
        self.sources.iter().find_map(|source| {
            Some((source, templates(&source.assembly).into_iter().find(|template| template.name() == Some(name))?))
        })
    }

    /// A copy of the class library's `Activator.Construct` that runs `constructor` where the template runs
    /// `Object`'s. `None` when no source declares the template, or when its body is not the one this expects.
    fn construction(
        &self,
        module: &mut Module,
        made: &Made,
        constructor: MethodId,
        value_type: bool,
        next_row: &mut u32,
    ) -> Option<MethodId> {
        let (library, template) = self.template(CONSTRUCT)?;
        let (id, operand) = copy(module, library, &template, the_construction_of_an_object, next_row)?;
        module.bind_token(library.asm, operand, constructor);
        if value_type {
            module.mark_value_type_ctor(library.asm, operand);
        }
        let made_slot = self.slot(module, made);
        let in_library = |sig: &SigType| {
            let types = self.types_of(library);
            slot_kind(module, library.asm, sig, SlotGenerics::default(), Some(types))
        };
        let locals: Vec<SlotKind> = template
            .local_variable_slots()
            .iter()
            .map(|local| if value_type && local.ty == SigType::Object { made_slot } else { in_library(&local.ty) })
            .collect();
        module.set_method_slot_kinds(id, &[], &locals);
        Some(id)
    }

    /// A copy of the class library's method that throws for the reason `why`, with the message for the type `name`.
    fn refusal(&self, module: &mut Module, why: &Unmakeable, name: &str, next_row: &mut u32) -> Option<MethodId> {
        let (template, message) = why.throws(name);
        let (library, template) = self.template(template)?;
        let (id, operand) = copy(module, library, &template, the_message, next_row)?;
        module.bind_string(library.asm, operand, &message.encode_utf16().collect::<Vec<u16>>());
        Some(id)
    }

    /// A method that returns the zero of the value type `made`: `initobj` on a local, and the local.
    fn zero(
        &self,
        module: &mut Module,
        made: &Made,
        owner: &str,
        asm: u8,
        call: Token,
        next_row: &mut u32,
    ) -> Result<MethodId, Refusal> {
        const TINY_TEN_BYTES: u8 = (10 << 2) | 0x02;
        const LDLOCA_S: u8 = 0x12;
        const INITOBJ: [u8; 2] = [0xFE, 0x15];
        const LDLOC_0: u8 = 0x06;
        const RET: u8 = 0x2A;
        let operand = Token::new(SYNTHETIC_TABLE, *next_row);
        *next_row += 1;
        bind_type_operand(
            module,
            next_row,
            &self.sources[made.written_in],
            asm,
            self.sources,
            made.world,
            made.name.as_deref(),
            &made.meaning,
            self.type_index,
            self.instantiations,
            self.emitted,
            owner,
            &OpenSite { operand_at: 0, token: call, opcode: Opcode::Initobj, caught: false },
            operand,
            &made.closed,
        )?;
        let mut body = Vec::with_capacity(11);
        body.extend_from_slice(&[TINY_TEN_BYTES, LDLOCA_S, 0]);
        body.extend_from_slice(&INITOBJ);
        body.extend_from_slice(&operand.0.to_le_bytes());
        body.extend_from_slice(&[LDLOC_0, RET]);
        let id = module.add_method(asm, owned_cil(body), 0);
        let kind = self.slot(module, made);
        module.set_method_slot_kinds(id, &[], &[kind]);
        Ok(id)
    }

    /// Where the kinds of the slots of code that `source` wrote are looked up.
    fn types_of<'s>(&'s self, source: &'s DefinitionSource<'pe>) -> TypeSource<'s, 'pe> {
        TypeSource {
            assembly: &source.assembly,
            asm: source.asm,
            type_offset: source.type_offset,
            type_index: Some(self.type_index),
            references: &[],
        }
    }

    /// The kind of a slot that holds a `made`.
    fn slot(&self, module: &Module, made: &Made) -> SlotKind {
        let source = &self.sources[made.written_in];
        slot_kind(module, source.asm, &made.closed, SlotGenerics::default(), Some(self.types_of(source)))
    }
}

/// Copies `template`, a static method without parameters that `library` declares, with a new token as the operand that
/// `operand_of` finds in the body. Answers the copy and the token, which the caller binds. `None` when the body is not the
/// one that `operand_of` expects.
fn copy(
    module: &mut Module,
    library: &DefinitionSource<'_>,
    template: &Method<'_>,
    operand_of: impl FnOnce(&Assembly<'_>, &[u8]) -> Option<usize>,
    next_row: &mut u32,
) -> Option<(MethodId, Token)> {
    let (_, raw) = template.body_and_bytes()?;
    let operand_at = operand_of(&library.assembly, raw)?;
    let operand = Token::new(SYNTHETIC_TABLE, *next_row);
    *next_row += 1;
    let mut bytes = raw.to_vec();
    bytes.get_mut(operand_at..operand_at + 4)?.copy_from_slice(&operand.0.to_le_bytes());
    Some((module.add_method(library.asm, owned_cil(bytes), 0), operand))
}

/// Where, in the raw body `raw` of `assembly`, the token of its one `new object()` stands. `None` when the body has
/// none or more than one.
fn the_construction_of_an_object(assembly: &Assembly<'_>, raw: &[u8]) -> Option<usize> {
    let object = TypeName { namespace: "System", name: "Object" };
    let makes_an_object = |token: Token| match token.table() {
        MEMBER_REF => assembly
            .member_ref(token.row())
            .is_some_and(|member| assembly.type_token_name(member.parent()) == Some(object)),
        METHOD_DEF => assembly
            .type_defs()
            .find(|declared| declared.name() == Some(object))
            .is_some_and(|declared| declared.methods().any(|method| method.token() == token)),
        _ => false,
    };
    the_only_operand(raw, |opcode, token| opcode == Opcode::Newobj && makes_an_object(token))
}

/// Where, in the raw body `raw`, the token of its one string literal stands. `None` when the body has none or more than
/// one.
fn the_message(_assembly: &Assembly<'_>, raw: &[u8]) -> Option<usize> {
    the_only_operand(raw, |opcode, _| opcode == Opcode::Ldstr)
}

/// Where, in the raw body `raw`, the token of the one instruction stands whose opcode and token `is_it` takes. `None` when
/// it takes none or more than one.
fn the_only_operand(raw: &[u8], is_it: impl Fn(Opcode, Token) -> bool) -> Option<usize> {
    let layout = lamella_cil::body::read_body_layout(raw).ok()?;
    let code = raw.get(layout.code_offset..layout.code_offset + layout.code_len)?;
    let (instructions, offsets) = lamella_cil::decode_with_offsets(code).ok()?;
    let mut found = None;
    for (index, instruction) in instructions.iter().enumerate() {
        let lamella_cil::Operand::Token(token) = instruction.operand else { continue };
        if !is_it(instruction.opcode, token) {
            continue;
        }
        let end = offsets.get(index + 1).map_or(layout.code_len, |next| *next as usize);
        if found.replace(layout.code_offset + end.checked_sub(4)?).is_some() {
            return None;
        }
    }
    found
}
