//! What a program's reflection can ask of a class library that is here member by member.
//!
//! The walk over a program brings in what its instructions name. Reflection reaches what none of them names:
//!
//! - a type that the signature of a member alone names: `FieldInfo.FieldType` of a `double` field;
//! - the members of the library's own types: `GetMethods()` on any class lists `ToString`, which `System.Object`
//!   declares, and `typeof(Version).GetProperties()` the properties of `Version`;
//! - the constructor that `Activator.CreateInstance(typeof(Version))` runs.
//!
//! So each assembly's declarations are read as it is walked, and what they lead to is brought in once the library
//! holds what can ask for it: a lookup of members, for the kind of members it finds ([`MemberLookups`]), or
//! `Activator.CreateInstance`. Most programs hold neither, and nothing is brought in for them.

use alloc::collections::{BTreeMap, BTreeSet};
use alloc::vec::Vec;

use lamella_cil_runtime::Module;
use lamella_cil_runtime::intrinsic_registry::{MemberLookups, intrinsic_id};
use lamella_cil_runtime::module::asm_key;
use lamella_metadata::{Assembly, SigType, TypeDef, TypeName};
use lamella_token::Token;

use super::{
    CorlibResolution, CorlibWalk, LAZY_CORLIB_ASM, METHOD_VIRTUAL, NamedType, SourceAssembly, TYPE_DEF, TYPE_REF,
    corlib_type_def, each_type_named, interface_member_key, materialize_corlib_type, record_type_members, sig_encode,
    type_name_key,
};

/// What the assemblies walked so far can ask of the class library. A type is a row of the library's `TypeDef` table.
#[derive(Default)]
pub(super) struct ReflectedLibrary {
    /// The lookups of members among the library's members that are here. A session has every one of them from the first
    /// on, for what a later submission looks up can be of a type that an earlier one declared.
    lookups: MemberLookups,
    /// Whether the assemblies are the submissions of a session.
    session: bool,
    /// Whether they hold `Activator.CreateInstance`.
    creates_instances: bool,
    /// The types that the signatures of members name, still to bring in, each with the lookups that find such a member.
    types: BTreeMap<u32, MemberLookups>,
    /// The types that a lookup can be asked for the members of, still to bring in with them: the base classes of
    /// the declared types, and what a `typeof` names that can be asked ([`super::typeof_uses`]), with its base classes.
    members: BTreeSet<u32>,
    /// The types that a `typeof` names, any of which `Activator.CreateInstance` can be given.
    made: BTreeSet<u32>,
    /// The types whose members are here, each with the lookups it was brought in for.
    here: BTreeMap<u32, MemberLookups>,
    /// Those among them that have members still to be recorded for reflection, with the lookups whose members are
    /// recorded already.
    unrecorded: BTreeMap<u32, MemberLookups>,
    /// The types whose constructors have still to be recorded.
    unrecorded_constructors: Vec<u32>,
    /// The members of a session's submissions that name one of the library's types, loaded while the session could not
    /// look one up: the member's handle, the place of the type in its signature (0 for a field's type or a result, and
    /// from 1 on the parameters) and the type.
    unbound: Vec<(u64, u32, u32)>,
}

/// The library's types that the signatures of one assembly name, each looked up once.
pub(super) struct LibraryRows<'a, 'p, 'c> {
    /// The assembly that the signatures are written in.
    assembly: &'a Assembly<'p>,
    corlib: &'a Assembly<'c>,
    /// Whether that assembly is the library itself, whose signatures name its types by their rows.
    own: bool,
    found: BTreeMap<NamedType, Option<u32>>,
}

impl<'a, 'p, 'c> LibraryRows<'a, 'p, 'c> {
    pub(super) fn new(assembly: &'a Assembly<'p>, corlib: &'a Assembly<'c>) -> LibraryRows<'a, 'p, 'c> {
        LibraryRows { assembly, corlib, own: false, found: BTreeMap::new() }
    }

    /// The row of the type that `named` names, where the library defines it.
    fn row(&mut self, named: NamedType) -> Option<u32> {
        if let Some(&row) = self.found.get(&named) {
            return row;
        }
        let row = match named {
            NamedType::Token(token) if token.table() == TYPE_DEF => (self.own && token.row() != 0).then(|| token.row()),
            NamedType::Token(token) if token.table() == TYPE_REF => {
                self.assembly.type_token_name(token).and_then(|name| corlib_type_def(self.corlib, name)).map(row_of)
            }
            NamedType::Token(_) => None,
            NamedType::System(name) => corlib_type_def(self.corlib, TypeName { namespace: "System", name }).map(row_of),
        };
        self.found.insert(named, row);
        row
    }
}

fn row_of(type_def: TypeDef<'_>) -> u32 {
    type_def.token().row()
}

