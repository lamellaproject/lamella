//! The first pass through exception clauses (ECMA-335 I.12.4.2.5).
//!
//! A catch in a caller can decide which cleanup runs in a callee. Each
//! invocation therefore keeps a chain of records on its own stack. A
//! record holds the next record, a test function and the addresses of
//! the variables its filter shares with the method. It is visible to a
//! callee only for the duration of the protected call.
//!
//! The first filter or finally starts the search. The program's search
//! function records the address of the chosen clause. The existing unwind
//! path then visits cleanups and handlers in the usual order. Saving the
//! decision together with the exception lets a cleanup replace either.

use super::*;
use core::cell::RefCell;

pub(crate) const STATE: &str = "__lamella_filter_state";
pub(crate) const SEARCH: &str = "__lamella_search_handlers";
pub(crate) const HEAD: u32 = 0;
pub(crate) const CHOICE: u32 = 4;
pub(crate) const NEXT: u32 = 0;
pub(crate) const TEST: u32 = 4;
const FIELDS: u32 = 8;
const PARAMETERS: [MirType; 3] = [MirType::NativeInt, MirType::ObjectRef, MirType::I32];

/// Outlined clause tests share the program's function index space.
/// A generic method and its resolver can both contribute tests.
pub struct ExceptionTests(RefCell<(usize, Vec<Function>)>);

impl ExceptionTests {
    pub(crate) fn new(first: usize) -> Self {
        Self(RefCell::new((first, Vec::new())))
    }

    fn add(&self, test: Function) -> u32 {
        let mut pending = self.0.borrow_mut();
        let index = pending.0 + pending.1.len();
        pending.1.push(test);
        index as u32
    }

    pub(crate) fn append_to(&self, functions: &mut Vec<Function>) {
        let mut pending = self.0.borrow_mut();
        debug_assert_eq!(functions.len(), pending.0);
        functions.append(&mut pending.1);
        pending.0 = functions.len();
    }
}

fn unsupported() -> CilError {
    CilError::UnsupportedControlFlow(ControlFlowGap::ExceptionFilter)
}

fn filter_code<'a>(
    code: &'a [Instruction],
    clause: &EhClause,
) -> Result<&'a [Instruction], CilError> {
    let EhKind::Filter { filter_start } = clause.kind else {
        return Err(unsupported());
    };
    let slice = code
        .get(filter_start as usize..clause.handler_range.start as usize)
        .ok_or_else(unsupported)?;
    if slice.last().is_none_or(|i| i.opcode != Opcode::Endfilter) {
        return Err(unsupported());
    }
    Ok(slice)
}

/// Keep shared variables in the method's stack cells. In particular,
/// storing a catch variable must survive both a false result and a call
/// which throws before the filter reaches endfilter.
#[derive(Default)]
pub(super) struct Captures {
    pub args: Vec<Option<u32>>,
    pub locals: Vec<Option<u32>>,
    size: u32,
}

impl Captures {
    pub fn scan(
        body: &MethodBodyImage,
        args: &[MirType],
        locals: &[MirType],
    ) -> Result<Self, CilError> {
        let mut result = Self {
            args: vec![None; args.len()],
            locals: vec![None; locals.len()],
            size: FIELDS,
        };
        let mut capture = |slot: &mut Option<u32>, ty: MirType| -> Result<(), CilError> {
            // Do not put an interior pointer into an untraced cell, or
            // treat a shared struct as a one-word value.
            if !is_cell_backable(ty) && ty != MirType::ObjectRef {
                return Err(unsupported());
            }
            if slot.is_none() {
                *slot = Some(result.size);
                result.size += 4;
            }
            Ok(())
        };
        for clause in &body.handlers {
            let EhKind::Filter { filter_start } = clause.kind else {
                continue;
            };
            let code = filter_code(&body.code, clause)?;
            if scan_slots(code).0 > args.len() {
                return Err(unsupported());
            }
            for (n, &ty) in args.iter().enumerate() {
                if names_argument(code, n as u16) {
                    capture(&mut result.args[n], ty)?;
                }
            }
            for inst in code {
                let Some(n) = local_load_slot(inst).or_else(|| local_store_slot(inst)) else {
                    continue;
                };
                let ty = *locals.get(n).ok_or_else(unsupported)?;
                // A struct used only inside a filter is an ordinary local
                // of the test. It never has to cross a frame boundary.
                if matches!(ty, MirType::ValueType { .. })
                    && !body.code.iter().enumerate().any(|(i, other)| {
                        !(filter_start..clause.handler_range.start).contains(&(i as u32))
                            && local_load_slot(other).or_else(|| local_store_slot(other)) == Some(n)
                    })
                {
                    continue;
                }
                capture(&mut result.locals[n], ty)?;
            }
        }
        Ok(result)
    }

