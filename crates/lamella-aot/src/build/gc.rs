//! Native images bind the four collector operations even when the class
//! library allows an empty implementation on a tier without a collector.

use super::*;
use cil::CallResolver;
use lamella_metadata::{Method, MethodSig, TypeName};

pub(super) fn required(
    core: &Assembly,
    owner: &TypeName,
    method: &Method,
    signature: Option<&MethodSig>,
) -> bool {
    if (owner.namespace, owner.name) != ("System", "GC") || !core.is_core_library() {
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
        && let SeamEmission::Synthesized(body) =
            synthesized_seam_body(assembly, references, owner, method, signature, SeamTarget::Library)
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
        || sig.return_type != SigType::Void
        || !core.is_runtime_provided(method.token())
    {
        return None;
    }
    let (import, can_fail) = match (method.name()?, sig.parameters.as_slice()) {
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
