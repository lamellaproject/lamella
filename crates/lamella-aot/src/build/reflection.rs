//! The program supplies the attribute readers with the identities of the types in its linked images.

use super::*;
use crate::resolver::{self, TypeMeta};
use alloc::collections::{BTreeMap, BTreeSet};
use alloc::string::String;
use lamella_metadata::{
    AttrArg, Method, MethodOwners, MethodSig, TypeName, decode_custom_attribute,
};

mod arguments;
mod factory;
mod members;
mod methods;
mod records;
mod types;

pub(crate) use records::Records;
mod values;

const VALUES: &str = "__lamella_member_attributes";

const IS_DEFINED: &str = "__lamella_member_is_defined";
const QUERY: &[MirType] = &[MirType::ObjectRef, MirType::ObjectRef, MirType::I32];

pub(super) fn seam(
    core: &Assembly<'_>,
    owner: &TypeName<'_>,
    method: &Method<'_>,
    sig: &MethodSig,
) -> Option<SeamEmission> {
    if method.is_static() == sig.has_this
        || sig.explicit_this
        || sig.is_vararg
        || sig.generic_param_count != 0
        || !sig.required_modifiers.is_empty()
        || !core.is_runtime_provided(method.token())
    {
        return None;
    }
    if method.is_static() {
        if (owner.namespace, owner.name, method.name())
            != ("System.Reflection", "Assembly", Some("HandleEquals"))
            || method.is_virtual()
            || sig.return_type != SigType::Boolean
        {
            return None;
        }
        let assembly = SigType::Class(core.find_type("System.Reflection", "Assembly")?.token());
        if sig.parameters != [assembly.clone(), assembly] {
            return None;
        }
        let slot = MetadataResolver::new(core).object_equals_slot()?;
        return Some(SeamEmission::Synthesized(assembly_equality(slot)));
    }
    if owner.namespace != "System.Reflection"
        || !matches!(owner.name, "MemberInfo" | "RuntimeAssembly" | "Module")
        || !matches!(
            method.name(),
            Some("IsDefinedCore" | "GetCustomAttributesCore" | "GetCustomAttributes")
        )
    {
        return methods::seam(core, owner, method, sig).map(SeamEmission::Synthesized);
    }
    let ty = core.find_type("System", "Type")?.token();
    let query = sig.parameters == [SigType::Class(ty), SigType::Boolean];
    let array = matches!(&sig.return_type, SigType::SzArray(t) if **t == SigType::Object);
    let (import, result_ty, params) = match (owner.name, method.name()?, method.is_virtual()) {
        (_, "IsDefinedCore", false) if query && sig.return_type == SigType::Boolean => {
            (IS_DEFINED, MirType::I32, QUERY)
        }
        (_, "GetCustomAttributesCore", false) if query && array => {
            (VALUES, MirType::ObjectRef, QUERY)
        }
        ("MemberInfo" | "Module", "GetCustomAttributes", true)
        | ("RuntimeAssembly", "GetCustomAttributesCore", false)
            if array && sig.parameters == [SigType::Boolean] =>
        {
            (
                VALUES,
                MirType::ObjectRef,
                &[MirType::ObjectRef, MirType::I32][..],
            )
        }
        _ => return None,
    };
    let (mut mb, mut args) = MirBuilder::new(params);
    if args.len() == 2 {
        // An unfiltered read returns object[], even for a single attribute.
        let handle = TypeHandle(core.find_type("System", "Object")?.token().0);
        let descriptor = mb.emit(MirType::I32, Inst::TypeDescAddr { handle });
        let filter = mb.emit(MirType::ObjectRef, Inst::TypeObject { descriptor });
        args.insert(1, filter);
    }
    let result = mb.emit(
        result_ty,
        Inst::PInvoke {
            import: import.into(),
            args,
        },
    );
    mb.ret(result);
    Some(SeamEmission::Synthesized(mb.finish(Some(result_ty))))
}

