//! A type and its module return the same assembly object, even across library calls.

use super::*;

const OWNER: &str = "__lamella_image_owner";
const DIRECTORY: &str = "__lamella_type_images";

// The directory holds two objects per image. Each address identifies the
// object even when two objects share an attribute key. The entry point, type
// count and descriptor addresses follow them. A zero header ends the directory.
const ASSEMBLY: u32 = 4;
const MODULE: u32 = 12;
const ENTRY: u32 = 16;
const TYPE_COUNT: u32 = 20;
const TYPES: u32 = 24;

// A relative pointer between two aligned words cannot be one. Reserve that
// value for an image built without entry point reflection. Zero means that
// the assembly has no entry point.
const UNAVAILABLE: u32 = 1;

pub(super) fn entry_reader(class: TypeHandle) -> Function {
    let (mut mb, args) = MirBuilder::new(&[OBJECT]);
    let trap = mb.block();
    let valid = instance(&mut mb, args[0], class);
    require(&mut mb, valid, trap);
    let base = mb.emit(
        WORD,
        Inst::Convert {
            value: args[0],
            kind: ConvKind::RefToInt,
        },
    );
    let slot = plus(&mut mb, base, ENTRY - ASSEMBLY);
    let delta = word(&mut mb, slot, 0);
    let present = mb.block();
    let absent = mb.block();
    mb.branch(delta, present, absent);
    mb.at(absent);
    return_null(&mut mb);
    mb.at(present);
    let missing = integer(&mut mb, UNAVAILABLE);
    let valid = compare(&mut mb, CmpOp::Ne, delta, missing);
    require(&mut mb, valid, trap);
    let address = binary(&mut mb, BinOp::Add, slot, delta);
    let method = object(&mut mb, address);
    mb.ret(method);
    mb.at(trap);
    mb.unreachable();
    mb.finish(Some(OBJECT))
}

/// The CLI header selects the method, including when a library declares a
/// method named Main. A File token redirects the lookup to the header of a
/// module in the same assembly (ECMA-335 1st ed II.24.3.3.2, Entry Point
/// Meta Data Token, and II.14.4.1.2, .entrypoint).
pub(super) fn entry_point(
    images: &Images<'_>,
    image: usize,
) -> Result<Option<Definition>, BuildError> {
    let source = images.images[image];
    let mut token = Token(source.image().entry_point_token());
    let invalid = |reason: &str| {
        BuildError::UnmetDemand(alloc::format!(
            "cannot reflect the entry point of {}: {reason}",
            source.module_name().unwrap_or("<unnamed module>")
        ))
    };
    // A native entry address is not a metadata token (ECMA-335 6th ed
    // II.25.3.3.1, Runtime flags).
    const NATIVE_ENTRY: u32 = 0x10;
    if source.image().flags() & NATIVE_ENTRY != 0 {
        return Err(invalid("native entry address"));
    }
    if token.0 == 0 {
        return Ok(None);
    }
    let mut home = image;
    if token.table() == table::FILE {
        if source.tables().row_count(table::ASSEMBLY) != 1 {
            return Err(invalid("a File token requires an assembly manifest"));
        }
        let file = source
            .tables()
            .row(table::FILE, token.row())
            .filter(|row| row.raw(0) == 0)
            .ok_or_else(|| invalid("expected a File row with metadata"))?;
        let name = source
            .image()
            .strings()
            .get(file.raw(1))
            .ok()
            .filter(|name| !name.is_empty())
            .ok_or_else(|| invalid("missing module name"))?;
        let mut modules = images.images.iter().enumerate().filter(|(i, module)| {
            *i != image
                && module.tables().row_count(table::ASSEMBLY) == 0
                && module.module_name() == Some(name)
        });
        let (index, module) = modules
            .next()
            .ok_or_else(|| invalid("entry module is absent"))?;
        if modules.next().is_some() || module.image().flags() & NATIVE_ENTRY != 0 {
            return Err(invalid("expected one managed entry module"));
        }
        home = index;
        token = Token(module.image().entry_point_token());
    }
    if token.table() != table::METHOD_DEF {
        return Err(invalid("expected a MethodDef token"));
    }
    let module = images.images[home];
    let method = module
        .method(token.row())
        .ok_or_else(|| invalid("missing MethodDef row"))?;
    let owner = module
        .method_owners()
        .owner_of(token)
        .and_then(|ty| ty.name())
        .ok_or_else(|| invalid("missing owner of the entry point"))?;
    if owner.name == "<Module>" {
        return Err(invalid("a global method has no declaring type descriptor"));
    }
    let sig = method
        .signature()
        .ok_or_else(|| invalid("missing method signature"))?;
    let vector = matches!(sig.parameters.as_slice(), [SigType::SzArray(element)] if **element == SigType::String);
    if !method.is_static()
        || sig.has_this
        || sig.explicit_this
        || sig.is_vararg
        || sig.generic_param_count != 0
        || (!sig.parameters.is_empty() && !vector)
        || !matches!(sig.return_type, SigType::Void | SigType::I4 | SigType::U4)
    {
        return Err(invalid("invalid entry point signature"));
    }
    Ok(Some(Definition { image: home, token }))
}

