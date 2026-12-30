//! Generic type queries depend on the program's definitions and constructions.
//! Supply readers only for the members the program or a library requests.

use super::*;
use arguments::Constructions;
use factory::{Factories, integer};

mod arrays;
mod constructed;
mod interfaces;
use constructed::RuntimeTypes;

const GENERIC: &str = "get_IsGenericType";
const DEFINITION: &str = "get_IsGenericTypeDefinition";
const OPEN: &str = "get_ContainsGenericParameters";
const PARAMETER: &str = "get_IsGenericParameter";
const ARGUMENTS: &str = "GetGenericArguments";
const INTERFACES: &str = "GetInterfaces";
const GET_DEFINITION: &str = "GetGenericTypeDefinition";
const ARRAY_RANK: &str = "GetArrayRank";
const MAKE_ARRAY: &str = "MakeArrayType";
const MAKE_GENERIC: &str = "MakeGenericType";

/// A GenericParam row identifies both its declaring type or method and
/// its position (ECMA-335 II.22.20). The program owns all these descriptors,
/// so its image number distinguishes identical rows in different libraries.
pub(super) fn parameter_handle(image: usize, row: u32) -> Option<TypeHandle> {
    (image <= 16 && (1..1 << 19).contains(&row)).then_some(TypeHandle(
        (resolver::PARAMETER_HANDLE_TABLE << 24) | ((image as u32) << 19) | row,
    ))
}

/// This descriptor can be returned by a query. It never supplies a layout
/// for an allocation. A real layout from the program takes precedence.
fn identity(handle: TypeHandle, tag: u32, name: Option<&str>) -> TypeMeta {
    TypeMeta {
        handle,
        type_tag: tag,
        vtable: Vec::new(),
        finalizer_slot: None,
        itable: Vec::new(),
        base: None,
        pointee: None,
        reflection_kind: 0,
        words: None,
        exported: false,
        laid_by_owner: false,
        full_name: name.map(Into::into),
    }
}

/// A nested type with no parameters of its own can still declare parameters
/// inherited from its enclosing type. Use the GenericParam owner, not the name.
#[derive(Default)]
struct Catalog {
    named: BTreeSet<Definition>,
    definitions: BTreeSet<Definition>,
    parameters: BTreeSet<TypeHandle>,
    open: BTreeSet<TypeHandle>,
    open_vectors: BTreeMap<TypeHandle, TypeHandle>,
    arguments: BTreeMap<TypeHandle, Vec<TypeHandle>>,
}

fn vector_definitions(images: &Images<'_>) -> Option<Vec<Definition>> {
    crate::generics::vectors::INTERFACES
        .iter()
        .map(|&(name, _)| {
            let (namespace, name) = name.rsplit_once('.')?;
            let ty = images.images[images.core].find_type(namespace, name)?;
            Some(Definition {
                image: images.core,
                token: ty.token(),
            })
        })
        .collect()
}

impl Catalog {
    fn collect(
        images: &Images<'_>,
        readers: &mut Readers,
        need_parameters: bool,
        vectors: &[Definition],
    ) -> Option<Self> {
        let mut named = BTreeSet::new();
        named.extend(vectors.iter().copied());
        for (i, source) in images
            .images
            .iter()
            .enumerate()
            .filter(|(i, _)| *i != images.core)
        {
            named.extend(
                source
                    .type_refs()
                    .filter_map(|r| images.resolve(i, r.token())),
            );
        }
        let mut catalog = Self::default();
        let mut positions = BTreeMap::new();
        for (image, source) in images.images.iter().enumerate() {
            for (index, (position, _, owner, name)) in source.generic_params().enumerate() {
                // TypeOrMethodDef has a one-bit tag. Zero denotes a TypeDef.
                if owner & 1 != 0 {
                    continue;
                }
                let def = Definition {
                    image,
                    token: Token::new(table::TYPE_DEF, owner >> 1),
                };
                if image == images.core
                    && !named.contains(&def)
                    && !images.constructions.contains_key(&def)
                {
                    continue;
                }
                catalog.definitions.insert(def);
                if need_parameters {
                    let handle = parameter_handle(image, index as u32 + 1)?;
                    readers.identities.push(identity(handle, handle.0, name));
                    catalog.parameters.insert(handle);
                    if positions.insert((def, position), handle).is_some() {
                        return None;
                    }
                }
            }
        }
        for ((def, position), handle) in positions {
            let list = catalog.arguments.entry(def.handle()?).or_default();
            if position as usize != list.len() {
                return None;
            }
            list.push(handle);
        }
        catalog.named = named;
        Some(catalog)
    }
}

