//! Field and method lookups return an immutable handle for each member and reflected type.

use super::*;
use factory::{Factories, integer};
use lamella_metadata::flags;
use records::Group;

mod accessors;
mod owners;

const WORD: MirType = MirType::I32;
const OBJECT: MirType = MirType::ObjectRef;
const METHODS: &str = "__lamella_methods";
const FIELDS: &str = "__lamella_fields";
const ACCESSORS: &str = "__lamella_accessors";
const ACCESSOR_ROW: &str = "__lamella_accessor_row";
const ENCLOSING: &str = "__lamella_enclosing_type";
const TABLE: &str = "__lamella_method_records";

// A handle points from its payload to the shared declaration. The next word gives
// the binding flags a lookup must supply to see this member through this type.
const HANDLE_SIZE: u32 = 12;
const DECLARING: u32 = 0;
const FLAGS: u32 = 4;
const NAME: u32 = 8;
const SIGNATURE_TYPE: u32 = 12;
const FIELD_KEY: u32 = 16;
// A field that can be the first of two matches carries the message inline.
// Its string header follows the attribute key, then comes the string payload.
const FIELD_MESSAGE: u32 = FIELD_KEY + 8;
const HAS_FIELD_MESSAGE: u32 = 1 << 30;
const COUNT: u32 = 16;
const PARAMETERS: u32 = 20;
const PARAM_SIZE: u32 = 8;
// A descriptor address is word aligned. This marker lets overload resolution
// skip a parameter that no type object in the image can match. Reading its
// type directly still traps, as it does for a missing descriptor.
const UNMATCHABLE: u32 = 1;
const HAS_ATTRIBUTES: u32 = 1 << 31;

const IGNORE_CASE: u32 = 1;
const DECLARED_ONLY: u32 = 2;
const INSTANCE: u32 = 4;
const STATIC: u32 = 8;
const PUBLIC: u32 = 16;
const NON_PUBLIC: u32 = 32;
const FLATTEN: u32 = 64;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Method,
    Field,
    Accessors,
}

fn binary(mb: &mut MirBuilder, op: BinOp, lhs: ValueId, rhs: ValueId) -> ValueId {
    mb.emit(WORD, Inst::Binary { op, lhs, rhs })
}

fn plus(mb: &mut MirBuilder, address: ValueId, offset: u32) -> ValueId {
    if offset == 0 {
        return address;
    }
    let n = integer(mb, offset);
    binary(mb, BinOp::Add, address, n)
}

fn word(mb: &mut MirBuilder, base: ValueId, offset: u32) -> ValueId {
    let address = plus(mb, base, offset);
    mb.emit(
        WORD,
        Inst::Load {
            address,
            width: 4,
            signed: false,
        },
    )
}

fn relative(mb: &mut MirBuilder, address: ValueId) -> ValueId {
    let delta = word(mb, address, 0);
    binary(mb, BinOp::Add, address, delta)
}

fn object(mb: &mut MirBuilder, value: ValueId) -> ValueId {
    mb.emit(
        OBJECT,
        Inst::Convert {
            value,
            kind: ConvKind::IntToRef,
        },
    )
}

fn compare(mb: &mut MirBuilder, op: CmpOp, lhs: ValueId, rhs: ValueId) -> ValueId {
    mb.emit(WORD, Inst::Compare { op, lhs, rhs })
}

pub(super) fn require(mb: &mut MirBuilder, condition: ValueId, trap: usize) {
    let next = mb.block();
    mb.branch(condition, next, trap);
    mb.at(next);
}

pub(super) fn instance(mb: &mut MirBuilder, receiver: ValueId, handle: TypeHandle) -> ValueId {
    let actual = mb.emit(WORD, Inst::LoadTypeDesc { object: receiver });
    let expected = mb.emit(WORD, Inst::TypeDescAddr { handle });
    compare(mb, CmpOp::Eq, actual, expected)
}

fn return_null(mb: &mut MirBuilder) {
    let value = mb.emit(OBJECT, cil::zero_inst(OBJECT));
    mb.ret(value);
}

fn return_name(mb: &mut MirBuilder, address: ValueId) {
    let delta = word(mb, address, 0);
    let missing = mb.block();
    require(mb, delta, missing);
    let absolute = binary(mb, BinOp::Add, address, delta);
    let name = object(mb, absolute);
    mb.ret(name);
    mb.at(missing);
    return_null(mb);
}

fn parameter(mb: &mut MirBuilder, row: ValueId, index: ValueId) -> ValueId {
    let size = integer(mb, PARAM_SIZE);
    let offset = binary(mb, BinOp::Mul, index, size);
    let start = plus(mb, row, PARAMETERS);
    binary(mb, BinOp::Add, start, offset)
}

fn require_attributes(mb: &mut MirBuilder, row: ValueId, trap: usize) {
    let flags = word(mb, row, FLAGS);
    let mask = integer(mb, HAS_ATTRIBUTES);
    let present = binary(mb, BinOp::And, flags, mask);
    require(mb, present, trap);
}

/// The method's attribute key follows the last parameter name. A MemberInfo
/// handle for each position follows the key, starting with the return value.
fn attributes(mb: &mut MirBuilder, row: ValueId, count: ValueId, trap: usize) -> ValueId {
    require_attributes(mb, row, trap);
    parameter(mb, row, count)
}

pub(super) fn attribute_key(
    mb: &mut MirBuilder,
    receiver: ValueId,
    targets: &members::Targets,
    trap: usize,
) -> ValueId {
    let join = mb.block();
    if let Some(classes) = targets.handles.images {
        let actual = mb.emit(WORD, Inst::LoadTypeDesc { object: receiver });
        let matched = mb.block();
        let next = mb.block();
        any_of(mb, actual, &classes.into(), matched, next);
        mb.at(matched);
        let key = mb.emit(
            WORD,
            Inst::FieldLoad {
                base: receiver,
                offset: 0,
            },
        );
        mb.jump(join, vec![key]);
        mb.at(next);
    }
    if let Some(handle) = targets.handles.field {
        let next = mb.block();
        let field = instance(mb, receiver, handle);
        require(mb, field, next);
        let row = reflected_descriptor(mb, receiver);
        require_attributes(mb, row, trap);
        let key = word(mb, row, FIELD_KEY);
        mb.jump(join, vec![key]);
        mb.at(next);
    }
    if let Some(handle) = targets.handles.method {
        let metadata = mb.block();
        let method = instance(mb, receiver, handle);
        require(mb, method, metadata);
        let row = reflected_descriptor(mb, receiver);
        let count = word(mb, row, COUNT);
        let start = attributes(mb, row, count, trap);
        let key = word(mb, start, 0);
        mb.jump(join, vec![key]);
        mb.at(metadata);
        let valid = instance(mb, receiver, targets.member_info);
        require(mb, valid, trap);
        let key = mb.emit(
            WORD,
            Inst::FieldLoad {
                base: receiver,
                offset: 0,
            },
        );
        mb.jump(join, vec![key]);
    } else {
        mb.jump(trap, Vec::new());
    }
    mb.enter(join, &[WORD])[0]
}

