//! GetInterfaces follows InterfaceImpl and base types, including marker
//! interfaces that have no dispatch slots. Each edge is read in its own image.
use super::TypeArgument as Argument;
use super::*;
use crate::generics::{TypeArg, sig_to_type_arg};
use alloc::boxed::Box;

struct Graph<'a, 'b, 'c> {
    images: &'b Images<'a>,
    factories: &'c Factories<'a, 'b>,
    catalog: &'c mut Catalog,
    readers: &'c mut Readers,
    roots: BTreeMap<TypeHandle, Definition>,
    active: BTreeSet<Definition>,
    lists: BTreeMap<TypeHandle, Vec<TypeHandle>>,
}

impl Graph<'_, '_, '_> {
    /// A type argument can come from the caller even when the declaration
    /// being read belongs to a library. Carry both the resolved descriptor
    /// and the name that identifies any further constructions.
    fn bind(
        &mut self,
        image: usize,
        sig: &SigType,
        outer: &[Argument],
    ) -> Option<(Argument, Vec<Argument>)> {
        if let SigType::Var(position) = sig {
            return Some((outer.get(*position as usize)?.clone(), Vec::new()));
        }
        if let SigType::SzArray(element) = sig {
            let (element, _) = self.bind(image, element, outer)?;
            let handle = self.factories.vector_type(element.handle)?;
            self.readers
                .records
                .array(handle, 1, element.handle, None)?;
            if !element.ty.is_closed() {
                self.catalog.open_vectors.insert(handle, element.handle);
                self.catalog.open.insert(handle);
            }
            let ty = TypeArg::SzArray(Box::new(element.ty));
            return Some((Argument { handle, ty }, Vec::new()));
        }
        let mut ty = sig_to_type_arg(self.images.images[image], sig).ok()?;
        let SigType::GenericInst { arguments, .. } = sig else {
            let handle = methods::signature_type(
                self.images,
                self.factories,
                &mut self.readers.records,
                image,
                sig,
            )?;
            return Some((Argument { handle, ty }, Vec::new()));
        };
        let root = self.images.generic_definition(image, sig)?;
        let bound = self.bind_all(image, arguments, outer)?;
        let TypeArg::Instance { arguments, .. } = &mut ty else {
            return None;
        };
        *arguments = bound.iter().map(|a| a.ty.clone()).collect();
        let name = ty.name();
        let handle = crate::generics::instantiation_handle(&name);
        let handles: Vec<_> = bound.iter().map(|a| a.handle).collect();
        if let Some(previous) = self.roots.insert(handle, root) {
            if previous != root {
                return None;
            }
        } else {
            self.include_definition(root)?;
            if !ty.is_closed() {
                self.catalog.open.insert(handle);
            }
            let tag = lamella_metadata::exception_tag_for_name("", &name);
            let display = ty
                .is_closed()
                .then(|| crate::generics::without_assemblies(&name));
            self.readers
                .identities
                .push(identity(handle, tag, display.as_deref()));
        }
        if let Some(previous) = self.catalog.arguments.insert(handle, handles.clone())
            && previous != handles
        {
            return None;
        }
        Some((Argument { handle, ty }, bound))
    }

    /// A base class can mention an interface whose definition has no
    /// reference in the caller. Its own parameter rows still identify
    /// the arguments that MakeGenericType will substitute.
    fn include_definition(&mut self, def: Definition) -> Option<()> {
        if !self.catalog.definitions.insert(def) {
            return Some(());
        }
        let mut parameters = BTreeMap::new();
        let source = self.images.images[def.image];
        for (i, (position, _, owner, name)) in source.generic_params().enumerate() {
            if owner != (def.token.row() << 1) {
                continue;
            }
            let handle = parameter_handle(def.image, i as u32 + 1)?;
            self.readers
                .identities
                .push(identity(handle, handle.0, name));
            self.catalog.parameters.insert(handle);
            if parameters.insert(position, handle).is_some() {
                return None;
            }
        }
        let list = self.catalog.arguments.entry(def.handle()?).or_default();
        for (position, handle) in parameters {
            if position as usize != list.len() {
                return None;
            }
            list.push(handle);
        }
        Some(())
    }

    fn declaration(&mut self, def: Definition) -> Option<()> {
        let handle = def.handle()?;
        // A relative !0 would conflate the parameters of two independent
        // definitions. Use each parameter's globally unique identity.
        let vars: Vec<_> = self
            .catalog
            .arguments
            .get(&handle)
            .into_iter()
            .flatten()
            .map(|&handle| Argument {
                handle,
                ty: TypeArg::Var(handle.0),
            })
            .collect();
        self.visit(def, handle, &vars)
    }

    fn bind_all(
        &mut self,
        image: usize,
        sigs: &[SigType],
        outer: &[Argument],
    ) -> Option<Vec<Argument>> {
        sigs.iter()
            .map(|sig| self.bind(image, sig, outer).map(|a| a.0))
            .collect()
    }

    fn follow(&mut self, image: usize, token: Token, outer: &[Argument]) -> Option<TypeHandle> {
        let (def, handle, args) = if token.table() == table::TYPE_SPEC {
            let sig = self.images.images[image].type_spec_signature(token)?;
            let def = self.images.generic_definition(image, &sig)?;
            let (arg, args) = self.bind(image, &sig, outer)?;
            (def, arg.handle, args)
        } else {
            let def = self.images.resolve(image, token)?;
            (def, def.handle()?, Vec::new())
        };
        self.visit(def, handle, &args)?;
        Some(handle)
    }

    fn visit(&mut self, def: Definition, handle: TypeHandle, args: &[Argument]) -> Option<()> {
        if self.lists.contains_key(&handle) {
            return Some(());
        }
        // A cycle can keep changing its arguments. Check the declarations
        // on the current path, then cache the result by the constructed type.
        if !self.active.insert(def) {
            return None;
        }
        let ty = self.images.images[def.image].type_def(def.token.row())?;
        let mut list = Vec::new();
        if ty.extends().row() != 0 {
            let base = self.follow(def.image, ty.extends(), args)?;
            list.extend_from_slice(self.lists.get(&base)?);
        }
        for token in ty.interfaces() {
            let direct = self.follow(def.image, token, args)?;
            for &item in core::iter::once(&direct).chain(self.lists.get(&direct)?) {
                if !list.contains(&item) {
                    list.push(item);
                }
            }
        }
        self.active.remove(&def);
        self.lists.insert(handle, list);
        Some(())
    }

    /// Reconstruct the element spelling from its declaring image. An
    /// element can itself be an array, a generic parameter or a construction.
    fn element_type(&self, handle: TypeHandle, depth: usize) -> Option<TypeArg> {
        let remaining = depth.checked_sub(1)?;
        if self.catalog.parameters.contains(&handle) {
            return Some(TypeArg::Var(handle.0));
        }
        if let Some(array) = self.readers.records.arrays.get(&handle) {
            let element = Box::new(self.element_type(array.element, remaining)?);
            return Some(if array.rank == 1 {
                TypeArg::SzArray(element)
            } else {
                TypeArg::Array {
                    element,
                    rank: array.rank,
                }
            });
        }
        let root = self.roots.get(&handle);
        let def = if let Some(&def) = root {
            def
        } else if let Some((ordinal, token)) = resolver::reference_handle_parts(handle) {
            Definition {
                image: ordinal + 1,
                token: Token(token),
            }
        } else {
            Definition {
                image: 0,
                token: Token(handle.0),
            }
        };
        if def.token.table() != table::TYPE_DEF {
            return None;
        }
        let image = *self.images.images.get(def.image)?;
        let name = crate::generics::type_def_full_name(image, def.token)?.into_boxed_str();
        let value_type = image.type_def(def.token.row())?.is_value_type();
        if root.is_some() {
            let arguments = self
                .catalog
                .arguments
                .get(&handle)?
                .iter()
                .map(|&arg| self.element_type(arg, remaining))
                .collect::<Option<Vec<_>>>()?;
            Some(TypeArg::Instance {
                definition: name,
                value_type,
                arguments,
            })
        } else {
            Some(TypeArg::Named { name, value_type })
        }
    }

    /// Every array inherits System.Array's interfaces. A vector also
    /// implements the collection interfaces at its exact element type
    /// (ECMA-335 6th ed I.8.9.1). Bind those through the ordinary graph so
    /// typeof(IList<T>) and the interface query return the same Type.
    fn arrays(&mut self, vectors: &[Definition]) -> Option<()> {
        if self.readers.records.arrays.is_empty() && vectors.is_empty() {
            return Some(());
        }
        let parent = self.images.system("Array")?;
        self.visit(parent, parent.handle()?, &[])?;
        let base = self.lists.get(&parent.handle()?)?.clone();
        let arrays: Vec<_> = self
            .readers
            .records
            .arrays
            .iter()
            .map(|(&handle, array)| (handle, array.rank, array.element))
            .collect();
        for (handle, rank, element) in arrays {
            let mut list = base.clone();
            if rank == 1 && element.0 >> 24 != resolver::POINTER_HANDLE_TABLE {
                let outer = [Argument {
                    handle: element,
                    ty: self.element_type(element, 128)?,
                }];
                for &def in vectors {
                    let signature = SigType::GenericInst {
                        definition: Box::new(SigType::Class(def.token)),
                        arguments: vec![SigType::Var(0)],
                    };
                    let (interface, args) = self.bind(def.image, &signature, &outer)?;
                    self.visit(def, interface.handle, &args)?;
                    list.push(interface.handle);
                }
            }
            self.lists.insert(handle, list);
        }
        Some(())
    }
}