fn requested(images: &Images<'_>) -> BTreeMap<&'static str, String> {
    let mut queries = BTreeMap::new();
    let Some(ty) = images.system("Type") else {
        return queries;
    };
    for (i, source) in images
        .images
        .iter()
        .enumerate()
        .filter(|(i, _)| *i != images.core)
    {
        for member in source.member_refs() {
            let name = match member.name() {
                Some(GENERIC) => GENERIC,
                Some(DEFINITION) => DEFINITION,
                Some(OPEN) => OPEN,
                Some(PARAMETER) => PARAMETER,
                Some(ARGUMENTS) => ARGUMENTS,
                Some(INTERFACES) => INTERFACES,
                Some(GET_DEFINITION) => GET_DEFINITION,
                Some(ARRAY_RANK) => ARRAY_RANK,
                Some(MAKE_ARRAY) => MAKE_ARRAY,
                Some(MAKE_GENERIC) => MAKE_GENERIC,
                _ => continue,
            };
            if queries.contains_key(name) {
                continue;
            }
            let Some(owner) = images.resolve(i, member.parent()) else {
                continue;
            };
            if owner != ty && Some(owner) != images.system("RuntimeType") {
                continue;
            }
            let Some(sig) = member.method_signature() else {
                continue;
            };
            let returns_type =
                |s: &SigType| matches!(s, SigType::Class(t) if images.resolve(i, *t) == Some(ty));
            let result = match name {
                ARGUMENTS | INTERFACES => {
                    matches!(&sig.return_type, SigType::SzArray(t) if returns_type(t))
                }
                GET_DEFINITION | MAKE_ARRAY | MAKE_GENERIC => returns_type(&sig.return_type),
                ARRAY_RANK => sig.return_type == SigType::I4,
                _ => sig.return_type == SigType::Boolean,
            };
            let parameters = if name == MAKE_GENERIC {
                matches!(sig.parameters.as_slice(), [SigType::SzArray(t)] if returns_type(t))
            } else {
                sig.parameters.is_empty()
            };
            if result
                && sig.has_this
                && !sig.explicit_this
                && !sig.is_vararg
                && sig.generic_param_count == 0
                && parameters
                && sig.required_modifiers.is_empty()
            {
                queries.insert(
                    name,
                    resolver::method_symbol(
                        "System.Type",
                        source,
                        name,
                        &sig.parameters,
                        &sig.return_type,
                    ),
                );
            }
        }
    }
    queries
}

// The arguments of a construction are tokens of the image that closed it.
type Arguments = BTreeMap<TypeHandle, (usize, Vec<SigType>)>;

/// An attribute can name types from several images without providing a
/// signature token for any of them. Carry the resolved identity and spelling.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct TypeArgument {
    pub handle: TypeHandle,
    pub ty: crate::generics::TypeArg,
}

fn library_types<'a>(
    resolver: &MetadataResolver<'a>,
    images: &mut Images<'a>,
    arguments: &mut Arguments,
    readers: &mut Readers,
) -> Option<()> {
    for (image, &source) in images.images.iter().enumerate().skip(1) {
        if image == images.core {
            continue;
        }
        let view = resolver.library_view(source);
        let elements = view.element_only_instantiations();
        let descriptors = view.instantiation_descriptors();
        for (handle, owner, token, args) in view.instantiation_owners() {
            // A value type mentioned solely as a possible array element
            // need not have a descriptor in the library object.
            if arguments.contains_key(&handle) || elements.contains(&handle) {
                continue;
            }
            let Some(meta) = descriptors.iter().find(|m| m.handle == handle) else {
                continue;
            };
            let home = images
                .images
                .iter()
                .position(|a| core::ptr::eq(*a, owner))?;
            let def = Definition { image: home, token };
            images.constructions.entry(def).or_default().insert(handle);
            arguments.insert(handle, (image, args));
            // Only the length of this table belongs in the program. The
            // library supplies the descriptor, including layout and methods.
            let mut ty = identity(handle, meta.type_tag, meta.full_name.as_deref());
            ty.laid_by_owner = true;
            ty.vtable = meta.vtable.clone();
            readers.identities.push(ty);
        }
    }
    Some(())
}

