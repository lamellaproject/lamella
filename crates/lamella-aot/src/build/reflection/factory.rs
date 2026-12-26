//! A factory calls the attribute constructor and applies the named arguments in metadata
//! order (ECMA-334 2nd ed 24.3.2, Run-time retrieval of an attribute instance).

use super::*;
use arguments::{Argument, Named, Shape, decode_arguments};
use cil::CallResolver;
use lamella_cil::Operand;
use lamella_metadata::{CustomAttribute, signature::element as el};

/// A reference owns its field layouts and method symbols. The program owns the
/// handles in the instructions it emits, even for types from a reference.
pub(super) struct Factories<'a, 'b> {
    images: &'b Images<'a>,
    program: &'b MetadataResolver<'a>,
    libraries: Vec<(MetadataResolver<'a>, Vec<Option<String>>)>,
}

impl<'a, 'b> Factories<'a, 'b> {
    pub(super) fn new(images: &'b Images<'a>, program: &'b MetadataResolver<'a>) -> Option<Self> {
        let mut libraries = Vec::new();
        for (i, owner) in program.references().iter().enumerate() {
            let view = program.rebased_on_reference(u8::try_from(i).ok()?, Vec::new())?;
            let symbols = library_function_symbols(owner, view.references())?;
            libraries.push((view, symbols));
        }
        Some(Self {
            images,
            program,
            libraries,
        })
    }

    fn view(&self, image: usize) -> &MetadataResolver<'a> {
        if image == 0 {
            self.program
        } else {
            &self.libraries[image - 1].0
        }
    }

    pub(super) fn call(&self, method: Definition, args: Vec<ValueId>) -> Option<Inst> {
        let rid = method.token.row();
        if method.image == 0 {
            Some(Inst::Call { callee: rid, args })
        } else {
            let symbol = self.libraries[method.image - 1]
                .1
                .get(rid as usize)?
                .as_ref()?;
            Some(Inst::PInvoke {
                import: symbol.as_str().into(),
                args,
            })
        }
    }

    pub(super) fn array(&self, ty: Definition) -> Option<cil::ArrayElement> {
        let mut array = self
            .view(ty.image)
            .array_element(&Operand::Token(ty.token))?;
        let handle = ty.handle()?;
        array.element = Some(handle);
        array.handle = lamella_ir::array_handle(handle);
        Some(array)
    }

    pub(super) fn constructed_array(
        &self,
        image: usize,
        token: Token,
    ) -> Option<cil::ArrayElement> {
        self.view(image).array_element(&Operand::Token(token))
    }

    pub(super) fn raise_ambiguity(
        &self,
        mb: &mut MirBuilder,
        message: ValueId,
        exhausted: usize,
    ) -> Option<()> {
        let namespace = "System.Reflection";
        let name = "AmbiguousMatchException";
        let layout = self.program.fault_layout(namespace, name)?;
        let offset = self
            .program
            .exception_message_offset()
            .filter(|offset| layout.reference_offsets.contains(offset))?;
        let base = allocate(mb, layout.handle, layout, exhausted);
        mb.side(Inst::FieldStore {
            base,
            offset,
            value: message,
        });
        let tag = integer(mb, lamella_metadata::exception_tag_for_name(namespace, name));
        mb.publish_exception(tag, Some(base));
        Some(())
    }

    fn parameters(&self, image: usize, sig: &MethodSig) -> Option<Vec<Shape>> {
        if !sig.has_this
            || sig.explicit_this
            || sig.is_vararg
            || sig.generic_param_count != 0
            || !sig.required_modifiers.is_empty()
            || sig.return_type != SigType::Void
        {
            return None;
        }
        sig.parameters
            .iter()
            .map(|param| self.images.shape(image, param))
            .collect()
    }

    /// Match the entire signature in the declaring image. Two overloads can
    /// take different enums with the same underlying representation.
    fn constructor(
        &self,
        image: usize,
        ctor: Token,
        kind: Definition,
    ) -> Option<(Definition, Vec<Shape>)> {
        let source = self.images.images[image];
        let signature = source.resolve_method(ctor)?.signature?;
        let params = self.parameters(image, &signature)?;
        let owner = self.images.images[kind.image].type_def(kind.token.row())?;
        if owner.is_abstract() {
            return None;
        }
        let mut candidates = owner.methods().filter(|m| {
            m.name() == Some(".ctor")
                && !m.is_static()
                && !m.is_abstract()
                && (ctor.table() != table::METHOD_DEF || ctor == m.token())
                && m.signature()
                    .and_then(|sig| self.parameters(kind.image, &sig))
                    .as_ref()
                    == Some(&params)
        });
        let token = candidates.next()?.token();
        candidates.next().is_none().then_some((
            Definition {
                image: kind.image,
                token,
            },
            params,
        ))
    }

