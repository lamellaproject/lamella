use super::*;
use crate::module::{AttrValue, MethodParam, ReflectType};
use alloc::{boxed::Box, vec};
use lamella_token::Token;

const NAMED: u64 = 0x0200_0001;
const OWNER: u64 = 0x0200_0002;
const MEMBER: u64 = 0x0400_0001;

fn storage_modes() -> &'static [u8] {
    #[cfg(feature = "code-in-place")]
    { &[0, 1, 2] }
    #[cfg(not(feature = "code-in-place"))]
    { &[0, 1] }
}

fn stored(mut module: Module, mode: u8) -> Module {
    if mode == 1 { module.freeze(); }
    #[cfg(feature = "code-in-place")]
    if mode == 2 {
        let image = module.write_baked(None).expect("bake type records");
        return Module::from_baked(Box::leak(image.into_boxed_slice())).expect("read type records").0;
    }
    module
}

fn fixture(asm: u8) -> (Module, u64) {
    let mut module = Module::new();
    let named = module.add_type(vec![]);
    let owner = module.add_type(vec![]);
    let alias = crate::asm_key(asm, 0x0100_0007);
    module.bind_type_token(0, Token(NAMED as u32), named);
    module.bind_type_token(asm, Token(alias as u32), named);
    module.bind_type_token(0, Token(OWNER as u32), owner);
    module.bind_reflect_type(alias, ReflectType {
        full_name: String::from("Sample.Item"), ..ReflectType::default()
    });
    module.bind_reflect_type(OWNER, ReflectType {
        full_name: String::from("Sample.Owner"), base_handle: alias, ..ReflectType::default()
    });
    module.bind_member_type(MEMBER, alias);
    module.bind_method_params(MEMBER, vec![MethodParam { type_handle: alias, name: String::from("value") }]);
    module.add_assembly_type(asm, alias);
    (module, alias)
}

fn assert_named(value: Result<Option<Value>, Trap>) {
    // Compare the returned references directly, as ceq does, without an equality intrinsic.
    assert_eq!(value, Ok(Some(Value::NativeInt(NAMED as i64))));
}

#[test]
fn type_identity_box_and_instance_producers_agree_with_typeof() {
    for &mode in storage_modes() {
        for asm in [0, 1] {
            let (module, alias) = fixture(asm);
            let module = stored(module, mode);
            let mut vm = Vm::new();
            assert_named(type_from_handle(&mut vm, &module, &[Value::NativeInt(alias as i64)]));
            for value in [Value::Int32(42), Value::Struct(vec![Value::Int32(7)].into_boxed_slice())] {
                let boxed = vm.heap_mut().alloc_boxed(alias, value);
                assert_named(object_get_type(&mut vm, &module, &[Value::Object(boxed)]));
            }
            let instance = vm.heap_mut().alloc_instance(0, vec![]);
            assert_named(object_get_type(&mut vm, &module, &[Value::Object(instance)]));
            let delegate = vm.heap_mut().alloc_delegate(Value::Null, 0, Some(0));
            assert_named(object_get_type(&mut vm, &module, &[Value::Object(delegate)]));
            let other = vm.heap_mut().alloc_instance(1, vec![]);
            assert_eq!(object_get_type(&mut vm, &module, &[Value::Object(other)]),
                Ok(Some(Value::NativeInt(OWNER as i64))));
        }
    }
}

#[cfg(feature = "reflection")]
#[test]
fn type_identity_member_types_intern_named_and_structural_tokens_in_either_order() {
    for &mode in storage_modes() {
        for asm in [0, 1] {
            for reverse in [false, true] {
                let (mut module, alias) = fixture(asm);
                for (row, element) in [CastElem::Prim(crate::CastPrim::I4), CastElem::String].into_iter().enumerate() {
                    let first = Token(0x1b00_0001 + row as u32);
                    let second = Token(0x1b00_0011 + row as u32);
                    let shape = CastElem::Array(Box::new(element));
                    module.bind_cast_elem(0, first, shape.clone());
                    module.bind_cast_elem(asm, second, shape);
                    module.bind_member_type(MEMBER + 1 + row as u64, crate::asm_key(asm, second.0));
                }
                let module = stored(module, mode);
                let mut vm = Vm::new();
                assert_named(member_get_type(&mut vm, &module, &[Value::NativeInt(MEMBER as i64)]));
                assert_named(type_from_handle(&mut vm, &module, &[Value::NativeInt(alias as i64)]));
                let mut distinct = Vec::new();
                for row in 0..2 {
                    let member_args = [Value::NativeInt((MEMBER + 1 + row) as i64)];
                    let type_args = [Value::NativeInt(0x1b00_0001 + row as i64)];
                    let (first, second) = if reverse {
                        let first = member_get_type(&mut vm, &module, &member_args);
                        (first, type_from_handle(&mut vm, &module, &type_args))
                    } else {
                        let first = type_from_handle(&mut vm, &module, &type_args);
                        (first, member_get_type(&mut vm, &module, &member_args))
                    };
                    assert_eq!(first, second, "mode={mode}, asm={asm}, reverse={reverse}");
                    assert!(!distinct.contains(&first), "different array elements retain distinct types");
                    distinct.push(first);
                }
                assert_eq!(member_get_type(&mut vm, &module, &[Value::NativeInt(99)]), Ok(Some(Value::Null)));
            }
        }
    }
}