pub(super) fn collect<'a>(
    images: &mut Images<'a>,
    resolver: &MetadataResolver<'a>,
    arguments: &Arguments,
    serialized: &Constructions,
    catalog: &mut Catalog,
    readers: &mut Readers,
    vectors: &mut Vec<Definition>,
) -> Option<BTreeMap<TypeHandle, Vec<TypeHandle>>> {
    let factories = Factories::new(images, resolver)?;
    let mut graph = Graph {
        images,
        factories: &factories,
        catalog,
        readers,
        roots: images
            .constructions
            .iter()
            .flat_map(|(&def, types)| types.iter().map(move |&h| (h, def)))
            .collect(),
        active: BTreeSet::new(),
        lists: BTreeMap::new(),
    };
    for (image, source) in images.images.iter().enumerate() {
        for ty in source.type_defs() {
            let def = Definition {
                image,
                token: ty.token(),
            };
            if image == images.core
                && !graph.catalog.named.contains(&def)
                && !images.constructions.contains_key(&def)
            {
                continue;
            }
            graph.declaration(def)?;
            for &instance in images.constructions.get(&def).into_iter().flatten() {
                if let Some((owner, args)) = arguments.get(&instance) {
                    let bound = graph.bind_all(*owner, args, &[])?;
                    graph
                        .catalog
                        .arguments
                        .entry(instance)
                        .or_insert_with(|| bound.iter().map(|arg| arg.handle).collect());
                    graph.visit(def, instance, &bound)?;
                } else {
                    graph.visit(def, instance, &serialized.get(&instance)?.arguments)?;
                }
            }
        }
    }
    // An interface signature can introduce the only vector in the image.
    if vectors.is_empty() && graph.readers.records.arrays.values().any(|a| a.rank == 1) {
        *vectors = vector_definitions(images)?;
        for &def in vectors.iter() {
            graph.include_definition(def)?;
        }
    }
    while let Some(def) = graph
        .catalog
        .definitions
        .iter()
        .copied()
        .find(|d| d.handle().is_some_and(|h| !graph.lists.contains_key(&h)))
    {
        graph.declaration(def)?;
    }
    graph.arrays(vectors)?;
    let Graph {
        roots, mut lists, ..
    } = graph;
    // The other type readers, including the custom attribute index, must
    // see exactly the same constructions as the interface query returns.
    for (handle, root) in roots {
        images.constructions.entry(root).or_default().insert(handle);
    }
    lists.retain(|_, list| !list.is_empty());
    Some(lists)
}

