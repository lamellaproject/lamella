//! Keep the declaring module's rules and the lifetime annotations on each
//! imported signature (C# 11 proposal, Low Level Struct Improvements).

use super::{Assembly, BTreeMap, BTreeSet, MethodSymbol, Model, Token, TypeInfo, TypeSymbol, Vec, table};
use alloc::borrow::Cow;
use lamella_metadata::{AttrArg, Method, SigType, decode_custom_attribute, signature::element};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum RuleVersion {
    #[default]
    Source,
    Legacy,
    Updated,
    Unknown(i32),
}

pub(super) struct RefSafetyIndex {
    version: RuleVersion,
    scoped: BTreeSet<Token>,
    unscoped: BTreeSet<Token>,
}

pub(super) fn index_ref_safety(assembly: &Assembly) -> RefSafetyIndex {
    let namespace = "System.Runtime.CompilerServices";
    let version = assembly.attribute_values(namespace, "RefSafetyRulesAttribute")
        .get(&Token::new(table::MODULE, 1))
        .and_then(|value| decode_custom_attribute(value, &[SigType::I4], &|_| element::I4))
        .map_or(RuleVersion::Legacy, |attribute| match attribute.fixed.as_slice() {
            [AttrArg::Int(11)] => RuleVersion::Updated,
            [AttrArg::Int(n)] => RuleVersion::Unknown(*n as i32),
            _ => RuleVersion::Legacy,
        });
    RefSafetyIndex {
        version,
        scoped: assembly.tokens_with_attribute(namespace, "ScopedRefAttribute"),
        unscoped: assembly.tokens_with_attribute("System.Diagnostics.CodeAnalysis", "UnscopedRefAttribute"),
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Member {
    Constructor(usize),
    Method(usize),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ParameterScope {
    ScopedAddress,
    ScopedValue,
    Unscoped,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Annotations {
    unscoped_receiver: bool,
    parameters: Vec<(usize, ParameterScope)>,
}

/// Only explicit annotations need an entry. A method without annotations
/// still follows the output default of its own module.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct MemberContracts {
    version: RuleVersion,
    members: BTreeMap<Member, Annotations>,
}

pub(super) fn record_ref_safety(
    info: &mut TypeInfo, index: &RefSafetyIndex, method: &Method, symbol: &MethodSymbol,
    association: Option<Token>,
) {
    info.ref_safety.version = index.version;
    if index.scoped.is_empty() && index.unscoped.is_empty() {
        return;
    }
    let unscoped_receiver = index.unscoped.contains(&method.token())
        || association.is_some_and(|parent| index.unscoped.contains(&parent));
    let parameters = method.params().filter_map(|parameter| {
        let slot = parameter.sequence().checked_sub(1)? as usize;
        let ty = symbol.parameters.get(slot)?;
        let token = parameter.token();
        let scope = if index.scoped.contains(&token) {
            if matches!(ty, TypeSymbol::ByRef(_)) {
                ParameterScope::ScopedAddress
            } else {
                ParameterScope::ScopedValue
            }
        } else if index.unscoped.contains(&token) {
            ParameterScope::Unscoped
        } else {
            return None;
        };
        Some((slot, scope))
    }).collect::<Vec<_>>();
    if unscoped_receiver || !parameters.is_empty() {
        let key = if &*symbol.name == ".ctor" {
            Member::Constructor(info.constructors.len())
        } else {
            Member::Method(info.methods.len())
        };
        info.ref_safety.members.insert(key, Annotations { unscoped_receiver, parameters });
    }
}

#[derive(Clone, Copy)]
pub(crate) struct MemberContract<'a> {
    pub(crate) updated: bool,
    annotations: Option<&'a Annotations>,
}

impl<'a> MemberContract<'a> {
    pub(crate) fn source(updated: bool) -> Self {
        Self { updated, annotations: None }
    }

    /// Two overloads can have identical parameter types after substitution.
    /// Match their open signatures before looking up a parameter's scope.
    pub(crate) fn selected(
        model: &'a Model, declaring: &TypeSymbol, name: &str, arity: usize,
        parameters: &[TypeSymbol], source_updated: bool,
    ) -> Self {
        let info = if let Some((definition, _)) = model.open_declaration(declaring) {
            definition
        } else if let Some(Cow::Borrowed(info)) = model.get_by_symbol(declaring) {
            info
        } else {
            return Self::source(source_updated);
        };
        let updated = match info.ref_safety.version {
            RuleVersion::Source => source_updated,
            RuleVersion::Updated => true,
            RuleVersion::Legacy | RuleVersion::Unknown(_) => false,
        };
        let members = &info.ref_safety.members;
        let annotations = if members.is_empty() {
            None
        } else {
            info.declared_method_index(name, arity, parameters).and_then(|index| {
                let key = if name == ".ctor" { Member::Constructor(index) } else { Member::Method(index) };
                members.get(&key)
            })
        };
        Self { updated, annotations }
    }

    fn parameter(self, slot: usize) -> Option<ParameterScope> {
        self.annotations?.parameters.iter().find_map(|&(i, scope)| (i == slot).then_some(scope))
    }

    pub(crate) fn forwards_receiver_address(self) -> bool {
        self.annotations.is_some_and(|a| a.unscoped_receiver)
    }

    /// A scoped reference limits the address and a scoped value limits the
    /// value. An output normally contributes neither under the updated rules
    /// (C# 11 proposal, Low Level Struct Improvements).
    pub(crate) fn forwards_address(self, slot: usize, output: bool) -> bool {
        match self.parameter(slot) {
            Some(ParameterScope::ScopedAddress) => false,
            Some(ParameterScope::Unscoped) => true,
            _ => !(output && self.updated),
        }
    }

    pub(crate) fn forwards_value(self, slot: usize, output: bool) -> bool {
        match self.parameter(slot) {
            Some(ParameterScope::ScopedValue) => false,
            Some(ParameterScope::Unscoped) => true,
            _ => !(output && self.updated),
        }
    }
}
