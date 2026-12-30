//! The generic METHODS of a lowering: a body for each generic method at each list of type arguments that a call names.
//!
//! A generic type gets its arguments from the instantiation that a program names. A generic method gets them from the call, a
//! `MethodSpec` row (ECMA-335 6th ed II.22.29), so one type can call one method at several lists, and each needs a body of its
//! own. A method that a generic type declares needs one for each constructed type too: `Box<int>.Beside<string>` and
//! `Box<string>.Beside<string>` read the fields of two types. So what gets a body is a method, the constructed type that
//! declares it where a generic type does, and the call's arguments ([`MethodPair`]).
//!
//! [`MethodAxis::lower`] goes from call to call. It begins with the calls in code that is not generic, whose arguments are closed
//! as they stand, and with those in the bodies that were copied for the constructed types. A body that it copies names further
//! calls, closed by the arguments that the copy is for, and this goes on until no copied body names a method without a body. A
//! method that instantiates itself without end is left out where the shared walk leaves it out
//! ([`lamella_generics::Program::is_cut`]), and the call that needs that body raises.
//!
//! It runs behind the types, because a call's arguments can mention the type parameters of the body that it stands in, and only
//! a copy of that body closes them.
//!
//! # A virtual method
//!
//! Which body a `callvirt` of a virtual method runs is for the receiver to say and not for the token (ECMA-335 6th ed III.4.2).
//! Such a call gets a key, which names the method and the call's arguments. Each type that an object can be of gets an entry
//! for the key in its dispatch map, with the body of the method that answers on that type ([`MethodAxis::receivers`]).
//!
//! It gets no slot in the types' tables of virtual methods. Such a table is frozen with the image and cannot grow, and a session
//! adds calls to a module that runs.
//!
//! **ONE MISSING BODY REFUSES THE WHOLE CALL.** A call that ran a base class's body on a derived object would be a wrong answer,
//! and a call that raises is not.

use alloc::collections::BTreeMap;
use alloc::string::String;
use alloc::vec::Vec;
use core::cell::OnceCell;

use lamella_cil_runtime::{MethodId, Module, TypeId};
use lamella_generics::{Program, RowAt, TypeAt};
use lamella_metadata::{Assembly, Method, SigType};
use lamella_token::Token;

use super::super::settle::type_of;
use super::super::{
    arg_count, encode_sig_type, extends_one, generic_definition_rows, record_slot_kinds, sig_encode, this_is_managed_pointer,
    CilMaterializer, SlotGenerics, TypeSource, MEMBER_REF, METHOD_DEF, METHOD_SPEC, METHOD_VIRTUAL, TYPE_DEF,
};
use super::{
    bind_arguments, bind_open_token, construct, definition_key, names_a_token, never_run_body, not_lowered, owned_cil, plan_rewrite, type_token_label,
    ClosedArguments, Declaring, DefMethod, DefinitionSource, Emitted, ExplicitIndex, FieldNameIndex, Instantiation, Lowering,
    MethodCall, OwnerLayout, Refusal, SameNames, TypeNameIndex, Worlds, PROGRAM_SOURCE, SYNTHETIC_TABLE,
};

/// The largest number of bodies that are planned. Only a method that instantiates itself without end in several ways at once
/// comes near it, because each way multiplies the others.
const MOST_PAIRS: usize = 1 << 14;

/// A generic method and the type arguments that it gets a body for.
struct MethodPair {
    /// The source that declares the method, by its place, and the method's `MethodDef` row there.
    method: RowAt,
    /// The constructed type that the body is for, by its place among the emitted ones, where a generic type declares the
    /// method: `Derived<int>` and `Derived<string>` each run a copy of their own.
    owner: Option<usize>,
    /// The arguments of `owner`, in the tokens that [`arguments`](Self::arguments) are in.
    type_arguments: Vec<SigType>,
    /// The call's arguments.
    arguments: ClosedArguments,
    /// What a message calls it: `Cell.Zero<System.Int32>`, `` Box`1[System.Int32].Beside<System.String> ``. Two overloads are
    /// called alike, so it is no identity.
    label: String,
}