impl ReflectedLibrary {
    /// Notes that the intrinsic `id` is among the library's members that are here.
    pub(super) fn note_intrinsic(&mut self, id: u32) {
        self.lookups = self.lookups.with(id);
        if self.session && !self.lookups.is_none() {
            self.lookups = MemberLookups::ALL;
        }
        self.creates_instances |= id == intrinsic_id("activator_create_instance");
    }

    /// Adds what can be asked about `type_def`, which the assembly of `rows` declares: its members' types, and the
    /// members of its base classes in the library. `submission` is the assembly id of a session's submission.
    pub(super) fn add_declared(
        &mut self,
        rows: &mut LibraryRows<'_, '_, '_>,
        type_def: &TypeDef<'_>,
        submission: Option<u8>,
    ) {
        self.session |= submission.is_some();
        if let Some(base) = rows.row(NamedType::Token(type_def.extends())) {
            self.add_with_bases(rows.corlib, base);
        }
        self.add_signatures(rows, type_def, submission);
    }

    /// Adds what can be asked about a type made from the library's generic definition `type_def`, whose members are
    /// recorded when the type is made.
    pub(super) fn add_definition(&mut self, corlib: &Assembly<'_>, type_def: &TypeDef<'_>) {
        let mut rows = LibraryRows { own: true, ..LibraryRows::new(corlib, corlib) };
        self.add_declared(&mut rows, type_def, None);
    }

    /// Adds what can be asked of the type that a `typeof` of `token` names, in the code of the assembly of `rows`: to make
    /// one and, where its use `asks` for members, those.
    pub(super) fn add_typeof(&mut self, rows: &mut LibraryRows<'_, '_, '_>, token: Token, asks: bool) {
        if let Some(row) = rows.row(NamedType::Token(token)) {
            self.made.insert(row);
            if asks {
                self.add_with_bases(rows.corlib, row);
            }
        }
    }

    /// Adds the members of the type `row` and of its base classes: a lookup finds the inherited ones too.
    fn add_with_bases(&mut self, corlib: &Assembly<'_>, row: u32) {
        let mut next = Some(row);
        while let Some(row) = next.filter(|row| !self.here.contains_key(row) && self.members.insert(*row)) {
            next = corlib
                .type_def(row)
                .and_then(|type_def| corlib.type_token_name(type_def.extends()))
                .and_then(|base| corlib_type_def(corlib, base))
                .map(row_of);
        }
    }

    /// Adds the types that the signatures of `type_def`'s fields and methods name.
    fn add_signatures(
        &mut self,
        rows: &mut LibraryRows<'_, '_, '_>,
        type_def: &TypeDef<'_>,
        submission: Option<u8>,
    ) {
        for field in type_def.fields() {
            if let Some(signature) = field.signature() {
                self.add_signature(rows, (field.token(), 0, MemberLookups::FIELDS), signature, submission);
            }
        }
        for method in type_def.methods() {
            let Some(signature) = method.signature() else {
                continue;
            };
            let found_by = MemberLookups::of_method(method.name().unwrap_or(""));
            let parameters = signature.parameters.into_iter();
            for (place, named) in (0..).zip(core::iter::once(signature.return_type).chain(parameters)) {
                self.add_signature(rows, (method.token(), place, found_by), named, submission);
            }
        }
    }

    /// Adds the types that `signature` names, at a place in the signature of a member that some lookups find.
    fn add_signature(
        &mut self,
        rows: &mut LibraryRows<'_, '_, '_>,
        (member, place, found_by): (Token, u32, MemberLookups),
        signature: SigType,
        submission: Option<u8>,
    ) {
        // A member whose type is an array, a pointer or a constructed type names no one row.
        let whole = !matches!(
            signature,
            SigType::SzArray(_)
                | SigType::Array { .. }
                | SigType::Pointer(_)
                | SigType::ByRef(_)
                | SigType::GenericInst { .. }
        );
        let submission = submission.filter(|_| whole && self.lookups.is_none());
        each_type_named(alloc::vec![signature], &mut |named| {
            let Some(row) = rows.row(named) else {
                return;
            };
            let found = self.types.entry(row).or_default();
            *found = found.and(found_by);
            if let Some(asm) = submission {
                self.unbound.push((asm_key(asm, member.0), place, row));
            }
        });
    }
}

