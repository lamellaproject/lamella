//! Shared first pass for native programs with exception filters.

use super::*;
use cil::filters::{CHOICE, HEAD, NEXT, SEARCH, STATE, TEST};

pub(super) fn append(
    statics: &mut AssemblyStatics,
    funcs: &mut Vec<Function>,
    names: &mut Vec<alloc::string::String>,
    filtered: bool,
) -> Result<(), BuildError> {
    // Both addresses point into native stack frames. Managed references
    // stay in the owning frame's traced cells.
    let owner = region(statics, "__lamella_filter_chain", 8, Vec::new())?;
    let (mut mb, _) = MirBuilder::new(&[]);
    let state = mb.emit(MirType::ManagedPtr, Inst::StaticAddr { owner, offset: 0 });
    mb.ret(state);
    funcs.push(mb.finish(Some(MirType::ManagedPtr)));
    names.push(STATE.into());
    if filtered {
        funcs.push(search(owner));
    } else {
        // With no filter to run, a library's finally can continue without
        // materializing the exception or leaving a cached decision.
        let ptr = MirType::NativeInt;
        let (mut mb, _) = MirBuilder::new(&[ptr]);
        let none = mb.emit(ptr, Inst::ConstInt { ty: ptr, value: 0 });
        mb.ret(none);
        funcs.push(mb.finish(Some(ptr)));
    }
    names.push(SEARCH.into());
    if filtered {
        funcs.push(switch(owner));
        names.push("__lamella_filter_switch".into());
    }
    Ok(())
}

/// The handler search follows the throwing thread's call stack
/// (ECMA-335, sixth edition, I.12.4.2.5). Keep its two native addresses
/// in the suspended call to the scheduler. A resumed thread returns
/// through its own call and restores its own pair. A new thread starts
/// with both words clear, even when reusing a previous thread's place.
fn switch(owner: StaticOwner) -> Function {
    let ptr = MirType::NativeInt;
    let (mut mb, args) = MirBuilder::new(&[ptr, ptr]);
    let head = mb.emit(ptr, Inst::StaticLoad { owner, offset: HEAD });
    let choice = mb.emit(ptr, Inst::StaticLoad { owner, offset: CHOICE });
    let zero = word(&mut mb, 0);
    for offset in [HEAD, CHOICE] {
        mb.side(Inst::StaticStore { owner, offset, value: zero });
    }
    mb.side(Inst::PInvoke {
        import: "__lamella_worker_switch".into(),
        args,
    });
    for (offset, value) in [(HEAD, head), (CHOICE, choice)] {
        mb.side(Inst::StaticStore { owner, offset, value });
    }
    mb.ret_void();
    mb.finish(None)
}

/// Return zero on a normal leave. Otherwise return the address of the
/// selected record, or a non-address (one) once all clauses decline.
/// Until a handler takes the exception, each cleanup saves this decision
/// with the pending tag and object. No filter should be called twice.
fn search(owner: StaticOwner) -> Function {
    let ptr = MirType::NativeInt;
    let object = MirType::ObjectRef;
    let (mut mb, args) = MirBuilder::new(&[ptr]);
    let zero = word(&mut mb, 0);
    let one = word(&mut mb, 1);
    let none = mb.emit(ptr, Inst::ConstInt { ty: ptr, value: 0 });
    let unhandled = mb.emit(ptr, Inst::ConstInt { ty: ptr, value: 1 });
    let normal = mb.block();
    let check = mb.block();
    let cached = mb.block();
    let begin = mb.block();
    let scan = mb.block();
    let test = mb.block();
    let decline = mb.block();
    let decide = mb.block();
    let tag = mb.load_own_static(MirType::I32, cil::G_EXCEPTION_TAG_OFFSET);
    mb.branch(tag, check, normal);
    mb.at(normal);
    mb.ret(none);
    mb.at(check);
    let previous = mb.emit(
        ptr,
        Inst::StaticLoad {
            owner,
            offset: CHOICE,
        },
    );
    let available = mb.block();
    mb.branch(previous, cached, available);
    // No enclosing catch or filter can see this exception. Leave it
    // untouched, without asking the factory to allocate an object.
    mb.at(available);
    mb.branch(args[0], begin, normal);
    mb.at(cached);
    mb.ret(previous);

    // A filter can call managed code, including another filtered try.
    // Give it a new search boundary and no exception in flight. The
    // original object remains a live root across each call.
    mb.at(begin);
    let head = mb.emit(
        ptr,
        Inst::StaticLoad {
            owner,
            offset: HEAD,
        },
    );
    mb.side(Inst::StaticStore {
        owner,
        offset: HEAD,
        value: zero,
    });
    let payload = mb.load_own_static(object, cil::G_EXCEPTION_MESSAGE_OFFSET);
    mb.store_own_static(cil::G_EXCEPTION_TAG_OFFSET, zero);
    let exception = mb.emit(
        object,
        Inst::PInvoke {
            import: cil::CAUGHT_EXCEPTION.into(),
            args: vec![tag, payload, one],
        },
    );
    let current = mb.cur;
    let actual = cil::caught_exception_tag(
        tag,
        exception,
        &mut mb.value_types,
        &mut mb.blocks[current].insts,
    );
    mb.jump(scan, vec![args[0]]);
    let record = mb.enter(scan, &[ptr])[0];
    let miss = mb.block();
    mb.branch(record, test, miss);
    mb.at(miss);
    mb.jump(decide, vec![unhandled]);

    mb.at(test);
    let target = mb.emit(
        MirType::I32,
        Inst::FieldLoad {
            base: record,
            offset: TEST,
        },
    );
    let accepted = mb.emit(
        MirType::I32,
        Inst::CallIndirect {
            target,
            args: vec![record, exception, actual],
            returns_value: true,
        },
    );
    let thrown = mb.load_own_static(MirType::I32, cil::G_EXCEPTION_TAG_OFFSET);
    let answer = mb.block();
    mb.branch(thrown, decline, answer);
    mb.at(answer);
    let take = mb.block();
    mb.branch(accepted, take, decline);
    mb.at(take);
    mb.jump(decide, vec![record]);

    mb.at(decline);
    mb.store_own_static(cil::G_EXCEPTION_TAG_OFFSET, zero);
    mb.side(Inst::StaticStore {
        owner,
        offset: CHOICE,
        value: zero,
    });
    let next = mb.emit(
        ptr,
        Inst::FieldLoad {
            base: record,
            offset: NEXT,
        },
    );
    mb.jump(scan, vec![next]);

    let selected = mb.enter(decide, &[ptr])[0];
    mb.side(Inst::StaticStore {
        owner,
        offset: HEAD,
        value: head,
    });
    mb.side(Inst::StaticStore {
        owner,
        offset: CHOICE,
        value: selected,
    });
    mb.publish_exception(actual, Some(exception));
    mb.ret(selected);
    mb.finish(Some(ptr))
}
