//! Host arguments supplied to a native entry point.

use super::*;
#[cfg(any(feature = "arm32", feature = "riscv32"))]
use lamella_elf::{Binding, Machine, Symbol, SymbolSection, SymbolType, write_relocatable_object};

const ARGUMENT_DATA: &str = "__lamella_entry_argument_data";
#[cfg(any(feature = "arm32", feature = "riscv32"))]
const EMPTY_STRING: &str = "__lamella_empty_string";

/// The accessor returns the address of the first record. Each record starts with its
/// word-aligned payload size. Zero selects the shared empty string. All other payloads
/// use the same encoding and terminator as a string literal in this build.
#[cfg(any(feature = "arm32", feature = "riscv32"))]
pub(super) fn object(
    arguments: &[Vec<u16>],
    header: fn() -> (Machine, Vec<u8>),
) -> Result<(u32, Option<Vec<u8>>), BuildError> {
    if arguments.is_empty() {
        return Ok((0, None));
    }
    let too_large =
        || BuildError::InvalidEntryArguments("arguments exceed the 32-bit image".into());
    let count = u32::try_from(arguments.len()).map_err(|_| too_large())?;
    count
        .checked_mul(4)
        .and_then(|n| n.checked_add(4))
        .ok_or_else(too_large)?;
    let (machine, mut text) = header();
    for argument in arguments {
        let blob = if argument.is_empty() {
            Vec::new()
        } else {
            u32::try_from(argument.len()).map_err(|_| too_large())?;
            crate::stringgen::string_blob_bytes(argument).map_err(|e| {
                BuildError::InvalidEntryArguments(alloc::format!(
                    "unencodable UTF-16 unit {} at index {}",
                    e.unit,
                    e.index
                ))
            })?
        };
        let size = u32::try_from(blob.len())
            .map_err(|_| too_large())?
            .checked_next_multiple_of(4)
            .ok_or_else(too_large)?;
        let end = u32::try_from(text.len())
            .map_err(|_| too_large())?
            .checked_add(4)
            .and_then(|n| n.checked_add(size))
            .ok_or_else(too_large)?;
        text.extend_from_slice(&size.to_le_bytes());
        text.extend_from_slice(&blob);
        text.resize(end as usize, 0);
    }
    let symbol = Symbol {
        name: ARGUMENT_DATA,
        value: u32::from(machine == Machine::Arm),
        size: text.len() as u32,
        binding: Binding::Global,
        kind: SymbolType::Func,
        section: SymbolSection::Text,
    };
    Ok((
        count,
        Some(write_relocatable_object(machine, &text, &[symbol], &[])),
    ))
}

#[cfg(feature = "arm32")]
pub(super) fn arm_header() -> (Machine, Vec<u8>) {
    use lamella_asm_arm32::{Encoder, Reg};
    let mut enc = Encoder::new();
    let data = enc.new_label();
    enc.adr(Reg::R0, data).expect("low return register");
    enc.bx(Reg::LR);
    enc.bind_label(data);
    (
        Machine::Arm,
        enc.finish().expect("adjacent argument data").bytes,
    )
}

#[cfg(feature = "riscv32")]
pub(super) fn riscv_header() -> (Machine, Vec<u8>) {
    use lamella_asm_riscv32::{Encoder, Reg};
    let mut enc = Encoder::new();
    let data = enc.new_label();
    enc.la(Reg::A0, data);
    enc.ret();
    enc.bind_label(data);
    (
        Machine::RiscV,
        enc.finish().expect("adjacent argument data").bytes,
    )
}