/// Identical references compare equal, including two nulls. A single null
/// compares unequal. Otherwise the left assembly decides through Equals.
/// Runtime assemblies inherit reference equality, and a derived assembly
/// can override Equals and even throw from the comparison.
fn assembly_equality((object, slot): (TypeHandle, u32)) -> Function {
    let (mut mb, args) = MirBuilder::new(&[MirType::ObjectRef; 2]);
    let same = mb.emit(
        MirType::I32,
        Inst::Compare {
            op: CmpOp::Eq,
            lhs: args[0],
            rhs: args[1],
        },
    );
    let equal = mb.block();
    let different = mb.block();
    let check = mb.block();
    mb.branch(same, equal, check);
    mb.at(equal);
    let yes = factory::integer(&mut mb, 1);
    mb.ret(yes);
    mb.at(check);
    methods::require(&mut mb, args[0], different);
    methods::require(&mut mb, args[1], different);
    let result = mb.call_preserving_exception(
        Inst::CallVirtual {
            declaring_type: Some(object),
            slot,
            args,
            returns_value: true,
        },
        different,
    );
    mb.ret(result);
    mb.at(different);
    let no = factory::integer(&mut mb, 0);
    mb.ret(no);
    mb.finish(Some(MirType::I32))
}

/// A metadata token belongs to one image. Image zero is the program and each subsequent
/// image has the same position as its entry in the program's reference list plus one.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct Definition {
    image: usize,
    token: Token,
}

impl Definition {
    fn handle(self) -> Option<TypeHandle> {
        if self.image == 0 {
            Some(TypeHandle(self.token.0))
        } else if self.image <= 16 && self.token.row() <= 0x000f_ffff {
            Some(resolver::reference_handle(self.image - 1, self.token.0))
        } else {
            None
        }
    }
}

struct Images<'a> {
    images: Vec<&'a Assembly<'a>>,
    core: usize,
    // Includes partially open types returned by reflection. This records
    // common declarations and never establishes a layout for allocation.
    constructions: BTreeMap<Definition, BTreeSet<TypeHandle>>,
    // Only parameters exposed by the program's type queries have descriptors.
    parameters: BTreeSet<TypeHandle>,
}

impl<'a> Images<'a> {
    fn new(images: Vec<&'a Assembly<'a>>, core: usize) -> Self {
        Self {
            images,
            core,
            constructions: BTreeMap::new(),
            parameters: BTreeSet::new(),
        }
    }

