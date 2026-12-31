//! The last step of a load: which method a virtual call or a call through an interface runs, where the tables of the
//! object's class do not tell.
//!
//! The interpreter finds such a method in one of two tables of the class: by the slot of the method that the call names, or,
//! where that one has no slot, by its name and parameters. An interface's member has no slot, nor has an abstract method, nor
//! any method of a class library that is brought in member by member. Two methods in one line of classes can have the name and
//! the parameters in common: one hides the other, and they may differ in the result or in a required modifier; one of them is
//! for its own assembly alone; or one is the explicit implementation of an interface's member. The second table then has one
//! of the two for every call, and an override can have the slot of the wrong one.
//!
//! `lamella_generics` has the rule for which one is right ([`Program::answer_on`]). [`settle`] asks it for the classes where
//! such a pair stands, asks the interpreter's own lookup for the same call, and changes something only where the two differ:
//! the slot, or an entry for the place of the call ([`Module::add_explicit_override`]). So a program without such a class gets
//! neither.

use alloc::collections::{BTreeMap, BTreeSet};
use alloc::string::String;
use alloc::vec::Vec;

use lamella_cil_runtime::module::IntrinsicType;
use lamella_cil_runtime::{CastElem, MethodId, Module, TypeId};
use lamella_generics::{Program, RowAt, TypeArg, TypeAt};
use lamella_metadata::{Assembly, Method, SigType, TypeDef};
use lamella_token::Token;

use super::monomorphize::DefinitionSource;
use super::variance::{self, Related, Variance};
use super::{MEMBER_REF, METHOD_DEF, METHOD_NEWSLOT, TYPE_DEF, TYPE_SPEC, generic_definition_rows, sig_encode};

mod value_fields;

/// A constructed type that the load has made: its definition, what its type parameters stand for, and its methods.
#[derive(Debug, Clone)]
pub(crate) struct Constructed {
    pub(crate) type_id: TypeId,
    /// The position of the assembly that declares the definition among the load's sources, and the definition's `TypeDef` row
    /// there.
    pub(crate) definition: RowAt,
    pub(crate) arguments: Arguments,
    /// The method made for each of the definition's, in order; `None` for one without a body.
    pub(crate) methods: Vec<Option<MethodId>>,
    /// Its arguments as a type test compares them, each with the variance of its type parameter. Empty where none varies.
    pub(crate) varying: Vec<(Variance, CastElem)>,
}

/// The arguments of a constructed type.
#[derive(Debug, Clone)]
pub(crate) enum Arguments {
    /// In the tokens of the load's source at `world`.
    Written { world: usize, types: Vec<SigType> },
    /// By the name that [`Program::naming_each_assembly`] gives each type. A session keeps them so, because the assembly
    /// that wrote them is gone when a later submission is loaded.
    Named(Vec<TypeArg>),
}

impl Arguments {
    /// The arguments by the names that `program` has for them. `None` where one of them does not decode.
    pub(crate) fn named(&self, program: &Program<'_>) -> Option<Vec<TypeArg>> {
        match self {
            Arguments::Named(arguments) => Some(arguments.clone()),
            Arguments::Written { world, types } => types.iter().map(|argument| program.type_named(*world, argument)).collect(),
        }
    }
}

/// What a submission of a session adds, for the load that has settled everything before it.
#[derive(Clone, Copy)]
pub(crate) struct Submission<'s> {
    /// The first type that its load made.
    pub(crate) first_type: TypeId,
    /// Its call sites of constructed types' members without a body. The others are its `MemberRef` rows, and it is the first
    /// of the sources.
    pub(crate) sites: &'s [(Member, Site)],
}

/// A member of a type: the type, and the member's position among its methods.
pub(crate) type Member = (TypeId, usize);

/// A place in the code that calls a member: the assembly whose tokens it is written in, and the token.
pub(crate) type Site = (u8, Token);

/// What the classes run for a member, by the member: each class, the one of its line that declares the method, and the method.
type Answers = BTreeMap<Member, Vec<(TypeId, (TypeId, RowAt))>>;