fn parameters_are(mb: &mut MirBuilder, row: ValueId, array: ValueId, trap: usize) {
    let no = mb.block();
    let yes = mb.block();
    let test = mb.block();
    let check = mb.block();
    let count = word(mb, row, COUNT);
    let length = mb.emit(
        WORD,
        Inst::FieldLoad {
            base: array,
            offset: 0,
        },
    );
    let same = compare(mb, CmpOp::Eq, count, length);
    require(mb, same, no);
    let zero = integer(mb, 0);
    mb.jump(test, vec![zero]);
    let i = mb.enter(test, &[WORD])[0];
    let done = compare(mb, CmpOp::Eq, i, count);
    mb.branch(done, yes, check);
    mb.at(check);
    let entry = parameter(mb, row, i);
    let descriptor = word(mb, entry, 0);
    require(mb, descriptor, trap);
    let missing = integer(mb, UNMATCHABLE);
    let represented = compare(mb, CmpOp::Ne, descriptor, missing);
    require(mb, represented, no);
    let actual = mb.emit(OBJECT, Inst::TypeObject { descriptor });
    let requested = mb.emit(
        OBJECT,
        Inst::ArrayLoad {
            array,
            index: i,
            element_size: 4,
            signed: false,
        },
    );
    let equal = compare(mb, CmpOp::Eq, actual, requested);
    require(mb, equal, no);
    let next = plus(mb, i, 1);
    mb.jump(test, vec![next]);
    for (block, value) in [(yes, 1), (no, 0)] {
        mb.at(block);
        let result = integer(mb, value);
        mb.ret(result);
    }
}

enum Read {
    Name,
    Declaring(Option<TypeHandle>),
    Flag(u32, u32),
    SignatureType,
    Count,
    ParameterType,
    ParameterName,
    ParameterRow,
    ParametersAre,
}

/// Check the receiver before following the relative pointer. A user subclass of
/// MethodInfo or FieldInfo can have arbitrary fields where the runtime object has its pointer.
fn reader(class: TypeHandle, read: Read) -> Function {
    let params = match read {
        Read::ParametersAre => &[OBJECT, OBJECT][..],
        Read::ParameterType | Read::ParameterName | Read::ParameterRow => &[OBJECT, WORD][..],
        _ => &[OBJECT][..],
    };
    let (mut mb, args) = MirBuilder::new(params);
    let trap = mb.block();
    let receiver = args[0];
    if let Read::Declaring(Some(type_class)) = read {
        let is_type = instance(&mut mb, receiver, type_class);
        let enclosing = mb.block();
        let method = mb.block();
        mb.branch(is_type, enclosing, method);
        mb.at(enclosing);
        let result = mb.emit(
            OBJECT,
            Inst::PInvoke {
                import: ENCLOSING.into(),
                args: vec![receiver],
            },
        );
        mb.ret(result);
        mb.at(method);
    }
    let valid = instance(&mut mb, receiver, class);
    require(&mut mb, valid, trap);
    let row = reflected_descriptor(&mut mb, receiver);
    let ty = match read {
        Read::Name => {
            let address = plus(&mut mb, row, NAME);
            return_name(&mut mb, address);
            OBJECT
        }
        Read::Flag(mask, expected) => {
            let flags = word(&mut mb, row, FLAGS);
            let mask = integer(&mut mb, mask);
            let bits = binary(&mut mb, BinOp::And, flags, mask);
            let expected = integer(&mut mb, expected);
            let result = compare(&mut mb, CmpOp::Eq, bits, expected);
            mb.ret(result);
            WORD
        }
        Read::Count => {
            let count = word(&mut mb, row, COUNT);
            mb.ret(count);
            WORD
        }
        Read::ParameterRow => {
            let count = word(&mut mb, row, COUNT);
            let start = attributes(&mut mb, row, count, trap);
            let sequence = plus(&mut mb, args[1], 1);
            let limit = plus(&mut mb, count, 1);
            let valid = compare(&mut mb, CmpOp::UnsignedLt, sequence, limit);
            require(&mut mb, valid, trap);
            let size = integer(&mut mb, 8);
            let offset = binary(&mut mb, BinOp::Mul, sequence, size);
            let first = plus(&mut mb, start, 8);
            let address = binary(&mut mb, BinOp::Add, first, offset);
            let result = object(&mut mb, address);
            mb.ret(result);
            OBJECT
        }
        Read::ParametersAre => {
            parameters_are(&mut mb, row, args[1], trap);
            WORD
        }
        Read::ParameterName | Read::ParameterType | Read::SignatureType | Read::Declaring(_) => {
            let address = if matches!(read, Read::ParameterName | Read::ParameterType) {
                let count = word(&mut mb, row, COUNT);
                let valid = compare(&mut mb, CmpOp::UnsignedLt, args[1], count);
                require(&mut mb, valid, trap);
                parameter(&mut mb, row, args[1])
            } else {
                plus(
                    &mut mb,
                    row,
                    if matches!(read, Read::SignatureType) {
                        SIGNATURE_TYPE
                    } else {
                        DECLARING
                    },
                )
            };
            if matches!(read, Read::ParameterName) {
                let name = plus(&mut mb, address, 4);
                return_name(&mut mb, name);
            } else {
                let descriptor = word(&mut mb, address, 0);
                let missing = integer(&mut mb, UNMATCHABLE);
                let represented = compare(&mut mb, CmpOp::UnsignedLt, missing, descriptor);
                require(&mut mb, represented, trap);
                let result = mb.emit(OBJECT, Inst::TypeObject { descriptor });
                mb.ret(result);
            }
            OBJECT
        }
    };
    mb.at(trap);
    mb.unreachable();
    mb.finish(Some(ty))
}