    /// A definition and its constructed types share declarations and an enclosing type.
    fn handles(&self, owner: Definition) -> Option<impl Iterator<Item = TypeHandle> + '_> {
        let instances = self.constructions.get(&owner).into_iter().flatten().copied();
        Some(core::iter::once(owner.handle()?).chain(instances))
    }

    fn generic_definition(&self, image: usize, sig: &SigType) -> Option<Definition> {
        let SigType::GenericInst { definition, .. } = sig else {
            return None;
        };
        let (SigType::Class(token) | SigType::ValueType(token)) = **definition else {
            return None;
        };
        self.resolve(image, token)
    }

    fn instance(&self, root: Definition, ty: &crate::generics::TypeArg) -> Option<TypeHandle> {
        let handle = crate::generics::instantiation_handle(&ty.name());
        self.constructions.get(&root)?.get(&handle).copied()
    }

    fn closed_type(&self, image: usize, sig: &SigType) -> Option<TypeHandle> {
        let root = self.generic_definition(image, sig)?;
        let ty = crate::generics::sig_to_type_arg(self.images[image], sig).ok()?;
        self.instance(root, &ty)
    }

    fn assembly_index(&self, name: &str) -> Option<usize> {
        let mut candidates = self
            .images
            .iter()
            .enumerate()
            .filter(|(_, a)| a.assembly_name() == Some(name));
        match candidates.next() {
            Some((index, _)) if candidates.next().is_none() => Some(index),
            None if matches!(
                name,
                "System.Runtime" | "mscorlib" | "System.Private.CoreLib" | "netstandard"
            ) =>
            {
                Some(self.core)
            }
            _ => None,
        }
    }

    fn resolve(&self, image: usize, token: Token) -> Option<Definition> {
        let source = self.images[image];
        if token.table() == table::TYPE_DEF {
            source.type_def(token.row())?;
            return Some(Definition { image, token });
        }
        if token.table() != table::TYPE_REF {
            return None;
        }
        let (namespace, name) = source.type_token_full_name(token)?;
        let mut scope = source.type_ref(token.row())?.resolution_scope();
        let mut seen = BTreeSet::new();
        while scope.table() == table::TYPE_REF {
            if !seen.insert(scope) {
                return None;
            }
            scope = source.type_ref(scope.row())?.resolution_scope();
        }
        let home = match scope.table() {
            table::MODULE => image,
            table::ASSEMBLY_REF => {
                let assembly = source.assembly_ref(scope.row())?.name()?;
                self.assembly_index(assembly)?
            }
            _ => return None,
        };
        let def = self.images[home].find_type_identified(&namespace, &name)?;
        Some(Definition {
            image: home,
            token: def.token(),
        })
    }

    /// A reference can name an inherited method through a derived type. Follow its base
    /// classes so that unrelated methods such as Enum.IsDefined need no attribute data.
    fn reader_owner(&self, image: usize, owner: Token) -> bool {
        let mut current = self.resolve(image, owner);
        let mut seen = BTreeSet::new();
        while let Some(def) = current {
            if !seen.insert(def) {
                break;
            }
            let source = self.images[def.image];
            if def.image == self.core
                && source.type_token_name(def.token).is_some_and(|ty| {
                    matches!(
                        (ty.namespace, ty.name),
                        ("System", "Attribute")
                            | (
                                "System.Reflection",
                                "MemberInfo"
                                    | "ICustomAttributeProvider"
                                    | "ParameterInfo"
                                    | "Assembly"
                                    | "Module"
                            )
                    )
                })
            {
                return true;
            }
            current = source
                .type_def(def.token.row())
                .and_then(|ty| self.resolve(def.image, ty.extends()));
        }
        false
    }

    fn attribute_type(
        &self,
        image: usize,
        owners: &MethodOwners<'_>,
        ctor: Token,
    ) -> Option<Definition> {
        let source = self.images[image];
        let parent = match ctor.table() {
            table::METHOD_DEF if source.method(ctor.row())?.name() == Some(".ctor") => {
                owners.owner_of(ctor)?.token()
            }
            table::MEMBER_REF => {
                let member = source.member_ref(ctor.row())?;
                (member.name() == Some(".ctor")).then(|| member.parent())?
            }
            _ => return None,
        };
        self.resolve(image, parent)
    }

    /// A filter can name the attribute, any of its base classes or an interface
    /// implemented anywhere in that hierarchy. An interface can itself extend others.
    fn filters(&self, attribute: Definition) -> Option<BTreeSet<TypeHandle>> {
        use crate::generics::{TypeArg, sig_to_type_arg};

        let mut todo = vec![(attribute, Vec::new(), BTreeSet::new())];
        let mut filters = BTreeSet::from([attribute.handle()?]);
        let mut seen = BTreeSet::new();
        while let Some((current, arguments, mut path)) = todo.pop() {
            if !path.insert(current) {
                return None;
            }
            if !seen.insert((current, arguments.clone())) {
                continue;
            }
            let source = self.images[current.image];
            let def = source.type_def(current.token.row())?;
            for parent in core::iter::once(def.extends()).chain(def.interfaces()) {
                if parent.row() == 0 {
                    continue;
                }
                if parent.table() == table::TYPE_SPEC {
                    let sig = source.type_spec_signature(parent)?;
                    let root = self.generic_definition(current.image, &sig)?;
                    let ty = sig_to_type_arg(source, &sig)
                        .ok()?
                        .substitute(&arguments, &[])?;
                    // The definition supplies the next base and interfaces. Only
                    // this particular construction can match a filter.
                    if let Some(handle) = self.instance(root, &ty) {
                        filters.insert(handle);
                    }
                    let TypeArg::Instance { arguments, .. } = ty else {
                        return None;
                    };
                    todo.push((root, arguments, path.clone()));
                } else {
                    let root = self.resolve(current.image, parent)?;
                    filters.insert(root.handle()?);
                    todo.push((root, Vec::new(), path.clone()));
                }
            }
        }
        Some(filters)
    }

    /// The applied attribute class supplies its own usage. The default permits
    /// inheritance even if a base attribute class declares a different policy.
    fn usage(&self, attribute: Definition) -> Option<Usage> {
        let source = self.images[attribute.image];
        let owners = source.method_owners();
        let usage = self.images[self.core]
            .find_type("System", "AttributeUsageAttribute")?
            .token();
        let mut policy = Usage {
            inherited: true,
            multiple: false,
        };
        let mut found = false;
        for row in source.custom_attributes(attribute.token) {
            let kind = self.attribute_type(attribute.image, &owners, row.constructor)?;
            if kind.image != self.core || kind.token != usage {
                continue;
            }
            if found {
                return None;
            }
            let args = decode_custom_attribute(row.value, &[SigType::I4], &|_| 4)?;
            found = true;
            for named in args.named {
                let AttrArg::Bool(value) = named.value else {
                    return None;
                };
                match named.name {
                    "Inherited" => policy.inherited = value,
                    "AllowMultiple" => policy.multiple = value,
                    _ => return None,
                }
            }
        }
        Some(policy)
    }
}

