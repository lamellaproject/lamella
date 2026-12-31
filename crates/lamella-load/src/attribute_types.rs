//! Type names stored in custom attributes (ECMA-335, sixth edition, II.23.3, Custom attributes).

use super::{
    Assembly, AttrArg, AttrElement, BTreeSet, Box, CastElem, Module, SigType, String, Token, Vec,
    asm_key, attr_definition, attr_definition_handle, cast_elem_of_name, decode_custom_attribute,
    monomorphize, record_reflect_type, serialized_type_parts,
};
use lamella_cil_runtime::module::ATTRIBUTE_TYPE;
#[cfg(feature = "generics")]
use lamella_generics::TypeArg;
use lamella_metadata::signature::element_byte;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Suffix {
    Pointer,
    Vector,
    Array(u32),
}

struct Name<'a> {
    definition: &'a str,
    assembly: Option<&'a str>,
    arguments: Vec<Name<'a>>,
    suffixes: Vec<Suffix>,
}

impl<'a> Name<'a> {
    /// Brackets around a qualified argument contain its assembly's commas. Array brackets
    /// contain only the rank and follow the argument list, if there is one.
    fn parse(text: &'a str, depth: usize) -> Option<Self> {
        if depth > 64 {
            return None;
        }
        let (full, assembly) = serialized_type_parts(text)?;
        let (definition, mut suffix) = full.split_at(full.find(['[', '*']).unwrap_or(full.len()));
        if definition.is_empty() || assembly.is_some_and(str::is_empty) {
            return None;
        }
        let mut arguments = Vec::new();
        if let Some(list) = suffix
            .strip_prefix('[')
            .filter(|s| !s.starts_with([',', ']', '*']))
        {
            let mut level = 0usize;
            let end = list.find(|c| match c {
                '[' => {
                    level += 1;
                    false
                }
                ']' if level == 0 => true,
                ']' => {
                    level -= 1;
                    false
                }
                _ => false,
            })?;
            let mut rest = Some(&list[..end]);
            while let Some(text) = rest {
                let (item, next) = serialized_type_parts(text)?;
                let inner = match item.strip_prefix('[') {
                    Some(qualified) => qualified.strip_suffix(']')?,
                    None => item,
                };
                arguments.push(Self::parse(inner, depth + 1)?);
                rest = next;
            }
            suffix = &list[end + 1..];
        }
        let mut suffixes = Vec::new();
        while !suffix.is_empty() {
            if suffixes.len() == 64 {
                return None;
            }
            if let Some(rest) = suffix.strip_prefix('*') {
                suffixes.push(Suffix::Pointer);
                suffix = rest;
                continue;
            }
            let (bounds, rest) = suffix.strip_prefix('[')?.split_once(']')?;
            let rank = bounds.split(',').count();
            if rank > 32
                || !(bounds.bytes().all(|b| b == b',') || bounds.split(',').all(|s| s == "*"))
            {
                return None;
            }
            suffixes.push(if bounds.is_empty() {
                Suffix::Vector
            } else {
                Suffix::Array(rank as u32)
            });
            suffix = rest;
        }
        Some(Self {
            definition,
            assembly,
            arguments,
            suffixes,
        })
    }