/// The constructors intern Type objects. Reuse them for the arguments
/// of inherited interfaces so equality also holds with a type literal.
#[derive(Clone, Copy)]
pub(super) struct Dynamic<'a> {
    pub(super) types: RuntimeTypes,
    pub(super) generic: u32,
    pub(super) array: Option<u32>,
    pub(super) catalog: &'a Catalog,
    pub(super) only: Option<&'a [Definition]>,
}

impl Dynamic<'_> {
    /// A reflected construction stores its definition and arguments,
    /// but has no dispatch table. The definition's interface list already
    /// includes the transitive closure of its base classes and interfaces.
    pub(super) fn emit(
        self,
        mb: &mut MirBuilder,
        descriptor: ValueId,
        images: &Images<'_>,
        lists: &BTreeMap<TypeHandle, Vec<TypeHandle>>,
        allocate: impl Fn(&mut MirBuilder, usize) -> Option<ValueId>,
    ) -> Option<()> {
        let (root, other) = self.types.links(mb, descriptor);
        let failed = mb.block();
        for &def in &self.catalog.definitions {
            if self.only.is_some_and(|roots| !roots.contains(&def)) {
                continue;
            }
            let handle = def.handle()?;
            let Some(list) = lists.get(&handle) else {
                continue;
            };
            let found = mb.block();
            let next = mb.block();
            any_of(mb, root, &BTreeSet::from([handle]), found, next);
            mb.at(found);
            let result = allocate(mb, list.len())?;
            let mut values = BTreeMap::new();
            for (index, &param) in self.catalog.arguments.get(&handle)?.iter().enumerate() {
                values.insert(param, RuntimeTypes::type_argument(mb, descriptor, index));
            }
            for (index, &interface) in list.iter().enumerate() {
                let item =
                    self.substitute(mb, images, interface, &mut values, &allocate, failed)?;
                put_type(mb, result, index, item);
            }
            mb.ret(result);
            mb.at(next);
        }
        mb.jump(other, vec![]);
        mb.at(failed);
        methods::return_null(mb);
        mb.at(other);
        Some(())
    }

    /// Substitute by parameter identity, including inside nested types
    /// (ECMA-335 6th ed II.9.4). A repeated argument in a diamond uses
    /// the same Type object and the same construction on this path.
    fn substitute(
        self,
        mb: &mut MirBuilder,
        images: &Images<'_>,
        handle: TypeHandle,
        values: &mut BTreeMap<TypeHandle, ValueId>,
        allocate: &impl Fn(&mut MirBuilder, usize) -> Option<ValueId>,
        failed: usize,
    ) -> Option<ValueId> {
        if let Some(&value) = values.get(&handle) {
            return Some(value);
        }
        if !self.catalog.open.contains(&handle) {
            return Some(type_object(mb, handle));
        }
        let value = if let Some(&element) = self.catalog.open_vectors.get(&handle) {
            let ty = self.substitute(mb, images, element, values, allocate, failed)?;
            construct_type(mb, self.array?, vec![ty], failed)
        } else {
            let (&def, _) = images
                .constructions
                .iter()
                .find(|(_, set)| set.contains(&handle))?;
            let arguments = self.catalog.arguments.get(&handle)?;
            let input = allocate(mb, arguments.len())?;
            for (position, &arg) in arguments.iter().enumerate() {
                let ty = self.substitute(mb, images, arg, values, allocate, failed)?;
                put_type(mb, input, position, ty);
            }
            let root = type_object(mb, def.handle()?);
            construct_type(mb, self.generic, vec![root, input], failed)
        };
        values.insert(handle, value);
        Some(value)
    }
}
