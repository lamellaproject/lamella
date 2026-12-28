//! Select the modifiers of generated record members across partial declarations.

use super::{Member, Modifier, RecordRole, Vec};

// A sealed root has no derived record to override its methods. Leave
// Equals without a virtual modifier so the emitter gives it the usual
// final slot for an interface implementation (C# 9 proposal, Records,
// Equality members, Copy and Clone members and Printing members).
pub(super) fn sealed_member(member: &mut Member, role: RecordRole) {
    let (modifiers, access) = match (role, member) {
        (RecordRole::EqualityContract, Member::Property { modifiers, .. })
        | (RecordRole::Copy, Member::Constructor { modifiers, .. })
        | (RecordRole::PrintMembers, Member::Method { modifiers, .. }) => (modifiers, Modifier::Private),
        (RecordRole::Clone | RecordRole::TypedEquals, Member::Method { modifiers, .. }) => {
            (modifiers, Modifier::Public)
        }
        _ => return,
    };
    modifiers.clear();
    modifiers.push(access);
}

// An abstract record gives derived types access to its primary or default
// constructor. The copy constructor has its own access rules (C# 9 proposal,
// Records, Primary Constructor and Copy and Clone members, and ECMA-334
// 2nd ed 17.10.4, Default constructors).
pub(super) fn abstract_member(owner: &mut Vec<Modifier>, member: &mut Member, role: RecordRole) {
    match (role, member) {
        (RecordRole::Primary | RecordRole::DefaultConstructor, Member::Constructor { modifiers, .. }) => {
            modifiers.clear();
            modifiers.push(Modifier::Protected);
        }
        (RecordRole::Clone, Member::Method { modifiers, body, .. }) => {
            // The member check uses the modifiers of the part that owns the method.
            if !owner.contains(&Modifier::Abstract) {
                owner.push(Modifier::Abstract);
            }
            modifiers.retain(|modifier| *modifier != Modifier::Virtual);
            modifiers.push(Modifier::Abstract);
            *body = None;
        }
        _ => {}
    }
}