/// A signature can mention Box<int> only as an argument of Holder<Box<int>>.
/// Include that inner type in all queries even when no code allocates it.
fn nested_arguments(
    images: &mut Images<'_>,
    arguments: &mut Arguments,
    readers: &mut Readers,
) -> Option<()> {
    let mut pending: Vec<_> = arguments.keys().copied().collect();
    while let Some(handle) = pending.pop() {
        let mut found = Vec::new();
        let &(image, ref args) = arguments.get(&handle)?;
        for arg in args {
            let SigType::GenericInst {
                arguments: inner, ..
            } = arg
            else {
                continue;
            };
            let root = images.generic_definition(image, arg)?;
            let ty = crate::generics::sig_to_type_arg(images.images[image], arg).ok()?;
            if !ty.is_closed() {
                return None;
            }
            let name = ty.name();
            let nested = crate::generics::instantiation_handle(&name);
            if images.constructions.entry(root).or_default().insert(nested) {
                let tag = lamella_metadata::exception_tag_for_name("", &name);
                let display = crate::generics::without_assemblies(&name);
                readers
                    .identities
                    .push(identity(nested, tag, Some(&display)));
                found.push((nested, inner.clone()));
            }
        }
        for (nested, inner) in found {
            if arguments.insert(nested, (image, inner)).is_some() {
                return None;
            }
            pending.push(nested);
        }
    }
    Some(())
}

fn subject(mb: &mut MirBuilder, receiver: ValueId, class: TypeHandle, trap: usize) -> ValueId {
    let entry = mb.cur;
    mb.at(trap);
    mb.unreachable();
    mb.at(entry);
    let valid = methods::instance(mb, receiver, class);
    methods::require(mb, valid, trap);
    reflected_descriptor(mb, receiver)
}

/// Read the rank from the reflected descriptor even when no array was
/// allocated. For non-arrays the original RuntimeType method creates
/// the ArgumentException with the class library's message.
fn array_rank(class: TypeHandle, original: &resolver::VtableEntry) -> Option<Function> {
    let resolver::VtableEntry::Extern(symbol) = original else {
        return None;
    };
    let (mut mb, args) = MirBuilder::new(&[MirType::ObjectRef]);
    let trap = mb.block();
    let other = mb.block();
    let address = subject(&mut mb, args[0], class, trap);
    // String storage also uses an array header. Check the same type
    // kind as IsArray before interpreting the low bits as a rank.
    let kind = mb.emit(
        MirType::I32,
        Inst::FieldLoad {
            base: args[0],
            offset: resolver::TYPE_KIND_OFFSET,
        },
    );
    let array = integer(&mut mb, u32::from(resolver::ARRAY_TYPE_KIND));
    let is_array = mb.emit(
        MirType::I32,
        Inst::Compare {
            op: CmpOp::Eq,
            lhs: kind,
            rhs: array,
        },
    );
    methods::require(&mut mb, is_array, other);
    let header = mb.emit(
        MirType::I32,
        Inst::Load {
            address,
            width: 4,
            signed: false,
        },
    );
    let rank = marked_array_rank(&mut mb, header, trap);
    mb.ret(rank);
    mb.at(other);
    let result = mb.emit(
        MirType::I32,
        Inst::PInvoke {
            import: symbol.as_str().into(),
            args,
        },
    );
    mb.ret(result);
    Some(mb.finish(Some(MirType::I32)))
}

