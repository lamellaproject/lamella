use super::*;

const ITEM: &str = "__lamella_typedesc_item";
const BASE: u32 = 0x8000;

fn address(image: &LinkedImage, name: &str) -> u32 {
    image
        .symbols
        .iter()
        .find(|(n, _)| n == name)
        .unwrap_or_else(|| panic!("missing {name}"))
        .1
}

fn absolute(machine: Machine) -> u32 {
    match machine {
        Machine::Arm => arm::R_ARM_ABS32,
        Machine::RiscV => riscv::R_RISCV_32,
    }
}

fn weak_copy(mut obj: Object) -> Object {
    obj.symbols
        .iter_mut()
        .find(|s| s.name == ITEM)
        .unwrap()
        .binding = Binding::Weak;
    obj
}

fn retained_label(machine: Machine) {
    let app = Managed::new(machine)
        .function("main", &[ITEM, "marker"])
        .function("read", &[])
        .function("discard", &[])
        .descriptor(ITEM, &["read"], &[])
        .calls_slot("main", 0, ITEM)
        .build();
    let mut lib = weak_copy(
        Managed::new(machine)
            .function("helper", &[ITEM])
            .descriptor(ITEM, &["discard"], &[])
            .build(),
    );
    let mut marker = lib.symbols.iter().find(|s| s.name == ITEM).unwrap().clone();
    marker.name = String::from("marker");
    marker.binding = Binding::Global;
    marker.size = 0;
    marker.value = lib.text.len() as u32;
    lib.input_sections[0].symbols.push(lib.symbols.len() as u32);
    lib.symbols.push(marker);
    let length = lib.text.len();
    let objects = [lib, app];
    let once = garbage_collect(&objects, "main");
    let twice = garbage_collect(&once, "main");
    for trimmed in [&once, &twice] {
        assert_eq!(trimmed[0].text.len(), length);
        assert!(defines(&trimmed[0], "marker"));
        assert!(!defines(&trimmed[0], ITEM));
        assert_eq!(trimmed[0].relocations.len(), 1);
        assert!(!defines(&trimmed[1], "discard"));
        let image = link_at_base(trimmed, "main", BASE).unwrap();
        assert_eq!(rd32(&image.text, 4), Some(BASE + address(&image, ITEM)));
    }
    assert!(!kept_names(&objects, "main").contains("discard"));
}

fn dropped_edge(machine: Machine) {
    let label = Symbol {
        name: ".L_local",
        value: 8,
        size: 0,
        binding: Binding::Local,
        kind: SymbolType::NoType,
        section: SymbolSection::Text,
    };
    let lib = read_object(&write_relocatable_object(
        machine,
        &[0; 12],
        &[weak_data(ITEM, 0, 8), label, func("unrelated", 8, 4)],
        &[Relocation {
            offset: 0,
            symbol: 1,
            kind: absolute(machine),
            addend: 0,
        }],
    ))
    .unwrap();
    let app = Managed::new(machine)
        .function("main", &[ITEM])
        .descriptor(ITEM, &[], &[])
        .build();
    let objects = [lib, app];
    let trimmed = garbage_collect(&objects, "main");
    assert!(trimmed[0].text.is_empty());
    assert!(!kept_names(&objects, "main").contains("unrelated"));
}

// These are calls. An absolute reference would give each function an
// observable address and prevent folding.
fn calls(machine: Machine) -> Object {
    let (code, kind, addend) = match machine {
        Machine::Arm => (vec![0x00, 0xf0, 0x00, 0xf8], arm::R_ARM_THM_CALL, -4),
        Machine::RiscV => (
            vec![0x97, 0, 0, 0, 0xe7, 0x80, 0, 0],
            riscv::R_RISCV_CALL_PLT,
            0,
        ),
    };
    let width = code.len() as u32;
    let mut app = read_object(&write_relocatable_object(
        machine,
        &code.repeat(2),
        &[
            func("main", u32::from(machine == Machine::Arm), 2 * width),
            undef("first"),
            undef("second"),
        ],
        &[
            Relocation {
                offset: 0,
                symbol: 1,
                kind,
                addend,
            },
            Relocation {
                offset: width,
                symbol: 2,
                kind,
                addend,
            },
        ],
    ))
    .unwrap();
    let marker = Managed::new(machine)
        .build()
        .symbols
        .into_iter()
        .find(|s| s.name == lamella_elf::dispatch::DISPATCH_RECORDS)
        .unwrap();
    app.symbols.push(marker);
    app
}

fn fold_after_drop(machine: Machine) {
    let first = Managed::new(machine)
        .function("first", &[ITEM])
        .descriptor(ITEM, &[], &[])
        .build();
    let mut second = weak_copy(
        Managed::new(machine)
            .function("second", &[ITEM])
            .descriptor(ITEM, &["ignored"], &[])
            .build(),
    );
    let label = second
        .symbols
        .iter_mut()
        .find(|s| s.name == "ignored")
        .unwrap();
    label.defined = true;
    label.binding = Binding::Local;
    label.value = 0;
    let index = second
        .symbols
        .iter()
        .position(|s| s.name == "ignored")
        .unwrap();
    second.input_sections[0].symbols.push(index as u32);
    let objects = [calls(machine), first, second];
    let image = link_icf(&objects, "main", Some(BASE)).unwrap();
    assert_eq!(address(&image, "first"), address(&image, "second"));
}