/// A type of the module whose metadata one of the sources holds.
#[derive(Clone, Copy)]
struct Declared {
    at: RowAt,
    /// Its position among the constructed types, for one of those.
    made: Option<usize>,
}

/// What the declaration of a type says that can make the tables answer wrongly.
#[derive(Default)]
struct Facts<'a> {
    /// The names of the methods that a `MethodImpl` row of it replaces.
    replaced: Vec<&'a str>,
    /// The virtual methods that it introduces.
    introduced: Vec<Introduced<'a>>,
}

/// A virtual method that a type introduces, by its name and the number of its parameters.
#[derive(Clone, Copy)]
struct Introduced<'a> {
    name: &'a str,
    parameters: usize,
    at: RowAt,
}

/// A class whose tables can answer wrongly: the classes from it up, itself first, and the methods in question.
struct Doubtful<'a> {
    line: Vec<TypeId>,
    /// The names of methods that a class of the line replaces.
    replaced: Vec<&'a str>,
    /// The name and the number of parameters of each method that the line introduces twice.
    twice: Vec<(&'a str, usize)>,
}

/// Everything that one load knows of its types.
struct Types<'a> {
    program: Program<'a>,
    assemblies: &'a [Assembly<'a>],
    sources: &'a [DefinitionSource<'a>],
    declared: BTreeMap<TypeId, Declared>,
    constructed: &'a [Constructed],
}

