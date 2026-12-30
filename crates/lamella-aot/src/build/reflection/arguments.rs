//! Attribute arguments keep their declared types so that a box, an enum and a vector
//! each carry the descriptor the caller expects.

use super::*;
use crate::generics::{TypeArg, instantiation_handle, type_def_full_name};
use alloc::boxed::Box;
use lamella_metadata::{
    Reader,
    signature::{element as el, element_byte, payload_free_sig},
};
use types::TypeArgument;

const TYPE: u8 = 0x50;
const OBJECT: u8 = 0x51;
const ENUM: u8 = 0x55;

/// The encoding selects the width and signedness of a number. An enum uses
/// the encoding of its underlying integer type (ECMA-335 1st ed II.22.3,
/// Custom Attributes). Keep the definition to distinguish types that share
/// that encoding.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Element {
    pub definition: Definition,
    pub code: u8,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Shape {
    pub element: Element,
    pub vector: bool,
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum Argument {
    Null,
    Text(Box<[u16]>),
    Type(TypeHandle),
    Number {
        element: Element,
        bits: i64,
        boxed: bool,
    },
    Vector(Element, Vec<Argument>),
}

#[derive(Debug, PartialEq, Eq)]
pub(super) struct Named<'a> {
    pub field: bool,
    pub name: &'a str,
    pub shape: Shape,
    pub value: Argument,
}

#[derive(Debug, PartialEq, Eq)]
pub(super) struct Arguments<'a> {
    pub fixed: Vec<Argument>,
    pub named: Vec<Named<'a>>,
    constructions: Constructions,
}

#[derive(Debug, PartialEq, Eq)]
pub(super) struct Construction {
    pub root: Definition,
    pub name: String,
    pub arguments: Vec<TypeArgument>,
}

pub(super) type Constructions = BTreeMap<TypeHandle, Construction>;

/// Both a list of arguments and an assembly qualification use commas.
/// In either case only the first comma outside brackets separates this item.
fn split_name(text: &str) -> Option<(&str, Option<&str>)> {
    let mut depth = 0usize;
    for (i, c) in text.bytes().enumerate() {
        match c {
            b'[' => depth += 1,
            b']' => depth = depth.checked_sub(1)?,
            b',' if depth == 0 => return Some((text[..i].trim(), Some(text[i + 1..].trim()))),
            _ => {}
        }
    }
    (depth == 0).then_some((text.trim(), None))
}

