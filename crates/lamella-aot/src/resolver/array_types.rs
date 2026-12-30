//! An array named by a type literal or a reflected signature can cross a
//! library boundary. Its type object must have one address across the link.

use super::*;

// Keep these identities separate from the allocation layouts in each object
// file. An array mentioned by reflection need never have been allocated.
const REFLECTED_ARRAY_TABLE: u32 = 0x0e;

pub(crate) fn is_reflected_array(handle: TypeHandle) -> bool {
    handle.0 >> 24 == REFLECTED_ARRAY_TABLE
}

impl MetadataResolver<'_> {
    /// Like descriptor_symbol, use the element's declaring assembly, never
    /// its position in the importing assembly's list of references.
    pub(crate) fn reflected_array_handle(
        &self,
        element: TypeHandle,
        rank: u32,
    ) -> Option<TypeHandle> {
        let (owner, local) = if let Some((index, token)) = reference_handle_parts(element) {
            (self.references.get(index)?.assembly_name()?, token)
        } else if element.0 >> 24 == POINTER_HANDLE_TABLE {
            let image = match (element.0 & POINTER_OWNER_MASK) >> POINTER_OWNER_SHIFT {
                0 => self.assembly,
                index => *self.references.get(index as usize - 1)?,
            };
            (image.assembly_name()?, element.0 & !POINTER_OWNER_MASK)
        } else if element.0 >> 24 == u32::from(table::TYPE_DEF) {
            (self.assembly.assembly_name()?, element.0)
        } else if assembly_independent_handle(element) || element.0 >> 24 == PARAMETER_HANDLE_TABLE {
            ("", element.0)
        } else {
            return None;
        };
        let scope = fnv1a32(0x811c_9dc5, owner.as_bytes());
        let key = fnv1a32(fnv1a32(scope, &local.to_le_bytes()), &rank.to_le_bytes());
        Some(TypeHandle(
            (REFLECTED_ARRAY_TABLE << 24) | (key & 0x00ff_ffff),
        ))
    }

    pub(super) fn array_literal(&self, token: Token) -> Option<Box<(u32, ArrayElement)>> {
        if token.table() != table::TYPE_SPEC {
            return None;
        }
        let open = self.assembly.type_spec_signature(token)?;
        if !matches!(
            open,
            SigType::SzArray(_) | SigType::Array { .. } | SigType::Var(_) | SigType::MVar(_)
        ) {
            return None;
        }
        // Use identity arguments. Layout substitution would turn an enum
        // into its underlying integer before taking the array's identity.
        let closed = crate::generics::substitute_sig_with(
            &open,
            &self.type_arguments,
            &self.method_arguments,
        )?;
        let (mut array, from_caller) =
            self.resolve_array_shape(&open, &closed, Self::array_type)?;
        if let Some(owner) = &self.reference_owner {
            // Inner arrays are independent of the image. Only the last
            // element link can still name a row of the library.
            let mut part = &mut array.1;
            while let Some(inner) = &mut part.component {
                part = &mut inner.1;
            }
            let element = part.element.as_mut()?;
            if !from_caller {
                *element = rebased_handle(*element, owner.ordinal)?;
            }
            element.0 |= ARGUMENT_WORLD_BIT;
        }
        Some(array)
    }

    fn array_type(&self, sig: &SigType) -> Option<Box<(u32, ArrayElement)>> {
        let (element, rank) = match sig {
            SigType::SzArray(e) => (e.as_ref(), 1),
            SigType::Array { element, rank } if (2..=32).contains(rank) => {
                (element.as_ref(), *rank)
            }
            _ => return None,
        };
        let layout = match element {
            SigType::SzArray(_) | SigType::Array { .. } => {
                let inner = self.array_type(element)?;
                ArrayElement {
                    handle: self.reflected_array_handle(inner.1.handle, rank)?,
                    element: Some(inner.1.handle),
                    component: Some(inner),
                    element_size: 4,
                    element_kind: ELEMENT_KIND_REFERENCE,
                    element_cast_class: ARRAY_CAST_CLASS_NONE,
                }
            }
            SigType::Pointer(pointee) => {
                let handle = self.pointer_descriptors(element)?.last()?.handle;
                ArrayElement {
                    handle: self.reflected_array_handle(handle, rank)?,
                    element: Some(handle),
                    component: None,
                    element_size: 4,
                    element_kind: ELEMENT_KIND_POINTER,
                    element_cast_class: self.pointer_element_class(pointee),
                }
            }
            _ => {
                let mut leaf = self.array_leaf(element)?;
                leaf.handle = self.reflected_array_handle(leaf.element?, rank)?;
                leaf
            }
        };
        Some(Box::new((rank, layout)))
    }
}
