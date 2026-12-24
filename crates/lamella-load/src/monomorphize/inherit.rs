//! Which method of a class implements each member of an interface, where a constructed type has a part in it and
//! the dispatch by name and parameters does not find it.
//!
//! A call through an interface finds the implementing method by name and parameters in the dispatch map of the
//! object's class. Two kinds of implementation need an entry of their own, one for each class that has them. An
//! explicit one is named after its interface, so no key reaches it, and every class derived from the one that
//! declares it inherits it. And a class that lists an interface again maps the members anew, also onto a method
//! that hides a virtual one of its base, whose place in the map stays the base's.
//!
//! [`bind_explicit_overrides`] makes the entries of the classes and interfaces that metadata declares, before any
//! constructed type exists. The others are made here, once the constructed types and their bases are known: those
//! of a class derived from `List<string>`, of a constructed type whose base class has explicit implementations,
//! and of a class that implements `IComparer<int>` or whose base does.
//!
//! [`bind_explicit_overrides`]: super::super::bind_explicit_overrides

use alloc::collections::{BTreeMap, BTreeSet};
use alloc::string::String;
use alloc::vec::Vec;

use lamella_cil_runtime::{MethodId, Module, TypeId};
use lamella_metadata::{Method, MethodSig, SigType, TypeDef};
use lamella_token::Token;

use super::super::{relink_one, GenericBaseHeir};
use super::{
    implemented_member, instantiation_of_spec, substituted_sig_key, DefMethod, DefinitionSource, Emitted, ExplicitIndex,
    ImplementedMember, Instantiation, SameNames, TypeNameIndex, TYPE_DEF, TYPE_SPEC,
};

/// `MethodAttributes` (ECMA-335 6th ed II.23.1.10): the accessibility mask, Public under it, and three flags.
const ACCESS: u32 = 0x0007;
const PUBLIC: u32 = 0x0006;
const STATIC: u32 = 0x0010;
const VIRTUAL: u32 = 0x0040;
const NEW_SLOT: u32 = 0x0100;

/// Where a type's metadata is: the source that declares it, its `TypeDef` row there, and for a constructed type
/// its position among the emitted ones.
#[derive(Clone, Copy)]
struct Declared {
    source: usize,
    row: u32,
    made: Option<usize>,
}

/// A class of the module and what its metadata says, where one of the sources holds it. A class that an earlier
/// submission of a session declared has none.
struct Class<'pe> {
    type_id: TypeId,
    metadata: Option<(Declared, TypeDef<'pe>)>,
}

/// The types of one lowering and of the sources beside it, as the mapping of interface members reads them.
pub(super) struct Hierarchy<'a, 'pe> {
    pub(super) sources: &'a [DefinitionSource<'pe>],
    pub(super) type_index: &'a TypeNameIndex,
    pub(super) instantiations: &'a [Instantiation],
    pub(super) emitted: &'a [(usize, Emitted)],
    pub(super) definition_methods: &'a BTreeMap<(usize, u32), Vec<DefMethod<'pe>>>,
    pub(super) same_names: &'a SameNames<'a, 'pe>,
    /// The constructed base of each declared class that has one ([`constructed_bases`]).
    pub(super) bases: &'a BTreeMap<TypeId, TypeId>,
}

/// The plain classes that stand below a constructed type, as `Low` does in `class Low : Base<int>`.
///
/// Such a class was laid out before `Base<int>` existed, and the loader lays it out again when the lowering is
/// over. A constructed type can stand below it in turn, `Lowest<string>` in `class Lowest<T> : Low`, and takes
/// its fields and its virtual methods from it, so there it is laid out again before that.
pub(super) struct PlainHeirs<'a, 'pe> {
    pub(super) heirs: &'a [GenericBaseHeir<'pe>],
    pub(super) bases: &'a BTreeMap<TypeId, TypeId>,
}

impl PlainHeirs<'_, '_> {
    /// The classes from `type_id` up to the constructed type above them, `type_id` first, each with its base.
    /// Empty when `type_id` is no such class.
    fn line(&self, module: &Module, type_id: TypeId) -> Vec<(&GenericBaseHeir<'_>, TypeId)> {
        let mut line = Vec::new();
        let mut at = type_id;
        while line.len() < self.heirs.len() {
            let heir = self.heirs.iter().find(|heir| heir.type_id == at);
            let base = self.bases.get(&at).copied().or_else(|| module.type_base(at));
            let (Some(heir), Some(base)) = (heir, base) else {
                break;
            };
            line.push((heir, base));
            at = base;
        }
        line
    }