fn predicate(
    class: TypeHandle,
    types: &BTreeSet<TypeHandle>,
    name: &str,
    follow_elements: bool,
    runtime: Option<RuntimeTypes>,
) -> Function {
    let (mut mb, args) = MirBuilder::new(&[MirType::ObjectRef]);
    let trap = mb.block();
    let yes = mb.block();
    let no = mb.block();
    let mut actual = subject(&mut mb, args[0], class, trap);
    if follow_elements {
        actual = arrays::innermost(&mut mb, actual, trap);
    }
    if let Some(runtime) = runtime
        && matches!(name, GENERIC | OPEN)
    {
        runtime.predicate(&mut mb, actual, name == OPEN);
    }
    any_of(&mut mb, actual, types, yes, no);
    for (block, answer) in [(yes, 1), (no, 0)] {
        mb.at(block);
        let value = integer(&mut mb, answer);
        mb.ret(value);
    }
    mb.finish(Some(MirType::I32))
}

fn type_object(mb: &mut MirBuilder, handle: TypeHandle) -> ValueId {
    let descriptor = mb.emit(MirType::I32, Inst::TypeDescAddr { handle });
    mb.emit(MirType::ObjectRef, Inst::TypeObject { descriptor })
}

fn static_address(mb: &mut MirBuilder, offset: u32) -> ValueId {
    let address = mb.emit(
        MirType::ManagedPtr,
        Inst::StaticAddr {
            owner: StaticOwner::Own,
            offset,
        },
    );
    mb.emit(
        MirType::I32,
        Inst::Convert {
            kind: ConvKind::RefToInt,
            value: address,
        },
    )
}

fn store(mb: &mut MirBuilder, base: ValueId, offset: u32, value: ValueId) {
    let address = methods::plus(mb, base, offset);
    mb.side(Inst::Store {
        address,
        value,
        width: 4,
    });
}

/// The same two-word Type payload and dispatch header as a linked descriptor.
fn type_header(mb: &mut MirBuilder, base: ValueId, offset: u32, class: TypeHandle, kind: u8) {
    let header = mb.emit(MirType::I32, Inst::TypeDescAddr { handle: class });
    store(mb, base, offset - 4, header);
    let relative = integer(mb, offset.wrapping_neg());
    store(mb, base, offset, relative);
    let code = integer(mb, u32::from(kind));
    store(mb, base, offset + resolver::TYPE_KIND_OFFSET, code);
}

fn finish(mut mb: MirBuilder, exhausted: usize) -> Function {
    mb.at(exhausted);
    factory::raise_exhaustion(&mut mb);
    methods::return_null(&mut mb);
    mb.finish(Some(MirType::ObjectRef))
}

fn get_definition(
    resolver: &MetadataResolver<'_>,
    images: &Images<'_>,
    class: TypeHandle,
    definitions: &BTreeSet<Definition>,
    runtime: Option<RuntimeTypes>,
) -> Option<Function> {
    let (mut mb, args) = MirBuilder::new(&[MirType::ObjectRef]);
    let trap = mb.block();
    let subject = subject(&mut mb, args[0], class, trap);
    let exhausted = mb.block();
    if let Some(runtime) = runtime {
        runtime.definition(&mut mb, subject);
    }
    for &def in definitions {
        let next = mb.block();
        let found = mb.block();
        any_of(
            &mut mb,
            subject,
            &images.handles(def)?.collect(),
            found,
            next,
        );
        mb.at(found);
        let result = type_object(&mut mb, def.handle()?);
        mb.ret(result);
        mb.at(next);
    }
    type_error(resolver, &mut mb, exhausted, "InvalidOperationException")?;
    Some(finish(mb, exhausted))
}

fn type_error(
    resolver: &MetadataResolver<'_>,
    mb: &mut MirBuilder,
    exhausted: usize,
    name: &str,
) -> Option<()> {
    let layout = resolver.fault_layout("System", name)?;
    let error = factory::allocate(mb, layout.handle, layout, exhausted);
    let tag = integer(mb, lamella_metadata::exception_tag_for_name("System", name));
    mb.publish_exception(tag, Some(error));
    methods::return_null(mb);
    Some(())
}

enum TypeList<'a> {
    Arguments(Option<RuntimeTypes>),
    Interfaces {
        vectors: &'a [Definition],
        dynamic: Option<interfaces::Dynamic<'a>>,
    },
}

fn put_type(mb: &mut MirBuilder, array: ValueId, position: usize, value: ValueId) {
    let index = integer(mb, position as u32);
    mb.side(Inst::ArrayStore {
        array,
        index,
        value,
        element_size: 4,
    });
}

