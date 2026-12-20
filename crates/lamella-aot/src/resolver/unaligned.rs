//! WHICH VALUE A DECLARED PACKING OR SIZE LEAVES OFF ITS ALIGNMENT, in words, so that a refusal names it.
//!
//! `[StructLayout(LayoutKind.Sequential, Pack = 1)]` can put an `int` at byte 1 of its struct, and `Size = 6` over
//! an `int` puts the one of an array's second element at byte 6 (ECMA-335 6th ed II.22.8). The back ends move a
//! halfword and a word with one access each. At such an address an ARMv6-M core faults on it, and so does a
//! RISC-V core that leaves the case to a trap handler. The standard allows either outcome for an access with no
//! `unaligned.` prefix (I.12.6.2), but a C# compiler writes none, and .NET reads the field. So this tier refuses
//! a method that holds such a value or reaches into one, and says which value it is.

use super::*;

impl<'a> MetadataResolver<'a> {
    /// Whether an assembly this body can name a type of declares a packing or a size for a struct with fields. No
    /// layout can leave a value off its alignment without one, so this is what keeps the walk below from every
    /// program that has none.
    fn a_struct_layout_is_declared(&self) -> bool {
        core::iter::once(self.assembly)
            .chain(self.references().iter().copied())
            .chain(self.argument_assembly)
            .chain(self.argument_world_references().iter().copied())
            .any(Assembly::declares_a_struct_layout)
    }

    /// The value that `body` holds, reads or writes at an address its width does not divide, as a clause for a
    /// refusal; `None` when there is none. `sizeof` is not asked: the size of such a type is known.
    ///
    /// Every way a body has of meeting the value names its type: a local's signature, or the token of the type,
    /// of a field, or of a constructor.
    pub(crate) fn unaligned_in_body(&self, body: &lamella_cil::MethodBodyImage) -> Option<String> {
        if !self.a_struct_layout_is_declared() {
            return None;
        }
        let locals = body.local_var_sig.map(|token| self.assembly.local_signature(token)).unwrap_or_default();
        locals.iter().find_map(|local| self.unaligned_in_value(&local.ty)).or_else(|| {
            body.code.iter().find_map(|inst| match inst.operand {
                Operand::Token(token) if inst.opcode != Opcode::Sizeof => self.unaligned_at(inst.opcode, token),
                _ => None,
            })
        })
    }

    fn unaligned_at(&self, opcode: Opcode, token: Token) -> Option<String> {
        match token.table() {
            table::TYPE_DEF | table::TYPE_REF => self.unaligned_in_value(&SigType::ValueType(token)),
            table::TYPE_SPEC => self.unaligned_in_value(&self.assembly.type_spec_signature(token)?),
            table::FIELD => self
                .unaligned_in_the_type_declaring(token)
                .or_else(|| self.unaligned_in_value(&self.closed_field_sig(token)?)),
            table::MEMBER_REF => {
                let member = self.assembly.member_ref(token.row())?;
                if member.is_field() {
                    self.unaligned_in_the_type_declaring(token)
                        .or_else(|| self.unaligned_in_value(&self.closed_field_sig(token)?))
                } else if opcode == Opcode::Newobj {
                    self.unaligned_in_the_type_declaring(token)
                } else {
                    None
                }
            }
            table::METHOD_DEF if opcode == Opcode::Newobj => self.unaligned_in_the_type_declaring(token),
            _ => None,
        }
    }

    /// [`Self::unaligned_in_body`] for the type that declares the member `token` names, and for a class the types
    /// it derives from, whose fields lie in the same object.
    fn unaligned_in_the_type_declaring(&self, token: Token) -> Option<String> {
        let parent = match token.table() {
            table::MEMBER_REF => self.assembly.member_ref(token.row())?.parent(),
            table::METHOD_DEF => self.type_token_of(token)?,
            _ => self.assembly.type_defs().find(|type_def| type_def.fields().any(|field| field.token() == token))?.token(),
        };
        let (owner, type_def, arguments) = if parent.table() == table::TYPE_SPEC {
            let (owner, type_def, arguments) = self.instantiated_parent(parent)?;
            (owner, type_def, self.caller_resolved(&arguments)?)
        } else {
            let (_, owner, type_def) = self.type_home(self.assembly, parent)?;
            let arguments = if is_generic_definition(owner, &type_def) { self.layout_arguments.clone() } else { Vec::new() };
            (owner, type_def, arguments)
        };
        self.cross_class_chain(owner, type_def, &arguments).iter().find_map(|link| {
            let fields = instance_fields(&link.type_def, &link.arguments)?;
            let layout = if link.arguments.is_empty() {
                self.own_block(link.assembly, link.type_def)
            } else {
                self.instantiated_block(link.assembly, link.type_def, &link.arguments)
            };
            unaligned_in_block(
                link.assembly,
                &link.type_def,
                &fields,
                &layout?,
                &|nested| self.link_nested_layout(link.assembly, &link.arguments, nested),
                &|nested| {
                    let (world, references) = (self.argument_world(), self.argument_world_references());
                    unaligned_in_signature(nested, link.assembly, Some(world), references, 0)
                },
            )
        })
    }