/// A value type derives directly from System.ValueType or System.Enum. System.Enum
/// itself is a class (ECMA-335 1st ed II.12, Semantics of Value Types, and IV.5.2,
/// Base Class Library, System.Type.IsValueType).
fn value_type_query(core: &Assembly<'_>) -> Option<Function> {
    let (mut mb, args) = MirBuilder::new(&[OBJECT]);
    let trap = mb.block();
    let yes = mb.block();
    let no = mb.block();
    let receiver = args[0];
    let valid = instance(&mut mb, receiver, type_object_class_handle(core)?);
    require(&mut mb, valid, trap);

    // A pointer links to its element and Nullable<T> links to T. Neither link
    // names a base class. The root object and interfaces have no base link.
    let kind = mb.emit(
        WORD,
        Inst::FieldLoad {
            base: receiver,
            offset: resolver::TYPE_KIND_OFFSET,
        },
    );
    for (code, answer) in [
        (resolver::ROOT_TYPE_KIND, no),
        (resolver::POINTER_TYPE_KIND, no),
        (resolver::ARRAY_TYPE_KIND, no),
        (resolver::NULLABLE_TYPE_KIND, yes),
    ] {
        let tag = integer(&mut mb, u32::from(code));
        let same = compare(&mut mb, CmpOp::Eq, kind, tag);
        let next = mb.block();
        mb.branch(same, answer, next);
        mb.at(next);
    }
    let descriptor = reflected_descriptor(&mut mb, receiver);
    let handle = TypeHandle(core.find_type("System", "Enum")?.token().0);
    let enumeration = mb.emit(WORD, Inst::TypeDescAddr { handle });
    let ordinary = compare(&mut mb, CmpOp::Ne, descriptor, enumeration);
    require(&mut mb, ordinary, no);
    let delta = word(&mut mb, descriptor, 12);
    require(&mut mb, delta, trap);
    let base = binary(&mut mb, BinOp::Add, descriptor, delta);
    let handle = TypeHandle(core.find_type("System", "ValueType")?.token().0);
    let value_type = mb.emit(WORD, Inst::TypeDescAddr { handle });
    let structure = compare(&mut mb, CmpOp::Eq, base, value_type);
    let enumerated = compare(&mut mb, CmpOp::Eq, base, enumeration);
    let result = binary(&mut mb, BinOp::Or, structure, enumerated);
    mb.ret(result);
    mb.at(yes);
    let one = integer(&mut mb, 1);
    mb.ret(one);
    mb.at(no);
    let zero = integer(&mut mb, 0);
    mb.ret(zero);
    mb.at(trap);
    mb.unreachable();
    Some(mb.finish(Some(WORD)))
}

pub(super) fn seam(
    core: &Assembly<'_>,
    owner: &TypeName<'_>,
    method: &Method<'_>,
    sig: &MethodSig,
) -> Option<Function> {
    let name = method.name()?;
    let info = |name| {
        core.find_type("System.Reflection", name)
            .map(|ty| ty.token())
    };
    let ty = SigType::Class(core.find_type("System", "Type")?.token());
    let params = sig.parameters.as_slice();
    let result = &sig.return_type;
    if (owner.namespace, owner.name, name)
        == ("System.Reflection", "RuntimeAssembly", "GetEntryPointCore")
        && params.is_empty()
        && !method.is_virtual()
        && *result == SigType::Class(info("MethodInfo")?)
    {
        return Some(owners::entry_reader(TypeHandle(info("RuntimeAssembly")?.0)));
    }
    if params.is_empty()
        && method.is_virtual()
        && let Some(getter) = owners::seam(core, owner, name, result)
    {
        return Some(getter);
    }
    if owner.namespace == "System" && matches!(owner.name, "RuntimeType" | "Type") {
        if owner.name == "Type"
            && name == "get_IsValueType"
            && !method.is_virtual()
            && params.is_empty()
            && *result == SigType::Boolean
        {
            return value_type_query(core);
        }
        if owner.name == "Type"
            && matches!(name, "GetPropertyRow" | "GetEventRow")
            && !method.is_virtual()
            && params == [SigType::String]
            && *result == SigType::Class(info("MemberInfo")?)
        {
            let (mut mb, args) = MirBuilder::new(&[OBJECT, OBJECT]);
            let event = integer(&mut mb, u32::from(name == "GetEventRow"));
            let row = mb.emit(
                OBJECT,
                Inst::PInvoke {
                    import: ACCESSOR_ROW.into(),
                    args: vec![args[0], event, args[1]],
                },
            );
            mb.ret(row);
            return Some(mb.finish(Some(OBJECT)));
        }
        let (element, import) = match (owner.name, name) {
            ("RuntimeType", "GetMethods" | "MethodsNamed") => (info("MethodInfo")?, METHODS),
            ("RuntimeType", "GetFields" | "FieldsNamed") => (info("FieldInfo")?, FIELDS),
            ("Type", "GetAccessorPairs") => (info("MethodInfo")?, ACCESSORS),
            _ => return None,
        };
        if !matches!(result, SigType::SzArray(t) if **t == SigType::Class(element)) {
            return None;
        }
        let flags =
            SigType::ValueType(core.find_type("System.Reflection", "BindingFlags")?.token());
        let args = match (name, method.is_virtual(), params) {
            ("GetAccessorPairs", false, [SigType::Boolean, SigType::String]) => {
                &[OBJECT, WORD, OBJECT][..]
            }
            ("GetMethods" | "GetFields", true, [f]) if *f == flags => &[OBJECT, WORD][..],
            ("MethodsNamed", true, [f, SigType::String])
            | ("FieldsNamed", false, [f, SigType::String])
                if *f == flags =>
            {
                &[OBJECT, WORD, OBJECT][..]
            }
            _ => return None,
        };
        let (mut mb, mut args) = MirBuilder::new(args);
        if args.len() == 2 {
            args.push(mb.emit(OBJECT, cil::zero_inst(OBJECT)));
        }
        let array = mb.emit(
            OBJECT,
            Inst::PInvoke {
                import: import.into(),
                args,
            },
        );
        mb.ret(array);
        return Some(mb.finish(Some(OBJECT)));
    }
    if owner.namespace != "System.Reflection" {
        return None;
    }
    let read = match (owner.name, name, method.is_virtual(), params, result) {
        ("MemberInfo", "get_DeclaringType", true, [], t) if *t == ty => {
            Read::Declaring(Some(type_object_class_handle(core)?))
        }
        ("MethodInfo", "get_ReturnType", false, [], t)
        | ("FieldInfo", "get_FieldType", false, [], t)
            if *t == ty =>
        {
            Read::SignatureType
        }
        ("FieldInfo", "get_IsStatic", false, [], SigType::Boolean) => {
            Read::Flag(flags::field_attr::STATIC, flags::field_attr::STATIC)
        }
        ("FieldInfo", "get_IsLiteral", false, [], SigType::Boolean) => {
            Read::Flag(flags::field_attr::LITERAL, flags::field_attr::LITERAL)
        }
        ("MethodBase", "GetParameterCount", false, [], SigType::I4) => Read::Count,
        ("MethodBase", "GetParameterType", false, [SigType::I4], t) if *t == ty => {
            Read::ParameterType
        }
        ("MethodBase", "GetParameterName", false, [SigType::I4], SigType::String) => {
            Read::ParameterName
        }
        ("MethodBase", "GetParameterRow", false, [SigType::I4], SigType::Class(t))
            if *t == core.find_type("System.Reflection", "MemberInfo")?.token() =>
        {
            Read::ParameterRow
        }
        ("MethodBase", "ParametersAre", false, [SigType::SzArray(t)], SigType::Boolean)
            if **t == ty =>
        {
            Read::ParametersAre
        }
        ("MethodBase", _, false, [], SigType::Boolean) => match name {
            "get_IsPublic" => Read::Flag(7, 6),
            "get_IsStatic" => Read::Flag(0x10, 0x10),
            "get_IsFinal" => Read::Flag(0x20, 0x20),
            "get_IsVirtual" => Read::Flag(0x40, 0x40),
            "get_IsAbstract" => Read::Flag(0x400, 0x400),
            _ => return None,
        },
        _ => return None,
    };
    let class = if owner.name == "FieldInfo" {
        "FieldInfo"
    } else {
        "MethodInfo"
    };
    Some(reader(TypeHandle(info(class)?.0), read))
}

