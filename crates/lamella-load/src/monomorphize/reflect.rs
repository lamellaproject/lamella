//! What reflection reads of a constructed type, `List<int>` for one, and of its members.
//!
//! Metadata has no row for a constructed type and none for a member of one: the rows of the generic
//! definition stand for every type made from it. So the walk that records the declared types for reflection
//! finds neither, and this pass records both once the types are made. A member is recorded under a token of
//! its own ([`CONSTRUCTED_MEMBER`]), which reaches this type's copy of the method or its own storage of the
//! field. The types that its signature names are recorded with the type arguments in place, and its
//! attributes are the ones that the definition declares.

use alloc::string::String;
use alloc::vec::Vec;

use lamella_cil_runtime::module::{asm_key, ReflectType};
#[cfg(feature = "reflection")]
use lamella_cil_runtime::module::CONSTRUCTED_MEMBER;
use lamella_cil_runtime::{Module, TypeId};
#[cfg(feature = "reflection")]
use lamella_metadata::tables::table::{EVENT, PROPERTY};
#[cfg(feature = "reflection")]
use lamella_metadata::{SigType, TypeDef};
use lamella_token::Token;

#[cfg(feature = "reflection")]
use super::super::{
    bind_reflect_fields, in_vectors, record_reflect_field, record_reflect_method, sigtype_to_type_handle, vector_type,
    MemberSignatures,
};
use super::super::record_target_attributes;
#[cfg(feature = "reflection")]
use super::{
    bind_explicit_bodies, instantiation_of_signature, substitute, substituted_is_an_argument, substituted_sig_key,
    BTreeMap, DefMethod, ExplicitIndex, TypeNameIndex, FIELD, METHOD_DEF,
};
use super::{simple_name, DefinitionSource, Emitted, Instantiation, SameNames, SYNTHETIC_TABLE};

/// The constructed types of one lowering, while what reflection reads of them is recorded.
pub(super) struct ReflectedTypes<'a, 'pe> {
    pub(super) sources: &'a [DefinitionSource<'pe>],
    pub(super) instantiations: &'a [Instantiation],
    pub(super) emitted: &'a [(usize, Emitted)],
    #[cfg_attr(not(feature = "reflection"), allow(dead_code))]
    pub(super) same_names: &'a SameNames<'a, 'pe>,
    #[cfg(feature = "reflection")]
    pub(super) type_index: &'a TypeNameIndex,
    #[cfg(feature = "reflection")]
    pub(super) definition_methods: &'a BTreeMap<(usize, u32), Vec<DefMethod<'pe>>>,
    #[cfg(feature = "reflection")]
    pub(super) explicit: &'a ExplicitIndex,
    /// The next free row of the tokens this lowering makes.
    pub(super) next_row: u32,
    /// Whether each of `emitted` has been recorded.
    pub(super) recorded: Vec<bool>,
    /// The types, by their positions in `emitted`, that only a base or a signature names, each of which was
    /// given a handle here and has yet to be recorded.
    pub(super) named: Vec<usize>,
}

impl ReflectedTypes<'_, '_> {
    /// Records every type that has a handle, and every type that the record of one of them names. Answers the
    /// next free row.
    ///
    /// A type that nothing names has no handle, and no program can ask for its record.
    pub(super) fn record(mut self, module: &mut Module) -> u32 {
        // An attribute may be the only place that names a base type. Its handle
        // must be known before a derived type records that base.
        #[cfg(feature = "reflection")]
        for (index, entry) in self.emitted {
            super::super::attribute_types::bind_instantiation(
                module,
                &self.instantiations[*index].name,
                self.sources[entry.source].asm,
                entry.type_id,
            );
        }
        for position in 0..self.emitted.len() {
            if module.type_handle_of(self.emitted[position].1.type_id).is_some() {
                self.record_type(module, position);
            }
        }
        loop {
            #[cfg(feature = "reflection")]
            self.resolve_member_types(module);
            let Some(position) = self.named.pop() else {
                return self.next_row;
            };
            self.record_type(module, position);
        }
    }