#[test]
fn type_identity_base_type_uses_the_same_reference() {
    for &mode in storage_modes() {
        for asm in [0, 1] {
            let (module, _) = fixture(asm);
            let module = stored(module, mode);
            let mut vm = Vm::new();
            assert_named(type_get_base_type(&mut vm, &module, &[Value::NativeInt(OWNER as i64)]));
        }
    }
}

#[cfg(feature = "reflection")]
#[test]
fn type_identity_assembly_name_lookup_uses_the_same_reference() {
    for &mode in storage_modes() {
        for asm in [0, 1] {
            let (module, _) = fixture(asm);
            let module = stored(module, mode);
            let mut vm = Vm::new();
            let name = vm.heap_mut().alloc_text("Sample.Item");
            let declaring = Value::NativeInt((u64::from(asm) << 32) as i64);
            assert_named(assembly_get_type(&mut vm, &module, &[declaring, Value::Object(name)]));
            let name = vm.heap_mut().alloc_text("Sample.Item");
            let other = Value::NativeInt((u64::from(1 - asm) << 32) as i64);
            assert_eq!(assembly_get_type(&mut vm, &module, &[other, Value::Object(name)]), Ok(Some(Value::Null)));
        }
    }
}

#[cfg(feature = "reflection")]
#[test]
fn type_identity_assembly_enumeration_uses_the_same_reference() {
    for &mode in storage_modes() {
        for asm in [0, 1] {
            let (module, _) = fixture(asm);
            let module = stored(module, mode);
            let mut vm = Vm::new();
            let value = assembly_get_types(&mut vm, &module, &[Value::NativeInt((u64::from(asm) << 32) as i64)]).unwrap();
            let Some(Value::Object(array)) = value else { panic!("type array") };
            assert_eq!(vm.heap().array_get(array, 0), Some(Value::NativeInt(NAMED as i64)));
        }
    }
}

#[cfg(feature = "reflection")]
#[test]
fn type_identity_parameter_types_use_the_same_reference() {
    for &mode in storage_modes() {
        for asm in [0, 1] {
            let (module, _) = fixture(asm);
            let module = stored(module, mode);
            let mut vm = Vm::new();
            assert_named(method_parameter_type(&mut vm, &module, &[Value::NativeInt(MEMBER as i64), Value::Int32(0)]));
            for index in [-1, 1] {
                assert_eq!(method_parameter_type(&mut vm, &module, &[Value::NativeInt(MEMBER as i64), Value::Int32(index)]), Ok(Some(Value::Null)));
            }
        }
    }
}

#[test]
fn type_identity_attribute_values_and_arrays_use_the_same_reference() {
    for &mode in storage_modes() {
        for asm in [0, 1] {
            let (module, alias) = fixture(asm);
            let module = stored(module, mode);
            let mut vm = Vm::new();
            let expected = type_from_handle(&mut vm, &module, &[Value::NativeInt(NAMED as i64)]).unwrap().unwrap();
            let mut read = |value: AttrValue| attribute_value(&mut vm, &module, &mut value.recorded(&mut Vec::new()));
            assert_eq!(read(AttrValue::Type(alias)), Ok(expected.clone()));
            let array = AttrValue::Array {
                element: CastElem::Lenient,
                elements: vec![AttrValue::Type(alias), AttrValue::Null].into_boxed_slice(),
            };
            let Value::Object(array) = read(array).unwrap() else {
                panic!("attribute Type array");
            };
            assert_eq!(vm.heap().array_get(array, 0), Some(expected));
            assert_eq!(vm.heap().array_get(array, 1), Some(Value::Null));
        }
    }
}