/// Look up the reflected type in the directory. Both addresses are zero for a
/// discarded type, so only read the group after matching a live descriptor.
fn group(mb: &mut MirBuilder, descriptor: ValueId, trap: usize) -> ValueId {
    require(mb, descriptor, trap);
    let table = mb.emit(
        WORD,
        Inst::PInvoke {
            import: TABLE.into(),
            args: vec![],
        },
    );
    let groups = word(mb, table, 0);
    let first = plus(mb, table, 4);
    let search = mb.block();
    mb.jump(search, vec![groups, first]);
    let at = mb.enter(search, &[WORD, WORD]);
    require(mb, at[0], trap);
    let owner = word(mb, at[1], 0);
    let found = mb.block();
    let next = mb.block();
    let same = compare(mb, CmpOp::Eq, owner, descriptor);
    mb.branch(same, found, next);
    mb.at(next);
    let one = integer(mb, 1);
    let remaining = binary(mb, BinOp::Sub, at[0], one);
    let following = plus(mb, at[1], 8);
    mb.jump(search, vec![remaining, following]);
    mb.at(found);
    word(mb, at[1], 4)
}

fn list_bounds(mb: &mut MirBuilder, group: ValueId) -> (ValueId, ValueId) {
    let count = word(mb, group, 0);
    let begin = plus(mb, group, 4);
    let size = integer(mb, HANDLE_SIZE);
    let length = binary(mb, BinOp::Mul, count, size);
    let end = binary(mb, BinOp::Add, begin, length);
    (begin, end)
}

fn string_equals(images: &Images<'_>) -> Option<Definition> {
    let image = images.core;
    let core = images.images[image];
    let comparison = core.find_type("System", "StringComparison")?.token();
    let method = core.find_type("System", "String")?.methods().find(|m| {
        m.is_static()
            && m.name() == Some("Equals")
            && m.signature().is_some_and(|sig| {
                sig.parameters
                    == [
                        SigType::String,
                        SigType::String,
                        SigType::ValueType(comparison),
                    ]
                    && sig.return_type == SigType::Boolean
            })
    })?;
    Some(Definition {
        image,
        token: method.token(),
    })
}

/// Count first so that the result has its exact length. The second pass stores
/// the same handles in a fresh array. Only the array can move during collection.
fn lookup(
    factories: &Factories<'_, '_>,
    class: TypeHandle,
    array: cil::ArrayElement,
    equals: Definition,
    kind: Kind,
) -> Option<Function> {
    let (mut mb, args) = MirBuilder::new(&[OBJECT, WORD, OBJECT]);
    let trap = mb.block();
    let failed = mb.block();
    let exhausted = mb.block();
    let valid = instance(&mut mb, args[0], class);
    require(&mut mb, valid, trap);
    let descriptor = reflected_descriptor(&mut mb, args[0]);
    let group = group(&mut mb, descriptor, trap);
    let methods = list_bounds(&mut mb, group);
    let (begin, end) = match kind {
        Kind::Method => methods,
        Kind::Field => list_bounds(&mut mb, methods.1),
        Kind::Accessors => accessors::bounds(&mut mb, methods.1, args[1]),
    };
    let (flags, comparison) = if kind == Kind::Accessors {
        (None, integer(&mut mb, 4))
    } else {
        // An inherited entry requires DeclaredOnly to be clear.
        let bit = integer(&mut mb, DECLARED_ONLY);
        let flags = binary(&mut mb, BinOp::Xor, args[1], bit);
        let ignore = integer(&mut mb, IGNORE_CASE);
        let ignore = binary(&mut mb, BinOp::And, flags, ignore);
        (Some(flags), plus(&mut mb, ignore, 4))
    };
    let wanted = mb.emit(
        WORD,
        Inst::Convert {
            value: args[2],
            kind: ConvKind::RefToInt,
        },
    );
    let zero = integer(&mut mb, 0);
    let none = mb.emit(OBJECT, cil::zero_inst(OBJECT));
    let test = mb.block();
    let select = mb.block();
    let by_name = mb.block();
    let take = mb.block();
    let store = mb.block();
    let advance = mb.block();
    let skip = mb.block();
    let finish = mb.block();
    let allocate = mb.block();
    let done = mb.block();
    mb.jump(test, vec![begin, zero, none]);
    let state = mb.enter(test, &[WORD, WORD, OBJECT]);
    let (entry, count, output) = (state[0], state[1], state[2]);
    let writing = mb.emit(
        WORD,
        Inst::Convert {
            value: output,
            kind: ConvKind::RefToInt,
        },
    );
    let more = compare(&mut mb, CmpOp::Ne, entry, end);
    mb.branch(more, select, finish);
    mb.at(select);
    let handle = plus(&mut mb, entry, 4);
    let next = plus(&mut mb, entry, HANDLE_SIZE);
    if let Some(flags) = flags {
        let required = word(&mut mb, entry, 8);
        let selected = binary(&mut mb, BinOp::And, required, flags);
        let visible = compare(&mut mb, CmpOp::Eq, selected, required);
        require(&mut mb, visible, skip);
    }
    mb.branch(wanted, by_name, take);
    mb.at(by_name);
    let address = if kind == Kind::Accessors {
        entry
    } else {
        let row = relative(&mut mb, handle);
        plus(&mut mb, row, NAME)
    };
    let name = relative(&mut mb, address);
    let name = object(&mut mb, name);
    let call = factories.call(equals, vec![name, args[2], comparison])?;
    let matches = mb.call_preserving_exception(call, failed);
    mb.branch(matches, take, skip);
    mb.at(skip);
    mb.jump(test, vec![next, count, output]);
    mb.at(take);
    mb.branch(writing, store, advance);
    mb.at(store);
    if kind == Kind::Field {
        // GetField takes the first match. Only a second match on that
        // declaring type makes the name ambiguous. GetFields keeps them all.
        let named = mb.block();
        let another = mb.block();
        let keep = mb.block();
        let ambiguous = mb.block();
        mb.branch(wanted, named, keep);
        mb.at(named);
        mb.branch(count, another, keep);
        mb.at(another);
        let first = mb.emit(
            OBJECT,
            Inst::ArrayLoad {
                array: output,
                index: zero,
                element_size: 4,
                signed: false,
            },
        );
        let first = reflected_descriptor(&mut mb, first);
        let owner = word(&mut mb, first, DECLARING);
        let row = relative(&mut mb, handle);
        let other = word(&mut mb, row, DECLARING);
        let same = compare(&mut mb, CmpOp::Eq, owner, other);
        mb.branch(same, ambiguous, keep);
        mb.at(ambiguous);
        let flags = word(&mut mb, first, FLAGS);
        let mask = integer(&mut mb, HAS_FIELD_MESSAGE);
        let present = binary(&mut mb, BinOp::And, flags, mask);
        let generic = mb.block();
        let raise = mb.block();
        require(&mut mb, present, generic);
        let address = plus(&mut mb, first, FIELD_MESSAGE);
        let message = object(&mut mb, address);
        mb.jump(raise, vec![message]);
        mb.at(generic);
        let message = mb.emit(
            OBJECT,
            Inst::StringLiteral {
                utf16: "Ambiguous match found.".encode_utf16().collect(),
            },
        );
        mb.jump(raise, vec![message]);
        let message = mb.enter(raise, &[OBJECT])[0];
        factories.raise_ambiguity(&mut mb, message, exhausted)?;
        mb.jump(failed, Vec::new());
        mb.at(keep);
    }
    let width = if kind == Kind::Accessors {
        accessors::store(&mut mb, entry, output, count);
        2
    } else {
        let value = object(&mut mb, handle);
        mb.side(Inst::ArrayStore {
            array: output,
            index: count,
            value,
            element_size: 4,
        });
        1
    };
    mb.jump(advance, Vec::new());
    mb.at(advance);
    let incremented = plus(&mut mb, count, width);
    mb.jump(test, vec![next, incremented, output]);
    mb.at(finish);
    mb.branch(writing, done, allocate);
    mb.at(allocate);
    let result = factory::allocate_array(&mut mb, array, count, exhausted);
    mb.jump(test, vec![begin, zero, result]);
    mb.at(done);
    mb.ret(output);
    mb.at(exhausted);
    factory::raise_exhaustion(&mut mb);
    mb.jump(failed, Vec::new());
    mb.at(failed);
    return_null(&mut mb);
    mb.at(trap);
    mb.unreachable();
    Some(mb.finish(Some(OBJECT)))
}

