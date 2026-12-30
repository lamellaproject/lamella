//! A vector implements generic collection interfaces at the caller's element
//! type (ECMA-335 I.8.9.1). The allocating assembly cannot list every view.
//! A library can return a string[] to a caller that uses it as an ICollection<object>.
//! Select the implementation at the interface call.

use super::*;
use crate::generics::{BodyOwner, vectors};
use crate::resolver::{ARRAY_DESC_MARK, interface_method_tag};
use alloc::collections::BTreeMap;
use lamella_metadata::TypeName;

/// Interface method tag to the closed static that accepts the vector as argument zero.
pub(super) struct Routes(BTreeMap<u32, u32>);

impl Routes {
    /// Check calls during lowering against exactly the routes that bind them afterwards.
    pub(super) fn plan(resolver: MetadataResolver<'_>) -> (MetadataResolver<'_>, Self) {
        let mut routes = BTreeMap::new();
        for body in resolver.monomorphized().bodies() {
            let Some(definition) = body.definition.as_deref() else {
                continue;
            };
            let Some(arguments) = body.instantiation.strip_prefix(definition) else {
                continue;
            };
            for &(interface, server) in vectors::INTERFACES {
                if !definition.ends_with(server) {
                    continue;
                }
                let owner = match body.owner {
                    BodyOwner::Own => resolver.assembly(),
                    BodyOwner::Reference(n) => resolver.references()[n as usize],
                };
                let Some((namespace, name)) = server.rsplit_once('.') else {
                    continue;
                };
                let Some(helper) = owner.find_type(namespace, name) else {
                    continue;
                };
                if !owner.is_core_library()
                    || crate::generics::type_def_full_name(owner, helper.token()).as_deref()
                        != Some(definition)
                {
                    continue;
                }
                let Some((namespace, name)) = interface.rsplit_once('.') else {
                    continue;
                };
                let Some(declaration) = owner.find_type(namespace, name) else {
                    continue;
                };
                let spelling = alloc::format!("{interface}{arguments}");
                let identity = TypeName {
                    namespace: "",
                    name: &spelling,
                };
                for method in declaration.methods() {
                    let Some(member) = method.name() else { continue };
                    if vectors::serving_static(server, member) != body.name.as_ref() {
                        continue;
                    }
                    let Some(signature) = method.signature() else {
                        continue;
                    };
                    if let Some(tag) = interface_method_tag(owner, &identity, member, &signature.parameters) {
                        routes.insert(tag, body.index);
                    }
                }
            }
        }
        (resolver.with_vector_methods(&routes), Self(routes))
    }

    /// The RISC-V work list needs the same edge as the final call.
    pub(super) fn target(&self, inst: &Inst) -> Option<(u32, u32)> {
        let (Inst::CallInterface { tag, .. } | Inst::InterfaceFuncAddr { tag, .. }) = inst else {
            return None;
        };
        Some((*tag, *self.0.get(tag)?))
    }

    /// Emit one dispatch function per method actually used. A delegate takes
    /// its address and keeps the receiver. Leave the ordinary interface call
    /// inside the new function intact.
    pub(super) fn bind(&self, funcs: &mut Vec<Function>) {
        if self.0.is_empty() {
            return;
        }
        let first = funcs.len() as u32;
        let mut dispatchers = BTreeMap::new();
        let mut pending = Vec::new();
        for func in funcs.iter_mut() {
            for (_, inst) in func.blocks.iter_mut().flat_map(|block| &mut block.insts) {
                let Some((tag, target)) = self.target(inst) else {
                    continue;
                };
                let callee = *dispatchers.entry(tag).or_insert_with(|| {
                    let index = first + pending.len() as u32;
                    pending.push((tag, target));
                    index
                });
                *inst = match inst {
                    Inst::CallInterface { args, .. } => Inst::Call {
                        callee,
                        args: core::mem::take(args),
                    },
                    Inst::InterfaceFuncAddr { .. } => Inst::FuncAddr { func: callee },
                    _ => unreachable!(),
                };
            }
        }
        for (tag, target) in pending {
            funcs.push(dispatch(tag, target, &funcs[target as usize]));
        }
    }
}

fn dispatch(tag: u32, callee: u32, helper: &Function) -> Function {
    let (mut mb, args) = MirBuilder::new(&helper.params);
    let result_type = helper.ret.unwrap_or(MirType::I32);
    // A deferred failure has a trap body without a signature. Preserve
    // its call edge so the link check can report the original cause.
    if let Some(&object) = args.first() {
        let descriptor = mb.emit(MirType::I32, Inst::LoadTypeDesc { object });
        let shape = mb.emit(
            MirType::I32,
            Inst::DescriptorWord {
                descriptor,
                offset: 0,
            },
        );
        let vector = mb.emit(
            MirType::I32,
            Inst::ConstInt {
                ty: MirType::I32,
                value: i64::from(ARRAY_DESC_MARK | 1),
            },
        );
        let matches = mb.emit(
            MirType::I32,
            Inst::Compare {
                op: CmpOp::Eq,
                lhs: shape,
                rhs: vector,
            },
        );
        let array = mb.block();
        let ordinary = mb.block();
        mb.branch(matches, array, ordinary);
        mb.at(ordinary);
        let result = mb.emit(
            result_type,
            Inst::CallInterface {
                tag,
                args: args.clone(),
                returns_value: helper.ret.is_some(),
            },
        );
        if helper.ret.is_some() {
            mb.ret(result)
        } else {
            mb.ret_void()
        }
        mb.at(array);
    }
    let result = mb.emit(result_type, Inst::Call { callee, args });
    if helper.ret.is_some() {
        mb.ret(result)
    } else {
        mb.ret_void()
    }
    mb.finish(helper.ret)
}
