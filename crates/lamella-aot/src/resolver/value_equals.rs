//! Metadata for the instance fields compared by ValueType.Equals.

use super::*;
use alloc::vec;

pub(crate) fn value_type_equals(name: TypeName<'_>, method: Option<&str>, sig: &MethodSig) -> bool {
    (name.namespace, name.name, method) == ("System", "ValueType", Some("Equals"))
        && sig.has_this
        && !sig.explicit_this
        && !sig.is_vararg
        && sig.generic_param_count == 0
        && sig.parameters == [SigType::Object]
        && sig.return_type == SigType::Boolean
        && sig.required_modifiers.is_empty()
}

pub(crate) enum EqualityField {
    Scalar(MirType, u8),
    Reference,
    Boxed(ReferenceLayout),
    Nullable {
        flag: u32,
        value: u32,
        boxed: ReferenceLayout,
    },
}

impl EqualityField {
    pub(crate) fn box_handle(&self) -> Option<TypeHandle> {
        match self {
            Self::Boxed(layout) | Self::Nullable { boxed: layout, .. } => Some(layout.handle),
            _ => None,
        }
    }
}

pub(crate) struct EqualityType {
    pub handle: TypeHandle,
    pub fields: Option<Vec<(u32, EqualityField)>>,
}

fn scalar(signature: &SigType) -> Option<EqualityField> {
    let (ty, width) = match signature {
        SigType::Boolean | SigType::I1 | SigType::U1 => (MirType::I32, 1),
        SigType::Char | SigType::I2 | SigType::U2 => (MirType::I32, 2),
        SigType::I4 | SigType::U4 | SigType::IntPtr | SigType::UIntPtr => (MirType::I32, 4),
        SigType::I8 | SigType::U8 => (MirType::I64, 8),
        SigType::R4 => (MirType::F32, 4),
        SigType::R8 => (MirType::F64, 8),
        _ => return None,
    };
    Some(EqualityField::Scalar(ty, width))
}

impl<'a> MetadataResolver<'a> {
    fn equality_handle(&self, owner: &Assembly, token: Token) -> Option<TypeHandle> {
        if core::ptr::eq(owner, self.assembly) {
            Some(TypeHandle(token.0))
        } else {
            let ordinal = self
                .references()
                .iter()
                .position(|r| core::ptr::eq(*r, owner))?;
            Some(reference_handle(ordinal, token.0))
        }
    }

    pub(crate) fn object_equals_slot(&self) -> Option<(TypeHandle, u32)> {
        let core = core::iter::once(self.assembly)
            .chain(self.references().iter().copied())
            .find(|a| a.is_core_library())?;
        let object = core.find_type("System", "Object")?;
        let key = param_key(core, 0, &[SigType::Object]);
        let slot = reference_vtable_slots(self.references(), &self.mono, core, object)
            .iter()
            .position(|slot| slot.name == Some("Equals") && slot.key == key)?;
        Some((self.equality_handle(core, object.token())?, slot as u32))
    }

    pub(crate) fn equality_types(&self) -> Vec<EqualityType> {
        let mut types = Vec::new();
        for def in self
            .descriptor_type_defs()
            .into_iter()
            .filter(TypeDef::is_value_type)
        {
            types.push(EqualityType {
                handle: TypeHandle(def.token().0),
                fields: self.equality_fields(self.assembly, def, &[]),
            });
        }
        for (name, spec) in self.required_instantiations() {
            if let Some((owner, def, args)) = self.instantiated_parent_named(&name, spec)
                && def.is_value_type()
            {
                types.push(EqualityType {
                    handle: crate::generics::instantiation_handle(&name),
                    fields: self.equality_fields(owner, def, &args),
                });
            }
        }
        types
    }