pub(super) fn seam(
    core: &Assembly<'_>,
    owner: &TypeName<'_>,
    name: &str,
    result: &SigType,
) -> Option<Function> {
    let class = |name| Some(core.find_type("System.Reflection", name)?.token());
    let (mut mb, args) = MirBuilder::new(&[OBJECT]);
    let receiver = args[0];
    let offset = match (owner.namespace, owner.name, name) {
        ("System", "RuntimeType", "get_Assembly")
            if *result == SigType::Class(class("Assembly")?) =>
        {
            ASSEMBLY
        }
        ("System", "RuntimeType", "get_Module") if *result == SigType::Class(class("Module")?) => {
            MODULE
        }
        ("System.Reflection", "Module", "get_Assembly")
            if *result == SigType::Class(class("Assembly")?) =>
        {
            // A subclass can inherit this getter. Only a manifest module in the
            // directory has its assembly beside it (ECMA-335 1st ed IV.5.4,
            // Reflection Library, System.Reflection.Module.Assembly).
            let trap = mb.block();
            let valid = instance(&mut mb, receiver, TypeHandle(class("Module")?.0));
            require(&mut mb, valid, trap);
            let address = mb.emit(
                WORD,
                Inst::Convert {
                    value: receiver,
                    kind: ConvKind::RefToInt,
                },
            );
            let distance = integer(&mut mb, MODULE - ASSEMBLY);
            let address = binary(&mut mb, BinOp::Sub, address, distance);
            let assembly = object(&mut mb, address);
            mb.ret(assembly);
            mb.at(trap);
            mb.unreachable();
            return Some(mb.finish(Some(OBJECT)));
        }
        _ => return None,
    };
    let offset = integer(&mut mb, offset);
    let result = mb.emit(
        OBJECT,
        Inst::PInvoke {
            import: OWNER.into(),
            args: vec![receiver, offset],
        },
    );
    mb.ret(result);
    Some(mb.finish(Some(OBJECT)))
}

/// A pointer or array belongs to the image of its element. Follow each level
/// separately because the descriptor stores the two links at different offsets.
fn definition(mb: &mut MirBuilder, receiver: ValueId, trap: usize) -> ValueId {
    let follow = mb.block();
    mb.jump(follow, vec![receiver]);
    let current = mb.enter(follow, &[OBJECT])[0];
    let descriptor = reflected_descriptor(mb, current);
    require(mb, descriptor, trap);
    let kind = mb.emit(
        WORD,
        Inst::FieldLoad {
            base: current,
            offset: resolver::TYPE_KIND_OFFSET,
        },
    );
    for (code, offset) in [
        (resolver::POINTER_TYPE_KIND, 12),
        (resolver::ARRAY_TYPE_KIND, 16),
    ] {
        let tag = integer(mb, u32::from(code));
        let matches = compare(mb, CmpOp::Eq, kind, tag);
        let element = mb.block();
        let next = mb.block();
        mb.branch(matches, element, next);
        mb.at(element);
        let delta = word(mb, descriptor, offset);
        require(mb, delta, trap);
        let descriptor = binary(mb, BinOp::Add, descriptor, delta);
        let ty = mb.emit(OBJECT, Inst::TypeObject { descriptor });
        mb.jump(follow, vec![ty]);
        mb.at(next);
    }
    descriptor
}