/// The constructor returns a Type object. Preserve a pending exception
/// across the call and propagate any new one before storing the result.
fn construct_type(mb: &mut MirBuilder, callee: u32, args: Vec<ValueId>, failed: usize) -> ValueId {
    mb.with_saved_exception(failed, |mb| {
        mb.emit(MirType::ObjectRef, Inst::Call { callee, args })
    })
}

fn type_array_query(
    images: &Images<'_>,
    factories: &Factories<'_, '_>,
    class: TypeHandle,
    arguments: &BTreeMap<TypeHandle, Vec<TypeHandle>>,
    query: TypeList<'_>,
) -> Option<Function> {
    let (mut mb, args) = MirBuilder::new(&[MirType::ObjectRef]);
    let trap = mb.block();
    let mut subject = subject(&mut mb, args[0], class, trap);
    let exhausted = mb.block();
    let ty = images.system("Type")?;
    if let TypeList::Arguments(runtime) = query {
        // GetGenericArguments on Box<int>[][] returns the arguments of
        // Box<int>. The array itself remains non-generic and its interfaces
        // belong to the array, independent of the element's interfaces.
        subject = arrays::innermost(&mut mb, subject, trap);
        if let Some(runtime) = runtime {
            runtime.arguments(&mut mb, subject, factories.array(ty)?, exhausted);
        }
    }
    // Only the elements are shared. Returning a cached array would let one
    // caller change a later answer by storing through the first result.
    let emit = |mb: &mut MirBuilder, list: &[TypeHandle], extra: usize| -> Option<ValueId> {
        let info = factories.array(ty)?;
        let count = integer(mb, u32::try_from(list.len() + extra).ok()?);
        let array = factory::allocate_array(mb, info, count, exhausted);
        for (i, &handle) in list.iter().enumerate() {
            let value = type_object(mb, handle);
            put_type(mb, array, i, value);
        }
        Some(array)
    };
    if let TypeList::Interfaces {
        dynamic: Some(runtime),
        ..
    } = query
    {
        runtime.emit(&mut mb, subject, images, arguments, |mb, n| {
            emit(mb, &[], n)
        })?;
    }
    for (&owner, list) in arguments {
        let next = mb.block();
        let found = mb.block();
        any_of(&mut mb, subject, &BTreeSet::from([owner]), found, next);
        mb.at(found);
        let result = emit(&mut mb, list, 0)?;
        mb.ret(result);
        mb.at(next);
    }
    if let TypeList::Interfaces {
        vectors,
        dynamic:
            Some(interfaces::Dynamic {
                generic: callee,
                array: Some(_),
                ..
            }),
    } = query
    {
        // A second MakeArrayType can introduce a vector with no literal
        // anywhere in the image. Its interfaces use the immediate element.
        let other = mb.block();
        let element = arrays::vector_element(&mut mb, args[0], subject, other);
        let base = arguments.get(&images.system("Array")?.handle()?)?;
        let pointer = mb.block();
        let kind = mb.emit(
            MirType::I32,
            Inst::FieldLoad {
                base: element,
                offset: resolver::TYPE_KIND_OFFSET,
            },
        );
        let ptr = integer(&mut mb, u32::from(resolver::POINTER_TYPE_KIND));
        let allowed = methods::compare(&mut mb, CmpOp::Ne, kind, ptr);
        methods::require(&mut mb, allowed, pointer);
        let result = emit(&mut mb, base, vectors.len())?;
        let input = emit(&mut mb, &[], 1)?;
        put_type(&mut mb, input, 0, element);
        let failed = mb.block();
        for (i, &def) in vectors.iter().enumerate() {
            let root = type_object(&mut mb, def.handle()?);
            let closed = construct_type(&mut mb, callee, vec![root, input], failed);
            put_type(&mut mb, result, base.len() + i, closed);
        }
        mb.ret(result);
        mb.at(failed);
        methods::return_null(&mut mb);
        mb.at(pointer);
        let result = emit(&mut mb, base, 0)?;
        mb.ret(result);
        mb.at(other);
    }
    let empty = emit(&mut mb, &[], 0)?;
    mb.ret(empty);
    Some(finish(mb, exhausted))
}

