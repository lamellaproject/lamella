//! Native images bind the collector controls and weak reference cells.

use super::*;
use cil::CallResolver;
use lamella_metadata::{Method, MethodSig, TypeName};

pub(super) fn required(
    core: &Assembly,
    owner: &TypeName,
    method: &Method,
    signature: Option<&MethodSig>,
) -> bool {
    if owner.namespace != "System" || !core.is_core_library() {
        return false;
    }
    if owner.name == "WeakReference" {
        return matches!(
            method.name(),
            Some("MakeWeakCell" | "ReadWeakCell" | "WriteWeakCell")
        );
    }
    if owner.name != "GC" {
        return false;
    }
    match method.name() {
        // The class library implements every overload with parameters.
        // An unreadable signature must still fail in required_body.
        Some("Collect") => signature.is_none_or(|s| s.parameters.is_empty()),
        Some("WaitForPendingFinalizers" | "SuppressFinalize" | "ReRegisterForFinalize") => true,
        _ => false,
    }
}

/// Check the emission before looking for CIL. A missing marker, an unexpected
/// signature or a missing native body must stop even a lenient library build.
pub(super) fn required_body<'a>(
    assembly: &'a Assembly<'a>,
    references: &[&'a Assembly<'a>],
    owner: &TypeName<'a>,
    method: &Method<'a>,
    signature: &Option<MethodSig>,
) -> Result<Function, BuildError> {
    if assembly.is_runtime_provided(method.token())
        && let SeamEmission::Synthesized(body) = synthesized_seam_body(
            assembly,
            references,
            owner,
            method,
            signature,
            SeamTarget::Library,
        )
    {
        return Ok(body);
    }
    Err(lower_cil_error(
        assembly,
        method.rid(),
        cil::CilError::BadOperand,
    ))
}

pub(super) fn body(core: &Assembly, method: &Method, sig: &MethodSig) -> Option<Function> {
    if !method.is_static()
        || method.is_virtual()
        || sig.has_this
        || sig.explicit_this
        || sig.is_vararg
        || sig.generic_param_count != 0
        || !sig.required_modifiers.is_empty()
        || !core.is_runtime_provided(method.token())
    {
        return None;
    }
    let name = method.name()?;
    if matches!(name, "MakeWeakCell" | "ReadWeakCell" | "WriteWeakCell") {
        // Only the class library can construct the opaque cell. Reject a
        // mismatched signature before it can be used as a field address.
        if method.flags() & 7 != 1 {
            return None;
        }
        return weak_cell(name, &sig.parameters, &sig.return_type);
    }
    if sig.return_type != SigType::Void {
        return None;
    }
    let (import, can_fail) = match (name, sig.parameters.as_slice()) {
        // GC.Collect returns normally even if the collector declines the
        // request because it cannot track all the pinned objects.
        ("Collect", []) => ("lamella_gc_force", false),
        ("WaitForPendingFinalizers", []) => ("lamella_gc_wait", false),
        ("SuppressFinalize", [SigType::Object]) => ("lamella_gc_suppress", false),
        ("ReRegisterForFinalize", [SigType::Object]) => ("lamella_gc_reregister", true),
        _ => return None,
    };
    let object = MirType::ObjectRef;
    let types = if sig.parameters.is_empty() {
        &[][..]
    } else {
        &[object][..]
    };
    let (mut b, params) = MirBuilder::new(types);
    let done = b.block();
    let mut args = Vec::new();
    if let Some(&arg) = params.first() {
        // Check null before entering the runtime, including in an image
        // with no finalizers. The constructor records the parameter name.
        let address = b.emit(
            MirType::I32,
            Inst::Convert {
                value: arg,
                kind: ConvKind::RefToInt,
            },
        );
        let valid = b.block();
        let null = b.block();
        b.branch(address, valid, null);
        b.at(null);
        argument_null(&mut b, core, done)?;
        b.at(valid);
        args.push(address);
    }
    let call = Inst::PInvoke {
        import: import.into(),
        args,
    };
    if can_fail {
        // A zero result means there is no record for the new registration.
        let success = b.emit(MirType::I32, call);
        let exhausted = b.block();
        b.branch(success, done, exhausted);
        b.at(exhausted);
        let tag = b.emit(
            MirType::I32,
            Inst::ConstInt {
                ty: MirType::I32,
                value: i64::from(cil::ImplicitFault::HEAP.tag()),
            },
        );
        b.publish_exception(tag, None);
    } else {
        b.side(call);
    }
    b.ret_void();
    b.at(done);
    b.ret_void();
    Some(b.finish(None))
}