struct Candidate<'a> {
    method: Definition,
    flags: u32,
    slot: Option<(&'a str, String)>,
}

struct Class<'a> {
    base: Option<Definition>,
    methods: Vec<Candidate<'a>>,
    fields: Vec<lamella_metadata::Field<'a>>,
    pairs: Vec<accessors::Pair<'a>>,
}

fn classes<'a>(
    images: &Images<'a>,
    handles: members::Handles,
    pairs: bool,
) -> Option<BTreeMap<Definition, Class<'a>>> {
    let mut classes = BTreeMap::new();
    for (image, source) in images.images.iter().enumerate() {
        let generic = source.type_parameter_names();
        let associations = if pairs {
            Some(accessors::Associations::read(source)?)
        } else {
            None
        };
        for ty in source.type_defs() {
            if generic.contains_key(&ty.token().row()) || ty.name()?.name == "<Module>" {
                continue;
            }
            let base = if ty.extends().row() == 0 {
                None
            } else if let Some(base) = images.resolve(image, ty.extends()) {
                Some(base)
            } else {
                // Without the base chain a lookup cannot distinguish a miss from an
                // inherited member. Leave this receiver out so the lookup traps.
                continue;
            };
            let mut methods = Vec::new();
            for method in ty.methods().filter(|_| handles.method.is_some()) {
                let name = method.name()?;
                if matches!(name, ".ctor" | ".cctor") {
                    continue;
                }
                let slot = if method.is_virtual() {
                    let sig = method.signature()?;
                    Some((
                        name,
                        resolver::param_key(source, sig.generic_param_count, &sig.parameters),
                    ))
                } else {
                    None
                };
                methods.push(Candidate {
                    method: Definition {
                        image,
                        token: method.token(),
                    },
                    flags: method.flags(),
                    slot,
                });
            }
            let mut fields = Vec::new();
            if handles.field.is_some() {
                fields.extend(ty.fields());
                // Within one declaring type, instance fields precede static fields.
                // Literal fields come last. Preserve declaration order in each set.
                fields.sort_by_key(|f| (f.is_literal(), f.is_static()));
            }
            classes.insert(
                Definition {
                    image,
                    token: ty.token(),
                },
                Class {
                    base,
                    methods,
                    fields,
                    pairs: match &associations {
                        Some(rows) => rows.pairs(source, image, &ty)?,
                        None => Vec::new(),
                    },
                },
            );
        }
    }
    Some(classes)
}

#[derive(Default)]
struct Visible {
    methods: Vec<(Definition, u32)>,
    fields: Vec<(Definition, u32)>,
}

fn binding_flags(public: bool, is_static: bool, inherited: bool) -> u32 {
    let mut required = if public { PUBLIC } else { NON_PUBLIC };
    required |= if is_static { STATIC } else { INSTANCE };
    if inherited {
        required |= DECLARED_ONLY;
        if is_static {
            required |= FLATTEN;
        }
    }
    required
}