/// Fills a managed string array from read-only image data. The loop keeps the startup
/// frame the same size for any number of arguments. Each nonempty argument gets its own
/// string object, including when the same text occurs twice, as .NET does.
pub(super) fn fill(mb: &mut MirBuilder, array: ValueId, length: ValueId, string: TypeHandle) {
    let word = MirType::I32;
    let object = MirType::ObjectRef;
    let head = mb.block();
    let copy = mb.block();
    let empty = mb.block();
    let store = mb.block();
    let repeat = mb.block();
    let done = mb.block();
    let data = mb.emit(
        word,
        Inst::PInvoke {
            import: ARGUMENT_DATA.into(),
            args: Vec::new(),
        },
    );
    let descriptor = mb.emit(word, Inst::TypeDescAddr { handle: string });
    let zero = mb.emit(word, Inst::ConstInt { ty: word, value: 0 });
    let one = mb.emit(word, Inst::ConstInt { ty: word, value: 1 });
    let four = mb.emit(word, Inst::ConstInt { ty: word, value: 4 });
    mb.jump(head, vec![zero, data]);

    let params = mb.enter(head, &[word, word]);
    let (index, record) = (params[0], params[1]);
    let size = mb.emit(
        word,
        Inst::Load {
            address: record,
            width: 4,
            signed: false,
        },
    );
    let payload = mb.emit(
        word,
        Inst::Binary {
            op: BinOp::Add,
            lhs: record,
            rhs: four,
        },
    );
    mb.branch(size, copy, empty);

    mb.at(copy);
    let value = mb.emit(
        object,
        Inst::AllocDescribed {
            descriptor,
            payload_size: size,
        },
    );
    mb.side(Inst::CopyBlock {
        dst: value,
        src: payload,
        size,
    });
    mb.jump(store, vec![value]);

    mb.at(empty);
    let value = mb.emit(
        object,
        Inst::StringLiteral {
            utf16: Default::default(),
        },
    );
    mb.jump(store, vec![value]);

    let value = mb.enter(store, &[object])[0];
    mb.side(Inst::ArrayStore {
        array,
        index,
        value,
        element_size: 4,
    });
    let next = mb.emit(
        word,
        Inst::Binary {
            op: BinOp::Add,
            lhs: index,
            rhs: one,
        },
    );
    let more = mb.emit(
        word,
        Inst::Compare {
            op: CmpOp::Ne,
            lhs: next,
            rhs: length,
        },
    );
    mb.branch(more, repeat, done);

    mb.at(repeat);
    let following = mb.emit(
        word,
        Inst::Binary {
            op: BinOp::Add,
            lhs: payload,
            rhs: size,
        },
    );
    mb.jump(head, vec![next, following]);
    mb.at(done);
}

/// Empty arguments, empty literals and the initializer of String.Empty must observe the
/// same object. The assembly defining System.String owns its address across the link.
/// ECMA-335 6th ed III.4.16 specifies the identity of repeated string literals.
#[cfg(any(feature = "arm32", feature = "riscv32"))]
pub(super) fn share_empty_literal(
    assembly: &Assembly,
    references: &[&Assembly],
    funcs: &mut Vec<Function>,
    names: &mut Vec<alloc::string::String>,
) {
    let owns_string = assembly.find_type("System", "String").is_some();
    if !owns_string
        && !references
            .iter()
            .any(|r| r.find_type("System", "String").is_some())
    {
        return;
    }
    let getter = funcs.len() as u32;
    for func in funcs.iter_mut() {
        for (_, inst) in func.blocks.iter_mut().flat_map(|b| &mut b.insts) {
            if matches!(inst, Inst::StringLiteral { utf16 } if utf16.is_empty()) {
                *inst = if owns_string {
                    Inst::Call {
                        callee: getter,
                        args: Vec::new(),
                    }
                } else {
                    Inst::PInvoke {
                        import: EMPTY_STRING.into(),
                        args: Vec::new(),
                    }
                };
            }
        }
    }
    if owns_string {
        let (mut mb, _) = MirBuilder::new(&[]);
        let value = mb.emit(
            MirType::ObjectRef,
            Inst::StringLiteral {
                utf16: Default::default(),
            },
        );
        mb.ret(value);
        funcs.push(mb.finish(Some(MirType::ObjectRef)));
        names.push(EMPTY_STRING.into());
    }
}