/// Settles each call of a virtual method and of an interface's that the module's tables would answer with another method
/// than the rule names.
///
/// `sources` are the assemblies of the load, and `constructed` the constructed types that it made of their definitions.
/// `sites` are the places that call a member without a body of a constructed type, which the lowering bound; the places that
/// name a plain type's member are found here. For a submission of a session they are those of the whole session, and
/// `submission` says what is new: a class that an earlier one declared is asked again only for the members that this one
/// calls.
///
/// `called` are the keys of all calls that the code can make through the second table, where the class library is brought in
/// member by member. Its own classes have no slots, so one that none of these names is not looked at.
///
/// The result are the rows of the methods that a call runs and the module does not have. That can only be methods of a class
/// library that is brought in member by member: its loader brings these in and asks again.
///
/// It records first which of the constructed types stand for which by variance, for the type tests and for the calls.
#[must_use]
pub(crate) fn settle(
    module: &mut Module,
    sources: &[DefinitionSource<'_>],
    constructed: &[Constructed],
    sites: &[(Member, Site)],
    submission: Option<Submission<'_>>,
    called: Option<&BTreeSet<String>>,
) -> BTreeSet<u32> {
    let mut missing = BTreeSet::new();
    let declared = declared_types(module, sources, constructed);
    value_fields::bind(module, sources, &declared, constructed, &mut missing);
    let related = if cfg!(feature = "generics") { variance::relate(module, constructed) } else { Related::new() };
    let is_interface = |of: TypeId| {
        let type_def = declared.get(&of).and_then(|declared| sources[declared.at.0].assembly.type_def(declared.at.1));
        type_def.is_some_and(|type_def| type_def.is_interface())
    };
    let is_stood_for = |of: TypeId| related.iter().any(|&(_, other)| other == of) && is_interface(of);
    let mut by_variance: BTreeSet<Member> = BTreeSet::new();
    if cfg!(feature = "generics") {
        by_variance.extend(sites.iter().map(|&(member, _)| member).filter(|&(of, _)| is_stood_for(of)));
    }
    let by_member = |position: usize| sources[position].type_offset.is_none();
    let called = called.map(|keys| set_of(keys.iter().filter_map(|key| key.split(['|', '`']).next())));
    let mut doubtful = doubtful_classes(module, sources, &declared, &|at: RowAt, name: &str| {
        !by_member(at.0) || called.as_ref().is_none_or(|called| called.contains(name))
    });
    if let Some(submission) = submission {
        let called = names_called(sources, &declared, submission);
        doubtful.retain(|class| class.line[0] >= submission.first_type || called.iter().any(|name| class.names(name)));
    }
    if doubtful.is_empty() && by_variance.is_empty() {
        return missing;
    }
    let assemblies: Vec<Assembly<'_>> = sources.iter().map(|source| source.assembly).collect();
    let types = Types {
        program: Program::new(&assemblies).naming_each_assembly(),
        assemblies: &assemblies,
        sources,
        declared,
        constructed,
    };
    let mut sites = types.sites(module, sites, &doubtful);
    let mut answers: Answers = BTreeMap::new();
    for &(member, _) in &sites {
        answers.entry(member).or_default();
    }
    for class in &doubtful {
        types.settle_overrides(module, class);
    }
    for class in &doubtful {
        types.settle_class(module, class, &mut answers);
    }
    if cfg!(feature = "generics") {
        types.settle_variance(module, &related, &by_variance, submission, &mut answers);
    }
    let answered = answers.iter().filter(|(_, answers)| !answers.is_empty());
    sites.extend(answered.filter_map(|(&member, _)| Some((member, types.own_site(member)?))));
    for (member, (asm, token)) in sites {
        let Some(answers) = answers.get(&member).filter(|answers| !answers.is_empty()) else {
            continue;
        };
        let is_called = module.call_target(asm, token).is_some();
        if !is_called && module.resolve(asm, token).is_some() {
            continue;
        }
        for &(receiver, (class, method)) in answers {
            match types.body(module, class, method) {
                Some(body) if module.dispatch_target_for(receiver, asm, token) == Some(body) => {}
                Some(body) => module.add_explicit_override(asm, receiver, token, body),
                None if is_called && sources[method.0].type_offset.is_none() => {
                    missing.insert(method.1);
                }
                None => {}
            }
        }
    }
    missing
}

/// Every type of the module whose metadata `sources` hold, a constructed type by its definition's. A generic definition
/// itself is none: no object is of it.
fn declared_types(
    module: &Module,
    sources: &[DefinitionSource<'_>],
    constructed: &[Constructed],
) -> BTreeMap<TypeId, Declared> {
    let mut declared = BTreeMap::new();
    for (position, source) in sources.iter().enumerate() {
        let generic = generic_definition_rows(&source.assembly);
        for (row, _) in (1u32..).zip(source.assembly.type_defs()).filter(|(row, _)| !generic.contains(row)) {
            if let Some(type_id) = type_of(module, source, row) {
                declared.insert(type_id, Declared { at: (position, row), made: None });
            }
        }
    }
    for (position, made) in constructed.iter().enumerate() {
        declared.insert(made.type_id, Declared { at: made.definition, made: Some(position) });
    }
    declared
}

/// The type of the module that the `TypeDef` row `row` of `source` declares.
pub(crate) fn type_of(module: &Module, source: &DefinitionSource<'_>, row: u32) -> Option<TypeId> {
    match source.type_offset {
        Some(offset) => Some((offset + row as usize - 1) as TypeId),
        None => module.type_id_of(source.asm, Token::new(TYPE_DEF, row)),
    }
}

/// The names of the methods that `submission` calls.
fn names_called<'a>(
    sources: &[DefinitionSource<'a>],
    declared: &BTreeMap<TypeId, Declared>,
    submission: Submission<'_>,
) -> BTreeSet<&'a str> {
    let named = (1..).map_while(|row| sources[0].assembly.member_ref(row)).filter_map(|member| member.name());
    let bound = submission.sites.iter().filter_map(|&((of, position), _)| {
        let at = declared.get(&of)?.at;
        sources[at.0].assembly.type_def(at.1)?.methods().nth(position)?.name()
    });
    set_of(named.chain(bound))
}

/// The names that `names` gives, each once.
///
/// They are put in one by one, because `collect` sorts them first, and a firmware gets a copy of the sort for each type that
/// a set or a map is collected from.
fn set_of<'a>(names: impl Iterator<Item = &'a str>) -> BTreeSet<&'a str> {
    let mut set = BTreeSet::new();
    set.extend(names);
    set
}