/// The calls of one virtual method at one list of arguments, and the bodies that they can run.
struct VirtualSite {
    /// The method that the calls name, and the constructed type that declares it where a generic type does.
    method: RowAt,
    declaring: Option<usize>,
    arguments: ClosedArguments,
    /// The calls, by their places.
    calls: Vec<usize>,
    /// Each type that an object can be of, with the body that runs on one, by its place among the pairs.
    receivers: Vec<(TypeId, usize)>,
    /// The key that the calls and the entries of the types share: the method's name, the arguments and the declared parameters.
    ///
    /// The key names the declaring type too where a class below can answer two methods that it would else spell alike: where a
    /// `new virtual` method hides an inherited one, where an interface declares the method, and where a constructed type or a
    /// reference does.
    key: String,
    /// The parameters and `this`.
    arg_count: u16,
}

/// What the axis has planned so far.
#[derive(Default)]
struct Plan {
    pairs: Vec<MethodPair>,
    /// Each call that runs one body whatever its receiver is: the call and the body, by their places.
    direct: Vec<(usize, usize)>,
    sites: Vec<VirtualSite>,
}

impl Plan {
    fn pair_of(&self, method: RowAt, owner: Option<usize>, arguments: &ClosedArguments) -> Option<usize> {
        let is_it = |pair: &MethodPair| pair.method == method && pair.owner == owner && pair.arguments.same(arguments);
        self.pairs.iter().position(is_it)
    }
}

/// The rules of the shared crate, over the sources of the lowering. Each index has every type name of every assembly, so it is
/// made only for a program that asks something of it.
struct Rules<'r> {
    assemblies: &'r [Assembly<'r>],
    program: OnceCell<Program<'r>>,
    naming_each: OnceCell<Program<'r>>,
}

impl<'r> Rules<'r> {
    fn program(&self) -> &Program<'r> {
        self.program.get_or_init(|| Program::new(self.assemblies))
    }

    /// The program that calls each type by its assembly's name too, so that two types of one name are two.
    fn naming_each_assembly(&self) -> &Program<'r> {
        self.naming_each.get_or_init(|| Program::new(self.assemblies).naming_each_assembly())
    }
}

/// What the axis reads: the lowering's input, and the constructed types that it has made.
pub(super) struct MethodAxis<'a, 'pe> {
    pub(super) sources: &'a [DefinitionSource<'pe>],
    pub(super) type_index: &'a TypeNameIndex,
    pub(super) field_index: &'a FieldNameIndex,
    pub(super) materialize: CilMaterializer<'pe>,
    pub(super) instantiations: &'a [Instantiation],
    pub(super) emitted: &'a [(usize, Emitted)],
    pub(super) definition_methods: &'a BTreeMap<(usize, u32), Vec<DefMethod<'pe>>>,
    pub(super) explicit: &'a ExplicitIndex,
    pub(super) same_names: &'a SameNames<'a, 'pe>,
    pub(super) worlds: &'a Worlds<'a, 'pe>,
    /// The constructed base of each class that has one ([`super::inherit::constructed_bases`]).
    pub(super) constructed_bases: &'a BTreeMap<TypeId, TypeId>,
}