    fn bind(&self, source: &Assembly, module: &mut Module, asm: u8) -> Option<(u64, String)> {
        let mut handle =
            attr_definition_handle(self.definition, self.assembly, source, module, asm)?;
        let owner = (handle >> 32) as u8;
        let existing = |module: &Module, name: &str| {
            module
                .type_handle_by_name(name)
                .filter(|h| (*h >> 32) as u8 == owner)
        };
        let token = Token(handle as u32);
        let mut name = String::from(self.definition);
        let (namespace, simple) = self
            .definition
            .rsplit_once('.')
            .unwrap_or(("", self.definition));
        let mut shape = cast_elem_of_name(owner, namespace, simple, token);
        if !self.arguments.is_empty() {
            // The enclosing type can supply parameters even when the nested name has no arity suffix.
            if owner == asm && module.reflect_type(handle).is_none() {
                record_reflect_type(source, module, asm, handle, &source.type_def(token.row())?);
            }
            let mut info = module.reflect_type(handle)?;
            let parameters = module.type_parameters(handle)?;
            if !info.generic_definition || parameters.split(',').count() != self.arguments.len() {
                return None;
            }
            name.push('[');
            for (index, argument) in self.arguments.iter().enumerate() {
                if index != 0 {
                    name.push(',');
                }
                name.push_str(&argument.bind(source, module, asm)?.1);
            }
            name.push(']');
            handle = if let Some(known) = existing(module, &name) {
                known
            } else {
                let token = module.bind_attribute_shape(owner, None)?;
                let key = asm_key(owner, token.0);
                info.full_name = name.clone();
                info.generic_definition = false;
                info.constructed_generic = true;
                module.bind_reflect_type(key, info);
                module.bind_type_name(owner, token, simple.rsplit('+').next()?.into());
                key
            };
            shape = CastElem::Named(handle);
        }
        if self.suffixes.is_empty() {
            return Some((handle, name));
        }
        for &suffix in &self.suffixes {
            let element = Box::new(shape);
            shape = match suffix {
                Suffix::Pointer => {
                    name.push('*');
                    CastElem::Pointer(element)
                }
                Suffix::Vector => {
                    name.push_str("[]");
                    CastElem::Array(element)
                }
                Suffix::Array(rank) => {
                    name.push('[');
                    if rank == 1 {
                        name.push('*');
                    }
                    for _ in 1..rank {
                        name.push(',');
                    }
                    name.push(']');
                    CastElem::MdArray { element, rank }
                }
            };
        }
        let key = match existing(module, &name) {
            Some(known) => known,
            None => asm_key(
                owner,
                module
                    .bind_attribute_shape(owner, Some((name.clone(), shape)))?
                    .0,
            ),
        };
        Some((key, name))
    }

    #[cfg(feature = "generics")]
    fn argument(&self, assemblies: &[Assembly]) -> Option<TypeArg> {
        let mut ty = if let Some(primitive) = TypeArg::primitive(self.definition) {
            if !self.arguments.is_empty() {
                return None;
            }
            primitive
        } else {
            let owner = self.assembly.and_then(|display| {
                let simple = display.split(',').next()?.trim();
                assemblies
                    .iter()
                    .find(|assembly| assembly.assembly_name() == Some(simple))
            });
            let (assembly, definition) = match owner {
                Some(owner) => (owner, attr_definition(owner, self.definition)?),
                None => assemblies.iter().find_map(|assembly| {
                    Some((assembly, attr_definition(assembly, self.definition)?))
                })?,
            };
            let arity = assembly
                .generic_params()
                .filter(|&(_, _, owner, _)| owner == definition.token().row() << 1)
                .count();
            if arity != self.arguments.len() {
                return None;
            }
            let value_type = definition.is_value_type();
            if self.arguments.is_empty() {
                TypeArg::Named {
                    name: self.definition.into(),
                    value_type,
                }
            } else {
                let arguments = self
                    .arguments
                    .iter()
                    .map(|arg| arg.argument(assemblies))
                    .collect::<Option<Vec<_>>>()?;
                TypeArg::Instance {
                    definition: self.definition.into(),
                    value_type,
                    arguments,
                }
            }
        };
        for &suffix in &self.suffixes {
            let element = Box::new(ty);
            ty = match suffix {
                Suffix::Pointer => TypeArg::Pointer(element),
                Suffix::Vector => TypeArg::SzArray(element),
                Suffix::Array(rank) => TypeArg::Array { element, rank },
            };
        }
        Some(ty)
    }
}

/// An executable instantiation and an earlier reference from an attribute share one identity.
pub(super) fn bind_instantiation(module: &mut Module, name: &str, owner: u8, id: super::TypeId) {
    if let Some(handle) = module.type_handle_by_name(name) {
        let token = Token(handle as u32);
        if (handle >> 32) as u8 == owner && token.table() == ATTRIBUTE_TYPE {
            module.bind_type_token(owner, token, id);
        }
    }
}

pub(super) fn resolve(text: &str, source: &Assembly, module: &mut Module, asm: u8) -> Option<u64> {
    Some(Name::parse(text, 0)?.bind(source, module, asm)?.0)
}

/// An array made from a type named only in an attribute still needs its element's
/// storage layout and its assignment rules. The loader constructs these types
/// together with those named by instructions and signatures.
#[cfg(feature = "generics")]
pub(super) fn constructed_types(assemblies: &[Assembly]) -> Vec<TypeArg> {
    let mut types = Vec::new();
    let source = &assemblies[0];
    visit_arguments(source, assemblies.get(1).unwrap_or(source), &mut |arg| {
        if let AttrArg::Type(text) = arg
            && let Some(name) = Name::parse(text, 0)
            && !name.arguments.is_empty()
            && let Some(ty) = name.argument(assemblies)
        {
            types.push(ty);
        }
    });
    types
}