    /// The type that `base` takes its fields and its virtual methods from in the end: the constructed type above
    /// the plain classes that begin at `base`, or `base` itself.
    pub(super) fn above(&self, module: &Module, base: TypeId) -> TypeId {
        self.line(module, base).last().map_or(base, |&(_, above)| above)
    }

    /// Lays the plain classes from `base` up to a constructed type out again, the highest first, from what the
    /// constructed type has by now.
    pub(super) fn lay_out(&self, module: &mut Module, base: TypeId) {
        for (heir, above) in self.line(module, base).into_iter().rev() {
            relink_one(module, heir, above);
        }
    }
}

/// The constructed base of each declared class that has one, which the module is told only after the lowering.
pub(super) fn constructed_bases(
    sources: &[DefinitionSource<'_>],
    instantiations: &[Instantiation],
    emitted: &[(usize, Emitted)],
    same_names: &SameNames<'_, '_>,
) -> BTreeMap<TypeId, TypeId> {
    let mut bases = BTreeMap::new();
    if emitted.is_empty() {
        return bases;
    }
    for (position, source) in sources.iter().enumerate() {
        let Some(offset) = source.type_offset else {
            continue;
        };
        for (row, type_def) in source.assembly.type_defs().enumerate() {
            let extends = type_def.extends();
            if extends.table() != TYPE_SPEC {
                continue;
            }
            let base =
                instantiation_of_spec(position, sources, position, extends, &[], instantiations, emitted, same_names);
            if let Some(base) = base {
                bases.insert((offset + row) as TypeId, base);
            }
        }
    }
    bases
}

impl<'pe> Hierarchy<'_, 'pe> {
    /// Adds to `index` each type that inherits an explicit implementation from a base class, and each that maps a
    /// constructed interface's member onto a method that hides another, with the body that a call of the member
    /// runs on it. `earlier` holds the implementations that the submissions before this one left, in a session.
    ///
    /// A class inherits its base's mapping of an interface unless it lists the interface itself. Then the members
    /// are mapped anew: from that class up, a class's explicit implementation and then its public method of the
    /// member's name, result and parameters (ECMA-334 2nd ed 20.4.2, 20.4.3 and 20.4.4).
    pub(super) fn map_interfaces(
        &self,
        module: &Module,
        index: &mut ExplicitIndex,
        earlier: Option<&BTreeMap<(TypeId, usize), Vec<(TypeId, MethodId)>>>,
    ) {
        if self.emitted.is_empty() {
            return;
        }
        let mut explicit: BTreeMap<TypeId, Vec<(ImplementedMember, MethodId)>> = BTreeMap::new();
        for (member, bodies) in &index.members {
            for &(implementer, body) in bodies {
                explicit.entry(implementer).or_default().push((member.clone(), body));
            }
        }
        for (&(interface, position), bodies) in earlier.into_iter().flatten() {
            let member = ImplementedMember::Instantiated(interface, position);
            for &(implementer, body) in bodies {
                let known = explicit.entry(implementer).or_default();
                if !known.iter().any(|(held, _)| *held == member) {
                    known.push((member.clone(), body));
                }
            }
        }

        let declared = self.declared(module);
        let constructed: BTreeSet<TypeId> = self.emitted.iter().map(|(_, entry)| entry.type_id).collect();
        let mut of_metadata: BTreeMap<TypeId, Vec<(ImplementedMember, MethodId)>> = BTreeMap::new();
        for type_id in 0..module.type_count() as TypeId {
            let mut chain: Vec<Class<'pe>> = Vec::new();
            let mut current = Some(type_id);
            while let Some(class) = current.filter(|&class| chain.iter().all(|nearer| nearer.type_id != class)) {
                let metadata = declared.get(&class).and_then(|&at| Some((at, self.type_def(&at)?)));
                chain.push(Class { type_id: class, metadata });
                current = self.bases.get(&class).copied().or_else(|| module.type_base(class));
            }

            let mut explicitly: Vec<(ImplementedMember, usize)> = Vec::new();
            let mut below_constructed = false;
            for (above, class) in chain.iter().enumerate() {
                let named: &[(ImplementedMember, MethodId)] =
                    if below_constructed && !constructed.contains(&class.type_id) {
                        of_metadata.entry(class.type_id).or_insert_with(|| self.named_members(module, class))
                    } else {
                        &[]
                    };
                for (member, body) in explicit.get(&class.type_id).into_iter().flatten().chain(named) {
                    if explicitly.iter().any(|(held, _)| held == member) {
                        continue;
                    }
                    explicitly.push((member.clone(), above));
                    let nearer = &chain[..above];
                    if above != 0 && self.mapped_anew(module, &declared, nearer, member).is_none() {
                        index.members.entry(member.clone()).or_default().push((type_id, *body));
                    }
                }
                below_constructed |= constructed.contains(&class.type_id);
            }
            self.map_listed_again(module, &declared, &constructed, &chain, &explicitly, index);
        }
    }

    /// Adds to `index`, for the first class of `chain`, the members of each constructed interface that it or a
    /// class above it lists, where the method that implements the member hides a virtual one of a base class.
    /// `explicitly` holds the members that a class of `chain` implements explicitly, each with the nearest such
    /// class's position.
    fn map_listed_again(
        &self,
        module: &Module,
        declared: &BTreeMap<TypeId, Declared>,
        constructed: &BTreeSet<TypeId>,
        chain: &[Class<'pe>],
        explicitly: &[(ImplementedMember, usize)],
        index: &mut ExplicitIndex,
    ) {
        if chain.len() < 3 {
            return;
        }
        let mut mapped: Vec<TypeId> = Vec::new();
        for lister in 0..chain.len() - 2 {
            for interface in (0..).map_while(|at| module.type_interface_at(chain[lister].type_id, at)) {
                if !constructed.contains(&interface) || mapped.contains(&interface) {
                    continue;
                }
                mapped.push(interface);
                let members = declared.get(&interface).and_then(|at| self.type_def(at));
                for position in 0..members.map_or(0, |members| members.methods().count()) {
                    let member = ImplementedMember::Instantiated(interface, position);
                    let Some((class, method)) = self.mapped_anew(module, declared, chain, &member) else {
                        continue;
                    };
                    if explicitly.iter().any(|(held, at)| *held == member && *at <= class) {
                        continue;
                    }
                    if method.flags() & NEW_SLOT == 0 || !self.hides(chain, class, &method) {
                        continue;
                    }
                    if let Some(body) = self.nearest_override(module, chain, class, &method) {
                        index.members.entry(member).or_default().push((chain[0].type_id, body));
                    }
                }
            }
        }
    }

    /// Every type whose metadata the sources hold, the constructed ones by their definitions'.
    fn declared(&self, module: &Module) -> BTreeMap<TypeId, Declared> {
        let mut declared = BTreeMap::new();
        for (position, source) in self.sources.iter().enumerate() {
            for (row, _) in (1u32..).zip(source.assembly.type_defs()) {
                let type_id = match source.type_offset {
                    Some(offset) => Some((offset + row as usize - 1) as TypeId),
                    None => module.type_id_of(source.asm, Token::new(TYPE_DEF, row)),
                };
                if let Some(type_id) = type_id {
                    declared.insert(type_id, Declared { source: position, row, made: None });
                }
            }
        }
        for (position, (_, entry)) in self.emitted.iter().enumerate() {
            let made = Declared { source: entry.source, row: entry.def_row, made: Some(position) };
            declared.insert(entry.type_id, made);
        }
        declared
    }

    /// The members of declared interfaces that `class`, which is not a constructed type, implements explicitly.
    fn named_members(&self, module: &Module, class: &Class<'pe>) -> Vec<(ImplementedMember, MethodId)> {
        let Some((at, type_def)) = &class.metadata else {
            return Vec::new();
        };
        let members = type_def.method_impls().filter_map(|(body, declaration)| {
            let member = implemented_member(
                at.source,
                declaration,
                &[],
                at.source,
                self.sources,
                self.instantiations,
                self.emitted,
                self.definition_methods,
                self.same_names,
            )?;
            let body = module.resolve(self.sources[at.source].asm, body)?;
            matches!(member, ImplementedMember::Named(_)).then_some((member, body))
        });
        members.collect()
    }

    /// The public method that one of `classes`, nearest first, implements `member` with because one of them lists
    /// the interface: the first class that lists it starts the mapping, and that class or the nearest above it
    /// with such a method has the answer. With the position of the class that declares the method.
    fn mapped_anew(
        &self,
        module: &Module,
        declared: &BTreeMap<TypeId, Declared>,
        classes: &[Class<'pe>],
        member: &ImplementedMember,
    ) -> Option<(usize, Method<'pe>)> {
        let interface = self.interface_of(member)?;
        let lists = |class: &Class<'pe>| {
            (0..).map_while(|at| module.type_interface_at(class.type_id, at)).any(|listed| {
                listed == interface || module.implements_interface(listed, interface)
            })
        };
        let first = classes.iter().position(lists)?;
        let at = declared.get(&interface)?;
        let method = self.method_of(at, member)?;
        let wanted = self.closed_signature(at, &method)?;
        (first..classes.len()).find_map(|position| {
            let implements = |flags: u32| flags & (ACCESS | STATIC | VIRTUAL) == PUBLIC | VIRTUAL;
            self.declares(&classes[position], method.name()?, &wanted, &implements)
                .map(|implementing| (position, implementing))
        })
    }

    /// Whether a class above the one at `class` in `chain` declares a virtual method that `method`, of that class,
    /// has the name and the signature of.
    fn hides(&self, chain: &[Class<'pe>], class: usize, method: &Method<'pe>) -> bool {
        let signature = chain[class].metadata.as_ref().and_then(|(at, _)| self.closed_signature(at, method));
        let Some((name, signature)) = method.name().zip(signature) else {
            return false;
        };
        chain[class + 1..]
            .iter()
            .any(|above| self.declares(above, name, &signature, &|flags| flags & VIRTUAL != 0).is_some())
    }

    /// The body that a virtual call of `method`, which the class at `class` in `chain` declares, runs on an object
    /// of the first class: the nearest override's, up to a class that starts a method of its own under the name.
    fn nearest_override(
        &self,
        module: &Module,
        chain: &[Class<'pe>],
        class: usize,
        method: &Method<'pe>,
    ) -> Option<MethodId> {
        let signature = chain[class].metadata.as_ref().and_then(|(at, _)| self.closed_signature(at, method))?;
        let mut body = self.body_of(module, &chain[class], method);
        for below in chain[..class].iter().rev() {
            let Some(next) = self.declares(below, method.name()?, &signature, &|flags| flags & VIRTUAL != 0) else {
                continue;
            };
            if next.flags() & NEW_SLOT != 0 {
                break;
            }
            body = self.body_of(module, below, &next).or(body);
        }
        body
    }

    /// The method of `class` with the name `name`, the signature `signature` ([`closed_signature`]) and flags that
    /// `accepts` takes.
    ///
    /// [`closed_signature`]: Self::closed_signature
    fn declares(
        &self,
        class: &Class<'pe>,
        name: &str,
        signature: &str,
        accepts: &dyn Fn(u32) -> bool,
    ) -> Option<Method<'pe>> {
        let (at, type_def) = class.metadata.as_ref()?;
        type_def.methods().find(|method| {
            method.name() == Some(name)
                && accepts(method.flags())
                && self.closed_signature(at, method).as_deref() == Some(signature)
        })
    }

    /// The body of `method`, which `class` declares: its own, or a constructed type's copy.
    fn body_of(&self, module: &Module, class: &Class<'pe>, method: &Method<'pe>) -> Option<MethodId> {
        let (at, type_def) = class.metadata.as_ref()?;
        let Some(made) = at.made else {
            return module.resolve(self.sources[at.source].asm, method.token());
        };
        let position = type_def.methods().position(|declared| declared.token() == method.token())?;
        self.emitted[made].1.methods.get(position).copied().flatten()
    }

    /// The interface that declares `member`.
    fn interface_of(&self, member: &ImplementedMember) -> Option<TypeId> {
        match member {
            ImplementedMember::Instantiated(interface, _) => Some(*interface),
            ImplementedMember::Named(identity) => self.type_index.get(identity.split_once('|')?.0).copied(),
        }
    }

    /// The method that `member` is, of the interface whose metadata is at `at`.
    fn method_of(&self, at: &Declared, member: &ImplementedMember) -> Option<Method<'pe>> {
        let type_def = self.type_def(at)?;
        match member {
            ImplementedMember::Instantiated(_, position) => type_def.methods().nth(*position),
            ImplementedMember::Named(identity) => {
                let assembly = &self.sources[at.source].assembly;
                type_def.methods().find(|method| {
                    super::super::method_identity_on(assembly, type_def.token(), method.token()).as_ref()
                        == Some(identity)
                })
            }
        }
    }

    /// The name, the result and the parameters of `method`, which the type at `at` declares, with the type
    /// arguments in place: what a method and an interface's member have in common when the one implements the other.
    fn closed_signature(&self, at: &Declared, method: &Method<'pe>) -> Option<String> {
        let MethodSig { return_type, parameters, generic_param_count, .. } = method.signature()?;
        let mut types: Vec<SigType> = Vec::with_capacity(parameters.len() + 1);
        types.push(return_type);
        types.extend(parameters);
        let want = at.made.map(|position| &self.instantiations[self.emitted[position].0]);
        let (world, arguments) = want.map_or((at.source, &[][..]), |want| (want.world, want.arguments.as_slice()));
        substituted_sig_key(
            &self.sources[at.source].assembly,
            &self.sources[world].assembly,
            method.name()?,
            &types,
            arguments,
            generic_param_count,
        )
    }

    fn type_def(&self, at: &Declared) -> Option<TypeDef<'pe>> {
        self.sources[at.source].assembly.type_def(at.row)
    }
}