fn candidates(classes: &BTreeMap<Definition, Class<'_>>, reflected: Definition) -> Option<Visible> {
    let mut visible = Visible::default();
    let mut seen = BTreeSet::new();
    let mut overrides = BTreeSet::new();
    let mut current = Some(reflected);
    while let Some(owner) = current {
        if !seen.insert(owner) {
            return None;
        }
        let class = classes.get(&owner)?;
        current = class.base;
        let inherited = owner != reflected;
        for candidate in &class.methods {
            let flags = candidate.flags;
            if let Some(slot) = &candidate.slot {
                // An override reuses the inherited slot. A newslot declaration
                // starts a separate slot (ECMA-335 1st ed II.9.3.1, Introducing
                // a Virtual Method). Stop hiding matches at that declaration.
                let hidden = overrides.remove(slot);
                if !flags::method_is_newslot(flags) {
                    overrides.insert(slot);
                }
                if hidden {
                    continue;
                }
            } else if inherited && flags & 7 == 1 {
                continue;
            }
            let required = binding_flags(flags & 7 == 6, flags::method_is_static(flags), inherited);
            visible.methods.push((candidate.method, required));
        }
        for field in &class.fields {
            let access = field.flags() & flags::field_attr::ACCESS_MASK;
            if inherited && access == 1 {
                continue;
            }
            let key = Definition {
                image: owner.image,
                token: field.token(),
            };
            let required = binding_flags(
                access == flags::field_attr::PUBLIC,
                field.is_static(),
                inherited,
            );
            visible.fields.push((key, required));
        }
    }
    Some(visible)
}

fn signature_type(
    images: &Images<'_>,
    factories: &Factories<'_, '_>,
    records: &mut Records,
    image: usize,
    sig: &SigType,
) -> Option<TypeHandle> {
    let definition = |sig: &SigType| match sig {
        SigType::Class(token) | SigType::ValueType(token) => images.resolve(image, *token),
        other => images.system(resolver::row_free_element_name(other)?.1),
    };
    match sig {
        SigType::Void => images.system("Void")?.handle(),
        SigType::GenericInst { .. } => images.closed_type(image, sig),
        SigType::SzArray(element) => {
            // Two vectors have the same type when their elements have the same
            // type (ECMA-335 1st ed II.13.1, Vectors). Resolve the element in
            // the declaring image before sharing one handle across signatures.
            let ty = definition(element)?;
            let element = ty.handle()?;
            let handle = lamella_ir::array_handle(element);
            if let alloc::collections::btree_map::Entry::Vacant(slot) =
                records.vectors.entry(handle)
            {
                slot.insert(factories.array(ty)?);
                records.handles.insert(element);
            }
            Some(handle)
        }
        other => definition(other)?.handle(),
    }
}

/// An implicit override reuses the slot of the inherited method with the
/// same name and signature (ECMA-335 1st ed II.9.3.1, Introducing a Virtual
/// Method). Follow that slot to the nearest declaration. A method does not
/// inherit attributes from a method it merely hides or from an interface.
fn overridden(
    classes: &BTreeMap<Definition, Class<'_>>,
    class: &Class<'_>,
    method: &Candidate<'_>,
) -> Option<Definition> {
    if method.slot.is_none() || flags::method_is_newslot(method.flags) {
        return None;
    }
    let mut base = class.base;
    while let Some(key) = base {
        let parent = classes.get(&key)?;
        if let Some(found) = parent.methods.iter().find(|m| m.slot == method.slot) {
            return Some(found.method);
        }
        base = parent.base;
    }
    None
}

struct AttributeKeys {
    member: TypeHandle,
    methods: BTreeMap<Definition, Vec<u32>>,
    direct: BTreeMap<Definition, u32>,
    pairs: BTreeMap<Definition, u32>,
}

fn attribute_keys<'a>(
    images: &Images<'a>,
    classes: &BTreeMap<Definition, Class<'_>>,
    index: &mut Index<'a>,
    handles: members::Handles,
) -> Option<AttributeKeys> {
    let member = Definition {
        image: images.core,
        token: images.images[images.core]
            .find_type("System.Reflection", "MemberInfo")?
            .token(),
    }
    .handle()?;
    let mut targets = members::Targets::new(handles, member);
    let mut owners = BTreeSet::new();
    if handles.images.is_some() {
        for image in 0..images.images.len() {
            owners.extend(owners::declarations(image));
        }
    }
    let mut positions = BTreeMap::new();
    let mut parents = BTreeMap::new();
    let mut associated = BTreeMap::new();
    for (&ty, class) in classes {
        if candidates(classes, ty).is_none() {
            continue;
        }
        owners.extend(class.fields.iter().map(|field| Definition {
            image: ty.image,
            token: field.token(),
        }));
        for pair in &class.pairs {
            owners.insert(pair.member);
            for method in pair.methods.into_iter().flatten() {
                if associated.insert(method, pair.member).is_some() {
                    return None;
                }
            }
        }
        for candidate in &class.methods {
            let key = candidate.method;
            let method = images.images[key.image].method(key.token.row())?;
            let count = method.signature()?.parameters.len();
            let mut rows = vec![None; count + 2];
            rows[0] = Some(key);
            owners.insert(key);
            for param in method.params() {
                let target = Definition {
                    image: key.image,
                    token: param.token(),
                };
                if rows
                    .get_mut(param.sequence() as usize + 1)?
                    .replace(target)
                    .is_some()
                {
                    return None;
                }
                owners.insert(target);
            }
            positions.insert(key, rows);
            if let Some(base) = overridden(classes, class, candidate) {
                parents.insert(key, base);
            }
        }
    }
    let direct = members::declarations(images, index, &owners)?;
    let mut methods = BTreeMap::new();
    for (&key, rows) in &positions {
        let mut chain = vec![rows];
        let mut current = key;
        while let Some(&parent) = parents.get(&current) {
            let base = positions.get(&parent)?;
            if base.len() != rows.len() {
                return None;
            }
            chain.push(base);
            current = parent;
        }
        let mut keys = Vec::new();
        for i in 0..rows.len() {
            let levels = chain.iter().map(|level| {
                level[i]
                    .and_then(|owner| direct.get(&owner))
                    .map_or(&[][..], Vec::as_slice)
            });
            let source = if i == 0 {
                members::Source::Member
            } else {
                members::Source::Parameter
            };
            keys.push(targets.register(index, levels, source)?);
        }
        methods.insert(key, keys);
    }
    let mut keys = BTreeMap::new();
    // Fields, assemblies and modules have no override chain. A hidden field
    // contributes no attributes, even when the caller requests inheritance.
    for (&key, ids) in &direct {
        if matches!(
            key.token.table(),
            table::FIELD | table::ASSEMBLY | table::MODULE
        ) {
            let own = core::iter::once(ids.as_slice());
            keys.insert(key, targets.register(index, own, members::Source::Member)?);
        }
    }
    let pairs = accessors::attribute_keys(&associated, &parents, &direct, &mut targets, index)?;
    index.members = Some(targets);
    Some(AttributeKeys {
        member,
        methods,
        direct: keys,
        pairs,
    })
}

#[derive(Clone, Copy)]
struct Lookups {
    methods: bool,
    fields: bool,
    pairs: bool,
    attributes: bool,
}