/// The type of a boxed number and a type named in a string need not occur in any instruction.
/// The on-demand loader brings in their definitions before it records the attributes.
pub(super) fn dependencies(source: &Assembly, core: &Assembly) -> BTreeSet<String> {
    fn names(ty: Name<'_>, found: &mut BTreeSet<String>) {
        found.insert(ty.definition.into());
        for argument in ty.arguments {
            names(argument, found);
        }
    }
    let mut found = BTreeSet::new();
    visit_arguments(source, core, &mut |arg| {
        let element = match arg {
            AttrArg::Type(name) => {
                if let Some(ty) = Name::parse(name, 0) {
                    names(ty, &mut found);
                }
                return;
            }
            AttrArg::Array(ty, _) | AttrArg::Boxed(ty, _) => ty,
            _ => return,
        };
        match element {
            AttrElement::Enum(name) => {
                if let Some((full, _)) = serialized_type_parts(name) {
                    found.insert(full.into());
                }
            }
            AttrElement::Sig(SigType::Class(_)) => {
                found.insert("System.Type".into());
            }
            AttrElement::Sig(sig) => {
                let simple = monomorphize::primitive_display_name(sig);
                if !simple.is_empty() {
                    found.insert(alloc::format!("System.{simple}"));
                }
            }
        }
    });
    found
}

fn visit_arguments(source: &Assembly, core: &Assembly, visit: &mut dyn FnMut(&AttrArg<'_>)) {
    fn walk(arg: &AttrArg<'_>, visit: &mut dyn FnMut(&AttrArg<'_>)) {
        visit(arg);
        match arg {
            AttrArg::Array(_, args) => {
                for arg in args {
                    walk(arg, visit);
                }
            }
            AttrArg::Boxed(_, inner) => walk(inner, visit),
            _ => {}
        }
    }
    let width = |full: &str| {
        let ty = attr_definition(source, full).or_else(|| attr_definition(core, full))?;
        ty.fields()
            .find(|field| !field.is_static() && field.name() == Some("value__"))?
            .signature()
    };
    let enum_tag = |name: &str| {
        let sig = serialized_type_parts(name)
            .and_then(|(full, _)| width(full))
            .unwrap_or(SigType::I4);
        element_byte(&sig)
    };
    for (_, attribute) in source.all_custom_attributes() {
        let Some(mut sig) = source
            .resolve_method(attribute.constructor)
            .and_then(|method| method.signature)
        else {
            continue;
        };
        for parameter in &mut sig.parameters {
            let element = match parameter {
                SigType::SzArray(element) => element.as_mut(),
                other => other,
            };
            if let SigType::ValueType(token) = element
                && let Some(full) = source.type_full_name(*token)
                && let Some(underlying) = width(&full)
            {
                *element = underlying;
            }
        }
        if let Some(decoded) = decode_custom_attribute(attribute.value, &sig.parameters, &enum_tag)
        {
            for arg in decoded
                .fixed
                .iter()
                .chain(decoded.named.iter().map(|arg| &arg.value))
            {
                walk(arg, visit);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{Name, Suffix};

    #[test]
    fn rank_and_assembly_commas_stay_with_their_arguments() {
        let name = Name::parse("Pair`2[[A[,], Lib, Version=1.0.0.0],B`1[C[]]][], App", 0).unwrap();
        assert_eq!(name.assembly, Some("App"));
        assert_eq!(name.suffixes, [Suffix::Vector]);
        let [left, right] = &name.arguments[..] else {
            panic!()
        };
        assert_eq!(left.assembly, Some("Lib, Version=1.0.0.0"));
        assert_eq!(left.suffixes, [Suffix::Array(2)]);
        assert_eq!(right.definition, "B`1");
        assert_eq!(right.arguments[0].definition, "C");
        assert_eq!(right.arguments[0].suffixes, [Suffix::Vector]);
    }

    #[test]
    fn incomplete_names_do_not_resolve_to_a_prefix() {
        for name in ["System.Int32[", "A]", "A[],", "B`1[[C, Lib]", "B`2[A,]"] {
            assert!(Name::parse(name, 0).is_none(), "{name}");
        }
    }
}
