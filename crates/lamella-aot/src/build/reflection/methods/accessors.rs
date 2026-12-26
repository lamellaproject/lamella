//! A property or event refers to the same method handles as a lookup on the reflected type.

use super::*;

pub(super) struct Associations(BTreeMap<Token, [Option<Token>; 2]>);

pub(super) struct Pair<'a> {
    pub(super) member: Definition,
    name: &'a str,
    signature: Option<(bool, String)>,
    pub(super) methods: [Option<Definition>; 2],
    public: bool,
    is_static: bool,
}

impl Associations {
    // MethodSemantics identifies the member and the role of each method
    // (ECMA-335 1st ed II.21.26, MethodSemantics : 0x18). The method name
    // alone cannot tell us which property a getter reads.
    pub(super) fn read(source: &Assembly<'_>) -> Option<Self> {
        let mut pairs = BTreeMap::<Token, [Option<Token>; 2]>::new();
        let tables = source.tables();
        for i in 1..=tables.row_count(table::METHOD_SEMANTICS) {
            let row = tables.row(table::METHOD_SEMANTICS, i)?;
            let owner = row.token(2);
            let side = match (owner.table(), row.raw(0)) {
                (table::PROPERTY, 2) | (table::EVENT, 8) => 0,
                (table::PROPERTY, 1) | (table::EVENT, 16) => 1,
                _ => continue,
            };
            let method = Token::new(table::METHOD_DEF, row.raw(1));
            if pairs.entry(owner).or_default()[side]
                .replace(method)
                .is_some()
            {
                return None;
            }
        }
        Some(Self(pairs))
    }

    pub(super) fn pairs<'a>(
        &self,
        source: &Assembly<'a>,
        image: usize,
        ty: &lamella_metadata::TypeDef<'a>,
    ) -> Option<Vec<Pair<'a>>> {
        let properties = ty.properties().map(|p| (p.token(), p.name()));
        let events = ty.events().map(|e| (e.token(), e.name()));
        let mut result = Vec::new();
        for (member, name) in properties.chain(events) {
            let name = name?;
            let Some(tokens) = self.0.get(&member) else {
                continue;
            };
            let event = member.table() == table::EVENT;
            let mut public = false;
            let mut signature = None;
            let mut is_static = None;
            for (side, &token) in tokens.iter().enumerate() {
                let Some(token) = token else { continue };
                let method = ty.methods().find(|m| m.token() == token)?;
                if is_static
                    .replace(method.is_static())
                    .is_some_and(|s| s != method.is_static())
                {
                    return None;
                }
                public |= method.flags() & 7 == 6;
                if !event {
                    // A setter takes the property value after any index parameters
                    // (ECMA-335 1st ed II.21.26, MethodSemantics : 0x18). Use that
                    // same order for a getter to compare read-only and write-only
                    // properties with one another.
                    let sig = method.signature()?;
                    let mut types = sig.parameters;
                    if side == 0 {
                        types.push(sig.return_type);
                    }
                    let key = (method.is_static(), resolver::param_key(source, 0, &types));
                    if signature.as_ref().is_some_and(|old| old != &key) {
                        return None;
                    }
                    signature = Some(key);
                }
            }
            if public {
                // The managed wrappers recover the name from the first accessor.
                let prefixes = if event {
                    ["add_", "remove_"]
                } else {
                    ["get_", "set_"]
                };
                for (token, prefix) in tokens.iter().zip(prefixes) {
                    if let Some(token) = token {
                        let accessor = source.method(token.row())?.name()?;
                        if accessor.strip_prefix(prefix) != Some(name) {
                            return None;
                        }
                    }
                }
            }
            result.push(Pair {
                member: Definition {
                    image,
                    token: member,
                },
                name,
                signature,
                methods: tokens.map(|t| t.map(|token| Definition { image, token })),
                public,
                is_static: is_static?,
            });
        }
        Some(result)
    }
}

// Follow accessor overrides to find inherited attributes. Use each base
// method's association (ECMA-335 1st ed II.21.26, MethodSemantics : 0x18).
// The accessors must lead to the same base property or event.
pub(super) fn attribute_keys(
    associated: &BTreeMap<Definition, Definition>,
    parents: &BTreeMap<Definition, Definition>,
    direct: &BTreeMap<Definition, Vec<usize>>,
    targets: &mut members::Targets,
    index: &Index<'_>,
) -> Option<BTreeMap<Definition, u32>> {
    let mut bases = BTreeMap::new();
    for (&method, &member) in associated {
        if let Some(parent) = parents.get(&method) {
            let base = *associated.get(parent)?;
            if base.token.table() != member.token.table()
                || bases
                    .insert(member, base)
                    .is_some_and(|other| other != base)
            {
                return None;
            }
        }
    }
    let mut keys = BTreeMap::new();
    for &member in associated.values() {
        if keys.contains_key(&member) {
            continue;
        }
        let levels = core::iter::successors(Some(member), |key| bases.get(key).copied())
            .map(|key| direct.get(&key).map_or(&[][..], Vec::as_slice));
        let key = targets.register(index, levels, members::Source::PropertyOrEvent)?;
        keys.insert(member, key);
    }
    Some(keys)
}