/// Match the defining descriptor by address. Two images can use the same name
/// and row number for different types (ECMA-335 1st ed II.6, Assemblies,
/// Manifests and Modules, and IV.5.2, Base Class Library, System.Type.Assembly
/// and System.Type.Module).
fn lookup(class: TypeHandle) -> Function {
    let (mut mb, args) = MirBuilder::new(&[OBJECT, WORD]);
    let trap = mb.block();
    let valid = instance(&mut mb, args[0], class);
    require(&mut mb, valid, trap);
    let descriptor = definition(&mut mb, args[0], trap);
    let directory = mb.emit(
        WORD,
        Inst::PInvoke {
            import: DIRECTORY.into(),
            args: vec![],
        },
    );
    let image = mb.block();
    mb.jump(image, vec![directory]);
    let record = mb.enter(image, &[WORD])[0];
    let header = word(&mut mb, record, 0);
    require(&mut mb, header, trap);
    let count = word(&mut mb, record, TYPE_COUNT);
    let first = plus(&mut mb, record, TYPES);
    let search = mb.block();
    mb.jump(search, vec![count, first]);
    let cursor = mb.enter(search, &[WORD, WORD]);
    let next = mb.block();
    let compare_type = mb.block();
    mb.branch(cursor[0], compare_type, next);
    mb.at(next);
    mb.jump(image, vec![cursor[1]]);
    mb.at(compare_type);
    let ty = word(&mut mb, cursor[1], 0);
    let found = compare(&mut mb, CmpOp::Eq, ty, descriptor);
    let matched = mb.block();
    let advance = mb.block();
    mb.branch(found, matched, advance);
    mb.at(advance);
    let one = integer(&mut mb, 1);
    let left = binary(&mut mb, BinOp::Sub, cursor[0], one);
    let following = plus(&mut mb, cursor[1], 4);
    mb.jump(search, vec![left, following]);
    mb.at(matched);
    let address = binary(&mut mb, BinOp::Add, record, args[1]);
    let result = object(&mut mb, address);
    mb.ret(result);
    mb.at(trap);
    mb.unreachable();
    mb.finish(Some(OBJECT))
}

pub(super) fn classes(images: &Images<'_>) -> Option<[TypeHandle; 2]> {
    let class = |name| {
        Definition {
            image: images.core,
            token: images.images[images.core]
                .find_type("System.Reflection", name)?
                .token(),
        }
        .handle()
    };
    Some([class("RuntimeAssembly")?, class("Module")?])
}

/// The assembly and its manifest module each occupy the first row of their
/// own table. The parent of a custom attribute identifies both the table
/// and the row (ECMA-335 1st ed II.21.10, CustomAttribute).
pub(super) fn declarations(image: usize) -> [Definition; 2] {
    [table::ASSEMBLY, table::MODULE].map(|table| Definition {
        image,
        token: Token::new(table, 1),
    })
}

pub(super) fn append(
    resolver: &MetadataResolver<'_>,
    images: &Images<'_>,
    readers: &mut Readers,
    classes: [TypeHandle; 2],
    keys: Option<&AttributeKeys>,
    entries: Option<&[Option<Definition>]>,
) -> Option<Function> {
    let mut records = Group::default();
    let mut types = Vec::new();
    for (image, source) in images.images.iter().enumerate() {
        let mut handles = BTreeSet::new();
        for ty in source.type_defs() {
            if ty.name()?.name != "<Module>" {
                handles.extend(images.handles(Definition {
                    image,
                    token: ty.token(),
                })?);
            }
        }
        for (class, owner) in classes.into_iter().zip(declarations(image)) {
            records.descriptor(class);
            let key = keys.and_then(|keys| keys.direct.get(&owner));
            records.push(key.copied().unwrap_or(0));
        }
        match entries {
            Some(entries) => match *entries.get(image)? {
                Some(method) => records.reference(method),
                None => {
                    records.push(0);
                }
            },
            None => {
                records.push(UNAVAILABLE);
            }
        }
        records.push(u32::try_from(handles.len()).ok()?);
        for handle in handles {
            types.push((records.push(0), handle));
        }
    }
    records.push(0);
    readers.records.images(DIRECTORY, records, types);
    readers.names.push(OWNER.into());
    Some(lookup(resolver.type_object_class_meta()?.handle))
}