    /// Search from the applied class toward its bases. The association in
    /// MethodSemantics identifies the setter even if its method name differs
    /// (ECMA-335 1st ed II.21.26, MethodSemantics : 0x18).
    fn assignment(
        &self,
        mut ty: Definition,
        named: &Named<'_>,
        base: ValueId,
        value: ValueId,
    ) -> Option<Inst> {
        let mut seen = BTreeSet::new();
        while seen.insert(ty) {
            let image = ty.image;
            let source = self.images.images[image];
            let owner = source.type_def(ty.token.row())?;
            if named.field {
                if let Some(f) = owner
                    .fields()
                    .find(|f| f.flags() & 7 == 6 && f.name() == Some(named.name))
                {
                    if f.is_static()
                        || f.flags() & 0x60 != 0
                        || self.images.shape(image, &f.signature()?)? != named.shape
                    {
                        return None;
                    }
                    let operand = Operand::Token(f.token());
                    let view = self.view(image);
                    let offset = view.field_offset(&operand)?;
                    return Some(
                        match view.field_narrow(&operand).and_then(cil::narrow_access) {
                            Some((size, _)) => Inst::FieldStoreNarrow {
                                base,
                                offset,
                                value,
                                size,
                            },
                            None => Inst::FieldStore {
                                base,
                                offset,
                                value,
                            },
                        },
                    );
                }
            } else {
                for property in owner.properties().filter(|p| p.name() == Some(named.name)) {
                    let tables = source.tables();
                    for i in 1..=tables.row_count(table::METHOD_SEMANTICS) {
                        let row = tables.row(table::METHOD_SEMANTICS, i)?;
                        if row.raw(0) != 1 || row.token(2) != property.token() {
                            continue;
                        }
                        let method = owner.methods().find(|m| m.rid() == row.raw(1))?;
                        if method.flags() & 7 == 6
                            && !method.is_static()
                            && !method.is_abstract()
                            && self.parameters(image, &method.signature()?)? == [named.shape]
                        {
                            return self.call(
                                Definition {
                                    image,
                                    token: method.token(),
                                },
                                vec![base, value],
                            );
                        }
                    }
                }
            }
            ty = self.images.resolve(image, owner.extends())?;
        }
        None
    }

    fn argument(
        &self,
        mb: &mut MirBuilder,
        arg: &Argument<'_>,
        exhausted: usize,
    ) -> Option<ValueId> {
        let object = MirType::ObjectRef;
        Some(match arg {
            Argument::Null => mb.emit(object, cil::zero_inst(object)),
            Argument::Text(text) => mb.emit(
                object,
                Inst::StringLiteral {
                    utf16: text.encode_utf16().collect(),
                },
            ),
            Argument::Type(ty) => {
                let descriptor = mb.emit(
                    MirType::I32,
                    Inst::TypeDescAddr {
                        handle: ty.handle()?,
                    },
                );
                mb.emit(object, Inst::TypeObject { descriptor })
            }
            Argument::Number {
                element,
                bits,
                boxed,
            } => {
                let ty = match element.code {
                    el::I8 | el::U8 => MirType::I64,
                    el::R4 => MirType::F32,
                    el::R8 => MirType::F64,
                    _ => MirType::I32,
                };
                let number = mb.emit(ty, Inst::ConstInt { ty, value: *bits });
                if !boxed {
                    return Some(number);
                }
                let def = element.definition;
                let layout = self
                    .view(def.image)
                    .boxed_layout(&Operand::Token(def.token))?;
                let base = allocate(mb, def.handle()?, layout, exhausted);
                mb.side(Inst::FieldStore {
                    base,
                    offset: 0,
                    value: number,
                });
                base
            }
            Argument::Vector(element, items) => {
                let info = self.array(element.definition)?;
                let stride = info.element_size;
                let count = u32::try_from(items.len()).ok()?;
                count.checked_mul(stride)?.checked_add(8)?;
                let length = integer(mb, count);
                let array = allocate_array(mb, info, length, exhausted);
                for (i, item) in items.iter().enumerate() {
                    let value = self.argument(mb, item, exhausted)?;
                    let index = integer(mb, i as u32);
                    mb.side(Inst::ArrayStore {
                        array,
                        index,
                        value,
                        element_size: stride,
                    });
                }
                array
            }
        })
    }

