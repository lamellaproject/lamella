//! What an access does when the initializer of its class has not ended well. It waits while
//! another thread runs the initializer, and it raises a failure, whose cause is kept even
//! when the first handler ignores it.

use super::*;

const UNRECORDED: u32 = 3;

// The key is a static address. Neither it nor the tag points into the heap.
// The other four words are references, including the cause of an earlier
// failure when one initializer called another.
const NEXT: u32 = 0;
const KEY: u32 = 4;
const NAME: u32 = 8;
const TAG: u32 = 12;
const PAYLOAD: u32 = 16;
const WRAPPER: u32 = 20;

fn address(mb: &mut MirBuilder, head: StaticOwner) -> ValueId {
    let value = mb.emit(
        MirType::ManagedPtr,
        Inst::StaticAddr {
            owner: head,
            offset: 0,
        },
    );
    mb.emit(
        MirType::ObjectRef,
        Inst::Convert {
            kind: ConvKind::IntToRef,
            value,
        },
    )
}

/// The thunk that ran the initializer calls this with the original exception
/// in flight and a flag that says the initializer has ended. Every other
/// call comes from an access to the class. The flag marks a failure even
/// when the heap had no room for the record. No path here needs the
/// constructor or the text of an exception message.
pub(super) fn unfinished(head: StaticOwner) -> Function {
    let object = MirType::ObjectRef;
    let (mut mb, args) = MirBuilder::new(&[MirType::ManagedPtr, object]);
    let flag = args[0];
    let read = Inst::Load {
        address: flag,
        width: 4,
        signed: false,
    };
    let runs = |mb: &mut MirBuilder, state| {
        let rhs = word(mb, UNRECORDED);
        let op = CmpOp::UnsignedGt;
        mb.emit(MirType::I32, Inst::Compare { op, lhs: state, rhs })
    };
    let state = mb.emit(MirType::I32, read.clone());
    let key = mb.emit(
        object,
        Inst::Convert {
            kind: ConvKind::IntToRef,
            value: flag,
        },
    );
    let running = mb.block();
    let ended = mb.block();
    let done = mb.block();
    let entered = mb.block();
    let waited = mb.block();
    let check = mb.block();
    let missing = mb.block();
    let first = mb.block();
    let retry = mb.block();
    let save = mb.block();
    let failed = mb.block();
    let raise = mb.block();
    let unended = runs(&mut mb, state);
    mb.branch(unended, running, entered);
    mb.at(entered);
    mb.jump(check, vec![state]);

    // Where it still runs behind this call, it runs on this thread, or
    // waiting for it would be a deadlock.
    mb.at(running);
    mb.side(Inst::PInvoke {
        import: RUNNING_INITIALIZER.into(),
        args: vec![flag],
    });
    let state = mb.emit(MirType::I32, read);
    let unended = runs(&mut mb, state);
    mb.branch(unended, done, ended);
    mb.at(ended);
    let well = matches_tag(&mut mb, state, TYPE_INIT_RAN as u32);
    mb.branch(well, done, waited);
    mb.at(waited);
    mb.jump(check, vec![state]);
    mb.at(done);
    mb.ret_void();

    let state = mb.enter(check, &[MirType::I32])[0];
    let recorded = matches_tag(&mut mb, state, TYPE_INIT_POISONED as u32);
    mb.branch(recorded, raise, missing);

    mb.at(missing);
    // The address of the list head asks for the reserve without referring
    // to it here. An image with no reading handler can omit both reserves.
    let marker = address(&mut mb, head);
    let exhausted = word(&mut mb, ImplicitFault::HEAP.tag());
    let fresh = matches_tag(&mut mb, state, TYPE_INIT_RAN as u32);
    mb.branch(fresh, first, retry);

    mb.at(first);
    let tag = mb.load_own_static(MirType::I32, cil::G_EXCEPTION_TAG_OFFSET);
    let payload = mb.load_own_static(object, cil::G_EXCEPTION_MESSAGE_OFFSET);
    mb.jump(save, vec![tag, payload]);

    // If the first allocation failed, only the memory failure survived.
    // Retry the allocation on each access until we can keep its wrapper.
    mb.at(retry);
    mb.jump(save, vec![exhausted, marker]);

    let cause = mb.enter(save, &[MirType::I32, object]);
    let clear = word(&mut mb, 0);
    mb.store_own_static(cil::G_EXCEPTION_TAG_OFFSET, clear);
    // The allocation can let other threads run while finalizers make room.
    // They wait until the flag says how the initializer has ended.
    let recording = mb.frame_address();
    mb.side(Inst::Store {
        address: flag,
        width: 4,
        value: recording,
    });
    // Row zero cannot name a declared type. Only the program allocates
    // these records, and a handler never receives one as its exception.
    let node = allocate(
        &mut mb,
        cil::ReferenceLayout {
            handle: TypeHandle(Token::new(table::TYPE_DEF, 0).0),
            size: WRAPPER + 4,
            reference_offsets: vec![NEXT, NAME, PAYLOAD, WRAPPER],
        },
        failed,
    );
    let previous = mb.emit(
        object,
        Inst::StaticLoad {
            owner: head,
            offset: 0,
        },
    );
    for (offset, value) in [
        (NEXT, previous),
        (KEY, key),
        (NAME, args[1]),
        (TAG, cause[0]),
        (PAYLOAD, cause[1]),
    ] {
        mb.side(Inst::FieldStore {
            base: node,
            offset,
            value,
        });
    }
    mb.side(Inst::StaticStore {
        owner: head,
        offset: 0,
        value: node,
    });
    let poisoned = word(&mut mb, TYPE_INIT_POISONED as u32);
    mb.side(Inst::Store {
        address: flag,
        width: 4,
        value: poisoned,
    });
    mb.jump(raise, Vec::new());

    mb.at(raise);
    let wrapper = word(&mut mb, ImplicitFault::INITIALIZER.tag());
    mb.publish_exception(wrapper, Some(key));
    mb.ret_void();

    mb.at(failed);
    let missing = word(&mut mb, UNRECORDED);
    mb.side(Inst::Store {
        address: flag,
        width: 4,
        value: missing,
    });
    mb.publish_exception(exhausted, Some(marker));
    mb.ret_void();
    mb.finish(None)
}