struct Usage {
    inherited: bool,
    multiple: bool,
}

struct Application {
    filters: BTreeSet<TypeHandle>,
    usage: Usage,
}

struct Declaration<'a> {
    image: usize,
    kind: Definition,
    row: lamella_metadata::CustomAttribute<'a>,
    owners: Vec<TypeHandle>,
}

#[derive(Default)]
struct Index<'a> {
    kinds: BTreeMap<Definition, Application>,
    declarations: Vec<Declaration<'a>>,
    members: Option<members::Targets>,
}

impl<'a> Index<'a> {
    fn add(
        &mut self,
        images: &Images<'a>,
        image: usize,
        methods: &MethodOwners<'_>,
        row: lamella_metadata::CustomAttribute<'a>,
        owners: Vec<TypeHandle>,
    ) -> Option<usize> {
        let kind = images.attribute_type(image, methods, row.constructor)?;
        if let alloc::collections::btree_map::Entry::Vacant(entry) = self.kinds.entry(kind) {
            entry.insert(Application {
                filters: images.filters(kind)?,
                usage: images.usage(kind)?,
            });
        }
        let id = self.declarations.len();
        self.declarations.push(Declaration {
            image,
            kind,
            row,
            owners,
        });
        Some(id)
    }
}

fn index_images<'a>(images: &Images<'a>) -> Result<Index<'a>, BuildError> {
    let mut index = Index::default();
    for (image, source) in images.images.iter().enumerate() {
        let methods = source.method_owners();
        for (token, row) in source.all_custom_attributes() {
            let incomplete = || {
                BuildError::UnmetDemand(alloc::format!(
                    "cannot resolve the custom attribute constructor {:?} on type {:?} in {}",
                    row.constructor,
                    token,
                    source.assembly_name().unwrap_or("the input image"),
                ))
            };
            let handles = match token.table() {
                table::TYPE_DEF => images
                    .handles(Definition { image, token })
                    .ok_or_else(incomplete)?
                    .collect(),
                table::GENERIC_PARAM => {
                    // A parameter owns its attributes independently of the
                    // declaring type and of every argument substituted for it.
                    let Some(handle) = types::parameter_handle(image, token.row())
                        .filter(|h| images.parameters.contains(h))
                    else {
                        continue;
                    };
                    vec![handle]
                }
                _ => continue,
            };
            index
                .add(images, image, &methods, row, handles)
                .ok_or_else(incomplete)?;
        }
    }
    Ok(index)
}

#[derive(Default)]
pub(super) struct Readers {
    pub(super) names: Vec<String>,
    pub(super) records: Records,
    identities: Vec<TypeMeta>,
    slots: Vec<(TypeHandle, usize, u32)>,
    static_range: Option<core::ops::Range<u32>>,
}

impl Readers {
    /// Reflected types can point only to the image and to one another.
    /// These words never hold references to managed heap objects.
    fn storage(&mut self, resolver: &MetadataResolver<'_>, bytes: u32) -> Option<u32> {
        let start = resolver::non_generic_region_words(resolver.assembly(), resolver.references())
            .checked_mul(4)?;
        let range = self.static_range.get_or_insert(start..start);
        let offset = range.end;
        range.end = offset.checked_add(bytes)?;
        Some(offset)
    }

    pub(super) fn reserve_statics(
        &self,
        statics: &mut crate::stackmaps::AssemblyStatics,
    ) -> Result<(), BuildError> {
        if let Some(range) = &self.static_range {
            if statics.region_bytes != range.start {
                return Err(BuildError::UnmetDemand("overlapping reflection statics".into()));
            }
            statics.region_bytes = range.end;
        }
        Ok(())
    }

