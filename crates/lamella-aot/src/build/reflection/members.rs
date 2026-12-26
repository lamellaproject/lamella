//! A member handle selects the ordered attribute reads for its declaration and overrides.

use super::*;

#[derive(Clone, Eq, PartialEq, Ord, PartialOrd)]
pub(super) struct Call {
    pub(super) id: usize,
    pub(super) store: bool,
}

#[derive(Clone, Default, Eq, PartialEq, Ord, PartialOrd)]
pub(super) struct Answer {
    pub(super) calls: Vec<Call>,
    pub(super) probe: Vec<usize>,
}

type Choices = BTreeMap<TypeHandle, [Answer; 2]>;

#[derive(Clone, Copy, Default)]
pub(super) struct Handles {
    pub(super) method: Option<TypeHandle>,
    pub(super) field: Option<TypeHandle>,
    pub(super) images: Option<[TypeHandle; 2]>,
}

pub(super) struct Targets {
    pub(super) handles: Handles,
    pub(super) member_info: TypeHandle,
    groups: BTreeMap<Choices, u32>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Source {
    Member,
    Parameter,
    PropertyOrEvent,
}

/// Keep row identity separate from construction. Two applications can share
/// a factory even when they occur at different positions in the same list.
pub(super) fn declarations<'a>(
    images: &Images<'a>,
    index: &mut Index<'a>,
    owners: &BTreeSet<Definition>,
) -> Option<BTreeMap<Definition, Vec<usize>>> {
    let mut direct = BTreeMap::<Definition, Vec<usize>>::new();
    let mut shared = BTreeMap::new();
    for (image, source) in images.images.iter().enumerate() {
        let methods = source.method_owners();
        for (token, row) in source.all_custom_attributes() {
            let owner = Definition { image, token };
            if !owners.contains(&owner) {
                continue;
            }
            let key = (image, row.constructor, row.value);
            let id = match shared.entry(key) {
                alloc::collections::btree_map::Entry::Occupied(e) => *e.get(),
                alloc::collections::btree_map::Entry::Vacant(e) => {
                    *e.insert(index.add(images, image, &methods, row, Vec::new())?)
                }
            };
            direct.entry(owner).or_default().push(id);
        }
    }
    Some(direct)
}

impl Targets {
    pub(super) fn new(handles: Handles, member_info: TypeHandle) -> Self {
        Self {
            handles,
            member_info,
            groups: BTreeMap::new(),
        }
    }

    /// The first level contains the declaration itself. Parameter sequence
    /// numbers can have gaps (ECMA-335 1st ed II.21.30, Param : 0x08). Keep
    /// empty levels because an override without a Param row can inherit a
    /// parameter attribute.
    pub(super) fn register<'a>(
        &mut self,
        index: &Index<'_>,
        levels: impl Iterator<Item = &'a [usize]>,
        source: Source,
    ) -> Option<u32> {
        let mut choices = Choices::new();
        let mut hidden = BTreeSet::new();
        let mut found = BTreeSet::new();
        for (depth, ids) in levels.enumerate() {
            let mut matches = Vec::new();
            for &id in ids {
                let kind = index.declarations[id].kind;
                let application = &index.kinds[&kind];
                let usage = &application.usage;
                let store =
                    depth == 0 || (usage.inherited && (usage.multiple || !hidden.contains(&kind)));
                if !store && source == Source::Member {
                    continue;
                }
                for &filter in &application.filters {
                    let [own, all] = choices.entry(filter).or_default();
                    if depth == 0 {
                        own.calls.push(Call { id, store });
                    } else if source == Source::Parameter && !found.contains(&filter) {
                        // A static presence query tries the local metadata first. At each
                        // base parameter it constructs all matches before testing usage.
                        all.probe.push(id);
                    }
                    // Static value queries on parameters, properties and events
                    // construct matching base attributes before applying usage rules.
                    all.calls.push(Call { id, store });
                    if store {
                        matches.push(filter);
                    }
                }
            }
            found.extend(matches);
            hidden.extend(ids.iter().map(|&id| index.declarations[id].kind));
        }
        if choices.is_empty() {
            return Some(0);
        }
        let next = u32::try_from(self.groups.len()).ok()?.checked_add(1)?;
        Some(*self.groups.entry(choices).or_insert(next))
    }

    pub(super) fn effects(&self, presence: bool, values: bool) -> BTreeSet<usize> {
        let mut ids = BTreeSet::new();
        for choices in self.groups.keys() {
            for [_, all] in choices.values() {
                if presence {
                    ids.extend(&all.probe);
                }
                if values {
                    ids.extend(all.calls.iter().filter(|c| !c.store).map(|c| c.id));
                }
            }
        }
        ids
    }

    pub(super) fn dispatch(
        &self,
        mb: &mut MirBuilder,
        key: ValueId,
        filter: ValueId,
        inherit: ValueId,
        miss: usize,
        mut select: impl FnMut(&mut MirBuilder, &Answer) -> usize,
    ) {
        for (choices, &id) in &self.groups {
            let next = mb.block();
            let wanted = factory::integer(mb, id);
            let same = mb.emit(
                MirType::I32,
                Inst::Compare {
                    op: CmpOp::Eq,
                    lhs: key,
                    rhs: wanted,
                },
            );
            methods::require(mb, same, next);
            let mut paths = BTreeMap::<(usize, usize), BTreeSet<TypeHandle>>::new();
            for (&handle, [own, all]) in choices {
                let path = (select(mb, own), select(mb, all));
                paths.entry(path).or_default().insert(handle);
            }
            for ((own, all), filters) in paths {
                let test = if own == all { own } else { mb.block() };
                let other = mb.block();
                any_of(mb, filter, &filters, test, other);
                if own != all {
                    mb.at(test);
                    mb.branch(inherit, all, own);
                }
                mb.at(other);
            }
            mb.jump(miss, Vec::new());
            mb.at(next);
        }
        mb.jump(miss, Vec::new());
    }
}