impl Lookups {
    fn include_accessors(self) -> bool {
        self.pairs || self.attributes
    }
}

// GetField names the declaring type in full. In the field signature it
// shortens primitive names and omits the enclosing type of a nested class.
fn field_type_name(image: &Assembly<'_>, sig: &SigType) -> Option<String> {
    let element = |ty| field_type_name(image, ty);
    Some(match sig {
        SigType::Class(token) | SigType::ValueType(token) => {
            let ty = image.type_token_name(*token)?;
            resolver::qualified_type_name(ty.namespace, ty.name).into_string()
        }
        SigType::SzArray(ty) => alloc::format!("{}[]", element(ty)?),
        SigType::Array {
            element: ty,
            rank: 1,
        } => alloc::format!("{}[*]", element(ty)?),
        SigType::Array { element: ty, rank } if (2..=32).contains(rank) => {
            alloc::format!("{}[{}]", element(ty)?, ",".repeat(*rank as usize - 1))
        }
        SigType::Pointer(ty) => alloc::format!("{}*", element(ty)?),
        SigType::Void => "Void".into(),
        SigType::Object | SigType::String => {
            let (ns, name) = resolver::row_free_element_name(sig)?;
            resolver::qualified_type_name(ns, name).into_string()
        }
        other => resolver::row_free_element_name(other)?.1.into(),
    })
}

// Filtering by visibility preserves the order of fields on each type. A
// second match must follow the first, even in a lookup on a derived type.
// Leave non-ASCII case comparisons to the runtime's ordinal comparison.
fn possible_first_matches(class: &Class<'_>) -> Option<BTreeSet<Token>> {
    let mut matches = BTreeSet::new();
    let ascii = class
        .fields
        .iter()
        .all(|f| f.name().is_some_and(str::is_ascii));
    let mut later = BTreeSet::new();
    for field in class.fields.iter().rev() {
        if !ascii || !later.insert(field.name()?.to_ascii_uppercase()) {
            matches.insert(field.token());
        }
    }
    Some(matches)
}

fn records<'a>(
    images: &Images<'a>,
    factories: &Factories<'_, '_>,
    handles: members::Handles,
    lookups: Lookups,
    classes: &BTreeMap<Definition, Class<'a>>,
    keys: Option<&AttributeKeys>,
    records: &mut Records,
) -> Option<()> {
    let include_accessors = lookups.include_accessors();
    let string = images.system("String")?.handle()?;
    records.name = TABLE;
    for (&owner, class) in classes {
        let Some(entries) = candidates(classes, owner) else {
            continue;
        };
        let handle = owner.handle()?;
        let mut group = Group::default();
        let mut signature_word = |group: &mut Group, image, sig: &SigType| {
            if let Some(handle) = signature_type(images, factories, records, image, sig) {
                group.descriptor(handle);
            } else if matches!(sig, SigType::ByRef(_) | SigType::GenericInst { .. }) {
                group.push(UNMATCHABLE);
            } else {
                // The type reader traps on a missing descriptor. The name, flags and
                // other parameters of the same method are still available.
                group.push(0);
            }
        };
        let mut positions = BTreeMap::new();
        group.push(entries.methods.len() as u32);
        for (method, required) in entries.methods {
            let header = group.descriptor(handles.method?);
            if lookups.pairs {
                positions.insert(method, header + 4);
            }
            group.reference(method);
            group.push(required);
        }
        if handles.field.is_some() || include_accessors {
            group.push(entries.fields.len() as u32);
        }
        if let Some(info) = handles.field {
            for (field, required) in entries.fields {
                group.descriptor(info);
                group.reference(field);
                group.push(required);
            }
        }

        // A handle can come from any derived type. The declaring type owns the
        // signature and the names, so all those handles share one copy.
        let mut names = BTreeMap::<&str, Vec<u32>>::new();
        if include_accessors {
            // With no accessor lookup, positions is empty. The two empty lists
            // still give the row reader the offsets of the attribute lists.
            accessors::write(classes, owner, &positions, &mut group, &mut names)?;
            if let Some(keys) = keys {
                accessors::write_rows(&class.pairs, keys, &mut group, &mut names)?;
            }
        }
        for candidate in &class.methods {
            let key = candidate.method;
            let method = images.images[key.image].method(key.token.row())?;
            let sig = method.signature()?;
            group.declare(key);
            group.descriptor(handle);
            group.push(method.flags() | if keys.is_some() { HAS_ATTRIBUTES } else { 0 });
            names.entry(method.name()?).or_default().push(group.push(0));
            signature_word(&mut group, key.image, &sig.return_type);
            group.push(sig.parameters.len() as u32);
            for (index, param) in sig.parameters.iter().enumerate() {
                signature_word(&mut group, key.image, param);
                let at = group.push(0);
                let sequence = index as u32 + 1;
                if let Some(p) = method.params().find(|p| p.sequence() == sequence)
                    && let Some(name) = p.name().filter(|n| !n.is_empty())
                {
                    names.entry(name).or_default().push(at);
                }
            }
            if let Some(keys) = keys {
                let ids = keys.methods.get(&key)?;
                group.push(ids[0]);
                for &id in &ids[1..] {
                    group.descriptor(keys.member);
                    group.push(id);
                }
            }
        }
        let possible = possible_first_matches(class)?;
        let image = images.images[owner.image];
        for field in &class.fields {
            let key = Definition {
                image: owner.image,
                token: field.token(),
            };
            let name = field.name()?;
            let sig = field.signature()?;
            let message = if possible.contains(&key.token)
                && let Some(class) = resolver::dotnet_type_name(image, owner.token)
                && let Some(ty) = field_type_name(image, &sig)
            {
                Some(alloc::format!(
                    "Ambiguous match found for '{class} {ty} {name}'."
                ))
            } else {
                None
            };
            group.declare(key);
            group.descriptor(handle);
            let flags = field.flags() | if keys.is_some() { HAS_ATTRIBUTES } else { 0 };
            group.push(flags | if message.is_some() { HAS_FIELD_MESSAGE } else { 0 });
            names.entry(name).or_default().push(group.push(0));
            signature_word(&mut group, key.image, &sig);
            if let Some(keys) = keys {
                group.push(keys.direct.get(&key).copied().unwrap_or(0));
            } else if message.is_some() {
                group.push(0);
            }
            if let Some(text) = message {
                group.string(string, &text)?;
            }
        }
        for (name, references) in names {
            let address = group.string(string, name)?;
            for site in references {
                group.point(site, address);
            }
        }
        records.insert(handle, group);
    }
    Some(())
}