/// Brings in what the program can ask of the library ([`ReflectedLibrary`]) and answers whether there was anything:
/// the walk has then to follow it.
pub(super) fn materialize_reflected<'c>(
    module: &mut Module,
    resolution: &mut CorlibResolution,
    corlib: &SourceAssembly<'c>,
    walk: &mut CorlibWalk,
) -> bool {
    let mut grew = false;
    if resolution.reflected.creates_instances {
        for row in core::mem::take(&mut resolution.reflected.made) {
            let Some(type_def) = corlib.type_def(row) else {
                continue;
            };
            let ctor = type_def.methods().find(|method| {
                method.name() == Some(".ctor")
                    && method.flags() & 0x0007 == 0x0006
                    && method.signature().is_some_and(|signature| signature.parameters.is_empty())
            });
            walk.worklist.extend(ctor.map(|ctor| ctor.rid()));
            resolution.reflected.unrecorded_constructors.push(row);
            grew = true;
        }
    }
    let lookups = resolution.reflected.lookups;
    if lookups.is_none() {
        return grew;
    }
    for (row, found_by) in core::mem::take(&mut resolution.reflected.types) {
        if !lookups.any_of(found_by) {
            resolution.reflected.types.insert(row, found_by);
            continue;
        }
        let Some(name) = corlib.type_def(row).and_then(|type_def| type_def.name()) else {
            continue;
        };
        if !resolution.type_index.contains_key(&type_name_key(name)) {
            materialize_corlib_type(module, resolution, corlib, name, walk);
            grew = true;
        }
    }
    let mut members = core::mem::take(&mut resolution.reflected.members);
    let outgrown = resolution.reflected.here.iter().filter(|(_, brought_for)| **brought_for != lookups);
    members.extend(outgrown.map(|(row, _)| *row));
    for row in members {
        let Some(type_def) = corlib.type_def(row) else {
            continue;
        };
        let Some(name) = type_def.name() else {
            continue;
        };
        let before = resolution.reflected.here.insert(row, lookups).unwrap_or_default();
        materialize_corlib_type(module, resolution, corlib, name, walk);
        if before.is_none() {
            let mut rows = LibraryRows { own: true, ..LibraryRows::new(corlib, corlib) };
            resolution.reflected.add_signatures(&mut rows, &type_def, None);
        }
        for method in type_def.methods() {
            let (Some(method_name), Some(signature)) = (method.name(), method.signature()) else {
                continue;
            };
            if !lookups.find_method(method_name) || before.find_method(method_name) {
                continue;
            }
            walk.worklist.push(method.rid());
            if method.flags() & METHOD_VIRTUAL == 0 {
                continue;
            }
            let key = sig_encode(corlib, method_name, &signature.parameters, signature.generic_param_count, &[]);
            let count = u16::try_from(signature.parameters.len() + 1).unwrap_or(u16::MAX);
            module.bind_call_target(LAZY_CORLIB_ASM, method.token(), key.clone(), count);
            if let Some(member) = interface_member_key(corlib, corlib, method.token(), &key) {
                walk.dispatch.want(member);
            }
            walk.dispatch.want(key);
        }
        resolution.reflected.unrecorded.entry(row).or_insert(before);
        grew = true;
    }
    grew
}

/// Records for reflection what [`materialize_reflected`] brought in, once the walk that followed it has ended.
pub(super) fn record_reflected(module: &mut Module, resolution: &mut CorlibResolution, corlib: &Assembly<'_>) {
    let reflected = &mut resolution.reflected;
    for row in core::mem::take(&mut reflected.unrecorded_constructors) {
        let Some(type_def) = corlib.type_def(row) else {
            continue;
        };
        let listed = reflected.here.get(&row).is_some_and(|found| found.any_of(MemberLookups::CONSTRUCTORS));
        let handle = asm_key(LAZY_CORLIB_ASM, type_def.token().0);
        for method in type_def.methods().filter(|method| method.name() == Some(".ctor")) {
            let count = method.signature().map_or(0, |signature| signature.parameters.len());
            let member = asm_key(LAZY_CORLIB_ASM, method.token().0);
            if !listed {
                module.bind_type_ctor_overload(handle, member, count);
            }
            if let Some(ctor) = module.resolve_by_handle(member).filter(|_| count == 0 && method.flags() & 0x0007 == 0x0006) {
                module.bind_type_ctor(handle, ctor);
            }
        }
    }
    for (row, before) in core::mem::take(&mut reflected.unrecorded) {
        if let Some(type_def) = corlib.type_def(row) {
            let handle = asm_key(LAZY_CORLIB_ASM, type_def.token().0);
            let now = reflected.here.get(&row).copied().unwrap_or_default();
            if now.any_of(MemberLookups::CONSTRUCTORS) && !before.any_of(MemberLookups::CONSTRUCTORS) {
                module.forget_type_ctor_overloads(handle);
            }
            record_type_members(corlib, module, LAZY_CORLIB_ASM, handle, &type_def, &resolution.type_index, (before, now));
        }
    }
    if reflected.lookups.is_none() {
        return;
    }
    for (member, place, row) in core::mem::take(&mut reflected.unbound) {
        let Some(handle) = corlib
            .type_def(row)
            .and_then(|type_def| resolution.type_index.get(&type_name_key(type_def.name()?)).copied())
            .and_then(|type_id| module.type_handle_of(type_id))
        else {
            continue;
        };
        let Some(parameter) = (place as usize).checked_sub(1) else {
            module.bind_member_type(member, handle);
            continue;
        };
        let mut parameters = module.method_params(member);
        if let Some(parameter) = parameters.get_mut(parameter) {
            parameter.type_handle = handle;
            module.bind_method_params(member, parameters);
        }
    }
}