fn weak_cell(name: &str, params: &[SigType], result: &SigType) -> Option<Function> {
    let object = MirType::ObjectRef;
    match (name, params, result) {
        ("MakeWeakCell", [SigType::Object], SigType::Object) => {
            let (mut b, args) = MirBuilder::new(&[object]);
            let descriptor = b.emit(
                MirType::I32,
                Inst::PInvoke {
                    import: "lamella_gc_weak_cell_type".into(),
                    args: Vec::new(),
                },
            );
            let size = b.emit(
                MirType::I32,
                Inst::ConstInt {
                    ty: MirType::I32,
                    value: 4,
                },
            );
            // The target remains a managed argument across allocation.
            // A collection can move it before the store into the cell.
            let cell = b.emit(
                object,
                Inst::PInvoke {
                    import: "lamella_gc_alloc".into(),
                    args: vec![size, descriptor],
                },
            );
            let address = b.emit(
                MirType::I32,
                Inst::Convert {
                    value: cell,
                    kind: ConvKind::RefToInt,
                },
            );
            let ready = b.block();
            let exhausted = b.block();
            b.branch(address, ready, exhausted);
            b.at(exhausted);
            let tag = b.emit(
                MirType::I32,
                Inst::ConstInt {
                    ty: MirType::I32,
                    value: i64::from(cil::ImplicitFault::HEAP.tag()),
                },
            );
            b.publish_exception(tag, None);
            b.ret(cell);
            b.at(ready);
            b.side(Inst::FieldStore {
                base: cell,
                offset: 0,
                value: args[0],
            });
            b.ret(cell);
            Some(b.finish(Some(object)))
        }
        ("ReadWeakCell", [SigType::Object], SigType::Object) => {
            let (mut b, args) = MirBuilder::new(&[object]);
            let target = b.emit(
                object,
                Inst::FieldLoad {
                    base: args[0],
                    offset: 0,
                },
            );
            b.ret(target);
            Some(b.finish(Some(object)))
        }
        ("WriteWeakCell", [SigType::Object, SigType::Object], SigType::Void) => {
            let (mut b, args) = MirBuilder::new(&[object, object]);
            b.side(Inst::FieldStore {
                base: args[0],
                offset: 0,
                value: args[1],
            });
            b.ret_void();
            Some(b.finish(None))
        }
        _ => None,
    }
}

fn argument_null(b: &mut MirBuilder, core: &Assembly, failed: usize) -> Option<()> {
    let ty = core.find_type("System", "ArgumentNullException")?;
    let layout = MetadataResolver::new(core)
        .catch_binding_layout(&lamella_cil::Operand::Token(ty.token()))?;
    let ctor = ty.methods().find(|m| {
        m.name() == Some(".ctor")
            && m.signature().is_some_and(|s| {
                s.has_this && s.return_type == SigType::Void && s.parameters == [SigType::String]
            })
    })?;
    let instance = b.emit(
        MirType::ObjectRef,
        Inst::Alloc {
            handle: layout.handle,
            payload_size: layout.size,
            ref_offsets: layout.reference_offsets.into_boxed_slice(),
        },
    );
    let name = b.emit(
        MirType::ObjectRef,
        Inst::StringLiteral {
            utf16: "obj".encode_utf16().collect(),
        },
    );
    b.call_preserving_exception(
        Inst::Call {
            callee: ctor.rid(),
            args: vec![instance, name],
        },
        failed,
    );
    let tag = lamella_metadata::exception_tag_for_name("System", "ArgumentNullException");
    let tag = b.emit(
        MirType::I32,
        Inst::ConstInt {
            ty: MirType::I32,
            value: i64::from(tag),
        },
    );
    b.publish_exception(tag, Some(instance));
    b.ret_void();
    Some(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn weak_cell_helpers_accept_only_the_three_private_signatures() {
        use SigType::{Object, Void};
        for (name, params, ret) in [
            ("MakeWeakCell", &[Object][..], Object),
            ("ReadWeakCell", &[Object][..], Object),
            ("WriteWeakCell", &[Object, Object][..], Void),
        ] {
            let body = weak_cell(name, params, &ret).unwrap();
            lamella_ir::verify(&body).expect("valid weak cell helper");
            assert!(weak_cell(name, &[], &ret).is_none());
            assert!(weak_cell(name, params, &SigType::I4).is_none());
            assert!(weak_cell(name, &[SigType::I4], &ret).is_none());
        }
        assert!(weak_cell("Unknown", &[Object], &Object).is_none());
    }

    #[test]
    fn weak_cell_target_stays_a_reference_until_after_allocation() {
        let body = weak_cell("MakeWeakCell", &[SigType::Object], &SigType::Object).unwrap();
        let entry = &body.blocks[0];
        let target = entry.params[0];
        assert_eq!(body.value_types[target.0 as usize], MirType::ObjectRef);
        let cell = entry
            .insts
            .iter()
            .find_map(|(id, inst)| match inst {
                Inst::PInvoke { import, args } if &**import == "lamella_gc_alloc" => {
                    assert!(!args.contains(&target));
                    Some(*id)
                }
                _ => None,
            })
            .unwrap();
        let stores: Vec<_> = body
            .blocks
            .iter()
            .flat_map(|b| &b.insts)
            .filter_map(|(_, i)| {
                if let Inst::FieldStore {
                    base,
                    offset,
                    value,
                } = i
                {
                    Some((*base, *offset, *value))
                } else {
                    None
                }
            })
            .collect();
        assert_eq!(stores, [(cell, 0, target)]);
    }
}