/// The classes in whose line the tables can confuse two methods.
///
/// Most programs have few, and then nothing is spelled and compared for the rest: the name and the number of parameters say
/// that there is no pair. `matters` says whether a method of a name does on an object of a class.
fn doubtful_classes<'a>(
    module: &Module,
    sources: &[DefinitionSource<'a>],
    declared: &BTreeMap<TypeId, Declared>,
    matters: &dyn Fn(RowAt, &str) -> bool,
) -> Vec<Doubtful<'a>> {
    let mut facts: BTreeMap<RowAt, Facts<'a>> = BTreeMap::new();
    let mut doubtful = Vec::new();
    for (&class, own) in declared {
        if sources[own.at.0].assembly.type_def(own.at.1).is_none_or(|type_def| type_def.is_interface()) {
            continue;
        }
        let line = line_of(module, class);
        let mut found = Doubtful { line: Vec::new(), replaced: Vec::new(), twice: Vec::new() };
        let mut seen: Vec<(Introduced<'a>, bool)> = Vec::new();
        for class in &line {
            let Some(&Declared { at, made }) = declared.get(class) else {
                continue;
            };
            let class = facts.entry(at).or_insert_with(|| facts_of(&sources[at.0].assembly, at));
            found.replaced.extend(class.replaced.iter().filter(|name| matters(own.at, name)));
            for &introduced in class.introduced.iter().filter(|introduced| matters(own.at, introduced.name)) {
                let alike = |(other, other_made): &(Introduced<'a>, bool)| {
                    other.name == introduced.name
                        && other.parameters == introduced.parameters
                        && (*other_made || made.is_some() || key_of(sources, other.at) == key_of(sources, introduced.at))
                };
                if seen.iter().any(alike) {
                    found.twice.push((introduced.name, introduced.parameters));
                }
                seen.push((introduced, made.is_some()));
            }
        }
        if !found.replaced.is_empty() || !found.twice.is_empty() {
            found.line = line;
            doubtful.push(found);
        }
    }
    doubtful
}

/// The key that the tables have the method at `at` under ([`sig_encode`]).
fn key_of(sources: &[DefinitionSource<'_>], at: RowAt) -> Option<String> {
    let assembly = &sources[at.0].assembly;
    let method = assembly.method(at.1)?;
    let signature = method.signature()?;
    Some(sig_encode(assembly, method.name()?, &signature.parameters, signature.generic_param_count, &[]))
}

fn facts_of<'a>(assembly: &Assembly<'a>, at: RowAt) -> Facts<'a> {
    let Some(type_def) = assembly.type_def(at.1) else {
        return Facts::default();
    };
    let named = |token: Token| match token.table() {
        METHOD_DEF => assembly.method(token.row())?.name(),
        MEMBER_REF => assembly.member_ref(token.row())?.name(),
        _ => None,
    };
    let introduced = |method: Method<'a>| {
        let introduces = method.flags() & METHOD_NEWSLOT != 0;
        let parameters = parameters(&method).filter(|_| introduces)?;
        Some(Introduced { name: method.name()?, parameters, at: (at.0, method.rid()) })
    };
    Facts {
        replaced: type_def.method_impls().filter_map(|(_, replaced)| named(replaced)).collect(),
        introduced: type_def.methods().filter_map(introduced).collect(),
    }
}

/// How many parameters `method` has. `None` for one that no virtual call finds in the tables: one that is not virtual, and a
/// generic one, whose calls have their own entries, made for the type arguments that they name.
fn parameters(method: &Method<'_>) -> Option<usize> {
    let signature = method.signature().filter(|signature| method.is_virtual() && signature.generic_param_count == 0)?;
    Some(signature.parameters.len())
}

/// The classes from `class` up, itself first.
fn line_of(module: &Module, class: TypeId) -> Vec<TypeId> {
    let mut line: Vec<TypeId> = Vec::new();
    let mut next = Some(class);
    while let Some(at) = next.filter(|at| !line.contains(at)) {
        line.push(at);
        next = module.type_base(at);
    }
    line
}