/// A throw can supply an ordinary object, including a wrapper that the
/// program constructed. Only a key on the list denotes a deferred wrapper.
pub(super) fn supplied(
    mb: &mut MirBuilder,
    resolver: &MetadataResolver<'_>,
    args: &[ValueId],
    head: StaticOwner,
    factory: u32,
    exhausted: usize,
) {
    let object = MirType::ObjectRef;
    let check = mb.block();
    let search = mb.block();
    let explicit = mb.block();
    let marker = address(mb, head);
    let missing = mb.emit(
        MirType::I32,
        Inst::Compare {
            op: CmpOp::Eq,
            lhs: args[1],
            rhs: marker,
        },
    );
    mb.branch(missing, exhausted, check);
    mb.at(check);
    let wrapper = matches_tag(mb, args[0], ImplicitFault::INITIALIZER.tag());
    mb.branch(wrapper, search, explicit);
    mb.at(explicit);
    mb.ret(args[1]);

    mb.at(search);
    let first = mb.emit(
        object,
        Inst::StaticLoad {
            owner: head,
            offset: 0,
        },
    );
    let scan = mb.block();
    let compare = mb.block();
    let next = mb.block();
    let found = mb.block();
    mb.jump(scan, vec![first]);
    let node = mb.enter(scan, &[object])[0];
    mb.branch(node, compare, explicit);
    mb.at(compare);
    let field =
        |mb: &mut MirBuilder, offset| mb.emit(object, Inst::FieldLoad { base: node, offset });
    let key = field(mb, KEY);
    let same = mb.emit(
        MirType::I32,
        Inst::Compare {
            op: CmpOp::Eq,
            lhs: args[1],
            rhs: key,
        },
    );
    mb.branch(same, found, next);
    mb.at(next);
    let link = field(mb, NEXT);
    mb.jump(scan, vec![link]);

    mb.at(found);
    let saved = field(mb, WRAPPER);
    let cached = mb.block();
    let make = mb.block();
    mb.branch(saved, cached, make);
    mb.at(cached);
    mb.ret(saved);

    // The inner exception is the one that escaped the initializer
    // (ECMA-334 2nd ed 23.3, How exceptions are handled). The factory
    // also resolves implicit faults and failures of other initializers.
    mb.at(make);
    let cause = mb.emit(
        MirType::I32,
        Inst::FieldLoad {
            base: node,
            offset: TAG,
        },
    );
    let payload = field(mb, PAYLOAD);
    // A saved marker denotes the cause itself. If building any other
    // cause runs out of memory, let the caller handle that new failure.
    let reserved = mb.emit(
        MirType::I32,
        Inst::Compare {
            op: CmpOp::Eq,
            lhs: payload,
            rhs: marker,
        },
    );
    let inner = mb.emit(
        object,
        Inst::Call {
            callee: factory,
            args: vec![cause, payload, reserved],
        },
    );
    let construct = mb.block();
    mb.branch(inner, construct, exhausted);
    mb.at(construct);
    let Some(layout) = resolver.fault_layout("System", "TypeInitializationException") else {
        mb.unreachable();
        return;
    };
    let handle = layout.handle;
    let instance = allocate(mb, layout, exhausted);
    let name = field(mb, NAME);
    let Some(call) = constructor(resolver, handle, vec![instance, name, inner]) else {
        mb.unreachable();
        return;
    };
    mb.call_preserving_exception(call, exhausted);
    // An allocation can let another handler run. If that handler already
    // saved the wrapper, both handlers must return the same object.
    let existing = field(mb, WRAPPER);
    let reuse = mb.block();
    let publish = mb.block();
    mb.branch(existing, reuse, publish);
    mb.at(reuse);
    mb.ret(existing);
    mb.at(publish);
    mb.side(Inst::FieldStore {
        base: node,
        offset: WRAPPER,
        value: instance,
    });
    mb.ret(instance);
}