    pub(super) fn descriptors(
        &self,
        resolver: &MetadataResolver<'_>,
        descriptors: &mut Vec<TypeMeta>,
    ) -> Result<(), BuildError> {
        let missing =
            |h| BuildError::UnmetDemand(alloc::format!("cannot describe reflection type {h:?}"));
        for descriptor in &self.identities {
            if !descriptors.iter().any(|d| d.handle == descriptor.handle) {
                descriptors.push(descriptor.clone());
            }
        }
        for &handle in &self.records.handles {
            if !self.records.arrays.contains_key(&handle)
                && !descriptors.iter().any(|d| d.handle == handle)
            {
                descriptors.push(
                    resolver
                        .reference_type_meta(handle)
                        .ok_or_else(|| missing(handle))?,
                );
            }
        }
        // A signature or MakeArrayType can be the only use of an array.
        // Resolve its name from the inside out regardless of handle order.
        let arrays = &self.records.arrays;
        if !arrays.is_empty() {
            let base = resolver.system_array_meta().ok_or_else(|| {
                BuildError::UnmetDemand("a reflected array needs System.Array".into())
            })?;
            for (&handle, array) in arrays {
                let mut ty = handle;
                let mut suffix = String::new();
                let mut depth = 0;
                while let Some(layer) = arrays.get(&ty) {
                    if depth == arrays.len() {
                        return Err(missing(handle));
                    }
                    suffix = alloc::format!("[{}]{suffix}", ",".repeat((layer.rank - 1) as usize));
                    ty = layer.element;
                    depth += 1;
                }
                let element = descriptors
                    .iter()
                    .find(|d| d.handle == ty)
                    .ok_or_else(|| missing(ty))?;
                let (kind, cast) = array.layout.unwrap_or((
                    resolver::ELEMENT_KIND_OPAQUE,
                    resolver::ARRAY_CAST_CLASS_NONE,
                ));
                let mut vector = array_dispatch(handle, &base);
                vector.full_name = element
                    .full_name
                    .as_ref()
                    .map(|name| alloc::format!("{name}{suffix}").into());
                vector.words = Some(
                    vec![
                        resolver::ARRAY_DESC_MARK | array.rank,
                        kind,
                        if ty == array.element { element.type_tag } else { 0 },
                        0,
                        0,
                        cast,
                    ]
                    .into_boxed_slice(),
                );
                descriptors.push(vector);
            }
        }
        for &(handle, slot, index) in &self.slots {
            let target = descriptors
                .iter_mut()
                .find(|d| d.handle == handle)
                .and_then(|d| d.vtable.get_mut(slot))
                .ok_or_else(|| missing(handle))?;
            *target = resolver::VtableEntry::Func(index);
        }
        Ok(())
    }
}

struct AttributeRequest {
    type_class: TypeHandle,
    presence: bool,
    values: bool,
}

/// The reference can be in a library, including a call through ICustomAttributeProvider.
/// The metadata retains call sites that lowering can discard. The linker drops the
/// reader if no call survives.
pub(super) fn append<'a>(
    resolver: &MetadataResolver<'a>,
    funcs: &mut Vec<Function>,
    descriptors: &[TypeMeta],
) -> Result<Readers, BuildError> {
    let mut readers = Readers::default();
    let images: Vec<_> = core::iter::once(resolver.assembly())
        .chain(resolver.references().iter().copied())
        .collect();
    let Some(core) = images.iter().position(|a| a.is_core_library()) else {
        return Ok(readers);
    };
    let mut images = Images::new(images, core);
    let mut arguments = BTreeMap::new();
    if descriptors
        .iter()
        .any(|meta| meta.handle.0 >> 24 == crate::generics::INSTANTIATION_HANDLE_TABLE)
    {
        for (handle, owner, token, args) in resolver.instantiation_owners() {
            if descriptors.iter().any(|meta| meta.handle == handle)
                && let Some(image) = images.images.iter().position(|a| core::ptr::eq(*a, owner))
            {
                arguments.insert(handle, (0, args));
                images
                    .constructions
                    .entry(Definition { image, token })
                    .or_default()
                    .insert(handle);
            }
        }
    }
    let mut presence = false;
    let mut values = false;
    let mut entry = false;
    for (i, image) in images.images.iter().enumerate().filter(|(i, _)| *i != core) {
        for member in image.member_refs() {
            let requested = match member.name() {
                Some("get_EntryPoint") => &mut entry,
                Some("IsDefined" | "IsDefinedCore" | "IsDefinedForStatics") => &mut presence,
                Some(
                    "GetCustomAttribute"
                    | "GetCustomAttributes"
                    | "GetCustomAttributesCore"
                    | "AttributesForStatics",
                ) => &mut values,
                _ => continue,
            };
            if !*requested && images.reader_owner(i, member.parent()) {
                *requested = true;
            }
        }
    }
    let serialized = if presence || values {
        arguments::constructions(&images).ok_or_else(|| {
            BuildError::UnmetDemand("conflicting type identities in custom attributes".into())
        })?
    } else {
        BTreeMap::new()
    };
    types::append(resolver, &mut images, arguments, serialized, funcs, &mut readers)?;
    let mut index = (presence || values)
        .then(|| index_images(&images))
        .transpose()?;
    let entries = entry.then(|| methods::entry_points(&images)).transpose()?;
    methods::append(
        resolver,
        &images,
        funcs,
        &mut readers,
        index.as_mut(),
        entries.as_deref(),
    )
    .ok_or_else(|| BuildError::UnmetDemand("cannot describe the member lookup records".into()))?;
    let Some(index) = index else {
        return Ok(readers);
    };
    let class = resolver.type_object_class_meta().ok_or_else(|| {
        BuildError::UnmetDemand("attribute query requires a runtime type descriptor".into())
    })?;
    values::append(
        resolver,
        &images,
        &index,
        descriptors,
        AttributeRequest { type_class: class.handle, presence, values },
        funcs,
        &mut readers.names,
    )?;
    Ok(readers)
}

