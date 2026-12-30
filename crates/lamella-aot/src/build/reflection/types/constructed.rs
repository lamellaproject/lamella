//! Reflection can describe a constructed type even if it has no executable
//! instantiation. Prefer the latter's canonical Type whenever one exists.

use super::*;
use methods::{binary, compare, plus, require, word};

const WORD: MirType = MirType::I32;
const OBJECT: MirType = MirType::ObjectRef;

// The ordinary descriptor has four header words, no reference offsets,
// an empty interface table, a null name, and a RuntimeType header. Its
// two-word Type payload is followed by links used only by these readers.
// Nothing here can serve as an allocation layout or refer into the heap.
const TYPE: u32 = 28;
const ROOT: u32 = TYPE + 8;
const COUNT: u32 = ROOT + 4;
const OPEN_FLAG: u32 = COUNT + 4;
const ARGS: u32 = OPEN_FLAG + 4;
// Room for 32 two-argument constructions, shared by all arities.
pub(super) const BYTES: u32 = 32 * (ARGS + 8);

#[derive(Clone, Copy)]
pub(super) struct RuntimeTypes {
    pub(super) offset: u32,
    arrays: bool,
}

fn argument(mb: &mut MirBuilder, array: ValueId, index: ValueId) -> ValueId {
    mb.emit(
        OBJECT,
        Inst::ArrayLoad {
            array,
            index,
            element_size: 4,
            signed: false,
        },
    )
}

fn slot(mb: &mut MirBuilder, record: ValueId, index: ValueId) -> ValueId {
    let width = integer(mb, 4);
    let offset = binary(mb, BinOp::Mul, index, width);
    let start = plus(mb, record, ARGS);
    binary(mb, BinOp::Add, start, offset)
}

fn next(mb: &mut MirBuilder, block: usize, index: ValueId) {
    let index = plus(mb, index, 1);
    mb.jump(block, vec![index]);
}

/// When both constructors are present, pack their records into one region.
/// The array header is nonzero. A zero header with a definition link
/// denotes a construction. If neither is set, this is the end of the list.
pub(super) fn skip_or_add(mb: &mut MirBuilder, record: ValueId, scan: usize, add: usize) {
    // These offsets must both fit when only a vector's worth of space remains.
    const {
        assert!(COUNT + 4 <= arrays::STRIDE);
    }
    let owner = word(mb, record, ROOT);
    require(mb, owner, add);
    let length = word(mb, record, COUNT);
    let following = slot(mb, record, length);
    mb.jump(scan, vec![following]);
}

impl RuntimeTypes {
    pub(super) fn reserve(
        readers: &mut Readers,
        resolver: &MetadataResolver<'_>,
        arrays: bool,
    ) -> Option<Self> {
        Some(Self {
            offset: readers.storage(resolver, BYTES)?,
            arrays,
        })
    }

    /// Only descriptors in this interval carry the extra links. Never read
    /// past a normal Type object to decide which sort of object it is.
    fn select(self, mb: &mut MirBuilder, descriptor: ValueId) -> usize {
        let other = mb.block();
        let start = static_address(mb, self.offset);
        let delta = binary(mb, BinOp::Sub, descriptor, start);
        let bytes = integer(mb, BYTES);
        let inside = compare(mb, CmpOp::UnsignedLt, delta, bytes);
        require(mb, inside, other);
        if self.arrays {
            let header = word(mb, descriptor, 0);
            let generic = mb.block();
            mb.branch(header, other, generic);
            mb.at(generic);
        }
        other
    }

    pub(super) fn predicate(self, mb: &mut MirBuilder, descriptor: ValueId, open: bool) {
        let other = self.select(mb, descriptor);
        let result = if open {
            word(mb, descriptor, OPEN_FLAG)
        } else {
            integer(mb, 1)
        };
        mb.ret(result);
        mb.at(other);
    }

    pub(super) fn definition(self, mb: &mut MirBuilder, descriptor: ValueId) {
        let other = self.select(mb, descriptor);
        let root = word(mb, descriptor, ROOT);
        let value = mb.emit(OBJECT, Inst::TypeObject { descriptor: root });
        mb.ret(value);
        mb.at(other);
    }

    /// Only a construction in this pool has a definition and argument
    /// links following its Type object. Other descriptors take the exit.
    pub(super) fn links(self, mb: &mut MirBuilder, descriptor: ValueId) -> (ValueId, usize) {
        let other = self.select(mb, descriptor);
        (word(mb, descriptor, ROOT), other)
    }

    /// The constructor checked the arity against the matching definition.
    pub(super) fn type_argument(mb: &mut MirBuilder, descriptor: ValueId, index: usize) -> ValueId {
        let descriptor = word(mb, descriptor, ARGS + 4 * index as u32);
        mb.emit(OBJECT, Inst::TypeObject { descriptor })
    }