    fn equality_fields(
        &self,
        owner: &'a Assembly<'a>,
        def: TypeDef<'a>,
        args: &[SigType],
    ) -> Option<Vec<(u32, EqualityField)>> {
        if let Some(name) = def.name()
            && let Some(field) = primitive_sig_type(name.namespace, name.name)
                .as_ref()
                .and_then(scalar)
            && owner.is_core_library()
        {
            return Some(vec![(0, field)]);
        }
        let layout = if args.is_empty() {
            self.own_block_layout(owner, def)?
        } else {
            self.instantiated_layout(owner, def, &self.caller_resolved(args)?)?
        };
        let mut fields = Vec::new();
        for (index, field) in def.fields().filter(|f| !f.is_static()).enumerate() {
            fields.push((
                *layout.field_offsets.get(index)?,
                self.equality_field(owner, &field.signature()?, args)?,
            ));
        }
        Some(fields)
    }

    fn equality_field(
        &self,
        world: &'a Assembly<'a>,
        signature: &SigType,
        args: &[SigType],
    ) -> Option<EqualityField> {
        if let Some(field) = scalar(signature) {
            return Some(field);
        }
        match signature {
            SigType::Var(n) => self.equality_field(self.assembly, args.get(*n as usize)?, &[]),
            SigType::Class(_)
            | SigType::String
            | SigType::Object
            | SigType::Array { .. }
            | SigType::SzArray(_) => Some(EqualityField::Reference),
            SigType::GenericInst { definition, .. }
                if matches!(**definition, SigType::Class(_)) =>
            {
                Some(EqualityField::Reference)
            }
            SigType::GenericInst {
                definition,
                arguments,
            } => {
                let SigType::ValueType(token) = **definition else {
                    return None;
                };
                let (_, owner, def) = self.type_home(world, token)?;
                if owner.is_core_library()
                    && def
                        .name()
                        .is_some_and(|n| n.namespace == "System" && n.name == "Nullable`1")
                {
                    let [underlying] = arguments.as_slice() else {
                        return None;
                    };
                    let layout = self.equality_layout(world, signature, args)?;
                    let (flag, value) = nullable_offsets(def, &layout)?;
                    let boxed = self.equality_box(world, underlying, args)?;
                    return Some(EqualityField::Nullable { flag, value, boxed });
                }
                self.equality_box(world, signature, args)
                    .map(EqualityField::Boxed)
            }
            SigType::ValueType(token) => {
                if let Some((_, underlying)) = enum_underlying_sig(world, *token, self.references())
                {
                    return scalar(&underlying);
                }
                self.equality_box(world, signature, args)
                    .map(EqualityField::Boxed)
            }
            _ => None,
        }
    }

    fn equality_layout(
        &self,
        world: &'a Assembly<'a>,
        signature: &SigType,
        args: &[SigType],
    ) -> Option<TypeLayout> {
        let located = crate::generics::substitute_sig(signature, &self.caller_resolved(args)?)?;
        value_layout_across(
            &located,
            world,
            Some(self.assembly),
            self.references(),
            &TargetLayout::ilp32(),
        )
    }

    fn equality_box(
        &self,
        world: &'a Assembly<'a>,
        signature: &SigType,
        args: &[SigType],
    ) -> Option<ReferenceLayout> {
        if let SigType::Var(n) = signature {
            return self.equality_box(self.assembly, args.get(*n as usize)?, &[]);
        }
        if let Some((ns, name)) = primitive_sig_name(signature) {
            let handle = self.primitive_box_handle(ns, name)?;
            let size = match signature {
                SigType::IntPtr | SigType::UIntPtr => TargetLayout::ilp32().pointer_size,
                _ => primitive_value_size(ns, name)?,
            };
            return Some(ReferenceLayout {
                handle,
                size,
                reference_offsets: Vec::new(),
            });
        }
        let handle = match signature {
            SigType::ValueType(token) => {
                let (_, home, def) = self.type_home(world, *token)?;
                self.equality_handle(home, def.token())?
            }
            SigType::GenericInst { .. } => {
                let name =
                    crate::generics::spell_sig_across(world, self.assembly, signature, args)?;
                crate::generics::instantiation_handle(&name)
            }
            _ => return None,
        };
        let layout = self.equality_layout(world, signature, args)?;
        Some(ReferenceLayout {
            handle,
            size: layout.size,
            reference_offsets: layout.reference_offsets,
        })
    }
}
