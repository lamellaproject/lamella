//! Attribute arguments keep their declared types so that a box, an enum and a vector
//! each carry the descriptor the caller expects.

use super::*;
use alloc::borrow::Cow;
use lamella_metadata::{
    Reader,
    signature::{element as el, element_byte, payload_free_sig},
};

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
pub(super) enum Argument<'a> {
    Null,
    Text(Cow<'a, str>),
    Type(Definition),
    Number {
        element: Element,
        bits: i64,
        boxed: bool,
    },
    Vector(Element, Vec<Argument<'a>>),
}

#[derive(Debug, PartialEq, Eq)]
pub(super) struct Named<'a> {
    pub field: bool,
    pub name: &'a str,
    pub shape: Shape,
    pub value: Argument<'a>,
}

#[derive(Debug, PartialEq, Eq)]
pub(super) struct Arguments<'a> {
    pub fixed: Vec<Argument<'a>>,
    pub named: Vec<Named<'a>>,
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
    fn serialized_type(&self, image: usize, name: &str) -> Option<Definition> {
        let mut parts = name.split(',');
        let full = parts.next()?.trim();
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
        match parts.next() {
            Some(assembly) => lookup(self.assembly_index(assembly.trim())?),
            None => lookup(image).or_else(|| lookup(self.core)),
        }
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
}

/// A string argument can contain an isolated surrogate. Whether retrieval
/// preserves the original string is implementation-defined (ECMA-334 7th ed
/// 22.4.2, Compilation of an attribute). Each encoded surrogate yields two
/// replacement characters. Metadata names still require valid UTF-8.
fn string_value(mut bytes: &[u8]) -> Option<Cow<'_, str>> {
    let mut text = String::new();
    loop {
        match core::str::from_utf8(bytes) {
            Ok(valid) if text.is_empty() => return Some(Cow::Borrowed(valid)),
            Ok(rest) => {
                text.push_str(rest);
                return Some(Cow::Owned(text));
            }
            Err(error) => {
                let (prefix, invalid) = bytes.split_at(error.valid_up_to());
                let [0xed, 0xa0..=0xbf, 0x80..=0xbf, rest @ ..] = invalid else {
                    return None;
                };
                text.push_str(core::str::from_utf8(prefix).ok()?);
                text.push_str("\u{fffd}\u{fffd}");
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
            let name = self.string()??;
            self.images
                .enum_element(self.images.serialized_type(self.image, name)?)?
        } else {
            self.images.simple_element(code)?
        };
        Some(Shape { element, vector })
    }

    fn value(&mut self, shape: Shape, boxed: bool, depth: usize) -> Option<Argument<'a>> {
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
                    Some(name) => Argument::Type(self.images.serialized_type(self.image, name)?),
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
    blob.reader.is_empty().then_some(Arguments { fixed, named })
}

