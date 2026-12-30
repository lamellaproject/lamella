//! Read caller attributes once per assembly. Resolve argument names after
//! all the parameters of a method have names (ECMA-334 5th ed 22.5.5,
//! Caller-info attributes, and C# 10 proposal, CallerArgumentExpression).

use super::Kind;
use crate::symbols::ParameterInfo;
use alloc::{boxed::Box, collections::BTreeMap};
use lamella_metadata::{
    Assembly, AttrArg, AttributeConstructors, Method, SigType, TypeName, decode_custom_attribute,
    signature::element, tables::table,
};
use lamella_token::Token;

pub(crate) struct ImportedCallers(BTreeMap<Token, (Kind, Option<Box<str>>)>);

impl ImportedCallers {
    // The constructor identifies the attribute class and supplies the
    // types of the fixed arguments (ECMA-335 1st ed II.21.10, CustomAttribute
    // : 0x0C, and II.22.3, Custom Attributes).
    pub(crate) fn read(assembly: &Assembly, constructors: &mut AttributeConstructors) -> Self {
        let mut markers = BTreeMap::new();
        for (parent, attribute) in assembly.all_custom_attributes() {
            if parent.table() != table::PARAM {
                continue;
            }
            let Some(ctor) = constructors.resolve(attribute.constructor) else {
                continue;
            };
            let Some(TypeName {
                namespace: "System.Runtime.CompilerServices",
                name,
            }) = ctor.declaring_type
            else {
                continue;
            };
            let Some(signature) = &ctor.signature else {
                continue;
            };
            if ctor.name != Some(".ctor")
                || !signature.has_this
                || signature.explicit_this
                || signature.is_vararg
                || signature.generic_param_count != 0
                || signature.return_type != SigType::Void
            {
                continue;
            }
            let parameters = signature.parameters.as_slice();
            let kind = match (name, parameters) {
                ("CallerLineNumberAttribute", []) => Kind::Line,
                ("CallerFilePathAttribute", []) => Kind::File,
                ("CallerMemberNameAttribute", []) => Kind::Member,
                ("CallerArgumentExpressionAttribute", [SigType::String]) => Kind::Expression,
                _ => continue,
            };
            if matches!(markers.get(&parent), Some((other, _)) if *other <= kind) {
                continue;
            }
            let Some(value) =
                decode_custom_attribute(attribute.value, parameters, &|_| element::I4)
            else {
                continue;
            };
            let argument = match value.fixed.as_slice() {
                [] => None,
                [AttrArg::Str(text)] => Some((*text).into()),
                _ => continue,
            };
            markers.insert(parent, (kind, argument));
        }
        Self(markers)
    }

    // Parameter rows may have gaps. Sequence zero belongs to the return
    // value (ECMA-335 1st ed II.21.30, Param : 0x08).
    pub(crate) fn apply(&self, method: &Method, info: &mut [ParameterInfo]) {
        if self.0.is_empty() || !info.iter().any(|p| p.default.is_some()) {
            return;
        }
        for param in method.params() {
            let Some((kind, argument)) = self.0.get(&param.token()) else {
                continue;
            };
            let Some(index) = (param.sequence() as usize).checked_sub(1) else {
                continue;
            };
            if info.get(index).is_some_and(|p| p.default.is_some()) {
                info[index].caller =
                    kind.resolve(argument.as_deref(), info.iter().map(|p| &*p.name));
            }
        }
    }
}