pub(super) fn write<'a>(
    classes: &BTreeMap<Definition, Class<'a>>,
    reflected: Definition,
    positions: &BTreeMap<Definition, u32>,
    group: &mut Group,
    names: &mut BTreeMap<&'a str, Vec<u32>>,
) -> Option<()> {
    let mut current = Some(reflected);
    let mut seen = BTreeSet::new();
    let mut properties = Vec::new();
    let mut events = Vec::new();
    while let Some(owner) = current {
        let class = classes.get(&owner)?;
        current = class.base;
        for pair in &class.pairs {
            let handles = pair
                .methods
                .map(|m| m.and_then(|key| positions.get(&key).copied()));
            if handles == [None, None] {
                continue;
            }
            // A nearer nonpublic member can hide an inherited public one. An
            // event hides by name alone. A property also needs the same signature.
            if !seen.insert((pair.name, &pair.signature))
                || !pair.public
                || (owner != reflected && pair.is_static)
            {
                continue;
            }
            if pair.signature.is_some() {
                properties.push((pair.name, handles));
            } else {
                events.push((pair.name, handles));
            }
        }
    }
    for list in [properties, events] {
        group.push(list.len() as u32);
        for (name, handles) in list {
            names.entry(name).or_default().push(group.push(0));
            for handle in handles {
                let site = group.push(0);
                if let Some(target) = handle {
                    group.point(site, target);
                }
            }
        }
    }
    Some(())
}

// A wrapper looks up its attributes on its declaring type. Store only local
// declarations here, even when the public accessor list includes base members.
pub(super) fn write_rows<'a>(
    pairs: &[Pair<'a>],
    keys: &AttributeKeys,
    group: &mut Group,
    names: &mut BTreeMap<&'a str, Vec<u32>>,
) -> Option<()> {
    for table in [table::PROPERTY, table::EVENT] {
        let rows = pairs
            .iter()
            .filter(|p| p.public && p.member.token.table() == table);
        group.push(rows.clone().count() as u32);
        for pair in rows {
            names.entry(pair.name).or_default().push(group.push(0));
            group.descriptor(keys.member);
            group.push(*keys.pairs.get(&pair.member)?);
        }
    }
    Some(())
}

// Each accessor triple has relative pointers to the name and two method
// handles. The attribute triples hold a name offset, a header and a key.
pub(super) fn bounds(mb: &mut MirBuilder, fields: ValueId, events: ValueId) -> (ValueId, ValueId) {
    let (_, properties) = list_bounds(mb, fields);
    select_list(mb, properties, events)
}

fn select_list(mb: &mut MirBuilder, properties: ValueId, events: ValueId) -> (ValueId, ValueId) {
    let property_list = list_bounds(mb, properties);
    let use_events = mb.block();
    let use_properties = mb.block();
    let ready = mb.block();
    mb.branch(events, use_events, use_properties);
    mb.at(use_properties);
    mb.jump(ready, vec![property_list.0, property_list.1]);
    mb.at(use_events);
    let event_list = list_bounds(mb, property_list.1);
    mb.jump(ready, vec![event_list.0, event_list.1]);
    let range = mb.enter(ready, &[WORD, WORD]);
    (range[0], range[1])
}

pub(super) fn row(
    factories: &Factories<'_, '_>,
    class: TypeHandle,
    equals: Definition,
) -> Option<Function> {
    let (mut mb, args) = MirBuilder::new(&[OBJECT, WORD, OBJECT]);
    let trap = mb.block();
    let failed = mb.block();
    let valid = instance(&mut mb, args[0], class);
    require(&mut mb, valid, trap);
    let descriptor = reflected_descriptor(&mut mb, args[0]);
    let methods = group(&mut mb, descriptor, trap);
    let (_, fields) = list_bounds(&mut mb, methods);
    let (_, properties) = list_bounds(&mut mb, fields);
    let (_, events) = list_bounds(&mut mb, properties);
    let (_, rows) = list_bounds(&mut mb, events);
    let (begin, end) = select_list(&mut mb, rows, args[1]);
    let zero = integer(&mut mb, 0);
    let ordinal = integer(&mut mb, 4);
    let test = mb.block();
    let finish = mb.block();
    let take = mb.block();
    let skip = mb.block();
    mb.jump(test, vec![begin, zero]);
    let state = mb.enter(test, &[WORD, WORD]);
    let (entry, found) = (state[0], state[1]);
    let more = compare(&mut mb, CmpOp::Ne, entry, end);
    require(&mut mb, more, finish);
    let next = plus(&mut mb, entry, HANDLE_SIZE);
    let address = relative(&mut mb, entry);
    let name = object(&mut mb, address);
    let call = factories.call(equals, vec![name, args[2], ordinal])?;
    let matches = mb.call_preserving_exception(call, failed);
    mb.branch(matches, take, skip);
    mb.at(skip);
    mb.jump(test, vec![next, found]);
    mb.at(take);
    // The wrapper supplies no index signature. A second match leaves no
    // way to identify which property's attributes the caller requested.
    let first = compare(&mut mb, CmpOp::Eq, found, zero);
    require(&mut mb, first, trap);
    let handle = plus(&mut mb, entry, 8);
    mb.jump(test, vec![next, handle]);
    mb.at(finish);
    let result = object(&mut mb, found);
    mb.ret(result);
    mb.at(failed);
    return_null(&mut mb);
    mb.at(trap);
    mb.unreachable();
    Some(mb.finish(Some(OBJECT)))
}

pub(super) fn store(mb: &mut MirBuilder, entry: ValueId, output: ValueId, count: ValueId) {
    for side in 0..2 {
        let address = plus(mb, entry, 4 + 4 * side);
        let delta = word(mb, address, 0);
        // Leave a missing accessor null in the freshly allocated array.
        let next = mb.block();
        require(mb, delta, next);
        let target = binary(mb, BinOp::Add, address, delta);
        let value = object(mb, target);
        let index = plus(mb, count, side);
        mb.side(Inst::ArrayStore {
            array: output,
            index,
            value,
            element_size: 4,
        });
        mb.jump(next, vec![]);
        mb.at(next);
    }
}