/// An instantiation's `Type` value carries the token the monomorphizer bound the instantiation under,
/// in a row space no metadata table uses (`typeof(List<int>)`). It is a type's value as much as a
/// `TypeDef`'s, so it dispatches as `System.RuntimeType`: a `callvirt` of a `Type` member `RuntimeType`
/// overrides reaches the override, and `GetType()` answers `RuntimeType`. Read in every storage mode,
/// since the type tokens are frozen and baked with the rest.
#[test]
fn an_instantiations_type_value_dispatches_as_runtime_type_in_every_storage_mode() {
    for &mode in storage_modes() {
        let mut module = Module::new();
        let runtime_type = module.add_type(vec![]);
        let instantiation = module.add_type(vec![]);
        module.set_intrinsic_type_id(crate::module::IntrinsicType::RuntimeType, runtime_type);
        module.bind_type_token(0, Token(0x0200_0005), runtime_type);
        let synthetic = Token::new(0x7E, 1);
        module.bind_type_token(1, synthetic, instantiation);
        let handle = crate::asm_key(1, synthetic.0);
        let module = stored(module, mode);
        assert_eq!(
            crate::interp::reflection_class_of(&module, handle),
            Some(runtime_type),
            "mode {mode}: an instantiation's Type value dispatches as RuntimeType"
        );
        assert_eq!(
            crate::interp::runtime_type_class_handle(&module, handle),
            Some(0x0200_0005),
            "mode {mode}: GetType() of an instantiation's Type value answers RuntimeType"
        );
        assert_eq!(crate::interp::reflection_class_of(&module, crate::asm_key(1, Token::new(0x7E, 2).0)), None);
    }
}

/// An assembly value, its assembly id with the Assembly row's token, dispatches as
/// `System.Reflection.RuntimeAssembly`, the class of the runtime's own assemblies, whose members answer
/// for it, and `GetType()` answers that class; `Assembly`'s own members throw for a class a program
/// derives from it. A class library that declares no such class keeps it dispatching as `Assembly`.
/// Read in every storage mode, since the names are frozen and baked with the rest.
#[test]
fn an_assembly_value_dispatches_as_runtime_assembly_in_every_storage_mode() {
    const ASSEMBLY: u32 = 0x0200_0003;
    const RUNTIME_ASSEMBLY: u32 = 0x0200_0004;
    let value = crate::asm_key(1, 0x2000_0001);
    for &mode in storage_modes() {
        for declared in [true, false] {
            let mut module = Module::new();
            let assembly = module.add_type(vec![]);
            module.bind_type_token(0, Token(ASSEMBLY), assembly);
            module.bind_reflect_type(crate::asm_key(0, ASSEMBLY), ReflectType {
                full_name: String::from("System.Reflection.Assembly"), ..ReflectType::default()
            });
            let runtime_assembly = declared.then(|| {
                let class = module.add_type(vec![]);
                module.bind_type_token(0, Token(RUNTIME_ASSEMBLY), class);
                module.bind_reflect_type(crate::asm_key(0, RUNTIME_ASSEMBLY), ReflectType {
                    full_name: String::from("System.Reflection.RuntimeAssembly"),
                    base_handle: crate::asm_key(0, ASSEMBLY),
                    ..ReflectType::default()
                });
                class
            });
            let module = stored(module, mode);
            let (class, token) = match runtime_assembly {
                Some(class) => (class, RUNTIME_ASSEMBLY),
                None => (assembly, ASSEMBLY),
            };
            assert_eq!(
                crate::interp::reflection_class_of(&module, value),
                Some(class),
                "mode {mode}, RuntimeAssembly declared {declared}: an assembly value dispatches as {token:#x}"
            );
            assert_eq!(
                crate::interp::assembly_class_handle(&module, value),
                Some(crate::asm_key(0, token)),
                "mode {mode}, RuntimeAssembly declared {declared}: GetType() of an assembly value answers {token:#x}"
            );
            assert_eq!(crate::interp::assembly_class_handle(&module, crate::asm_key(1, 0x0000_0001)), None);
            assert_eq!(crate::interp::assembly_class_handle(&module, crate::asm_key(0, ASSEMBLY)), None);
        }
    }
}