impl<'pe> MethodAxis<'_, 'pe> {
    /// Makes the bodies that the calls of generic methods need, and binds each call to what it runs. `deferred` are the calls in
    /// the bodies that were copied for the constructed types.
    ///
    /// The mark of a call ([`Module::mark_unlowered_generic`]) comes off after the call is bound and never before, so a bake
    /// refuses a program with a call that got nothing.
    pub(super) fn lower(
        &self,
        module: &mut Module,
        deferred: Vec<MethodCall>,
        next_synthetic_row: &mut u32,
        never_run: &mut Option<MethodId>,
        lowering: &mut Lowering,
    ) {
        let mut calls = self.calls_outside_generic_code(module, never_run, lowering);
        calls.extend(deferred);
        if calls.is_empty() {
            return;
        }
        let assemblies: Vec<Assembly<'_>> = self.sources.iter().map(|source| source.assembly).collect();
        let rules = Rules { assemblies: &assemblies, program: OnceCell::new(), naming_each: OnceCell::new() };
        let mut plan = Plan::default();
        let mut bodies: Vec<Option<MethodId>> = Vec::new();
        let mut refused: Vec<(usize, Refusal)> = Vec::new();
        let mut placed = 0;
        loop {
            if bodies.len() == plan.pairs.len() {
                let mut by_receiver: Vec<(usize, RowAt)> = Vec::new();
                for (at, call) in calls.iter().enumerate().skip(placed) {
                    match self.place(&rules, (at, call), &mut plan) {
                        Ok(Some(method)) => by_receiver.push((at, method)),
                        Ok(None) => {}
                        Err(refusal) => refused.push((at, refusal)),
                    }
                }
                placed = calls.len();
                for (at, method) in by_receiver {
                    if let Err(refusal) = self.dispatch(module, &rules, (at, &calls[at]), method, &mut plan) {
                        refused.push((at, refusal));
                    }
                }
                if bodies.len() == plan.pairs.len() {
                    break;
                }
            }
            let body = self.body_of(module, &plan.pairs[bodies.len()], next_synthetic_row, &mut calls, lowering);
            bodies.push(body);
        }

        let token_of = |call: usize| (self.sources[calls[call].written_in].asm, calls[call].token);
        for &(call, pair) in &plan.direct {
            if let Some(id) = bodies[pair] {
                let (asm, token) = token_of(call);
                module.bind_token(asm, token, id);
                module.clear_unlowered_generic(asm, token);
            }
        }
        for site in &plan.sites {
            let answers: Option<Vec<(TypeId, MethodId)>> =
                site.receivers.iter().map(|&(type_id, pair)| Some((type_id, bodies[pair]?))).collect();
            let Some(answers) = answers else {
                let refusal = |call: &usize| {
                    let (token, method) = (calls[*call].written, self.method_name(site.method));
                    (*call, Refusal::VirtualGenericBodyNotEmitted { token, method })
                };
                refused.extend(site.calls.iter().map(refusal));
                continue;
            };
            for &(type_id, body) in &answers {
                module.add_sig_method(type_id, &site.key, body);
            }
            lowering.generic_answers.push((site.key.clone(), answers));
            let own = plan.pair_of(site.method, site.declaring, &site.arguments).and_then(|pair| bodies[pair]);
            for &call in &site.calls {
                let (asm, token) = token_of(call);
                if let Some(own) = own {
                    module.bind_token(asm, token, own);
                }
                module.bind_call_target(asm, token, site.key.clone(), site.arg_count);
                module.clear_unlowered_generic(asm, token);
            }
        }

        for (call, refusal) in refused {
            self.mark(module, &calls[call], Some(&refusal));
            lowering.refusals.push(refusal);
        }
        for call in &calls {
            let asm = self.sources[call.written_in].asm;
            if module.resolve(asm, call.token).is_none() && module.call_target(asm, call.token).is_none() {
                let label = self.label_of(call);
                let because = lowering.refusals.iter().find(|refusal| refusal.concerns(&label));
                self.mark(module, call, because);
            }
        }
    }

    /// The calls of generic methods in code that is not generic, with their arguments as they stand: the program's, and those of each
    /// reference that the module holds code of. A call is there when some loaded body has it.
    ///
    /// A row that mentions a type parameter stands in a generic body. Each copy of that body has a call of its own in the row's
    /// place, and no call runs the body itself. But an image keeps it where a type's tables hold it, and a bake refuses a call
    /// without a target, so the row gets a body that no call runs.
    fn calls_outside_generic_code(
        &self,
        module: &mut Module,
        never_run: &mut Option<MethodId>,
        lowering: &mut Lowering,
    ) -> Vec<MethodCall> {
        let mut calls = Vec::new();
        for (written_in, source) in self.sources.iter().enumerate() {
            let (assembly, asm) = (&source.assembly, source.asm);
            for row in 1..=u32::from(u16::MAX) {
                let token = Token::new(METHOD_SPEC, row);
                let Some(definition) = assembly.method_spec_method(token) else {
                    break;
                };
                if !module.is_unlowered_generic(asm, token)
                    || module.resolve(asm, token).is_some()
                    || construct::constructed(assembly, token).is_some()
                {
                    continue;
                }
                let types = assembly.method_spec_instantiation(token);
                let is_open = types.as_ref().is_some_and(|types| types.iter().any(super::mentions_parameter));
                if is_open || Declaring::is_open(assembly, definition) {
                    let id = never_run_body(module, asm, never_run);
                    module.bind_token(asm, token, id);
                    module.clear_unlowered_generic(asm, token);
                    continue;
                }
                let arguments = types.and_then(|types| ClosedArguments::of(self.sources, self.same_names, written_in, types));
                let Some(arguments) = arguments else {
                    lowering.refusals.push(Refusal::OpenMethodInstantiation { token: token.0 });
                    continue;
                };
                let declaring = Declaring::of(
                    self.sources,
                    self.instantiations,
                    self.emitted,
                    self.same_names,
                    (written_in, written_in),
                    definition,
                    &[],
                    &[],
                );
                calls.push(MethodCall {
                    written_in,
                    token,
                    written: token.0,
                    within: None,
                    definition,
                    declaring,
                    arguments,
                    by_receiver: true,
                });
            }
        }
        calls
    }

    /// Gives a call its body, which is planned when no call before it named it. `Some` with the method that the call names where
    /// the receiver chooses the body ([`dispatch`](Self::dispatch)).
    fn place(&self, rules: &Rules<'_>, (at, call): (usize, &MethodCall), plan: &mut Plan) -> Result<Option<RowAt>, Refusal> {
        let not_here = || match &call.within {
            Some(owner) => Refusal::NestedGenericMethodCall { owner: owner.clone(), token: call.written },
            None => Refusal::GenericMethodNotHere { token: call.written },
        };
        let method = match call.definition.table() {
            METHOD_DEF => Some((call.written_in, call.definition.row())),
            MEMBER_REF => rules.program().method_named_by(call.written_in, call.definition),
            _ => None,
        };
        let method = method.ok_or_else(not_here)?;
        let declared = self.method(method).ok_or_else(not_here)?;
        if self.sources[method.0].assembly.is_runtime_provided(declared.token()) {
            return Err(not_here());
        }
        let declaring = match &call.declaring {
            Declaring::Plain => None,
            Declaring::Constructed(position) => Some(*position),
            Declaring::NotMade(wanted) => {
                let instantiation = call.within.clone().unwrap_or_else(|| self.label_of(call));
                return Err(Refusal::InstantiationNotInSet { instantiation, wanted: wanted.clone() });
            }
        };
        if declared.is_static() && declared.is_virtual() {
            return Err(Refusal::StaticVirtual { token: call.written, method: self.method_name(method) });
        }
        let by_receiver = call.by_receiver && declared.flags() & METHOD_VIRTUAL != 0;
        if !by_receiver && let Some(known) = plan.pair_of(method, declaring, &call.arguments) {
            plan.direct.push((at, known));
            return Ok(None);
        }
        if call.within.is_some() && (plan.pairs.len() >= MOST_PAIRS || self.is_cut(rules, method, &call.arguments)) {
            return Err(Refusal::MethodWithoutEnd { instantiation: self.label(method, declaring, &call.arguments) });
        }
        if by_receiver {
            return Ok(Some(method));
        }
        let pair = self.planned(plan, method, declaring, &call.arguments).ok_or_else(|| {
            let owner = call.within.clone().unwrap_or_else(|| self.label_of(call));
            Refusal::ArgumentsOfSeveralAssemblies { owner, token: call.written }
        })?;
        plan.direct.push((at, pair));
        Ok(None)
    }

    /// Whether the method is left out at these arguments for having no end.
    fn is_cut(&self, rules: &Rules<'_>, method: RowAt, arguments: &ClosedArguments) -> bool {
        if arguments.types.iter().all(|argument| nesting(argument) <= lamella_generics::CYCLE_DEPTH) {
            return false;
        }
        let program = rules.program();
        let named = arguments.types.iter().map(|argument| program.type_named(arguments.world, argument));
        named.collect::<Option<Vec<_>>>().is_none_or(|named| program.is_cut(method, &named))
    }

    /// The place of the body of `method` at `arguments`, for the constructed type `owner` where a generic type declares it. A body
    /// that no call before named is added. `None` where the two lists of arguments cannot be read in one assembly.
    fn planned(&self, plan: &mut Plan, method: RowAt, owner: Option<usize>, arguments: &ClosedArguments) -> Option<usize> {
        if let Some(known) = plan.pair_of(method, owner, arguments) {
            return Some(known);
        }
        let mut arguments = arguments.clone();
        let mut type_arguments = Vec::new();
        if let Some(want) = owner.map(|owner| &self.instantiations[self.emitted[owner].0]) {
            type_arguments.clone_from(&want.arguments);
            let (own, given) = (want.arguments.iter().any(names_a_token), arguments.types.iter().any(names_a_token));
            if want.world != arguments.world && own && given {
                let by_name = |world: usize, types: &[SigType]| {
                    let assembly = &self.sources[world].assembly;
                    types.iter().map(|argument| lamella_generics::sig_to_type_arg(assembly, argument).ok()).collect::<Option<Vec<_>>>()
                };
                let mut named = by_name(want.world, &want.arguments)?;
                named.extend(by_name(arguments.world, &arguments.types)?);
                let mut meaning = self.same_names.of_arguments(want.world, &want.arguments);
                meaning.extend_from_slice(&arguments.meaning);
                (arguments.world, type_arguments) = self.worlds.written(self.same_names, &named, &meaning)?;
                arguments.types = type_arguments.split_off(want.arguments.len());
            } else if own {
                arguments.world = want.world;
            }
        }
        let label = self.label(method, owner, &arguments);
        plan.pairs.push(MethodPair { method, owner, type_arguments, arguments, label });
        Some(plan.pairs.len() - 1)
    }

    /// Plans what a `callvirt` of the virtual method `method` runs on an object of each type, and the key that finds it.
    ///
    /// Nothing in the metadata names those bodies: `b.Tag<int>()` on a `Base` names `Base.Tag`, and what runs where `b` holds a
    /// `Derived` is `Derived.Tag<int>`.
    fn dispatch(
        &self,
        module: &Module,
        rules: &Rules<'_>,
        (at, call): (usize, &MethodCall),
        method: RowAt,
        plan: &mut Plan,
    ) -> Result<(), Refusal> {
        let declaring = match call.declaring {
            Declaring::Constructed(position) => Some(position),
            _ => None,
        };
        let is_it = |site: &&mut VirtualSite| {
            site.method == method && site.declaring == declaring && site.arguments.same(&call.arguments)
        };
        if let Some(known) = plan.sites.iter_mut().find(is_it) {
            known.calls.push(at);
            return Ok(());
        }
        let name = self.method_name(method);
        let unreadable = || Refusal::VirtualGenericDeclarationUnreadable { token: call.written, method: name.clone() };
        let declared = self.method(method).ok_or_else(unreadable)?;
        let signature = declared.signature().ok_or_else(unreadable)?;
        let declared_by = self.name_of_declaring(method, declaring).ok_or_else(unreadable)?;
        let assembly = &self.sources[method.0].assembly;
        let on_interface = self.holder(method).and_then(|row| assembly.type_def(row)).is_some_and(|holder| holder.is_interface());
        if on_interface && rules.program().is_left_to_an_interface(method) {
            return Err(Refusal::VirtualGenericLeftToAnInterface { token: call.written, method: name });
        }
        let mut receivers: Vec<(TypeId, usize)> = Vec::new();
        for (type_id, answer, owner) in self.receivers(module, rules, call, method, declaring)? {
            let pair = self.planned(plan, answer, owner, &call.arguments).ok_or_else(|| Refusal::VirtualGenericBodyNotEmitted {
                token: call.written,
                method: name.clone(),
            })?;
            receivers.push((type_id, pair));
        }

        let written = &self.sources[call.arguments.world].assembly;
        let mut key = sig_encode(written, &name, &[], signature.generic_param_count, &call.arguments.types);
        for parameter in &signature.parameters {
            key.push_str(&encode_sig_type(assembly, parameter));
            key.push(',');
        }
        let seed = || lamella_generics::MethodPair {
            declaring: declared_by.as_str().into(),
            method: name.as_str().into(),
            parameters: signature.parameters.clone(),
            arity: signature.generic_param_count,
            arguments: call.arguments.types.clone(),
        };
        let named = if on_interface || declaring.is_some() || method.0 != PROGRAM_SOURCE {
            Some(declared_by.clone())
        } else {
            rules.program().virtual_slot(&seed()).filter(|slot| slot.hides_inherited).map(|slot| String::from(slot.introduced_by))
        };
        if let Some(named) = named {
            key.push('@');
            key.push_str(&named);
        }
        plan.sites.push(VirtualSite {
            method,
            declaring,
            arguments: call.arguments.clone(),
            calls: alloc::vec![at],
            receivers,
            key,
            arg_count: arg_count(&declared),
        });
        Ok(())
    }

    /// Each type that an object can be of and on which something answers a call of `method`, with the method that does and, where a
    /// generic type declares that one, the constructed type that the object is or inherits from.
    ///
    /// **AN ANSWER IS ABOUT A DECLARATION, AND AN OBJECT IS OF A CONSTRUCTED TYPE.** What the rule says of `Derived<L>` holds for
    /// `Derived<int>` and for `Derived<string>`, and each runs a body of its own, because the body can name `L`. Where a
    /// constructed type declares `method` itself, the rule is asked for each type with its arguments in place: `Read<T>(A)` of
    /// `Basis<int>` and `Read<T>(int)` are one method to a class below it (ECMA-335 6th ed II.9.9).
    ///
    /// An object of a type that implements a variant interface at other arguments can be the receiver too. It runs what it has for
    /// those ([`Program::variants_of`]).
    fn receivers(
        &self,
        module: &Module,
        rules: &Rules<'_>,
        call: &MethodCall,
        method: RowAt,
        declaring: Option<usize>,
    ) -> Result<Vec<(TypeId, RowAt, Option<usize>)>, Refusal> {
        let unreadable = || Refusal::VirtualGenericDeclarationUnreadable { token: call.written, method: self.method_name(method) };
        let mut answers: Vec<(TypeId, RowAt)> = Vec::new();
        if let Some(declaring) = declaring {
            let program = rules.naming_each_assembly();
            let of = self.type_at(program, declaring).ok_or_else(unreadable)?;
            let of_type = self.emitted[declaring].1.type_id;
            let is_variant = program.is_variant(of.at);
            for (type_id, at, made) in self.objects(module) {
                let inherits = |class: &TypeId| *class == of_type || extends_one(module, *class, &|listed| listed == of_type);
                let is_of = self.line(module, type_id).iter().any(inherits);
                if !is_of && !is_variant {
                    continue;
                }
                let receiver = match made {
                    Some(made) => self.type_at(program, made).ok_or_else(unreadable)?,
                    None => TypeAt { at, arguments: Vec::new() },
                };
                let own = if is_of { program.answer_on(&receiver, &of, method) } else { None };
                let variants = if own.is_some() { Vec::new() } else { program.variants_of(&receiver, &of) };
                let answer = match &variants[..] {
                    [] => own,
                    [one] => program.answer_on(&receiver, one, method),
                    _ => return Err(Refusal::VirtualGenericByVariance { token: call.written, method: self.method_name(method) }),
                };
                answers.extend(answer.map(|(_, answer)| (type_id, answer)));
            }
        } else {
            for answer in rules.program().answers(method) {
                answers.extend(self.objects_of(module, answer.receiver).into_iter().map(|type_id| (type_id, answer.method)));
            }
        }
        answers.retain(|&(_, answer)| self.method(answer).is_some_and(|answer| answer.body_and_bytes().is_some()));
        let with_owner = |(type_id, answer): (TypeId, RowAt)| {
            let holder = (answer.0, self.holder(answer).ok_or_else(unreadable)?);
            if !self.is_generic(holder) {
                return Ok((type_id, answer, None));
            }
            let is_from = |class: &TypeId| {
                let is_it = |entry: &Emitted| entry.type_id == *class && (entry.source, entry.def_row) == holder;
                self.emitted.iter().position(|(_, entry)| is_it(entry))
            };
            let owner = self.line(module, type_id).iter().find_map(is_from).ok_or_else(|| {
                Refusal::VirtualGenericBodyNotEmitted { token: call.written, method: self.method_name(method) }
            })?;
            Ok((type_id, answer, Some(owner)))
        };
        answers.into_iter().map(with_owner).collect()
    }

    /// The types from `type_id` up, itself first.
    fn line(&self, module: &Module, type_id: TypeId) -> Vec<TypeId> {
        let mut line = alloc::vec![type_id];
        let mut at = type_id;
        while let Some(base) = self.constructed_bases.get(&at).copied().or_else(|| module.type_base(at)) {
            if line.len() > module.type_count() {
                break;
            }
            line.push(base);
            at = base;
        }
        line
    }

    /// Every type that an object can be of: its declaration and, for a constructed one, its place among the emitted ones.
    fn objects(&self, module: &Module) -> Vec<(TypeId, RowAt, Option<usize>)> {
        let mut objects = Vec::new();
        for (position, source) in self.sources.iter().enumerate() {
            let generic = generic_definition_rows(&source.assembly);
            for (row, declared) in (1u32..).zip(source.assembly.type_defs()) {
                if !declared.is_interface() && !generic.contains(&row) {
                    objects.extend(type_of(module, source, row).map(|type_id| (type_id, (position, row), None)));
                }
            }
        }
        for (made, (_, entry)) in self.emitted.iter().enumerate() {
            let at = (entry.source, entry.def_row);
            if self.sources[at.0].assembly.type_def(at.1).is_some_and(|declared| !declared.is_interface()) {
                objects.push((entry.type_id, at, Some(made)));
            }
        }
        objects
    }

    /// The types of the objects that the declaration at `at` stands for: the type itself, and for a generic one those that are
    /// constructed from it, because no object is of the open type.
    fn objects_of(&self, module: &Module, at: RowAt) -> Vec<TypeId> {
        if !self.is_generic(at) {
            return type_of(module, &self.sources[at.0], at.1).into_iter().collect();
        }
        let constructed = self.emitted.iter().filter(|(_, entry)| (entry.source, entry.def_row) == at);
        constructed.map(|(_, entry)| entry.type_id).collect()
    }

    /// The constructed type at `position` as `program` names it.
    fn type_at(&self, program: &Program<'_>, position: usize) -> Option<TypeAt> {
        let (index, entry) = &self.emitted[position];
        let want = &self.instantiations[*index];
        let arguments = want.arguments.iter().map(|argument| program.type_named(want.world, argument));
        Some(TypeAt { at: (entry.source, entry.def_row), arguments: arguments.collect::<Option<_>>()? })
    }

    /// The body of one pair: a copy of the method's, with every token in it bound whose meaning depends on the arguments. The
    /// calls of generic methods in it join `calls`. `None` where a token gets no meaning, and then nothing that only this body
    /// would run is made.
    fn body_of(
        &self,
        module: &mut Module,
        pair: &MethodPair,
        next_synthetic_row: &mut u32,
        calls: &mut Vec<MethodCall>,
        lowering: &mut Lowering,
    ) -> Option<MethodId> {
        let source = &self.sources[pair.method.0];
        let (assembly, asm) = (&source.assembly, source.asm);
        let method = self.method(pair.method)?;
        let unreadable = || Refusal::BodyUnreadable {
            instantiation: pair.label.clone(),
            method: method.name().unwrap_or("").into(),
        };
        let owner = pair.owner.map(|owner| &self.emitted[owner].1);
        let layout = owner.map(|entry| OwnerLayout {
            def_row: entry.def_row,
            statics: &entry.own_static_slots,
            instance: &entry.own_field_slots,
            type_id: entry.type_id,
        });
        let raw = method.body_and_bytes().map(|(_, raw)| raw);
        let planned = raw.and_then(|raw| Some((raw, plan_rewrite(assembly, raw, owner.map(|entry| entry.def_row)).ok()?)));
        let Some((raw, plan)) = planned else {
            lowering.refusals.push(unreadable());
            return None;
        };
        let mut refused = false;
        let mut named: Vec<MethodCall> = Vec::new();
        let cil = if plan.is_empty() {
            (self.materialize)(raw)
        } else {
            let mut bytes = raw.to_vec();
            for site in &plan {
                let synthetic = Token::new(SYNTHETIC_TABLE, *next_synthetic_row);
                *next_synthetic_row += 1;
                let bound = bind_open_token(
                    module,
                    assembly,
                    asm,
                    self.sources,
                    pair.method.0,
                    pair.arguments.world,
                    self.type_index,
                    self.field_index,
                    self.instantiations,
                    self.emitted,
                    self.definition_methods,
                    &pair.label,
                    &pair.type_arguments,
                    &pair.arguments.types,
                    layout,
                    site,
                    synthetic,
                    next_synthetic_row,
                    &mut named,
                    self.explicit,
                    self.same_names,
                    self.worlds,
                );
                match bound {
                    Ok(()) => bytes[site.operand_at..site.operand_at + 4].copy_from_slice(&synthetic.0.to_le_bytes()),
                    Err(refusal) => {
                        lowering.refusals.push(refusal);
                        refused = true;
                    }
                }
            }
            owned_cil(bytes)
        };
        if refused {
            return None;
        }
        calls.append(&mut named);
        let copied = (asm, pair.method.1);
        if !lowering.copied_methods.contains(&copied) {
            lowering.copied_methods.push(copied);
        }
        let id = module.add_method(asm, cil, arg_count(&method));
        if !method.is_static() {
            module.mark_takes_this(id);
        }
        let arguments_asm = self.sources[pair.arguments.world].asm;
        let generics = SlotGenerics {
            type_arguments: &pair.type_arguments,
            type_asm: arguments_asm,
            method_arguments: &pair.arguments.types,
            method_asm: arguments_asm,
        };
        bind_arguments(module, self.sources, self.type_index, pair.arguments.world, &pair.type_arguments);
        bind_arguments(module, self.sources, self.type_index, pair.arguments.world, &pair.arguments.types);
        let holder = self.holder(pair.method);
        let class = holder.and_then(|row| assembly.type_def(row));
        let this_by_ref = class.as_ref().is_some_and(this_is_managed_pointer);
        if class.is_some_and(|class| crate::initializes_its_class(&class, &method)) {
            module.mark_initializes_class(id);
        }
        let types = TypeSource { assembly, asm, type_offset: None, type_index: Some(self.type_index), references: &[] };
        record_slot_kinds(module, id, asm, &method, this_by_ref, generics, Some(types));
        #[cfg(feature = "runtime-async")]
        if method.impl_flags() & lamella_metadata::runtime_async::ASYNC != 0 {
            lowering.marked.push(crate::runtime_async::CopyOfBody {
                id, asm, token: method.token(), world: pair.arguments.world,
                types: pair.type_arguments.clone(), methods: pair.arguments.types.clone(),
            });
        }
        let declaring = owner.map(|entry| entry.type_id).or_else(|| type_of(module, source, holder?));
        if let Some(type_id) = declaring {
            module.set_method_type(id, type_id);
        }
        #[cfg(feature = "debug-names")]
        module.set_method_debug(id, pair.label.clone(), Vec::new());
        Some(id)
    }

    /// Marks a call that has no body to run, with what it names and why there is none. The call raises a
    /// `MissingMethodException` that says so, and a bake that keeps the code refuses it by name.
    fn mark(&self, module: &mut Module, call: &MethodCall, because: Option<&Refusal>) {
        let asm = self.sources[call.written_in].asm;
        if module.unlowered_generic_name(asm, call.token).is_some() {
            return;
        }
        module.mark_unlowered_generic(asm, call.token);
        module.name_unlowered_generic(asm, call.token, &not_lowered("Method", &self.label_of(call), because));
    }

    /// What a message calls the method that `call` names.
    fn label_of(&self, call: &MethodCall) -> String {
        let assembly = &self.sources[call.written_in].assembly;
        let made = match &call.declaring {
            Declaring::Constructed(position) => Some(self.instantiations[self.emitted[*position].0].name.clone()),
            _ => None,
        };
        let (declaring, method) = match call.definition.table() {
            METHOD_DEF => {
                let method = (call.written_in, call.definition.row());
                (made.or_else(|| self.name_of_declaring(method, None)), Some(self.method_name(method)))
            }
            _ => {
                let member = assembly.member_ref(call.definition.row());
                let declaring = made.or_else(|| type_token_label(assembly, member.as_ref()?.parent()));
                (declaring, member.as_ref().and_then(|member| member.name()).map(String::from))
            }
        };
        called(&declaring.unwrap_or_default(), &method.unwrap_or_default(), &call.arguments)
    }

    fn label(&self, method: RowAt, owner: Option<usize>, arguments: &ClosedArguments) -> String {
        called(&self.name_of_declaring(method, owner).unwrap_or_default(), &self.method_name(method), arguments)
    }

    /// The canonical name of the constructed type at `owner`, or else the full name of the type that declares `method`.
    fn name_of_declaring(&self, method: RowAt, owner: Option<usize>) -> Option<String> {
        if let Some(owner) = owner {
            return Some(self.instantiations[self.emitted[owner].0].name.clone());
        }
        definition_key(&self.sources[method.0].assembly, Token::new(TYPE_DEF, self.holder(method)?))
    }

    fn method_name(&self, method: RowAt) -> String {
        self.method(method).and_then(|declared| declared.name()).unwrap_or("").into()
    }

    fn method(&self, (source, row): RowAt) -> Option<Method<'pe>> {
        self.sources[source].assembly.method(row)
    }

    /// The `TypeDef` row of the type that declares `method`.
    fn holder(&self, (source, row): RowAt) -> Option<u32> {
        Some(self.sources[source].assembly.method_def_owner(Token::new(METHOD_DEF, row))?.token().row())
    }

    fn is_generic(&self, (source, row): RowAt) -> bool {
        super::type_parameter_count(&self.sources[source].assembly, row) > 0
    }
}

/// What a message calls a generic method at some arguments, as the class library's own messages write it.
fn called(declaring: &str, method: &str, arguments: &ClosedArguments) -> String {
    alloc::format!("{declaring}.{method}<{}>", arguments.names.join(","))
}

/// How many types stand around the innermost one of `sig`: 2 for `List<int[]>`.
fn nesting(sig: &SigType) -> usize {
    match sig {
        SigType::GenericInst { arguments, .. } => 1 + arguments.iter().map(nesting).max().unwrap_or(0),
        SigType::SzArray(inner) | SigType::Pointer(inner) | SigType::ByRef(inner) => 1 + nesting(inner),
        SigType::Array { element, .. } => 1 + nesting(element),
        _ => 0,
    }
}