pub(super) fn append<'a>(
    resolver: &MetadataResolver<'a>,
    images: &mut Images<'a>,
    mut arguments: Arguments,
    serialized: Constructions,
    funcs: &mut Vec<Function>,
    readers: &mut Readers,
) -> Result<(), BuildError> {
    let mut queries = requested(images);
    if queries.is_empty() && serialized.is_empty() {
        return Ok(());
    }
    let missing = || BuildError::UnmetDemand("cannot describe the generic type arguments".into());
    let runtime = resolver.type_object_class_meta().ok_or_else(missing)?;
    let class = runtime.handle;
    let need_arguments = queries.contains_key(ARGUMENTS);
    let need_interfaces = queries.contains_key(INTERFACES);
    let make_array = queries.contains_key(MAKE_ARRAY);
    // The same constructor interns both explicit constructions and
    // interfaces first needed when a vector is inspected at run time.
    let vectors_only = need_interfaces && make_array && !queries.contains_key(MAKE_GENERIC);
    if vectors_only {
        queries
            .entry(MAKE_GENERIC)
            .or_insert_with(|| "__lamella_vector_interface".into());
    }
    let make_generic = queries.contains_key(MAKE_GENERIC);
    let describe_arguments = need_arguments || need_interfaces || make_array || make_generic;
    if describe_arguments || queries.contains_key(GENERIC) || queries.contains_key(GET_DEFINITION) {
        library_types(resolver, images, &mut arguments, readers).ok_or_else(missing)?;
    }
    if describe_arguments {
        nested_arguments(images, &mut arguments, readers).ok_or_else(missing)?;
    }
    // The attribute may be the only mention of this construction. Reuse
    // real descriptors, and never give a new identity an allocation layout.
    for (&handle, item) in &serialized {
        if images
            .constructions
            .entry(item.root)
            .or_default()
            .insert(handle)
        {
            if images
                .constructions
                .iter()
                .any(|(&other, types)| other != item.root && types.contains(&handle))
            {
                return Err(missing());
            }
            let tag = lamella_metadata::exception_tag_for_name("", &item.name);
            let display = crate::generics::without_assemblies(&item.name);
            readers
                .identities
                .push(identity(handle, tag, Some(&display)));
        }
    }
    if queries.is_empty() {
        return Ok(());
    }
    let mut elements = BTreeSet::new();
    if make_array || need_interfaces {
        arrays::inputs(resolver, images, &mut readers.records, &mut elements)
            .ok_or_else(missing)?;
    }
    let mut vector_interfaces = Vec::new();
    if need_interfaces && (make_array || readers.records.arrays.values().any(|a| a.rank == 1)) {
        vector_interfaces = vector_definitions(images).ok_or_else(missing)?;
    }
    let mut catalog = Catalog::collect(
        images,
        readers,
        describe_arguments || queries.contains_key(PARAMETER),
        &vector_interfaces,
    )
    .ok_or_else(missing)?;
    for (&handle, item) in &serialized {
        catalog
            .arguments
            .insert(handle, item.arguments.iter().map(|a| a.handle).collect());
    }
    if need_arguments || make_generic {
        let factories = Factories::new(images, resolver).ok_or_else(missing)?;
        for (&handle, (image, args)) in &arguments {
            let list = args
                .iter()
                .map(|sig| {
                    methods::signature_type(images, &factories, &mut readers.records, *image, sig)
                })
                .collect::<Option<Vec<_>>>()
                .ok_or_else(missing)?;
            if let Some(previous) = catalog.arguments.insert(handle, list.clone())
                && previous != list
            {
                return Err(missing());
            }
        }
    }
    let interfaces = if need_interfaces {
        interfaces::collect(
            images,
            resolver,
            &arguments,
            &serialized,
            &mut catalog,
            readers,
            &mut vector_interfaces,
        )
        .ok_or_else(|| {
            BuildError::UnmetDemand("cannot describe the implemented interfaces".into())
        })?
    } else {
        BTreeMap::new()
    };
    // Substituting an argument in I<T[]> needs the same canonical array
    // as an explicit MakeArrayType call, even if no caller names it.
    if make_generic && !catalog.open_vectors.is_empty() {
        queries
            .entry(MAKE_ARRAY)
            .or_insert_with(|| "__lamella_interface_vector".into());
    }
    let make_array = queries.contains_key(MAKE_ARRAY);
    let vectors = if make_array {
        elements.extend(&catalog.parameters);
        arrays::vectors(resolver, &mut readers.records, elements).ok_or_else(missing)?
    } else {
        BTreeMap::new()
    };
    let definitions = catalog
        .definitions
        .iter()
        .map(|d| d.handle())
        .collect::<Option<BTreeSet<_>>>()
        .ok_or_else(missing)?;
    let dynamic = if make_generic {
        Some(RuntimeTypes::reserve(readers, resolver, make_array).ok_or_else(missing)?)
    } else {
        None
    };
    // Each requested member below emits one body, in map order. Use the
    // same predicate for arguments supplied to a constructor and callers.
    let reader = |name| {
        queries
            .keys()
            .position(|&q| q == name)
            .map(|i| (funcs.len() + i) as u32)
    };
    let openness = reader(OPEN);
    let constructors =
        dynamic
            .zip(reader(MAKE_GENERIC))
            .map(|(types, generic)| interfaces::Dynamic {
                types,
                generic,
                array: reader(MAKE_ARRAY),
                catalog: &catalog,
                only: vectors_only.then_some(vector_interfaces.as_slice()),
            });
    for (name, symbol) in queries {
        let slot = if name == MAKE_GENERIC {
            None
        } else {
            resolver.reference_nullary_vtable_slot(class, name)
        };
        let body = match name {
            MAKE_GENERIC => dynamic
                .ok_or_else(missing)?
                .constructor(
                    resolver,
                    images,
                    class,
                    &catalog,
                    openness,
                    vectors_only.then_some(vector_interfaces.as_slice()),
                )
                .ok_or_else(|| {
                    BuildError::UnmetDemand("cannot describe MakeGenericType results".into())
                })?,
            MAKE_ARRAY => arrays::constructor(resolver, images, class, &vectors, readers, dynamic)
                .ok_or_else(|| {
                    BuildError::UnmetDemand("cannot describe MakeArrayType results".into())
                })?,
            ARRAY_RANK => slot
                .and_then(|i| runtime.vtable.get(i))
                .and_then(|original| array_rank(class, original))
                .ok_or_else(|| {
                    BuildError::UnmetDemand("cannot resolve Type.GetArrayRank".into())
                })?,
            ARGUMENTS => {
                let factories = Factories::new(images, resolver).ok_or_else(missing)?;
                type_array_query(
                    images,
                    &factories,
                    class,
                    &catalog.arguments,
                    TypeList::Arguments(dynamic),
                )
                .ok_or_else(missing)?
            }
            INTERFACES => {
                let factories = Factories::new(images, resolver).ok_or_else(missing)?;
                let query = TypeList::Interfaces {
                    vectors: &vector_interfaces,
                    dynamic: constructors,
                };
                type_array_query(images, &factories, class, &interfaces, query)
                    .ok_or_else(missing)?
            }
            GET_DEFINITION => {
                get_definition(resolver, images, class, &catalog.definitions, dynamic)
                    .ok_or_else(missing)?
            }
            PARAMETER => predicate(class, &catalog.parameters, name, false, None),
            _ => {
                let mut yes = definitions.clone();
                if name == GENERIC {
                    yes.extend(images.constructions.values().flatten().copied());
                } else if name == OPEN {
                    yes.extend(&catalog.parameters);
                    yes.extend(&catalog.open);
                }
                predicate(class, &yes, name, name == OPEN && make_array, dynamic)
            }
        };
        // Override the declared RuntimeType slot where one exists. The
        // device library omits some System.Type members of the .NET contract.
        // These calls import their exact method symbol, even for callvirt.
        if let Some(slot) = slot {
            readers.records.handles.insert(class);
            readers.slots.push((class, slot, funcs.len() as u32));
            readers.names.push(alloc::format!("__lamella_type_{name}"));
        } else {
            readers.names.push(symbol);
        }
        funcs.push(body);
    }
    if need_arguments {
        images.parameters = catalog.parameters;
    }
    Ok(())
}