/// The interfaces that the classes of `line` list, and those that these extend.
fn interfaces_of(module: &Module, line: &[TypeId]) -> Vec<TypeId> {
    let mut found: Vec<TypeId> = Vec::new();
    let mut waiting: Vec<TypeId> = line.to_vec();
    while let Some(at) = waiting.pop() {
        for interface in (0..).map_while(|index| module.type_interface_at(at, index)) {
            if !found.contains(&interface) {
                found.push(interface);
                waiting.push(interface);
            }
        }
    }
    found
}

impl Doubtful<'_> {
    /// Whether the tables can answer a call of `method` wrongly.
    fn concerns(&self, method: &Method<'_>) -> bool {
        let named = method.name().zip(parameters(method));
        named.is_some_and(|(name, parameters)| self.replaced.contains(&name) || self.twice.contains(&(name, parameters)))
    }

    /// Whether a method in question is called `name`.
    fn names(&self, name: &str) -> bool {
        self.replaced.contains(&name) || self.twice.iter().any(|(twice, _)| *twice == name)
    }
}

impl<'a> Types<'a> {
    /// The type `type_id` as the rule names it.
    fn named(&self, type_id: TypeId) -> Option<TypeAt> {
        let declared = self.declared.get(&type_id)?;
        let arguments = match declared.made {
            None => Vec::new(),
            Some(position) => self.constructed[position].arguments.named(&self.program)?,
        };
        Some(TypeAt { at: declared.at, arguments })
    }

    /// The type that the `TypeDef` row `at` declares, where it is a plain one.
    fn plain_type(&self, module: &Module, at: RowAt) -> Option<TypeId> {
        let type_id = type_of(module, &self.sources[at.0], at.1)?;
        let declared = self.declared.get(&type_id)?;
        (declared.at == at && declared.made.is_none()).then_some(type_id)
    }