fn element_stand_in(machine: Machine) {
    // The array has a relative pointer to the element's words at offset 16.
    // The library allocates the element and supplies its only virtual method.
    let mut app = Managed::new(machine)
        .function("main", &[ITEM, ITEM, "create"])
        .calls_slot("main", 0, ITEM)
        .descriptor(ITEM, &[], &[])
        .build();
    let relative = match machine {
        Machine::Arm => arm::R_LAMELLA_REL_DESC,
        Machine::RiscV => riscv::R_LAMELLA_REL_DESC,
    };
    let element = app.relocations.iter_mut().find(|r| r.offset == 8).unwrap();
    element.kind = relative;
    element.addend = 16;
    let mut lib = weak_copy(
        Managed::new(machine)
            .function("create", &[ITEM])
            .function("read", &[])
            .descriptor(ITEM, &["read"], &[])
            .build(),
    );
    lib.relocations
        .iter_mut()
        .find(|r| r.offset == 4)
        .unwrap()
        .addend = 4;
    for obj in [&mut app, &mut lib] {
        let item = obj.symbols.iter_mut().find(|s| s.name == ITEM).unwrap();
        item.size += 12;
        obj.input_sections[0].size += 12;
        obj.text.extend_from_slice(&[0; 12]);
    }
    let objects = [app, lib];
    for pair in [objects.clone(), [objects[1].clone(), objects[0].clone()]] {
        let once = garbage_collect(&pair, "main");
        let twice = garbage_collect(&once, "main");
        for trimmed in [&once, &twice] {
            assert_eq!(entries_of(trimmed, ITEM), ["read"]);
        }
        for objects in [&pair[..], &twice] {
            let image = link_at_base(objects, "main", BASE).unwrap();
            let words = BASE + address(&image, ITEM) + 4;
            let entry = address(&image, "main");
            let create = address(&image, "create");
            assert_eq!(rd32(&image.text, entry as usize + 4), Some(words));
            assert_eq!(rd32(&image.text, create as usize + 4), Some(words));
            let delta = rd32(&image.text, entry as usize + 8).unwrap();
            assert_eq!((BASE + entry + 8).wrapping_add(delta), words + 16);
        }
    }
}

fn folded_finalizer(machine: Machine) {
    let first = Managed::new(machine)
        .function("first", &[ITEM])
        .function("finish", &[])
        .descriptor(ITEM, &["finish"], &[])
        .build();
    let mut second = Managed::new(machine).function("second", &[ITEM]);
    second
        .records
        .push(lamella_elf::dispatch::finalizer_record_name(
            ITEM, "finish", "second",
        ));
    let objects = [calls(machine), first, second.build()];
    let separate = link_at_base_gc(&objects, "main", BASE).unwrap();
    assert_ne!(address(&separate, "first"), address(&separate, "second"));
    let folded = link_icf(&objects, "main", Some(BASE)).unwrap();
    assert_eq!(address(&folded, "first"), address(&folded, "second"));
    for image in [&separate, &folded] {
        let table = address(image, "__lamella_finalizers") as usize;
        assert_eq!(rd32(&image.text, table), Some(1));
        assert_eq!(
            rd32(&image.text, table + 4),
            Some(BASE + address(image, ITEM) + 4)
        );
        let thumb = u32::from(machine == Machine::Arm);
        assert_eq!(
            rd32(&image.text, table + 8),
            Some(BASE + address(image, "finish") + thumb)
        );
    }
}

fn debug_reference(machine: Machine) {
    let mut lib = weak_copy(Managed::new(machine).descriptor(ITEM, &[], &[]).build());
    let index = lib.symbols.iter().position(|s| s.name == ITEM).unwrap();
    lib.sections.push(lamella_elf::ParsedSection {
        name: String::from(".debug_info"),
        flags: 0,
        addralign: 1,
        data: vec![0; 4],
        relocations: vec![ParsedRelocation {
            offset: 0,
            symbol: index as u32,
            kind: absolute(machine),
            addend: 0,
            implicit_addend: false,
        }],
    });
    for live in [true, false] {
        let app = Managed::new(machine)
            .function("main", if live { &[ITEM] } else { &[] })
            .descriptor(ITEM, &[], &[])
            .build();
        let once = garbage_collect(&[lib.clone(), app], "main");
        let image = link_at_base_gc(&once, "main", BASE).unwrap();
        let expected = if live {
            BASE + address(&image, ITEM)
        } else {
            u32::MAX
        };
        assert_eq!(debug_word(&image, ".debug_info", 0), expected);
    }
}

fn separate_address_spaces(machine: Machine) {
    const OTHER: &str = "__lamella_typedesc_other";
    for (data, bss, section) in [
        (true, false, None),
        (false, true, None),
        (false, false, Some(0)),
    ] {
        let mut obj = Managed::new(machine)
            .function("main", &[ITEM, OTHER])
            .function("read", &[])
            .descriptor(ITEM, &["read"], &[])
            .calls_slot("main", 0, ITEM)
            .derives(ITEM, None)
            .derives(OTHER, None)
            .build();
        let value = obj.symbols.iter().find(|s| s.name == ITEM).unwrap().value;
        let other = obj.symbols.iter_mut().find(|s| s.name == OTHER).unwrap();
        other.defined = true;
        other.value = value;
        other.size = 8;
        other.data = data;
        other.bss = bss;
        other.section = section;
        let trimmed = garbage_collect(&[obj], "main");
        assert_eq!(entries_of(&trimmed, ITEM), ["read"]);
    }
}

macro_rules! check {
    ($target:ident, $machine:ident, $($case:ident),+) => {
        mod $target {
            $(
                #[test]
                fn $case() {
                    super::$case(super::Machine::$machine);
                }
            )+
        }
    };
}

check!(
    arm32,
    Arm,
    retained_label,
    dropped_edge,
    fold_after_drop,
    element_stand_in,
    folded_finalizer,
    debug_reference,
    separate_address_spaces
);
check!(
    rv32,
    RiscV,
    retained_label,
    dropped_edge,
    fold_after_drop,
    element_stand_in,
    folded_finalizer,
    debug_reference,
    separate_address_spaces
);