impl Images<'_> {
    pub(super) fn system(&self, name: &str) -> Option<Definition> {
        let token = self.images[self.core].find_type("System", name)?.token();
        Some(Definition {
            image: self.core,
            token,
        })
    }

    /// An unqualified type name in a blob refers first to the image that contains
    /// the attribute application and then to the core library. A nested type needs
    /// its complete enclosing name (ECMA-335 1st ed II.22.3, Custom Attributes).
    fn serialized_definition(
        &self,
        image: usize,
        full: &str,
        assembly: Option<&str>,
    ) -> Option<Definition> {
        let simple = full.rsplit(['.', '+']).next()?;
        let lookup = |image: usize| {
            let source = self.images[image];
            let mut candidates = source.type_defs().filter(|ty| {
                ty.name().is_some_and(|n| n.name == simple)
                    && resolver::dotnet_type_name(source, ty.token()).as_deref() == Some(full)
            });
            let token = candidates.next()?.token();
            candidates
                .next()
                .is_none()
                .then_some(Definition { image, token })
        };
        match assembly {
            Some(name) if name.contains(['[', ']']) => None,
            Some(name) => lookup(self.assembly_index(name.split(',').next()?.trim())?),
            None => lookup(image).or_else(|| lookup(self.core)),
        }
    }

    /// An argument enclosed in an extra pair of brackets may itself carry
    /// an assembly name. Resolve unqualified arguments in the image of the
    /// attribute application, even when the generic definition is elsewhere.
    fn serialized_type(
        &self,
        image: usize,
        name: &str,
        depth: usize,
        types: &mut Constructions,
    ) -> Option<TypeArgument> {
        if depth > 64 {
            return None;
        }
        let (full, assembly) = split_name(name)?;
        let (base, list) = match full.split_once('[') {
            Some((base, args)) => (base, Some(args.strip_suffix(']')?)),
            None => (full, None),
        };
        let root = self.serialized_definition(image, base, assembly)?;
        let source = self.images[root.image];
        let name = type_def_full_name(source, root.token)?.into_boxed_str();
        let value_type = source.type_def(root.token.row())?.is_value_type();
        let arity = || {
            source
                .generic_params()
                .filter(|&(_, _, owner, _)| owner == root.token.row() << 1)
                .count()
        };
        let Some(list) = list else {
            if depth != 0 && arity() != 0 {
                return None;
            }
            return Some(TypeArgument {
                handle: root.handle()?,
                ty: TypeArg::Named { name, value_type },
            });
        };
        let mut arguments = Vec::new();
        let mut rest = Some(list);
        while let Some(text) = rest {
            let (item, next) = split_name(text)?;
            let inner = match item.strip_prefix('[') {
                Some(bracketed) => bracketed.strip_suffix(']')?,
                None => item,
            };
            arguments.push(self.serialized_type(image, inner, depth + 1, types)?);
            rest = next;
        }
        if arguments.len() != arity() {
            return None;
        }
        let ty = TypeArg::Instance {
            definition: name,
            value_type,
            arguments: arguments.iter().map(|a| a.ty.clone()).collect(),
        };
        let name = ty.name();
        let handle = instantiation_handle(&name);
        let entry = Construction {
            root,
            name,
            arguments,
        };
        if types.get(&handle).is_some_and(|old| old != &entry) {
            return None;
        }
        types.insert(handle, entry);
        Some(TypeArgument { handle, ty })
    }

    fn enum_element(&self, definition: Definition) -> Option<Element> {
        let source = self.images[definition.image];
        let (_, sig) = resolver::enum_underlying_sig(source, definition.token, &[])?;
        let code = element_byte(&sig);
        matches!(code, el::I1..=el::U8).then_some(Element { definition, code })
    }

    fn simple_element(&self, code: u8) -> Option<Element> {
        let (name, code) = match code {
            TYPE => ("Type", TYPE),
            OBJECT | el::OBJECT => ("Object", OBJECT),
            el::BOOLEAN..=el::STRING => {
                let (_, name) = resolver::row_free_element_name(&payload_free_sig(code)?)?;
                (name, code)
            }
            _ => return None,
        };
        Some(Element {
            definition: self.system(name)?,
            code,
        })
    }

    pub(super) fn shape(&self, image: usize, sig: &SigType) -> Option<Shape> {
        let (item, vector) = match sig {
            SigType::SzArray(item) => (item.as_ref(), true),
            other => (other, false),
        };
        let element = match item {
            SigType::ValueType(token) => self.enum_element(self.resolve(image, *token)?)?,
            SigType::Class(token) => {
                let definition = self.resolve(image, *token)?;
                if definition != self.system("Type")? {
                    return None;
                }
                Element {
                    definition,
                    code: TYPE,
                }
            }
            _ => self.simple_element(element_byte(item))?,
        };
        Some(Shape { element, vector })
    }
}

struct Blob<'a, 'b, 'c> {
    reader: Reader<'a>,
    images: &'b Images<'c>,
    image: usize,
    constructions: Constructions,
}

/// Preserve the UTF-16 units of a string argument, including the three-byte
/// encoding of an isolated surrogate (ECMA-334 7th ed 22.4.2). Reject other
/// malformed sequences. Metadata names still require valid UTF-8.
fn string_value(mut bytes: &[u8]) -> Option<Box<[u16]>> {
    let mut units = Vec::new();
    loop {
        match core::str::from_utf8(bytes) {
            Ok(rest) => {
                units.extend(rest.encode_utf16());
                return Some(units.into_boxed_slice());
            }
            Err(error) => {
                let (prefix, invalid) = bytes.split_at(error.valid_up_to());
                let [0xed, b @ 0xa0..=0xbf, c @ 0x80..=0xbf, rest @ ..] = invalid else {
                    return None;
                };
                units.extend(core::str::from_utf8(prefix).ok()?.encode_utf16());
                units.push(0xd800 | (u16::from(b & 0x1f) << 6) | u16::from(c & 0x3f));
                bytes = rest;
            }
        }
    }
}