    pub fn arg(&self, n: usize) -> Option<u32> {
        self.args.get(n).copied().flatten()
    }

    pub fn local(&self, n: usize) -> Option<u32> {
        self.locals.get(n).copied().flatten()
    }
}

pub(super) fn entry(types: &mut Vec<MirType>) -> Vec<ValueId> {
    PARAMETERS.iter().map(|&ty| new_value(types, ty)).collect()
}

/// Rebase branches onto the outlined body. Branching across its
/// boundary would give the second pass control during the first.
fn outline(
    body: &MethodBodyImage,
    clause: &EhClause,
    resolver: &dyn CallResolver,
    args: &[MirType],
    locals: &[MirType],
    narrowing: Narrowing<'_>,
    captures: &Captures,
) -> Result<Function, CilError> {
    let EhKind::Filter { filter_start } = clause.kind else {
        return Err(unsupported());
    };
    let mut code = filter_code(&body.code, clause)?.to_vec();
    let adjust = |target: &mut u32| {
        if !(filter_start..clause.handler_range.start).contains(target) {
            return Err(unsupported());
        }
        *target -= filter_start;
        Ok(())
    };
    for inst in &mut code {
        match &mut inst.operand {
            Operand::Target(target) => adjust(target)?,
            Operand::Switch(targets) => {
                for target in targets {
                    adjust(target)?;
                }
            }
            _ => {}
        }
    }
    let test = MethodBodyImage {
        code: code.into_boxed_slice(),
        handlers: Box::default(),
        max_stack: body.max_stack,
        init_locals: true,
        local_var_sig: body.local_var_sig,
    };
    let (test, _) = lower_body(
        &test,
        resolver,
        args,
        locals,
        Returns::Value(MirType::I32),
        narrowing,
        crate::BuildKind::Release,
        Some(captures),
    )?;
    Ok(test)
}

fn typed(matcher: &DispatchMatch) -> Function {
    let mut types = Vec::new();
    let params = entry(&mut types);
    let mut insts = Vec::new();
    let result = match_tag(matcher, params[2], &mut types, &mut insts);
    Function {
        params: PARAMETERS.to_vec(),
        ret: Some(MirType::I32),
        entry: BlockId(0),
        value_types: types,
        blocks: vec![BasicBlock {
            params,
            insts,
            terminator: Some(Terminator::Return(Some(result))),
        }],
    }
}

type Instructions = Vec<(ValueId, Inst)>;

fn emit(ty: MirType, inst: Inst, types: &mut Vec<MirType>, code: &mut Instructions) -> ValueId {
    let id = new_value(types, ty);
    code.push((id, inst));
    id
}

pub(super) fn store(
    base: ValueId,
    offset: u32,
    value: ValueId,
    types: &mut Vec<MirType>,
    code: &mut Instructions,
) {
    emit(
        MirType::I32,
        Inst::FieldStore {
            base,
            offset,
            value,
        },
        types,
        code,
    );
}

pub(super) fn search(first: ValueId, types: &mut Vec<MirType>, code: &mut Instructions) -> ValueId {
    emit(
        MirType::NativeInt,
        Inst::PInvoke {
            import: SEARCH.into(),
            args: vec![first],
        },
        types,
        code,
    )
}