    /// Records the type at `position` of `emitted`, which has a handle, and its members where the module can
    /// hand one out.
    ///
    /// Every lookup of members reads the record. A session of a board takes in the class library as the
    /// submissions reach it, and until one reaches a lookup, the members of each `List<T>` it uses would fill
    /// memory that nothing reads.
    fn record_type(&mut self, module: &mut Module, position: usize) {
        if core::mem::replace(&mut self.recorded[position], true) {
            return;
        }
        let (emitted, sources) = (self.emitted, self.sources);
        let (index, entry) = &emitted[position];
        let source = &sources[entry.source];
        let (Some(handle), Some(type_def)) =
            (module.type_handle_of(entry.type_id), source.assembly.type_def(entry.def_row))
        else {
            return;
        };
        let fresh = !(entry.made && module.reflect_type(handle).is_some());
        let definition = asm_key(source.asm, type_def.token().0);
        let is_enum = module.is_enum_by_handle(definition);
        if fresh && is_enum {
            module.copy_enum(definition, handle);
        }
        if fresh {
            let base = module.type_base(entry.type_id);
            let base_handle = base.and_then(|base| self.handle_of_type(module, base)).unwrap_or(0);
            module.bind_reflect_type(
                handle,
                ReflectType {
                    namespace: type_def.name().map_or(String::new(), |name| String::from(name.namespace)),
                    full_name: self.instantiations[*index].name.clone(),
                    is_enum,
                    is_value_type: entry.is_value_type,
                    is_interface: type_def.is_interface(),
                    is_abstract: type_def.is_abstract(),
                    is_public: type_def.is_public(),
                    base_handle,
                    generic_definition: false,
                    constructed_generic: true,
                },
            );
            record_target_attributes(&source.assembly, module, source.asm, handle, type_def.token());
        }
        #[cfg(feature = "reflection")]
        if !module.has_type_methods(handle) && !module.member_lookups().is_none() {
            self.record_members(module, position, handle, &type_def);
        } else if fresh {
            for (method, copy) in type_def.methods().zip(entry.methods.iter()) {
                let (Some(".ctor"), Some(copy)) = (method.name(), *copy) else {
                    continue;
                };
                let count = method.signature().map_or(0, |signature| signature.parameters.len());
                let token = self.next_token(METHOD_DEF | CONSTRUCTED_MEMBER);
                let asm = (handle >> 32) as u8;
                module.bind_token(asm, token, copy);
                module.bind_type_ctor_overload(handle, asm_key(asm, token.0), count);
                if count == 0 && method.flags() & 0x0007 == 0x0006 {
                    module.bind_type_ctor(handle, copy);
                }
            }
        }
    }

    /// The handle of the type `type_id`: the one it has or, for a constructed type of this lowering that
    /// nothing has named before, a new one, under which the type is recorded next.
    fn handle_of_type(&mut self, module: &mut Module, type_id: TypeId) -> Option<u64> {
        if let Some(handle) = module.type_handle_of(type_id) {
            return Some(handle);
        }
        let position = self.emitted.iter().position(|(_, entry)| entry.type_id == type_id)?;
        let (index, entry) = &self.emitted[position];
        let asm = self.sources[entry.source].asm;
        let token = self.next_token(SYNTHETIC_TABLE);
        module.bind_type_token(asm, token, type_id);
        module.bind_type_name(asm, token, simple_name(&self.instantiations[*index].definition));
        self.named.push(position);
        Some(asm_key(asm, token.0))
    }

    /// The next free token of `table`.
    fn next_token(&mut self, table: u8) -> Token {
        let token = Token::new(table, self.next_row);
        self.next_row += 1;
        token
    }
}

#[cfg(feature = "reflection")]
impl ReflectedTypes<'_, '_> {
    /// Records the members that the definition `type_def` declares, as those of the type at `position`, whose
    /// handle is `handle`.
    fn record_members(&mut self, module: &mut Module, position: usize, handle: u64, type_def: &TypeDef<'_>) {
        let (emitted, sources) = (self.emitted, self.sources);
        let (index, entry) = &emitted[position];
        let want = &self.instantiations[*index];
        let source = &sources[entry.source];
        let asm = (handle >> 32) as u8;
        module.forget_type_ctor_overloads(handle);

        let mut instance_slots = entry.own_field_slots.iter();
        let mut static_slots = entry.own_static_slots.iter();
        let arguments = want.arguments.iter()
            .map(|sig| lamella_generics::sig_to_type_arg(&sources[want.world].assembly, sig))
            .collect::<Result<Vec<_>, _>>()
            .unwrap_or_default();
        let mut fields = Vec::new();
        for field in type_def.fields() {
            let token = self.next_token(FIELD | CONSTRUCTED_MEMBER);
            let member = asm_key(asm, token.0);
            if !field.is_static() {
                if let Some(&slot) = instance_slots.next() {
                    module.bind_field(asm, token, slot);
                }
            } else if !field.is_literal() {
                if let Some(&slot) = static_slots.next() {
                    module.bind_static_field_ref(asm, token, slot);
                }
            }
            module.bind_field_type(asm, token, entry.type_id);
            record_target_attributes(&source.assembly, module, source.asm, member, field.token());
            let mut types = MemberSignatures {
                assembly: &source.assembly,
                arguments: &arguments,
                resolve: &mut |module, signature| self.handle_of_signature(module, position, signature),
            };
            fields.extend(record_reflect_field(module, handle, member, &field, &mut types));
        }
        bind_reflect_fields(module, handle, fields);

        let definitions = self.definition_methods.get(&(entry.source, entry.def_row)).map_or(&[][..], Vec::as_slice);
        let mut methods = Vec::new();
        for (row, method) in type_def.methods().enumerate() {
            let token = self.next_token(METHOD_DEF | CONSTRUCTED_MEMBER);
            let member = asm_key(asm, token.0);
            if let Some(copy) = entry.methods.get(row).copied().flatten() {
                module.bind_token(asm, token, copy);
            } else if let Some(declared) = definitions.get(row).filter(|_| method.flags() & 0x0400 != 0) {
                let key = substituted_sig_key(
                    &source.assembly,
                    &sources[want.world].assembly,
                    &declared.name,
                    &declared.params,
                    &want.arguments,
                    declared.generic_arity,
                );
                if let Some(key) = key {
                    module.bind_abstract_method_sig(member, &key);
                    let count = u16::try_from(declared.params.len() + 1).unwrap_or(u16::MAX);
                    module.bind_call_target(asm, token, key, count);
                }
                bind_explicit_bodies(module, asm, token, entry, row, self.explicit);
            }
            record_target_attributes(&source.assembly, module, source.asm, member, method.token());
            let mut types = MemberSignatures {
                assembly: &source.assembly,
                arguments: &arguments,
                resolve: &mut |module, signature| self.handle_of_signature(module, position, signature),
            };
            methods.extend(record_reflect_method(
                &source.assembly, module, source.asm, handle, member, &method, &mut types,
            ));
        }
        module.bind_type_methods(handle, methods);

        for property in type_def.properties() {
            let member = asm_key(asm, self.next_token(PROPERTY | CONSTRUCTED_MEMBER).0);
            record_target_attributes(&source.assembly, module, source.asm, member, property.token());
            if let Some(name) = property.name() {
                module.bind_type_property_name(handle, name, member);
            }
        }
        for event in type_def.events() {
            let member = asm_key(asm, self.next_token(EVENT | CONSTRUCTED_MEMBER).0);
            record_target_attributes(&source.assembly, module, source.asm, member, event.token());
            if let Some(name) = event.name() {
                module.bind_type_event_name(handle, name, member);
            }
        }
    }