    pub(super) fn arguments(
        self,
        mb: &mut MirBuilder,
        descriptor: ValueId,
        array: cil::ArrayElement,
        exhausted: usize,
    ) {
        let other = self.select(mb, descriptor);
        let count = word(mb, descriptor, COUNT);
        let output = factory::allocate_array(mb, array, count, exhausted);
        let copy = mb.block();
        let done = mb.block();
        let zero = integer(mb, 0);
        mb.jump(copy, vec![zero]);
        let i = mb.enter(copy, &[WORD])[0];
        let more = compare(mb, CmpOp::UnsignedLt, i, count);
        require(mb, more, done);
        let address = slot(mb, descriptor, i);
        let arg = word(mb, address, 0);
        let value = mb.emit(OBJECT, Inst::TypeObject { descriptor: arg });
        mb.side(Inst::ArrayStore {
            array: output,
            index: i,
            value,
            element_size: 4,
        });
        next(mb, copy, i);
        mb.at(done);
        mb.ret(output);
        mb.at(other);
    }

    pub(super) fn constructor(
        self,
        resolver: &MetadataResolver<'_>,
        images: &Images<'_>,
        class: TypeHandle,
        catalog: &Catalog,
        openness: Option<u32>,
        only: Option<&[Definition]>,
    ) -> Option<Function> {
        let (mut mb, args) = MirBuilder::new(&[OBJECT, OBJECT]);
        let trap = mb.block();
        let exhausted = mb.block();
        let null = mb.block();
        let invalid = mb.block();
        let wrong_receiver = mb.block();
        let unsupported = mb.block();
        let construct = mb.block();
        let root = subject(&mut mb, args[0], class, trap);
        let array = args[1];
        require(&mut mb, array, null);
        let count = mb.emit(
            WORD,
            Inst::FieldLoad {
                base: array,
                offset: 0,
            },
        );
        let constraints: Vec<_> = images
            .images
            .iter()
            .map(|a| a.generic_param_constraints())
            .collect();
        for &def in &catalog.definitions {
            if only.is_some_and(|roots| !roots.contains(&def)) {
                continue;
            }
            let check = mb.block();
            let other = mb.block();
            let handle = def.handle()?;
            any_of(&mut mb, root, &BTreeSet::from([handle]), check, other);
            mb.at(check);
            let arity = catalog.arguments.get(&handle)?.len();
            let length = integer(&mut mb, u32::try_from(arity).ok()?);
            let correct = compare(&mut mb, CmpOp::Eq, count, length);
            require(&mut mb, correct, invalid);

            // This includes the definition itself when the input is its
            // original parameter list. Compare the ordered type objects.
            for candidate in images.handles(def)? {
                let list = catalog.arguments.get(&candidate)?;
                if list.len() != arity {
                    return None;
                }
                let different = mb.block();
                for (i, &ty) in list.iter().enumerate() {
                    let index = integer(&mut mb, i as u32);
                    let actual = argument(&mut mb, array, index);
                    let expected = type_object(&mut mb, ty);
                    let same = compare(&mut mb, CmpOp::Eq, actual, expected);
                    require(&mut mb, same, different);
                }
                let result = type_object(&mut mb, candidate);
                mb.ret(result);
                mb.at(different);
            }
            // Metadata alone cannot certify a new constrained instantiation.
            // Allow known constructions above. Never claim that a new one
            // satisfies a constraint the runtime does not check.
            let constrained = (0..arity).any(|i| {
                constraints[def.image]
                    .get(&(def.token.row() << 1, i as u32))
                    .is_some_and(|(flags, named)| flags & 0x1c != 0 || !named.is_empty())
            });
            let restricted = integer(&mut mb, u32::from(constrained));
            mb.jump(construct, vec![restricted]);
            mb.at(other);
        }
        mb.jump(wrong_receiver, vec![]);

        // Validate the whole array before placing any links in static storage.
        let restricted = mb.enter(construct, &[WORD])[0];
        let verify = mb.block();
        let verified = mb.block();
        let zero = integer(&mut mb, 0);
        mb.jump(verify, vec![zero, zero]);
        let pos = mb.enter(verify, &[WORD, WORD]);
        let i = pos[0];
        let more = compare(&mut mb, CmpOp::UnsignedLt, i, count);
        require(&mut mb, more, verified);
        let ty = argument(&mut mb, array, i);
        require(&mut mb, ty, null);
        let real = methods::instance(&mut mb, ty, class);
        require(&mut mb, real, unsupported);
        let kind = mb.emit(
            WORD,
            Inst::FieldLoad {
                base: ty,
                offset: resolver::TYPE_KIND_OFFSET,
            },
        );
        let pointer = integer(&mut mb, u32::from(resolver::POINTER_TYPE_KIND));
        let valid = compare(&mut mb, CmpOp::Ne, kind, pointer);
        require(&mut mb, valid, invalid);
        if let Some(void) = images.system("Void") {
            let forbidden = type_object(&mut mb, void.handle()?);
            let valid = compare(&mut mb, CmpOp::Ne, ty, forbidden);
            require(&mut mb, valid, invalid);
        }
        let open = if let Some(callee) = openness {
            let open = mb.emit(
                WORD,
                Inst::Call {
                    callee,
                    args: vec![ty],
                },
            );
            binary(&mut mb, BinOp::Or, pos[1], open)
        } else {
            pos[1]
        };
        let advance = plus(&mut mb, i, 1);
        mb.jump(verify, vec![advance, open]);
        mb.at(verified);
        let ready = mb.block();
        mb.branch(restricted, unsupported, ready);
        mb.at(ready);
        let record = self.find(&mut mb, root, array, count, exhausted);
        Self::write(&mut mb, record, root, array, count, pos[1], class);

        for (block, name) in [
            (wrong_receiver, "InvalidOperationException"),
            (invalid, "ArgumentException"),
            (null, "ArgumentNullException"),
            (unsupported, "NotSupportedException"),
        ] {
            mb.at(block);
            type_error(resolver, &mut mb, exhausted, name)?;
        }
        Some(finish(mb, exhausted))
    }