/// The classes of the reflection values, as the class library declares them: each class's name, the class it
/// derives from, and the interfaces it lists itself.
const REFLECTION_CLASSES: [(&str, &str, &[&str]); 14] = [
    ("System.Object", "", &[]),
    ("System.ICloneable", "", &[]),
    ("System.Reflection.ICustomAttributeProvider", "", &[]),
    ("System.String", "System.Object", &["System.ICloneable"]),
    ("System.Reflection.MemberInfo", "System.Object", &["System.Reflection.ICustomAttributeProvider"]),
    ("System.Type", "System.Reflection.MemberInfo", &[]),
    ("System.RuntimeType", "System.Type", &["System.ICloneable"]),
    ("System.Reflection.FieldInfo", "System.Reflection.MemberInfo", &[]),
    ("System.Reflection.MethodBase", "System.Reflection.MemberInfo", &[]),
    ("System.Reflection.MethodInfo", "System.Reflection.MethodBase", &[]),
    ("System.Reflection.ConstructorInfo", "System.Reflection.MethodBase", &[]),
    ("System.Reflection.Assembly", "System.Object", &["System.Reflection.ICustomAttributeProvider"]),
    ("System.Reflection.RuntimeAssembly", "System.Reflection.Assembly", &[]),
    ("System.Reflection.Module", "System.Object", &["System.Reflection.ICustomAttributeProvider"]),
];

/// The token of the `n`th of [`REFLECTION_CLASSES`] in the class library, assembly 0.
const fn reflection_class_token(n: usize) -> Token {
    Token(0x0200_0100 + n as u32)
}

/// What reflection hands out, a `Type`, a member, an assembly or a module, is its token, and a type test reads
/// it as an object of its class (ECMA-335 6th ed III.4.3, III.4.6): an instance of that class, of each class it
/// derives from and of each interface those implement, and of nothing else. A number that names no type, no member,
/// no assembly and no module is an instance of nothing.
///
/// A program's image can leave out a class that nothing in it names, and a member's value is then an instance of the
/// nearest base class the image holds, so each value is also asked where the classes derived from `MethodBase`, and
/// where those derived from `MemberInfo`, are left out. Read in every storage mode, since the names, the base classes and the
/// interfaces are frozen and baked with the rest.
#[test]
fn a_reflection_value_is_an_instance_of_its_class_in_every_storage_mode() {
    const TYPE: &[&str] = &["System.RuntimeType", "System.Type", "System.ICloneable"];
    const FIELD: &[&str] = &["System.Reflection.FieldInfo"];
    const METHOD: &[&str] = &["System.Reflection.MethodInfo", "System.Reflection.MethodBase"];
    const CONSTRUCTOR: &[&str] = &["System.Reflection.ConstructorInfo", "System.Reflection.MethodBase"];
    const ASSEMBLY: &[&str] = &["System.Reflection.RuntimeAssembly", "System.Reflection.Assembly"];
    const MODULE: &[&str] = &["System.Reflection.Module"];
    let program = |token: u32| crate::asm_key(1, token);
    let (instantiation, array_argument) = (Token::new(0x7E, 1), Token::new(0x7E, 2));
    let values: [(&str, u64, &[&str], bool); 15] = [
        ("a type definition", program(0x0200_0001), TYPE, true),
        ("a type reference", program(0x0100_0001), TYPE, true),
        ("a type specification", program(0x1B00_0001), TYPE, true),
        ("an instantiation", program(instantiation.0), TYPE, true),
        ("a type argument that is an array", program(array_argument.0), TYPE, true),
        ("a field", program(0x0400_0001), FIELD, true),
        ("a method", program(0x0600_0001), METHOD, true),
        ("an instance constructor", program(0x0600_0002), CONSTRUCTOR, true),
        ("a type initializer", program(0x0600_0003), CONSTRUCTOR, true),
        ("an event", program(0x1400_0001), &[], true),
        ("a property", program(0x1700_0001), &[], true),
        ("a parameter", crate::module::param_attr_key(program(0x0600_0001), 1), &[], true),
        ("an assembly", program(0x2000_0001), ASSEMBLY, false),
        ("a module", program(0x0000_0001), MODULE, false),
        ("a number", program(0x0000_0007), &[], false),
    ];
    for &mode in storage_modes() {
        for left_out in [
            &[][..],
            &["System.Reflection.MethodInfo", "System.Reflection.ConstructorInfo"],
            &[
                "System.Reflection.MethodInfo",
                "System.Reflection.ConstructorInfo",
                "System.Reflection.MethodBase",
                "System.Reflection.FieldInfo",
            ],
        ] {
            let mut module = Module::new();
            let mut ids = alloc::collections::BTreeMap::new();
            for (n, &(name, base, interfaces)) in REFLECTION_CLASSES.iter().enumerate() {
                if left_out.contains(&name) {
                    continue;
                }
                let class = module.add_type(vec![]);
                module.bind_type_token(0, reflection_class_token(n), class);
                module.bind_reflect_type(crate::asm_key(0, reflection_class_token(n).0), ReflectType {
                    full_name: String::from(name), ..ReflectType::default()
                });
                module.set_type_base(class, ids.get(base).copied());
                module.set_type_interfaces(class, interfaces.iter().map(|interface| ids[interface]).collect());
                ids.insert(name, class);
            }
            module.mark_object_type_token(0, reflection_class_token(0));
            module.set_intrinsic_type_id(crate::module::IntrinsicType::RuntimeType, ids["System.RuntimeType"]);
            for (row, name) in [(1, "Run"), (2, ".ctor"), (3, ".cctor")] {
                module.bind_type_name(1, Token(0x0600_0000 | row), String::from(name));
            }
            let constructed = module.add_type(vec![]);
            module.bind_type_token(1, instantiation, constructed);
            let ints = CastElem::Array(Box::new(CastElem::Prim(crate::CastPrim::I4)));
            module.bind_cast_elem(1, array_argument, ints.clone());
            let int_array = Token(0x1B00_0009);
            module.bind_cast_elem(0, int_array, ints);
            let module = stored(module, mode);
            let vm = Vm::new();
            for (what, handle, classes, member) in values {
                let value = Value::NativeInt(handle as i64);
                let is = |token: Token| crate::interp::cast_matches(&module, 0, &vm, &value, token);
                let an_object = !classes.is_empty() || member;
                for (n, (name, ..)) in REFLECTION_CLASSES.iter().enumerate() {
                    let expected = match *name {
                        "System.Object" | "System.Reflection.ICustomAttributeProvider" => an_object,
                        "System.Reflection.MemberInfo" => member,
                        name => classes.contains(&name),
                    };
                    assert_eq!(
                        is(reflection_class_token(n)),
                        expected && !left_out.contains(name),
                        "mode {mode}, {left_out:?} left out: {what} is {name}"
                    );
                }
                assert!(!is(int_array), "mode {mode}: {what} is int[]");
                assert!(!is(Token(0x0200_0999)), "mode {mode}: {what} is a type the module does not hold");
            }
        }
    }
}