    /// For a retained attribute the caller supplies the result array and index.
    /// The array and each value stay live across allocations and calls. A query
    /// that needs only the constructor and setter effects supplies no arguments.
    pub(super) fn factory(
        &self,
        image: usize,
        kind: Definition,
        row: CustomAttribute<'_>,
        store: bool,
    ) -> Option<Function> {
        let (constructor, params) = self.constructor(image, row.constructor, kind)?;
        let arguments = decode_arguments(self.images, image, row.value, &params)?;
        let params = if store {
            &[MirType::ObjectRef, MirType::I32][..]
        } else {
            &[]
        };
        let (mut mb, out) = MirBuilder::new(params);
        let exhausted = mb.block();
        let failed = mb.block();
        let mut args = Vec::new();
        for arg in &arguments.fixed {
            args.push(self.argument(&mut mb, arg, exhausted)?);
        }
        let view = self.view(kind.image);
        let method = Operand::Token(constructor.token);
        if let Some(thunk) = view.type_init_thunk(&method, cil::InitTrigger::Method) {
            mb.call_preserving_exception(thunk.into_call(), failed);
        }
        let layout = view.newobj_reference_layout(&method)?;
        let base = allocate(&mut mb, kind.handle()?, layout, exhausted);
        args.insert(0, base);
        mb.call_preserving_exception(self.call(constructor, args)?, failed);
        for named in &arguments.named {
            let value = self.argument(&mut mb, &named.value, exhausted)?;
            let assign = self.assignment(kind, named, base, value)?;
            if named.field {
                mb.side(assign);
            } else {
                // A failing setter requires CustomAttributeFormatException.
                // Propagating the setter's exception would select the wrong handler.
                let trap = mb.block();
                mb.call_preserving_exception(assign, trap);
                let resume = mb.cur;
                mb.at(trap);
                mb.unreachable();
                mb.at(resume);
            }
        }
        if store {
            mb.side(Inst::ArrayStore {
                array: out[0],
                index: out[1],
                value: base,
                element_size: 4,
            });
        }
        mb.ret_void();
        mb.at(exhausted);
        raise_exhaustion(&mut mb);
        mb.jump(failed, Vec::new());
        mb.at(failed);
        mb.ret_void();
        Some(mb.finish(None))
    }
}

pub(super) fn integer(mb: &mut MirBuilder, n: u32) -> ValueId {
    mb.emit(
        MirType::I32,
        Inst::ConstInt {
            ty: MirType::I32,
            value: i64::from(n),
        },
    )
}

pub(super) fn raise_exhaustion(mb: &mut MirBuilder) {
    cil::emit_exception_tag(
        cil::ImplicitFault::HEAP.tag(),
        &mut mb.value_types,
        &mut mb.blocks[mb.cur].insts,
    );
}

fn checked(mb: &mut MirBuilder, inst: Inst, exhausted: usize) -> ValueId {
    let object = mb.emit(MirType::ObjectRef, inst);
    let next = mb.block();
    mb.blocks[mb.cur].terminator = Some(Terminator::Allocation {
        object,
        success: BlockId(next as u32),
        exhausted: BlockId(exhausted as u32),
    });
    mb.at(next);
    object
}

fn allocate(
    mb: &mut MirBuilder,
    handle: TypeHandle,
    layout: cil::ReferenceLayout,
    exhausted: usize,
) -> ValueId {
    checked(
        mb,
        Inst::Alloc {
            handle,
            payload_size: layout.size,
            ref_offsets: layout.reference_offsets.into_boxed_slice(),
        },
        exhausted,
    )
}

pub(super) fn allocate_array(
    mb: &mut MirBuilder,
    info: cil::ArrayElement,
    length: ValueId,
    exhausted: usize,
) -> ValueId {
    checked(
        mb,
        Inst::AllocArray {
            handle: info.handle,
            element: info.element,
            length,
            element_size: info.element_size,
            element_cast_class: info.element_cast_class,
            element_kind: info.element_kind,
        },
        exhausted,
    )
}