    /// The handle of the type that `signature`, of a member of the type at `position`, names once the type
    /// arguments are in place; nothing for a rectangular array, a pointer and a type that the lowering did not make.
    fn handle_of_signature(&mut self, module: &mut Module, position: usize, signature: &SigType) -> Option<u64> {
        if let SigType::SzArray(element) = signature {
            return self.handle_of_signature(module, position, element).and_then(vector_type);
        }
        let (emitted, sources) = (self.emitted, self.sources);
        let (index, entry) = &emitted[position];
        let want = &self.instantiations[*index];
        let closed = substitute(signature, &want.arguments)?;
        if matches!(closed, SigType::GenericInst { .. }) {
            return self.handle_of_constructed(module, entry.source, want.world, signature, &want.arguments);
        }
        let written_in = &sources[if substituted_is_an_argument(signature) { want.world } else { entry.source }];
        sigtype_to_type_handle(&written_in.assembly, module, written_in.asm, &closed, self.type_index)
    }

    /// The handle of the constructed type that `signature`, written in the source `written_in`, names under
    /// `arguments`, which are written in the source `world`; nothing where the lowering made none.
    fn handle_of_constructed(
        &mut self,
        module: &mut Module,
        written_in: usize,
        world: usize,
        signature: &SigType,
        arguments: &[SigType],
    ) -> Option<u64> {
        let target = instantiation_of_signature(
            written_in,
            self.sources,
            world,
            signature,
            arguments,
            &[],
            self.instantiations,
            self.emitted,
            self.same_names,
        )?;
        self.handle_of_type(module, self.emitted[target].1.type_id)
    }

    /// Records the constructed types that the members of declared types name: a field `List<string> Tags`, or a
    /// method that answers one. The walk that records those members runs before any constructed type exists, and
    /// notes each member that names one ([`Module::note_unresolved_member_type`]).
    fn resolve_member_types(&mut self, module: &mut Module) {
        for member in module.take_unresolved_member_types() {
            let token = Token(member as u32);
            let Some(written_in) = self.sources.iter().position(|source| source.asm == (member >> 32) as u8) else {
                continue;
            };
            let assembly = &self.sources[written_in].assembly;
            let (parameters, result) = match token.table() {
                FIELD => (Vec::new(), assembly.field_signature(token)),
                METHOD_DEF => match assembly.method(token.row()).and_then(|method| method.signature()) {
                    Some(signature) => (signature.parameters, Some(signature.return_type)),
                    None => continue,
                },
                _ => continue,
            };
            let mut constructed = |module: &mut Module, signature: &SigType, sequence: u16| {
                let (element, vectors) = in_vectors(signature);
                if !matches!(element, SigType::GenericInst { .. }) {
                    return None;
                }
                let handle = self.handle_of_constructed(module, written_in, written_in, element, &[])?;
                let handle = (0..vectors).try_fold(handle, |handle, _| vector_type(handle))?;
                module.forget_signature_type(member, sequence);
                Some(handle)
            };
            if let Some(handle) = result.and_then(|signature| constructed(module, &signature, 0)) {
                module.bind_member_type(member, handle);
            }
            let mut recorded = module.method_params(member);
            let mut found = false;
            for (sequence, (parameter, signature)) in (1..).zip(recorded.iter_mut().zip(&parameters)) {
                if let Some(handle) = constructed(module, signature, sequence) {
                    parameter.type_handle = handle;
                    found = true;
                }
            }
            if found {
                module.bind_method_params(member, recorded);
            }
        }
    }
}