fn any_of(
    mb: &mut MirBuilder,
    actual: ValueId,
    handles: &BTreeSet<TypeHandle>,
    yes: usize,
    no: usize,
) {
    for &handle in handles {
        let next = mb.block();
        let wanted = mb.emit(MirType::I32, Inst::TypeDescAddr { handle });
        let same = mb.emit(
            MirType::I32,
            Inst::Compare {
                op: CmpOp::Eq,
                lhs: actual,
                rhs: wanted,
            },
        );
        mb.branch(same, yes, next);
        mb.at(next);
    }
    mb.jump(no, Vec::new());
}

fn checked_query(
    mb: &mut MirBuilder,
    type_class: TypeHandle,
    args: &[ValueId],
    trap: usize,
    index: &Index<'_>,
    miss: usize,
    select: impl FnMut(&mut MirBuilder, &members::Answer) -> usize,
) -> (ValueId, ValueId) {
    let valid = methods::instance(mb, args[1], type_class);
    methods::require(mb, valid, trap);
    let filter = reflected_descriptor(mb, args[1]);
    let is_type = methods::instance(mb, args[0], type_class);
    if let Some(targets) = &index.members {
        let ty = mb.block();
        let member = mb.block();
        mb.branch(is_type, ty, member);
        mb.at(member);
        let key = methods::attribute_key(mb, args[0], targets, trap);
        targets.dispatch(mb, key, filter, args[2], miss, select);
        mb.at(ty);
    } else {
        methods::require(mb, is_type, trap);
    }
    let subject = reflected_descriptor(mb, args[0]);
    (subject, filter)
}

/// Type and method presence checks read only metadata. The static parameter
/// query also constructs matching attributes on the overridden parameters it visits.
fn is_defined(
    type_class: TypeHandle,
    index: &Index<'_>,
    groups: &values::Groups,
    effects: &BTreeMap<usize, u32>,
) -> Function {
    let word = MirType::I32;
    let (mut mb, args) = MirBuilder::new(QUERY);
    let trap = mb.block();
    let yes = mb.block();
    let no = mb.block();
    let mut probes = BTreeMap::new();
    let (subject, filter) =
        checked_query(&mut mb, type_class, &args, trap, index, no, |mb, answer| {
            let result = if answer.calls.iter().any(|call| call.store) {
                yes
            } else {
                no
            };
            if answer.probe.is_empty() {
                result
            } else {
                *probes
                    .entry((answer.probe.clone(), result))
                    .or_insert_with(|| mb.block())
            }
        });
    for (sequence, block) in values::select_types(&mut mb, groups, subject, args[2], no) {
        let filters = sequence
            .iter()
            .flat_map(|(kind, _)| index.kinds[kind].filters.iter().copied())
            .collect();
        mb.at(block);
        any_of(&mut mb, filter, &filters, yes, no);
    }
    for ((calls, result), block) in probes {
        mb.at(block);
        for id in calls {
            mb.call_preserving_exception(
                Inst::Call {
                    callee: effects[&id],
                    args: Vec::new(),
                },
                no,
            );
        }
        mb.jump(result, Vec::new());
    }
    mb.at(trap);
    mb.unreachable();
    for (block, value) in [(yes, 1), (no, 0)] {
        mb.at(block);
        let result = mb.emit(word, Inst::ConstInt { ty: word, value });
        mb.ret(result);
    }
    mb.finish(Some(word))
}