/// An initializer's failure is caught by the runtime and wrapped. The
/// caller can filter the wrapper, never the cause. Keep the saved chain
/// outside the initializer's search and discard any decision on its return.
pub(crate) fn isolated_call(
    call: Inst,
    types: &mut Vec<MirType>,
    code: &mut Instructions,
) -> ValueId {
    let state = emit(
        MirType::ManagedPtr,
        Inst::PInvoke {
            import: STATE.into(),
            args: vec![],
        },
        types,
        code,
    );
    let previous = emit(
        MirType::NativeInt,
        Inst::FieldLoad {
            base: state,
            offset: HEAD,
        },
        types,
        code,
    );
    let choice = emit(
        MirType::NativeInt,
        Inst::FieldLoad {
            base: state,
            offset: CHOICE,
        },
        types,
        code,
    );
    let zero = emit(MirType::I32, zero_inst(MirType::I32), types, code);
    store(state, HEAD, zero, types, code);
    store(state, CHOICE, zero, types, code);
    let value = emit(MirType::I32, call, types, code);
    store(state, HEAD, previous, types, code);
    store(state, CHOICE, choice, types, code);
    value
}

pub(super) fn first(
    clauses: &[&EhClause],
    targets: &[CatchTarget],
    covered: lamella_cil::InstructionRange,
) -> Option<ValueId> {
    clauses
        .iter()
        .zip(targets)
        .filter(|(clause, _)| {
            clause.try_range.start <= covered.start && covered.end <= clause.try_range.end
        })
        .min_by_key(|(clause, _)| clause.try_range.end - clause.try_range.start)
        .and_then(|(_, target)| target.record)
}

pub(super) struct Frame {
    pub state: ValueId,
    caller: ValueId,
}

impl Frame {
    #[allow(clippy::too_many_arguments)]
    pub fn create(
        table: &ExceptionTests,
        body: &MethodBodyImage,
        clauses: &[&EhClause],
        targets: &mut [CatchTarget],
        resolver: &dyn CallResolver,
        arg_types: &[MirType],
        local_types: &[MirType],
        narrowing: Narrowing<'_>,
        captures: &Captures,
        arg_cells: &[Option<ValueId>],
        local_homes: &[Option<ValueId>],
        types: &mut Vec<MirType>,
        code: &mut Instructions,
    ) -> Result<Self, CilError> {
        let state = emit(
            MirType::ManagedPtr,
            Inst::PInvoke {
                import: STATE.into(),
                args: vec![],
            },
            types,
            code,
        );
        let caller = emit(
            MirType::NativeInt,
            Inst::FieldLoad {
                base: state,
                offset: HEAD,
            },
            types,
            code,
        );
        // Put later siblings and enclosing regions in place first. A
        // clause can be reached from several throw sites but always has
        // the same successor when it declines.
        let mut order: Vec<usize> = (0..clauses.len()).collect();
        order.sort_by_key(|&i| clauses[i].try_range.end - clauses[i].try_range.start);
        for &i in order.iter().rev() {
            let range = clauses[i].try_range;
            let next = order
                .iter()
                .find_map(|&j| {
                    let outer = clauses[j].try_range;
                    if outer.start <= range.start && range.end <= outer.end {
                        targets[j].record
                    } else {
                        None
                    }
                })
                .unwrap_or(caller);
            let filtered = matches!(clauses[i].kind, EhKind::Filter { .. });
            let test = if filtered {
                outline(
                    body,
                    clauses[i],
                    resolver,
                    arg_types,
                    local_types,
                    narrowing,
                    captures,
                )?
            } else {
                typed(&catch_dispatch(resolver, clauses, targets, i)?.0)
            };
            let func = table.add(test);
            let cell = emit(
                MirType::ValueType {
                    handle: TypeHandle(0),
                    size: if filtered { captures.size } else { FIELDS },
                    refs: lamella_ir::RefWords::NONE,
                    align: 4,
                },
                Inst::InitStruct,
                types,
                code,
            );
            let address = emit(
                MirType::NativeInt,
                Inst::FieldAddr {
                    base: cell,
                    offset: 0,
                },
                types,
                code,
            );
            targets[i].record = Some(address);
            let test = emit(MirType::I32, Inst::FuncAddr { func }, types, code);
            store(cell, NEXT, next, types, code);
            store(cell, TEST, test, types, code);
            if filtered {
                let homes = captures
                    .args
                    .iter()
                    .zip(arg_cells)
                    .chain(captures.locals.iter().zip(local_homes));
                for (&slot, &home) in homes {
                    let Some(offset) = slot else { continue };
                    let base = home.ok_or_else(unsupported)?;
                    let ptr = emit(
                        MirType::NativeInt,
                        Inst::FieldAddr { base, offset: 0 },
                        types,
                        code,
                    );
                    store(cell, offset, ptr, types, code);
                }
            }
        }
        Ok(Self { state, caller })
    }