    /// Return a matching type immediately or position the builder at an
    /// unused record. All records of the same definition have equal arity.
    fn find(
        self,
        mb: &mut MirBuilder,
        root: ValueId,
        array: ValueId,
        count: ValueId,
        exhausted: usize,
    ) -> ValueId {
        let first = static_address(mb, self.offset);
        let end = plus(mb, first, BYTES);
        let last = plus(mb, first, BYTES - ARGS);
        let scan = mb.block();
        let existing = mb.block();
        let vacant = mb.block();
        let advance = mb.block();
        let inspect = mb.block();
        let found = mb.block();
        mb.jump(scan, vec![first]);
        let record = mb.enter(scan, &[WORD])[0];
        let room = compare(mb, CmpOp::UnsignedLe, record, last);
        require(mb, room, exhausted);
        if self.arrays {
            let header = word(mb, record, 0);
            let vector = mb.block();
            let generic = mb.block();
            mb.branch(header, vector, generic);
            mb.at(vector);
            let following = plus(mb, record, arrays::STRIDE);
            mb.jump(scan, vec![following]);
            mb.at(generic);
        }
        let owner = word(mb, record, ROOT);
        mb.branch(owner, existing, vacant);
        mb.at(existing);
        let same = compare(mb, CmpOp::Eq, owner, root);
        require(mb, same, advance);
        let zero = integer(mb, 0);
        mb.jump(inspect, vec![zero]);
        let i = mb.enter(inspect, &[WORD])[0];
        let more = compare(mb, CmpOp::UnsignedLt, i, count);
        require(mb, more, found);
        let address = slot(mb, record, i);
        let stored = word(mb, address, 0);
        let ty = argument(mb, array, i);
        let arg = reflected_descriptor(mb, ty);
        let same = compare(mb, CmpOp::Eq, stored, arg);
        require(mb, same, advance);
        next(mb, inspect, i);
        mb.at(found);
        let result = mb.emit(OBJECT, Inst::TypeObject { descriptor: record });
        mb.ret(result);

        mb.at(advance);
        let length = word(mb, record, COUNT);
        let following = slot(mb, record, length);
        mb.jump(scan, vec![following]);

        mb.at(vacant);
        // Count already equals the declaration's metadata arity.
        let limit = slot(mb, record, count);
        let fits = compare(mb, CmpOp::UnsignedLe, limit, end);
        require(mb, fits, exhausted);
        record
    }

    fn write(
        mb: &mut MirBuilder,
        record: ValueId,
        root: ValueId,
        array: ValueId,
        count: ValueId,
        open: ValueId,
        class: TypeHandle,
    ) {
        let copy = mb.block();
        let done = mb.block();
        let zero = integer(mb, 0);
        mb.jump(copy, vec![zero]);
        let i = mb.enter(copy, &[WORD])[0];
        let more = compare(mb, CmpOp::UnsignedLt, i, count);
        require(mb, more, done);
        let address = slot(mb, record, i);
        let ty = argument(mb, array, i);
        let arg = reflected_descriptor(mb, ty);
        store(mb, address, 0, arg);
        next(mb, copy, i);
        mb.at(done);
        type_header(mb, record, TYPE, class, 0);
        store(mb, record, COUNT, count);
        store(mb, record, OPEN_FLAG, open);
        store(mb, record, ROOT, root);
        let result = mb.emit(OBJECT, Inst::TypeObject { descriptor: record });
        mb.ret(result);
    }
}
