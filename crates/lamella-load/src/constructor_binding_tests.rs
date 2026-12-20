//! A program's reference to a constructor binds only to a constructor of the class it names. A
//! class does not inherit its base class's constructors (ECMA-335 I.8.10.2), so a reference to one
//! the class lacks is left unbound and traps where it is called, where .NET throws
//! `MissingMethodException`. A reference to a method the class inherits still binds to the base
//! class's method (ECMA-335 III.4.2).

use super::*;
use lamella_cil_runtime::{Trap, Vm, run};
use lamella_pe::ImageBuilder;

/// `instance void ()`: a parameterless constructor.
const INSTANCE_VOID: &[u8] = &[0x20, 0, 0x01];
/// `instance void (int32)`: a constructor that takes one `int`.
const INSTANCE_VOID_INT: &[u8] = &[0x20, 1, 0x01, 0x08];
/// `instance int32 ()`.
const INSTANCE_INT: &[u8] = &[0x20, 0, 0x08];
/// `int32 ()`, a static method's.
const STATIC_INT: &[u8] = &[0, 0, 0x08];
/// `public specialname rtspecialname`, an instance constructor's flags.
const CONSTRUCTOR: u16 = 0x1806;
/// `public`, an instance method's flags.
const PUBLIC: u16 = 0x0006;
/// `public static`.
const PUBLIC_STATIC: u16 = 0x0016;

/// A tiny-format method body (ECMA-335 II.25.4.2) holding `code`.
fn body(code: &[u8]) -> Vec<u8> {
    let mut bytes = alloc::vec![((code.len() as u8) << 2) | 2];
    bytes.extend_from_slice(code);
    bytes
}

/// `opcode` followed by `token`, little-endian, as a call instruction and its operand are encoded.
fn instruction(opcode: u8, token: Token) -> Vec<u8> {
    let mut code = alloc::vec![opcode];
    code.extend_from_slice(&token.0.to_le_bytes());
    code
}

fn read_assembly(image: ImageBuilder, entry: Token) -> Assembly<'static> {
    let bytes = Box::leak(image.finish(entry, entry.0 == 0).into_boxed_slice());
    Assembly::read(bytes).unwrap()
}

#[test]
fn a_constructor_the_named_class_lacks_stays_unbound_while_an_inherited_method_binds() {
    // The class library: `Fixture.Base` declares `Base()` and `Answer()`, and `Fixture.Derived`,
    // derived from it, declares only `Derived(int)`.
    let mut image = ImageBuilder::new("mscorlib.dll", "mscorlib");
    let base = image.add_type("Fixture", "Base", Token(0), 1);
    image.add_method(".ctor", INSTANCE_VOID, &body(&[0x2a]), CONSTRUCTOR, 0, &[]);
    image.add_method(
        "Answer",
        INSTANCE_INT,
        &body(&[0x1f, 23, 0x2a]),
        PUBLIC,
        0,
        &[],
    );
    image.add_type("Fixture", "Derived", base, 1);
    image.add_method(
        ".ctor",
        INSTANCE_VOID_INT,
        &body(&[0x2a]),
        CONSTRUCTOR,
        0,
        &[],
    );
    let library = read_assembly(image, Token(0));

    // The program names all three on `Derived`, as a program built against a library whose
    // `Derived` declares `Derived()` and `Answer()` does.
    let mut image = ImageBuilder::new("caller.dll", "caller");
    let derived = image.type_ref("Fixture", "Derived");
    let missing = image.member_ref(derived, ".ctor", INSTANCE_VOID);
    let declared = image.member_ref(derived, ".ctor", INSTANCE_VOID_INT);
    let inherited = image.member_ref(derived, "Answer", INSTANCE_INT);
    image.add_type("", "Host", Token(0), 1);
    // `new Derived(); return 7;`
    let mut code = instruction(0x73, missing);
    code.extend_from_slice(&[0x26, 0x1f, 7, 0x2a]);
    let make_missing = image.add_method(
        "MakeMissing",
        STATIC_INT,
        &body(&code),
        PUBLIC_STATIC,
        0,
        &[],
    );
    // `return new Derived(5).Answer();`
    let mut code = alloc::vec![0x1f, 5];
    code.extend_from_slice(&instruction(0x73, declared));
    code.extend_from_slice(&instruction(0x28, inherited));
    code.push(0x2a);
    let make_declared = image.add_method(
        "MakeDeclared",
        STATIC_INT,
        &body(&code),
        PUBLIC_STATIC,
        0,
        &[],
    );
    let caller = read_assembly(image, make_missing);
    let program = load_with_corlib_unfrozen(&library, &caller).unwrap();
    let module = &program.module;

    assert_eq!(
        module.resolve(1, missing),
        None,
        "Derived::.ctor() is bound, though Derived declares no such constructor"
    );
    assert!(
        module.resolve(1, declared).is_some(),
        "Derived::.ctor(int32) is unbound"
    );
    assert!(
        module.resolve(1, inherited).is_some(),
        "Derived::Answer() is unbound, though Base declares it"
    );
    let entry = module.resolve(1, make_missing).unwrap();
    assert_eq!(
        run(module, &mut Vm::new(), entry, Vec::new()),
        Err(Trap::UnresolvedCall(missing))
    );
    let entry = module.resolve(1, make_declared).unwrap();
    assert_eq!(
        run(module, &mut Vm::new(), entry, Vec::new()),
        Ok(Some(Value::Int32(23)))
    );
}