    fn type_def(&self, type_id: TypeId) -> Option<TypeDef<'a>> {
        let at = self.declared.get(&type_id)?.at;
        self.assemblies[at.0].type_def(at.1)
    }

    /// The method of the module that is the `MethodDef` row `method` on the class `class`, which declares it: its own, or the
    /// one made for a constructed type.
    fn body(&self, module: &Module, class: TypeId, method: RowAt) -> Option<MethodId> {
        let declared = self.declared.get(&class)?;
        let Some(made) = declared.made else {
            return module.resolve(self.sources[method.0].asm, Token::new(METHOD_DEF, method.1));
        };
        let position = self.type_def(class)?.methods().position(|each| each.rid() == method.1)?;
        self.constructed[made].methods.get(position).copied().flatten()
    }

    /// Gives each override that the first class of `class.line` declares the slot of the method that it overrides.
    ///
    /// It has a slot by its name and parameters, and that can be another method's: of one that hides the overridden one, or
    /// that a type argument makes alike, `Read(int)` beside `Read(T)` at `int`. Where the overridden method has no slot, an
    /// abstract one for instance, a slot of another is taken from the override again.
    fn settle_overrides(&self, module: &mut Module, class: &Doubtful<'a>) {
        let Some((receiver, type_def)) = self.named(class.line[0]).zip(self.type_def(class.line[0])) else {
            return;
        };
        let is_override = |method: &Method<'_>| method.flags() & METHOD_NEWSLOT == 0;
        let named = |method: Method<'a>| Some((method.name()?, method.rid()));
        let mut own: Vec<(&str, u32)> =
            type_def.methods().filter(|method| is_override(method) && class.concerns(method)).filter_map(named).collect();
        if own.is_empty() {
            return;
        }
        let mut slots: Vec<(Option<u32>, TypeAt, RowAt, &str)> = Vec::new();
        for &above in &class.line[1..] {
            let Some((of, type_def)) = self.named(above).zip(self.type_def(above)) else {
                continue;
            };
            let begins = type_def.methods().filter(|method| !is_override(method) && class.concerns(method));
            for (name, row) in begins.filter_map(named) {
                let at = (of.at.0, row);
                let slot = self.body(module, above, at).and_then(|held| module.method_slot(held));
                slots.push((slot, of.clone(), at, name));
            }
        }
        for (slot, of, declaration, name) in &slots {
            let Some((0, (_, row))) = self.program.answer_on(&receiver, of, *declaration) else {
                continue;
            };
            let Some(place) = own.iter().position(|own| *own == (*name, row)) else {
                continue;
            };
            own.swap_remove(place);
            let Some(body) = self.body(module, class.line[0], (receiver.at.0, row)) else {
                continue;
            };
            let has = module.method_slot(body);
            match slot {
                Some(slot) if has != Some(*slot) => module.bind_method_slot(body, *slot),
                None if has.is_some() && slots.iter().any(|(other, ..)| *other == has) => module.unbind_method_slot(body),
                _ => {}
            }
        }
    }

    /// Asks the rule for each method in question that an object of the first class of `class.line` can be called by. A
    /// method with a slot gets it settled here. For one without, the answer goes to `answers`, because it takes the places
    /// of the calls to say whether the tables have it. One that nothing calls is not asked for: neither one that is a key of
    /// `answers`, which a `MemberRef` calls, nor one that is called by its own row.
    fn settle_class(&self, module: &mut Module, class: &Doubtful<'a>, answers: &mut Answers) {
        let receiver = class.line[0];
        let Some(of_receiver) = self.named(receiver) else {
            return;
        };
        let has_objects = self.has_objects(module, receiver);
        let interfaces = if has_objects { interfaces_of(module, &class.line) } else { Vec::new() };
        let mut settled: Vec<u32> = Vec::new();
        for &declaring in class.line.iter().rev().chain(&interfaces) {
            let Some((of, type_def)) = self.named(declaring).zip(self.type_def(declaring)) else {
                continue;
            };
            for (position, method) in type_def.methods().enumerate() {
                if !class.concerns(&method) {
                    continue;
                }
                let declaration = (of.at.0, method.rid());
                let slot = if type_def.is_interface() {
                    None
                } else {
                    self.body(module, declaring, declaration).and_then(|held| module.method_slot(held))
                };
                let is_called = || {
                    let member = (declaring, position);
                    answers.contains_key(&member)
                        || self.own_site(member).is_some_and(|(asm, token)| module.call_target(asm, token).is_some())
                };
                if slot.is_some_and(|slot| settled.contains(&slot)) || (slot.is_none() && !(has_objects && is_called())) {
                    continue;
                }
                let answer = self.program.answer_on(&of_receiver, &of, declaration);
                let Some((above, answer)) = answer else {
                    continue;
                };
                let Some(&holder) = class.line.get(above) else {
                    continue;
                };
                let Some(slot) = slot else {
                    answers.entry((declaring, position)).or_default().push((receiver, (holder, answer)));
                    continue;
                };
                settled.push(slot);
                let Some(body) = self.body(module, holder, answer) else {
                    continue;
                };
                if module.vtable_entry(receiver, slot).is_some_and(|held| held != body) {
                    module.set_vtable_entry(receiver, slot, body);
                }
            }
        }
    }

    /// Whether an object can be of the class or structure `type_id`.
    fn has_objects(&self, module: &Module, type_id: TypeId) -> bool {
        let is_array = || module.intrinsic_type_id(IntrinsicType::Array) == Some(type_id);
        self.type_def(type_id).is_some_and(|type_def| !type_def.is_interface() && (!type_def.is_abstract() || is_array()))
    }

    /// Gives `answers` what each class runs for `members`, an interface's, where an object of it is called as that interface by variance: an
    /// `IOut<Cat>` as an `IOut<Animal>`. The tables have the method under the types of its own parameters, or for that one interface alone.
    fn settle_variance(
        &self,
        module: &Module,
        related: &Related,
        members: &BTreeSet<Member>,
        submission: Option<Submission<'_>>,
        answers: &mut Answers,
    ) {
        for &receiver in self.declared.keys() {
            if !self.has_objects(module, receiver) {
                continue;
            }
            let line = line_of(module, receiver);
            let implemented = interfaces_of(module, &line);
            for &member in members {
                let (interface, position) = member;
                let is_new = submission.is_none_or(|new| receiver >= new.first_type || new.sites.iter().any(|&(site, _)| site == member));
                let mut fitting = implemented.iter().copied().filter(|&one| one == interface || related.contains(&(one, interface)));
                let Some(first) = fitting.next().filter(|_| is_new) else {
                    continue;
                };
                let meant = if fitting.next().is_some() {
                    self.meant_by_variance(related, receiver, member)
                } else {
                    Some(first).filter(|&one| one != interface)
                };
                let Some(meant) = meant else {
                    continue;
                };
                let asked = answers.get(&(meant, position)).and_then(|all| all.iter().find(|(class, _)| *class == receiver));
                let answer = asked.map(|&(_, answer)| answer).or_else(|| {
                    let ((of_receiver, meant), row) = self.named(receiver).zip(self.named(meant)).zip(self.method_row(member))?;
                    let (above, answer) = self.program.answer_on(&of_receiver, &meant, (meant.at.0, row))?;
                    Some((*line.get(above)?, answer))
                });
                let Some(answer) = answer else {
                    continue;
                };
                let known = answers.entry(member).or_default();
                known.retain(|&(class, _)| class != receiver);
                known.push((receiver, answer));
            }
        }
    }

    /// The interface by which an object of `receiver` answers a call of `member`, where several that it implements fit
    /// ([`Program::meant_by_variance`]). `None` where it answers as the interface that is called.
    fn meant_by_variance(&self, related: &Related, receiver: TypeId, member: Member) -> Option<TypeId> {
        let (of, row) = (self.named(member.0)?, self.method_row(member)?);
        let from = related.iter().filter(|&&(_, other)| other == member.0);
        let from: Vec<(TypeId, TypeAt)> = from.filter_map(|&(one, _)| Some((one, self.named(one)?))).collect();
        let stands_for = |arguments: &[TypeArg]| from.iter().any(|(_, one)| one.arguments == arguments);
        let meant = self.program.meant_by_variance(&self.named(receiver)?, &of, (of.at.0, row), &stands_for)?;
        from.iter().find(|(_, one)| *one == meant).map(|&(one, _)| one)
    }

    /// The `MethodDef` row of `member`.
    fn method_row(&self, member: Member) -> Option<u32> {
        Some(self.type_def(member.0)?.methods().nth(member.1)?.rid())
    }

    /// The places that call a member that a class of `doubtful` can answer wrongly: those of constructed types from `bound`,
    /// and for a plain type each `MemberRef` that a virtual call names the member by, in every assembly.
    fn sites(&self, module: &Module, bound: &[(Member, Site)], doubtful: &[Doubtful<'a>]) -> Vec<(Member, Site)> {
        let mut sites: Vec<(Member, Site)> = bound.to_vec();
        let twice = doubtful.iter().flat_map(|class| class.twice.iter().map(|(name, _)| *name));
        let names = set_of(doubtful.iter().flat_map(|class| class.replaced.iter().copied()).chain(twice));
        for (position, assembly) in self.assemblies.iter().enumerate() {
            for (row, reference) in (1..).map_while(|row| Some((row, assembly.member_ref(row)?))) {
                if reference.parent().table() == TYPE_SPEC || !reference.name().is_some_and(|name| names.contains(name)) {
                    continue;
                }
                let site = (self.sources[position].asm, Token::new(MEMBER_REF, row));
                if module.call_target(site.0, site.1).is_none() {
                    continue;
                }
                let member = self.program.method_named_by(position, site.1).and_then(|(declaring, method)| {
                    let owner = self.assemblies[declaring].method_def_owner(Token::new(METHOD_DEF, method))?;
                    let place = owner.methods().position(|each| each.rid() == method)?;
                    Some((self.plain_type(module, (declaring, owner.token().row()))?, place))
                });
                sites.extend(member.map(|member| (member, site)));
            }
        }
        sites
    }

    /// The own row of `member`, a plain type's, which its assembly calls it by, and `MethodInfo.Invoke` one without a body.
    fn own_site(&self, member: Member) -> Option<Site> {
        let declared = self.declared.get(&member.0).filter(|declared| declared.made.is_none())?;
        Some((self.sources[declared.at.0].asm, self.type_def(member.0)?.methods().nth(member.1)?.token()))
    }
}