    pub fn clear(&self, types: &mut Vec<MirType>, code: &mut Instructions) {
        let zero = emit(MirType::I32, zero_inst(MirType::I32), types, code);
        store(self.state, CHOICE, zero, types, code);
    }

    pub fn suspend(
        &self,
        first: Option<ValueId>,
        types: &mut Vec<MirType>,
        code: &mut Instructions,
    ) -> (ValueId, ValueId) {
        let choice = search(first.unwrap_or(self.caller), types, code);
        self.clear(types, code);
        (self.state, choice)
    }

    pub fn protect_call(
        &self,
        first: ValueId,
        at: usize,
        types: &mut Vec<MirType>,
        code: &mut Instructions,
    ) {
        let suffix = code.split_off(at);
        store(self.state, HEAD, first, types, code);
        code.extend(suffix);
        store(self.state, HEAD, self.caller, types, code);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use lamella_cil::InstructionRange;

    struct Native(ExceptionTests);

    impl CallResolver for Native {
        fn exception_tests(&self) -> Option<&ExceptionTests> {
            Some(&self.0)
        }
        fn carries_exception_objects(&self) -> bool {
            true
        }
        fn resolve(&self, _: &Operand) -> Option<CallInfo> {
            None
        }
        fn builtin_exception_tag(&self, namespace: &str, name: &str) -> Option<u32> {
            Some(lamella_metadata::exception_tag_for_name(namespace, name))
        }
    }

    fn example() -> MethodBodyImage {
        let mut code = vec![
            Instruction::simple(Opcode::Ldnull),
            Instruction::simple(Opcode::Throw),
            Instruction::simple(Opcode::Endfinally),
        ];
        let mut handlers = vec![EhClause {
            try_range: InstructionRange { start: 0, end: 2 },
            handler_range: InstructionRange { start: 2, end: 3 },
            kind: EhKind::Finally,
        }];
        for (start, answer) in [(3, Opcode::LdcI40), (8, Opcode::LdcI41)] {
            code.extend([
                Instruction::simple(Opcode::Stloc0),
                Instruction::simple(answer),
                Instruction::simple(Opcode::Endfilter),
                Instruction::simple(Opcode::Pop),
                Instruction::new(Opcode::LeaveS, Operand::Target(13)),
            ]);
            handlers.push(EhClause {
                try_range: InstructionRange { start: 0, end: 3 },
                handler_range: InstructionRange {
                    start: start + 3,
                    end: start + 5,
                },
                kind: EhKind::Filter {
                    filter_start: start,
                },
            });
        }
        code.push(Instruction::simple(Opcode::Ldloc0));
        code.push(Instruction::simple(Opcode::Ret));
        MethodBodyImage {
            max_stack: 1,
            init_locals: true,
            local_var_sig: None,
            code: code.into_boxed_slice(),
            handlers: handlers.into_boxed_slice(),
        }
    }

    #[test]
    fn first_pass_starts_at_the_first_sibling_before_taking_the_exception_for_cleanup() {
        let resolver = Native(ExceptionTests::new(0));
        let (method, _) = lower_method_typed(
            &example(),
            &resolver,
            &[],
            &[MirType::ObjectRef],
            Returns::Value(MirType::ObjectRef),
            Narrowing::default(),
        )
        .unwrap();
        let mut tests = Vec::new();
        resolver.0.append_to(&mut tests);
        assert_eq!(tests.len(), 2);
        for func in tests.iter().chain([&method]) {
            lamella_ir::verify(func).unwrap();
        }
        let search = method
            .blocks
            .iter()
            .find_map(|block| {
                let call = block.insts.iter().position(|(_, inst)| {
                    matches!(inst,
                Inst::PInvoke { import, .. } if &**import == SEARCH)
                })?;
                let take = block.insts.iter().position(|(_, inst)| {
                    matches!(
                        inst,
                        Inst::StaticStore {
                            offset: G_EXCEPTION_TAG_OFFSET,
                            ..
                        }
                    )
                })?;
                assert!(call < take);
                let Inst::PInvoke { args, .. } = &block.insts[call].1 else {
                    unreachable!()
                };
                Some(args[0])
            })
            .expect("search and suspend the exception before cleanup");
        let entry = &method.blocks[0].insts;
        let address = |id| {
            entry
                .iter()
                .find_map(|(v, inst)| match inst {
                    Inst::FieldAddr { base, .. } if *v == id => Some(*base),
                    _ => None,
                })
                .unwrap()
        };
        let field = |base, offset| {
            entry
                .iter()
                .find_map(|(_, inst)| match inst {
                    Inst::FieldStore {
                        base: b,
                        offset: at,
                        value,
                    } if *b == base && *at == offset => Some(*value),
                    _ => None,
                })
                .unwrap()
        };
        let first = address(search);
        let second = address(field(first, NEXT));
        for (record, answer) in [(first, 0), (second, 1)] {
            let target = field(record, TEST);
            let index = entry
                .iter()
                .find_map(|(v, inst)| match inst {
                    Inst::FuncAddr { func } if *v == target => Some(*func as usize),
                    _ => None,
                })
                .unwrap();
            let body = &tests[index].blocks[0];
            let Some(Terminator::Return(Some(value))) = body.terminator else {
                panic!()
            };
            assert!(body.insts.iter().any(|(id, inst)| *id == value
                && matches!(inst, Inst::ConstInt { value, .. } if *value == answer)));
        }
        assert_eq!(
            address(field(first, FIELDS)),
            address(field(second, FIELDS))
        );
    }

    #[test]
    fn a_try_beginning_inside_a_cleanup_can_only_catch_a_new_exception() {
        let range = |start, end| InstructionRange { start, end };
        let inner = EhClause {
            try_range: range(2, 4),
            handler_range: range(6, 8),
            kind: EhKind::Filter { filter_start: 4 },
        };
        let outer = EhClause {
            try_range: range(0, 9),
            handler_range: range(11, 13),
            kind: EhKind::Filter { filter_start: 9 },
        };
        let clauses = [&inner, &outer];
        let targets = [
            CatchTarget {
                block: 6,
                record: Some(ValueId(1)),
            },
            CatchTarget {
                block: 11,
                record: Some(ValueId(2)),
            },
        ];
        // The cleanup begins at 2. A throw from its protected region
        // [0, 2) cannot select the inner clause, but a call at 2 can.
        assert_eq!(first(&clauses, &targets, range(0, 2)), Some(ValueId(2)));
        assert_eq!(first(&clauses, &targets, range(2, 3)), Some(ValueId(1)));
    }

    #[test]
    fn a_filter_must_not_branch_into_its_handler() {
        let resolver = Native(ExceptionTests::new(0));
        let mut body = example();
        body.code[4] = Instruction::new(Opcode::BrS, Operand::Target(6));
        assert!(matches!(
            lower_method_typed(
                &body,
                &resolver,
                &[],
                &[MirType::ObjectRef],
                Returns::Value(MirType::ObjectRef),
                Narrowing::default()
            ),
            Err(CilError::UnsupportedControlFlow(
                ControlFlowGap::ExceptionFilter
            ))
        ));
    }
}
