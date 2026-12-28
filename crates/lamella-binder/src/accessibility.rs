//! Preserve both restrictions of a private protected declaration
//! (ECMA-334 7th ed 7.5.2, Declared accessibility).

use crate::symbols::{Accessibility, Model, TypeInfo};
use lamella_metadata::Assembly;
use lamella_syntax::ast::{Accessor, Modifier};
use lamella_syntax::span::Span;

pub(crate) fn remember_friend(model: &mut Model, assembly: &Assembly, granted: bool) {
    if !granted || !assembly.assembly_public_key().is_empty() {
        return;
    }
    let Some(name) = assembly.assembly_name() else { return };
    let (major, minor, build, revision) = assembly.assembly_version();
    let culture = assembly.assembly_culture().filter(|s| !s.is_empty()).unwrap_or("neutral");
    let display = alloc::format!(
        "{name}, Version={major}.{minor}.{build}.{revision}, Culture={culture}, PublicKeyToken=null"
    );
    model.friend_display_names.insert(name.into(), display.into());
}

pub(crate) fn paired_access(modifiers: &[Modifier]) -> Option<Accessibility> {
    let pair = crate::program::is_private_protected(modifiers)
        && !modifiers.contains(&Modifier::Public)
        && !modifiers.contains(&Modifier::Internal);
    pair.then_some(Accessibility::PrivateProtected)
}

pub(crate) fn accessor_site(
    accessor: &Accessor,
    declared: Accessibility,
    other: Accessibility,
) -> Span {
    if [declared, other].contains(&Accessibility::PrivateProtected) {
        accessor.keyword_span
    } else {
        accessor.span
    }
}

/// The declared accessibility of a property applies to the accessor without
/// its own restriction (ECMA-334 7th ed 15.7.5, Accessibility). Wait for both
/// methods before choosing the wider level, since either can come first.
pub(crate) fn family_property_access(info: &mut TypeInfo) {
    use Accessibility::{Private, PrivateProtected};

    for property in &mut info.properties {
        let other = match (property.getter_accessibility, property.setter_accessibility) {
            (Some(PrivateProtected), other) | (other, Some(PrivateProtected)) => other,
            _ => continue,
        };
        property.accessibility = match other {
            None | Some(Private) => PrivateProtected,
            Some(access) => access,
        };
    }
}