impl<'a> Blob<'a, '_, '_> {
    fn string_bytes(&mut self) -> Option<Option<&'a [u8]>> {
        if self.reader.peek_u8().ok()? == 0xff {
            self.reader.read_u8().ok()?;
            return Some(None);
        }
        let n = self.reader.read_compressed_u32().ok()? as usize;
        Some(Some(self.reader.read_bytes(n).ok()?))
    }

    fn string(&mut self) -> Option<Option<&'a str>> {
        self.string_bytes()?
            .map(core::str::from_utf8)
            .transpose()
            .ok()
    }

    fn tagged_shape(&mut self) -> Option<Shape> {
        let tag = self.reader.read_u8().ok()?;
        let vector = tag == el::SZARRAY;
        let code = if vector {
            self.reader.read_u8().ok()?
        } else {
            tag
        };
        let element = if code == ENUM {
            let (name, assembly) = split_name(self.string()??)?;
            self.images.enum_element(
                self.images
                    .serialized_definition(self.image, name, assembly)?,
            )?
        } else {
            self.images.simple_element(code)?
        };
        Some(Shape { element, vector })
    }

    fn value(&mut self, shape: Shape, boxed: bool, depth: usize) -> Option<Argument> {
        // An object array can contain another object array. Bound the recursion
        // before following any further tags in an untrusted image.
        if depth > 64 {
            return None;
        }
        let element = shape.element;
        if shape.vector {
            let length = self.reader.read_u32().ok()?;
            if length == u32::MAX {
                return Some(Argument::Null);
            }
            if length > i32::MAX as u32 || length as usize > self.reader.remaining() {
                return None;
            }
            let mut items = Vec::new();
            for _ in 0..length {
                items.push(self.value(
                    Shape {
                        element,
                        vector: false,
                    },
                    false,
                    depth + 1,
                )?);
            }
            return Some(Argument::Vector(element, items));
        }
        let bits = match element.code {
            el::STRING => {
                return Some(match self.string_bytes()? {
                    None => Argument::Null,
                    Some(bytes) => Argument::Text(string_value(bytes)?),
                });
            }
            TYPE => {
                return Some(match self.string()? {
                    None => Argument::Null,
                    Some(name) => Argument::Type(
                        self.images
                            .serialized_type(self.image, name, 0, &mut self.constructions)?
                            .handle,
                    ),
                });
            }
            OBJECT if !boxed => {
                let tagged = self.tagged_shape()?;
                return self.value(tagged, true, depth + 1);
            }
            el::BOOLEAN => i64::from(self.reader.read_u8().ok()? != 0),
            el::I1 => i64::from(self.reader.read_u8().ok()? as i8),
            el::U1 => i64::from(self.reader.read_u8().ok()?),
            el::I2 => i64::from(self.reader.read_u16().ok()? as i16),
            el::U2 | el::CHAR => i64::from(self.reader.read_u16().ok()?),
            el::I4 => i64::from(self.reader.read_u32().ok()? as i32),
            el::U4 | el::R4 => i64::from(self.reader.read_u32().ok()?),
            el::I8 | el::U8 | el::R8 => self.reader.read_u64().ok()? as i64,
            _ => return None,
        };
        Some(Argument::Number {
            element,
            bits,
            boxed,
        })
    }
}

/// The constructor signature supplies the fixed argument types. Each named
/// argument supplies its own type before its name (ECMA-335 1st ed II.22.3,
/// Custom Attributes). Preserve the order of the assignments because a setter
/// can observe an earlier store (ECMA-334 2nd ed 24.3.2, Run-time retrieval
/// of an attribute instance).
pub(super) fn decode_arguments<'a>(
    images: &Images<'_>,
    image: usize,
    bytes: &'a [u8],
    parameters: &[Shape],
) -> Option<Arguments<'a>> {
    let mut blob = Blob {
        reader: Reader::new(bytes),
        images,
        image,
        constructions: BTreeMap::new(),
    };
    if blob.reader.read_u16().ok()? != 1 {
        return None;
    }
    let mut fixed = Vec::new();
    for &param in parameters {
        fixed.push(blob.value(param, false, 0)?);
    }
    let count = blob.reader.read_u16().ok()?;
    let mut named = Vec::new();
    for _ in 0..count {
        let field = match blob.reader.read_u8().ok()? {
            0x53 => true,
            0x54 => false,
            _ => return None,
        };
        let shape = blob.tagged_shape()?;
        let name = blob.string()??;
        let value = blob.value(shape, false, 0)?;
        named.push(Named {
            field,
            name,
            shape,
            value,
        });
    }
    blob.reader.is_empty().then_some(Arguments {
        fixed,
        named,
        constructions: blob.constructions,
    })
}

/// Discover the types that a factory can return before the program's type
/// queries are emitted. Skip ordinary blobs. Only a decoded System.Type
/// value counts, including in named fields, boxed arguments and vectors.
pub(super) fn constructions(images: &Images<'_>) -> Option<Constructions> {
    let mut types = BTreeMap::new();
    for (image, source) in images.images.iter().enumerate() {
        for (_, row) in source.all_custom_attributes() {
            if !row.value.contains(&b'[') {
                continue;
            }
            let decode = || {
                let sig = source.resolve_method(row.constructor)?.signature?;
                let params = sig
                    .parameters
                    .iter()
                    .map(|sig| images.shape(image, sig))
                    .collect::<Option<Vec<_>>>()?;
                decode_arguments(images, image, row.value, &params)
            };
            // The factory reports failures for requested attributes. Other
            // declarations in the linked images need not be constructible.
            if let Some(values) = decode() {
                for (handle, entry) in values.constructions {
                    if types.get(&handle).is_some_and(|old| old != &entry) {
                        return None;
                    }
                    types.insert(handle, entry);
                }
            }
        }
    }
    Some(types)
}