/// The generics questions read two bits of a type's record, which are frozen and baked as flags with
/// the rest of it: a generic type definition, and a type constructed from one.
#[test]
fn the_generics_bits_of_a_type_record_survive_every_storage_mode() {
    for &mode in storage_modes() {
        let mut module = Module::new();
        let definition = crate::asm_key(0, 0x0200_0001);
        let constructed = crate::asm_key(0, 0x7E00_0001);
        let plain = crate::asm_key(0, 0x0200_0002);
        module.bind_reflect_type(definition, ReflectType { generic_definition: true, ..ReflectType::default() });
        module.bind_reflect_type(constructed, ReflectType { constructed_generic: true, ..ReflectType::default() });
        module.bind_reflect_type(plain, ReflectType::default());
        let module = stored(module, mode);
        let mut vm = Vm::new();
        let ask = |vm: &mut Vm, f: fn(&mut Vm, &Module, &[Value]) -> Result<Option<Value>, Trap>, handle: u64| {
            f(vm, &module, &[Value::NativeInt(handle as i64)])
        };
        for (handle, generic, definition_bit) in [(definition, 1, 1), (constructed, 1, 0), (plain, 0, 0)] {
            assert_eq!(ask(&mut vm, type_is_generic_type, handle), Ok(Some(Value::Int32(generic))), "mode {mode}");
            assert_eq!(
                ask(&mut vm, type_is_generic_type_definition, handle),
                Ok(Some(Value::Int32(definition_bit))),
                "mode {mode}"
            );
            assert_eq!(
                ask(&mut vm, type_contains_generic_parameters, handle),
                Ok(Some(Value::Int32(definition_bit))),
                "mode {mode}"
            );
        }
    }
}