    fn unaligned_in_value(&self, sig: &SigType) -> Option<String> {
        let closed = self.apply_instantiation(sig)?;
        unaligned_in_signature(&closed, self.assembly, self.argument_assembly, self.argument_world_references(), 0)
    }
}

/// `type_def`'s instance fields, each with its type under `arguments`, or `None` when one does not decode or
/// substitute.
fn instance_fields<'x>(type_def: &TypeDef<'x>, arguments: &[SigType]) -> Option<Vec<(&'x str, SigType)>> {
    type_def
        .fields()
        .filter(|field| !field.is_static())
        .map(|field| {
            let declared = field.signature()?;
            let closed = if arguments.is_empty() { declared } else { crate::generics::substitute_sig(&declared, arguments)? };
            Some((field.name().unwrap_or("?"), closed))
        })
        .collect()
}

/// [`MetadataResolver::unaligned_in_body`] for a value-type field signature, its tokens read as
/// [`value_layout_at_depth`] reads them.
fn unaligned_in_signature<'x>(
    sig: &SigType,
    world: &'x Assembly<'x>,
    argument_world: Option<&'x Assembly<'x>>,
    references: &[&'x Assembly<'x>],
    depth: u32,
) -> Option<String> {
    let target = TargetLayout::ilp32();
    let layout = value_layout_at_depth(sig, world, argument_world, references, &target, depth)?;
    if !layout.unaligned {
        return None;
    }
    let read_in = |token: Token| match argument_world_token(token) {
        Some(argument) => (argument_world.unwrap_or(world), argument),
        None => (world, token),
    };
    let (declaring, type_def, arguments, inner_world) = match sig {
        SigType::ValueType(token) => {
            let (token_world, token) = read_in(*token);
            let (declaring, type_def) = resolve_value_type_def(token_world, token, references)?;
            (declaring, type_def, Vec::new(), None)
        }
        SigType::GenericInst { definition, arguments } => {
            let SigType::ValueType(token) = definition.as_ref() else {
                return None;
            };
            let (token_world, token) = read_in(*token);
            let (declaring, type_def) = resolve_generic_definition(token_world, token, references)?;
            let mut inner_world = None;
            let located = arguments
                .iter()
                .map(|argument| located_layout_argument(argument, &read_in, &mut inner_world))
                .collect::<Option<Vec<_>>>()?;
            (declaring, type_def, located, inner_world)
        }
        _ => return None,
    };
    unaligned_in_block(
        declaring,
        &type_def,
        &instance_fields(&type_def, &arguments)?,
        &layout,
        &|nested| value_layout_at_depth(nested, declaring, inner_world, references, &target, depth + 1),
        &|nested| unaligned_in_signature(nested, declaring, inner_world, references, depth + 1),
    )
}

/// The first value of `type_def`'s own block that `layout` leaves off its alignment: inside a struct the block
/// holds, which `inner` words, or a field of the block itself, or the same field of the next one in an array.
fn unaligned_in_block<'x>(
    assembly: &Assembly<'x>,
    type_def: &TypeDef<'x>,
    fields: &[(&str, SigType)],
    layout: &TypeLayout,
    resolve: &impl Fn(&SigType) -> Option<TypeLayout>,
    inner: &impl Fn(&SigType) -> Option<String>,
) -> Option<String> {
    if !layout.unaligned {
        return None;
    }
    let target = TargetLayout::ilp32();
    let type_name = assembly
        .type_token_full_name(type_def.token())
        .map(|(namespace, name)| qualified_type_name(&namespace, &name))
        .unwrap_or_default();
    for ((name, sig), offset) in fields.iter().zip(&layout.field_offsets) {
        let alone = layout_value_type(core::slice::from_ref(sig), &target, resolve).ok()?;
        if alone.unaligned && let Some(value) = inner(sig) {
            return Some(value);
        }
        let width = alone.natural_alignment.min(target.pointer_size);
        if !offset.is_multiple_of(width) {
            return Some(alloc::format!(
                "the field `{type_name}::{name}`, read {width} bytes at a time, lies at byte {offset} of its type"
            ));
        }
    }
    let width = layout.natural_alignment.min(target.pointer_size);
    Some(alloc::format!(
        "`{type_name}` is {} bytes long, so an array holds the {width}-byte value in it at addresses that are no multiple of {width}",
        layout.size,
    ))
}