fn enclosing(images: &Images<'_>) -> Option<Function> {
    let (mut mb, args) = MirBuilder::new(&[OBJECT]);
    let actual = reflected_descriptor(&mut mb, args[0]);
    let mut nested = BTreeMap::<TypeHandle, BTreeSet<TypeHandle>>::new();
    for (image, source) in images.images.iter().enumerate() {
        for ty in source.type_defs().filter(|ty| ty.is_nested()) {
            let parent = Definition {
                image,
                token: source.enclosing_token(ty.token())?,
            };
            let child = Definition {
                image,
                token: ty.token(),
            };
            nested
                .entry(parent.handle()?)
                .or_default()
                .extend(images.handles(child)?);
        }
    }
    for (handle, children) in nested {
        let found = mb.block();
        let next = mb.block();
        any_of(&mut mb, actual, &children, found, next);
        mb.at(found);
        let descriptor = mb.emit(WORD, Inst::TypeDescAddr { handle });
        let result = mb.emit(OBJECT, Inst::TypeObject { descriptor });
        mb.ret(result);
        mb.at(next);
    }
    return_null(&mut mb);
    Some(mb.finish(Some(OBJECT)))
}

pub(super) fn entry_points(images: &Images<'_>) -> Result<Vec<Option<Definition>>, BuildError> {
    (0..images.images.len())
        .map(|image| owners::entry_point(images, image))
        .collect()
}

pub(super) fn append<'a>(
    resolver: &MetadataResolver<'a>,
    images: &Images<'a>,
    funcs: &mut Vec<Function>,
    readers: &mut Readers,
    index: Option<&mut Index<'a>>,
    entries: Option<&[Option<Definition>]>,
) -> Option<()> {
    let mut methods = entries.is_some();
    let mut fields = false;
    let mut pairs = false;
    let mut declaring = false;
    let mut owner = entries.is_some();
    for (i, source) in images
        .images
        .iter()
        .enumerate()
        .filter(|(i, _)| *i != images.core)
    {
        for member in source.member_refs() {
            let demand = match member.name() {
                Some("GetMethod" | "GetMethods" | "MethodsNamed") => &mut methods,
                Some("GetField" | "GetFields" | "FieldsNamed") => &mut fields,
                Some("GetProperty" | "GetProperties" | "GetEvent" | "GetEvents") => &mut pairs,
                Some("get_DeclaringType") => &mut declaring,
                Some("get_Assembly" | "get_Module" | "get_AssemblyQualifiedName") => &mut owner,
                _ => continue,
            };
            if !*demand && images.reader_owner(i, member.parent()) {
                *demand = true;
            }
        }
    }
    let members = methods || fields || pairs || index.is_some();
    if members || declaring {
        readers.names.push(ENCLOSING.into());
        funcs.push(enclosing(images)?);
    }
    if !members && !owner {
        return Some(());
    }
    let lookups = Lookups {
        methods,
        fields,
        pairs,
        attributes: index.is_some(),
    };
    let factories = if members {
        Some(Factories::new(images, resolver)?)
    } else {
        None
    };
    let (mut handles, classes) = if let Some(factories) = &factories {
        let handles = append_lookups(resolver, images, factories, funcs, readers, lookups)?;
        (
            handles,
            classes(images, handles, lookups.include_accessors())?,
        )
    } else {
        (members::Handles::default(), BTreeMap::new())
    };
    // An attribute constructor can ask the class library for a type's assembly.
    // Supply the owner lookup even when the program reads no attributes from
    // the assembly or module. Their attributes can require other libraries.
    let image_classes = if owner || index.is_some() {
        Some(owners::classes(images)?)
    } else {
        None
    };
    if owner {
        handles.images = image_classes;
    }
    // The two directories share one set of attribute keys. An assembly or
    // module can supply attributes even when the program looks up no members.
    let keys = match index {
        Some(index) => Some(attribute_keys(images, &classes, index, handles)?),
        None => None,
    };
    if let Some(classes) = image_classes {
        funcs.push(owners::append(
            resolver,
            images,
            readers,
            classes,
            keys.as_ref(),
            entries,
        )?);
    }
    if let Some(factories) = &factories {
        records(
            images,
            factories,
            handles,
            lookups,
            &classes,
            keys.as_ref(),
            &mut readers.records,
        )?;
    }
    Some(())
}

fn append_lookups<'a>(
    resolver: &MetadataResolver<'a>,
    images: &Images<'a>,
    factories: &Factories<'_, '_>,
    funcs: &mut Vec<Function>,
    readers: &mut Readers,
    lookups: Lookups,
) -> Option<members::Handles> {
    let class = resolver.type_object_class_meta()?.handle;
    let equals = string_equals(images)?;
    let mut handles = members::Handles::default();
    // A type literal or a signature can retain the virtual attribute readers
    // of PropertyInfo and EventInfo even when no member lookup survives.
    if lookups.attributes {
        readers.names.push(ACCESSOR_ROW.into());
        funcs.push(accessors::row(factories, class, equals)?);
    }
    for (enabled, kind, name, lookup_name, getter_name) in [
        (
            lookups.methods || lookups.pairs,
            Kind::Method,
            "MethodInfo",
            METHODS,
            "__lamella_method_name",
        ),
        (
            lookups.fields,
            Kind::Field,
            "FieldInfo",
            FIELDS,
            "__lamella_field_name",
        ),
    ] {
        if !enabled {
            continue;
        }
        let ty = images.images[images.core].find_type("System.Reflection", name)?;
        let info = Definition {
            image: images.core,
            token: ty.token(),
        };
        let handle = info.handle()?;
        if kind == Kind::Method && lookups.pairs {
            readers.names.push(ACCESSORS.into());
            funcs.push(lookup(
                factories,
                class,
                factories.array(info)?,
                equals,
                Kind::Accessors,
            )?);
        }
        if kind == Kind::Field || lookups.methods {
            readers.names.push(lookup_name.into());
            funcs.push(lookup(
                factories,
                class,
                factories.array(info)?,
                equals,
                kind,
            )?);
        }
        let slot = resolver.reference_nullary_vtable_slot(handle, "get_Name")?;
        readers.names.push(getter_name.into());
        readers.slots.push((handle, slot, funcs.len() as u32));
        funcs.push(reader(handle, Read::Name));
        match kind {
            Kind::Accessors => unreachable!(),
            Kind::Method => handles.method = Some(handle),
            Kind::Field => {
                handles.field = Some(handle);
                let slot = resolver.reference_nullary_vtable_slot(handle, "get_DeclaringType")?;
                readers.names.push("__lamella_field_declaring_type".into());
                readers.slots.push((handle, slot, funcs.len() as u32));
                funcs.push(reader(handle, Read::Declaring(None)));
            }
        }
    }
    Some(handles)
}