/// Resolve the constructor in the assembly that owns the descriptor.
/// Its managed body sets the type name, message and original cause.
fn constructor(
    resolver: &MetadataResolver<'_>,
    handle: TypeHandle,
    args: Vec<ValueId>,
) -> Option<Inst> {
    let reference = crate::resolver::reference_handle_parts(handle);
    let owner = match reference {
        Some((ordinal, _)) => *resolver.references().get(ordinal)?,
        None => resolver.assembly(),
    };
    let (callee, ty, params) = wrapper_constructor(owner)?;
    if reference.is_none() {
        return Some(Inst::Call { callee, args });
    }
    let declaring = crate::resolver::symbol_type_name(owner, ty);
    let symbol =
        crate::resolver::method_symbol(&declaring, owner, ".ctor", &params, &SigType::Void);
    Some(Inst::PInvoke {
        import: symbol.into(),
        args,
    })
}

pub(super) fn wrapper_constructor(owner: &Assembly<'_>) -> Option<(u32, Token, [SigType; 2])> {
    let exception = owner.find_type("System", "Exception")?.token();
    let ty = owner.find_type("System", "TypeInitializationException")?;
    let params = [SigType::String, SigType::Class(exception)];
    let ctor = ty.methods().find(|m| {
        m.name() == Some(".ctor")
            && !m.is_static()
            && m.signature().is_some_and(|s| {
                s.has_this
                    && !s.explicit_this
                    && !s.is_vararg
                    && s.generic_param_count == 0
                    && s.required_modifiers.is_empty()
                    && s.return_type == SigType::Void
                    && s.parameters == params
            })
    })?;
    Some((ctor.rid(), ty.token(), params))
}
