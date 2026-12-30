//! The object heap: a realm that may live in flash, and everything a program allocated.

use core::cell::Cell;

use crate::{Box, Vec};
use crate::object::Object;
use crate::value::ObjectId;

/// No RAM copy exists yet: this resident object is still being read from flash.
///
/// A sentinel rather than `Option<u32>` because it costs nothing either way here -- `u32::MAX`
/// cannot be a real slot, since a heap with that many objects has already exhausted the id space.
const NOT_PROMOTED: u32 = u32::MAX;

/// How many objects one chunk of [`Heap::program`] holds, as a power of two: an index splits into a
/// chunk and a place in it with a shift and a mask.
const CHUNK_BITS: u32 = 5;

/// Objects per chunk. A chunk is reserved whole when the first object lands in it and never grows,
/// so making an object never moves the ones already made, and the largest block the table ever asks
/// the allocator for is one chunk.
///
/// A chunk is a fixed array rather than a vector, so a place in it, masked to the chunk's size, is
/// in bounds by construction and costs no check: an id resolves with one shift, one mask, one check
/// against the directory and one against the place's generation.
const CHUNK: usize = 1 << CHUNK_BITS;

/// Every place of a chunk, as a mask with one bit for each.
const ALL_PLACES: u32 = if CHUNK == 32 { u32::MAX } else { (1 << CHUNK) - 1 };

/// The end of the list of chunks with a free place: no chunk.
const NO_CHUNK: u32 = u32::MAX;

/// One entry of the directory: a chunk, while its memory is held, and what the table knows about each
/// of its places.
///
/// What the table knows about a place outlives the chunk's memory. A chunk whose every place was freed
/// may give its memory back, and its generations stay, so an id kept from before still reaches no
/// object once the chunk holds objects again.
struct Entry {
    /// The chunk's objects; `None` while its memory is given back.
    objects: Option<Box<[Object; CHUNK]>>,
    /// One bit for each place that holds an object an id names.
    occupied: u32,
    /// One bit for each place the stress build freed and never gives out again. Always 0 outside it.
    retired: u32,
    /// The chunk listed after this one among the chunks with a free place: the lowest above it with
    /// one, or [`NO_CHUNK`].
    next_with_room: u32,
    /// Each place's generation: the high bits of the id its object gets.
    generation: [u8; CHUNK],
    /// One bit for each place the collection under way has reached. A cell, so the collector marks
    /// what an object names while it reads the object.
    marked: Cell<u32>,
    /// One bit for each reached place whose object is still to be traced: one reached while the
    /// collector's mark stack was full.
    grey: Cell<u32>,
}

impl Entry {
    /// An entry holding `objects`, every place free and in its first generation.
    fn holding(objects: Box<[Object; CHUNK]>) -> Self {
        Self {
            objects: Some(objects),
            occupied: 0,
            retired: 0,
            next_with_room: NO_CHUNK,
            generation: [0; CHUNK],
            marked: Cell::new(0),
            grey: Cell::new(0),
        }
    }

    /// Whether a place of this chunk can be given to a new object.
    fn has_room(&self) -> bool {
        self.occupied | self.retired != ALL_PLACES
    }

    /// Frees the object at `place`: the object is dropped, and the place holds no object and takes its
    /// next generation; in the stress build it is retired, never to be given out again.
    fn release(&mut self, place: usize) {
        if let Some(objects) = self.objects.as_mut() {
            objects[place] = Object::new(None);
        }
        self.occupied &= !(1 << place);
        self.generation[place] = next_generation(self.generation[place]);
        if cfg!(feature = "gc-stress") {
            self.retired |= 1 << place;
        }
    }
}

/// The generation a place takes when its object is freed: the next one, and after `u8::MAX`, 1 again.
///
/// 0 is only a place's first generation, so objects made in order in an empty table, as the realm's
/// are, have their places as their ids, and an id of a place's first generation is never given out
/// twice.
const fn next_generation(generation: u8) -> u8 {
    if generation == u8::MAX { 1 } else { generation + 1 }
}

/// The object table: `ObjectId` resolution, and the write barrier for whole objects.
///
/// See the module header. The fields are private ON PURPOSE and that is load-bearing: the only way
/// out of here with a `&mut Object` is [`Self::get_mut`], which promotes.
pub(crate) struct Heap {
    /// The realm, emitted at build time and read where it lies.
    ///
    /// **EMPTY in every configuration.** The generated realm does not live here: `Interpreter::new`
    /// allocates each of its descriptors as an ordinary program object backed by that descriptor.
    /// Only a test fills this slice ([`Self::with_resident`]), to exercise it and the promotion
    /// map. With it empty every id falls through to [`Self::program`] and this type is a plain
    /// object table.
    resident: &'static [Object],
    /// For each resident object, the [`Self::copies`] slot that has superseded it, or
    /// [`NOT_PROMOTED`].
    ///
    /// Parallel to `resident` and the same length. Empty when `resident` is.
    promoted: Vec<u32>,
    /// The RAM copies of resident objects something has written. Nothing else lives here.
    ///
    /// Addressed only through `promoted`, so it may reallocate freely: a promotion records an
    /// INDEX, never a pointer.
    copies: Vec<Object>,
    /// Everything the running program allocated, at places `resident.len()..`, in chunks of
    /// [`CHUNK`].
    ///
    /// An object's place never changes while it lives. A freed place holds an empty object that no
    /// id reaches until a new object is given the place. Only this directory of chunks grows by
    /// doubling, and it is one [`Entry`] per chunk.
    program: Vec<Entry>,
    /// How many places of [`Self::program`] hold an object.
    live: usize,
    /// The lowest chunk with a free place, or [`NO_CHUNK`]. The chunks with a free place are listed
    /// from here, through each one's `next_with_room`, in place order, so a new object takes the
    /// lowest free place of the lowest chunk with one, and a new chunk is opened only when no chunk
    /// has one.
    with_room: u32,
    /// The lowest chunk that may hold an object the collection under way recorded as still to be
    /// traced, or [`NO_CHUNK`]: where the next search for one starts.
    grey_from: Cell<u32>,
}

/// A chunk of empty objects, made in place: the slots are collected to exactly [`CHUNK`] and the
/// block is then retyped, not copied, so no chunk-sized value passes through the stack.
fn new_chunk() -> Box<[Object; CHUNK]> {
    let slots: Vec<Object> = (0..CHUNK).map(|_| Object::new(None)).collect();
    match slots.into_boxed_slice().try_into() {
        Ok(chunk) => chunk,
        Err(_) => unreachable!("a chunk is collected from exactly CHUNK slots"),
    }
}

/// [`new_chunk`], asked of the allocator in a way it can refuse: `None` where it cannot give one.
fn try_new_chunk() -> Option<Box<[Object; CHUNK]>> {
    let mut slots: Vec<Object> = Vec::new();
    slots.try_reserve_exact(CHUNK).ok()?;
    slots.extend((0..CHUNK).map(|_| Object::new(None)));
    slots.into_boxed_slice().try_into().ok()
}

impl Heap {
    /// A heap with no flash-resident realm: every object is allocated in RAM.
    ///
    /// `hint` is how many objects are expected; it sizes the directory of chunks, so that directory
    /// does not double while the realm is built. The chunks themselves are reserved one at a time,
    /// as objects arrive.
    #[must_use]
    pub(crate) fn new(hint: usize) -> Self {
        Self {
            resident: &[],
            promoted: Vec::new(),
            copies: Vec::new(),
            program: Vec::with_capacity(hint.div_ceil(CHUNK)),
            live: 0,
            with_room: NO_CHUNK,
            grey_from: Cell::new(NO_CHUNK),
        }
    }

    /// A heap whose realm is resident, holding ids `0..resident.len()`.
    ///
    /// NOTE: `promoted` is sized here and never grows, so it is the one allocation a resident realm
    /// costs -- four bytes per object, against the 128 a slot costs.
    ///
    /// # Panics
    ///
    /// Where the realm holds more objects than the object table's index range names.
    ///
    #[cfg_attr(not(test), allow(dead_code))]
    #[must_use]
    pub(crate) fn with_resident(resident: &'static [Object]) -> Self {
        assert!(
            resident.len() <= ObjectId::PLACES,
            "the realm holds more objects than the object table's index range names"
        );
        Self {
            resident,
            promoted: crate::vec![NOT_PROMOTED; resident.len()],
            copies: Vec::new(),
            program: Vec::new(),
            live: 0,
            with_room: NO_CHUNK,
            grey_from: Cell::new(NO_CHUNK),
        }
    }

    /// How many objects are addressable: the resident realm plus the program's objects that are not
    /// freed.
    ///
    /// **NOT how many objects are in RAM**, which is [`Self::ram_objects`]. Keeping the two names
    /// apart is deliberate: the whole point of a resident realm is that those two numbers differ,
    /// and a residency figure that used this one would report no saving at all.
    #[must_use]
    pub(crate) fn len(&self) -> usize {
        self.resident.len() + self.live
    }

    /// How many objects the realm holds in flash. Zero until the tables exist.
    #[must_use]
    pub(crate) fn resident_len(&self) -> usize {
        self.resident.len()
    }

    /// How many resident objects have been promoted -- the number the mutation census prices.
    #[must_use]
    pub(crate) fn promoted_len(&self) -> usize {
        self.copies.len()
    }

    /// How many `Object` structs are actually in RAM: the promoted copies and the program's own.
    #[must_use]
    pub(crate) fn ram_objects(&self) -> usize {
        self.copies.len() + self.live
    }

    /// The bytes the RAM-side object tables have RESERVED, which is what the allocator was made to
    /// hand over. Capacity rather than length, for the reason
    /// [`Object::property_store_bytes`] gives.
    #[must_use]
    pub(crate) fn ram_table_bytes(&self) -> usize {
        let chunks = self.program.iter().filter(|entry| entry.objects.is_some()).count();
        (self.copies.capacity() + chunks * CHUNK) * core::mem::size_of::<Object>()
            + self.program.capacity() * core::mem::size_of::<Entry>()
            + self.promoted.capacity() * core::mem::size_of::<u32>()
    }

    /// Whether this id is still being read from flash. False for a program object, false for a
    /// resident object that has been promoted, and false for an id that names no object.
    ///
    /// The whole id is compared, its generation included, as in [`Self::is_realm`].
    #[cfg_attr(not(test), allow(dead_code))]
    #[must_use]
    pub(crate) fn is_resident(&self, id: ObjectId) -> bool {
        let index = id.0 as usize;
        index < self.resident.len() && self.promoted[index] == NOT_PROMOTED
    }

    /// Whether this id belongs to the realm rather than to the running program.
    ///
    /// A range check, for the reason `realm_boundary` is an index rather than a flag on every
    /// object: the realm is built first and the id space is ordered, so the question is a
    /// comparison. It compares the whole id, its generation included: a realm object has only its
    /// place's first generation, so an id of a realm object's place in any other generation names
    /// no object, the realm's or another.
    #[must_use]
    pub(crate) fn is_realm(&self, id: ObjectId) -> bool {
        (id.0 as usize) < self.resident.len()
    }

    /// Gives `object` a place and answers its id: the lowest free place of the lowest chunk with
    /// one, or the first place of a new chunk where no chunk has a free place.
    ///
    /// # Panics
    ///
    /// Where the object table's index range is full.
    pub(crate) fn allocate(&mut self, object: Object) -> ObjectId {
        if self.with_room == NO_CHUNK {
            let chunk = self.program.len();
            assert!(self.can_open(chunk), "the object table's index range is full");
            self.program.push(Entry::holding(new_chunk()));
            self.with_room = chunk as u32;
        }
        let entry = &mut self.program[self.with_room as usize];
        if entry.objects.is_none() {
            entry.objects = Some(new_chunk());
        }
        self.place(object)
    }

    /// [`Self::allocate`], asked of the allocator in a way it can refuse: `None`, with the table as
    /// it was, where it cannot give the chunk the object needs or the directory's room for it, or
    /// where the object table's index range is full.
    pub(crate) fn try_allocate(&mut self, object: Object) -> Option<ObjectId> {
        if self.with_room == NO_CHUNK {
            let chunk = self.program.len();
            if !self.can_open(chunk) {
                return None;
            }
            let objects = try_new_chunk()?;
            self.program.try_reserve(1).ok()?;
            self.program.push(Entry::holding(objects));
            self.with_room = chunk as u32;
        }
        let entry = &mut self.program[self.with_room as usize];
        if entry.objects.is_none() {
            entry.objects = Some(try_new_chunk()?);
        }
        Some(self.place(object))
    }

    /// Whether chunk `chunk` can be opened: whether every place in it can be named by an id.
    fn can_open(&self, chunk: usize) -> bool {
        self.resident.len() + (chunk + 1) * CHUNK <= ObjectId::PLACES
    }

    /// The bytes [`Self::try_allocate`] asks the allocator for: none while the lowest chunk with a
    /// free place holds its memory, a chunk where that chunk gave its memory back, and a chunk and
    /// the directory's growth where no chunk has a free place.
    pub(crate) fn growth_for_next(&self) -> usize {
        let chunk_bytes = CHUNK * core::mem::size_of::<Object>();
        if self.with_room != NO_CHUNK {
            return if self.program[self.with_room as usize].objects.is_some() { 0 } else { chunk_bytes };
        }
        let directory = crate::object::growth_bytes(
            self.program.len(),
            self.program.capacity(),
            1,
            core::mem::size_of::<Entry>(),
        );
        chunk_bytes.saturating_add(directory)
    }

    /// Puts `object` in the lowest free place of the lowest chunk with one, which holds its memory.
    fn place(&mut self, object: Object) -> ObjectId {
        let chunk = self.with_room as usize;
        let entry = &mut self.program[chunk];
        let place = (!(entry.occupied | entry.retired)).trailing_zeros() as usize;
        match entry.objects.as_mut() {
            Some(objects) => objects[place] = object,
            None => unreachable!("a chunk is given its memory before any place in it"),
        }
        entry.occupied |= 1 << place;
        if !entry.has_room() {
            self.with_room = entry.next_with_room;
            entry.next_with_room = NO_CHUNK;
        }
        self.live += 1;
        ObjectId::at(self.resident.len() + chunk * CHUNK + place, entry.generation[place])
    }

    /// Frees the object `id` names: the object is dropped, its place takes its next generation, and
    /// the place can be given to another object, under another id. `id`, and every copy of it, then
    /// reaches no object until the place's generation comes round to `id`'s again, `u8::MAX` objects
    /// later ([`ObjectId`] says how); an id of a place's first generation never does.
    ///
    /// In the stress build the place is never given out again, so its generation never comes round,
    /// and a copy of `id` reaches no object at any use.
    ///
    /// # Panics
    ///
    /// Where `id` names no object of the program: a resident realm object lives as long as the
    /// table, and an object is freed once.
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn free(&mut self, id: ObjectId) {
        let (chunk, place) = self.locate(id);
        let entry = &mut self.program[chunk];
        let had_room = entry.has_room();
        entry.release(place);
        let gained_room = !had_room && entry.has_room();
        self.live -= 1;
        if gained_room {
            self.list_with_room(chunk);
        }
    }

    /// Lists chunk `chunk`, which has just gained a free place and holds its memory, among the chunks
    /// with a free place, where the list's order puts it: after every listed chunk below it that
    /// holds its memory, and before every other.
    fn list_with_room(&mut self, chunk: usize) {
        let mut below = NO_CHUNK;
        let mut above = self.with_room;
        while above != NO_CHUNK && (above as usize) < chunk && self.program[above as usize].objects.is_some() {
            below = above;
            above = self.program[above as usize].next_with_room;
        }
        self.program[chunk].next_with_room = above;
        if below == NO_CHUNK {
            self.with_room = chunk as u32;
        } else {
            self.program[below as usize].next_with_room = chunk as u32;
        }
    }

    /// Marks the object `id` names as reached by the collection under way, and answers whether it
    /// had not been reached before. A resident realm object is never marked: the collector traces
    /// every one as a root.
    ///
    /// # Panics
    ///
    /// Where `id` names no object, as [`Self::get`].
    pub(crate) fn try_mark(&self, id: ObjectId) -> bool {
        if self.is_realm(id) {
            return false;
        }
        let (chunk, place) = self.locate(id);
        let marked = &self.program[chunk].marked;
        let bit = 1 << place;
        if marked.get() & bit != 0 {
            return false;
        }
        marked.set(marked.get() | bit);
        true
    }

    /// Records that the reached object `id` names is still to be traced: the collector's mark stack
    /// had no room for it. A resident realm object is traced as a root, and never recorded.
    ///
    /// # Panics
    ///
    /// Where `id` names no object, as [`Self::get`].
    pub(crate) fn set_grey(&self, id: ObjectId) {
        if self.is_realm(id) {
            return;
        }
        let (chunk, place) = self.locate(id);
        let grey = &self.program[chunk].grey;
        grey.set(grey.get() | 1 << place);
        if (chunk as u32) < self.grey_from.get() {
            self.grey_from.set(chunk as u32);
        }
    }

    /// A reached object still to be traced, taken off that record; `None` when there is none.
    ///
    /// The search starts at the lowest chunk an object was recorded in since the last search ended,
    /// so a collection's searches together read each chunk's record about once, however many objects
    /// its mark stack had no room for.
    pub(crate) fn take_grey(&self) -> Option<ObjectId> {
        let from = self.grey_from.get() as usize;
        let found = self.program.iter().enumerate().skip(from).find(|(_, entry)| entry.grey.get() != 0);
        let Some((chunk, entry)) = found else {
            self.grey_from.set(NO_CHUNK);
            return None;
        };
        self.grey_from.set(chunk as u32);
        let grey = entry.grey.get();
        let place = grey.trailing_zeros() as usize;
        entry.grey.set(grey & (grey - 1));
        Some(ObjectId::at(self.resident.len() + chunk * CHUNK + place, entry.generation[place]))
    }

    /// Frees every object of the program that the collection did not reach, except those whose
    /// places are below `keep_below` (the realm's), and clears every mark for the next collection;
    /// answers how many it freed. Each object is freed as [`Self::free`] frees one.
    ///
    /// Then a chunk left with no object gives its memory back to the allocator, except one, kept
    /// for the next objects made (in the stress build, a chunk whose every place was freed gives its
    /// memory back too, since none of its places is given out again); and the chunks with a free place
    /// are listed so that a new object takes the lowest free place of a chunk that holds its memory,
    /// before any chunk that does not.
    pub(crate) fn sweep(&mut self, keep_below: usize) -> usize {
        let resident = self.resident.len();
        let mut freed = 0;
        for (chunk, entry) in self.program.iter_mut().enumerate() {
            let mut dying = entry.occupied & !entry.marked.replace(0);
            entry.grey.set(0);
            while dying != 0 {
                let place = dying.trailing_zeros() as usize;
                dying &= dying - 1;
                if resident + chunk * CHUNK + place < keep_below {
                    continue;
                }
                entry.release(place);
                freed += 1;
            }
        }
        self.grey_from.set(NO_CHUNK);
        self.live -= freed;
        self.relist_chunks_with_room();
        freed
    }

    /// Gives back the memory of every chunk with no object, but one with a free place, and lists the
    /// chunks with a free place: those holding their memory first, each group in place order.
    fn relist_chunks_with_room(&mut self) {
        let mut kept_one = false;
        for entry in &mut self.program {
            if entry.occupied != 0 || entry.objects.is_none() {
                continue;
            }
            if entry.has_room() && !kept_one {
                kept_one = true;
            } else {
                entry.objects = None;
            }
        }
        self.with_room = NO_CHUNK;
        for holding in [false, true] {
            for chunk in (0..self.program.len()).rev() {
                let entry = &mut self.program[chunk];
                if entry.has_room() && entry.objects.is_some() == holding {
                    entry.next_with_room = self.with_room;
                    self.with_room = chunk as u32;
                } else if !entry.has_room() {
                    entry.next_with_room = NO_CHUNK;
                }
            }
        }
    }

    /// The chunk and the place of the program object `id` names.
    ///
    /// # Panics
    ///
    /// Where `id` names no object of the program: a place past the directory, a place that holds no
    /// object, or one whose generation is not the id's.
    fn locate(&self, id: ObjectId) -> (usize, usize) {
        let index = id.place().wrapping_sub(self.resident.len());
        let (chunk, place) = (index >> CHUNK_BITS, index & (CHUNK - 1));
        let named = id.place() >= self.resident.len()
            && self.program.get(chunk).is_some_and(|entry| {
                entry.occupied & (1 << place) != 0 && entry.generation[place] == id.generation()
            });
        assert!(named, "no object has the id {}", id.0);
        (chunk, place)
    }

    /// Reading. Incapable of promoting anything, on either side of the split.
    ///
    /// # Panics
    ///
    /// Where `id` names no object: past the last place made, a freed place, or a place whose
    /// generation has moved on since the id was given out.
    #[must_use]
    pub(crate) fn get(&self, id: ObjectId) -> &Object {
        let index = id.place();
        if index < self.resident.len() {
            assert!(id.generation() == 0, "no object has the id {}", id.0);
            let slot = self.promoted[index];
            return if slot == NOT_PROMOTED {
                &self.resident[index]
            } else {
                &self.copies[slot as usize]
            };
        }
        let (chunk, place) = self.locate(id);
        match &self.program[chunk].objects {
            Some(objects) => &objects[place],
            None => unreachable!("a chunk holding an object holds its memory"),
        }
    }

    /// Writing, and **the only way to obtain a `&mut Object` in the engine.**
    ///
    /// A resident object is copied into RAM here, once, and every later write finds the copy. See
    /// the module header for why the barrier is one object-level promotion rather than a wrapper
    /// around each of the twenty slots.
    ///
    /// # Panics
    ///
    /// Where `id` names no object, as [`Self::get`].
    pub(crate) fn get_mut(&mut self, id: ObjectId) -> &mut Object {
        let index = id.place();
        if index < self.resident.len() {
            assert!(id.generation() == 0, "no object has the id {}", id.0);
            let mut slot = self.promoted[index];
            if slot == NOT_PROMOTED {
                self.copies.push(self.resident[index].clone());
                slot = (self.copies.len() - 1) as u32;
                self.promoted[index] = slot;
            }
            return &mut self.copies[slot as usize];
        }
        let (chunk, place) = self.locate(id);
        match &mut self.program[chunk].objects {
            Some(objects) => &mut objects[place],
            None => unreachable!("a chunk holding an object holds its memory"),
        }
    }

    /// The program's objects, in place order: each occupied place of each chunk.
    fn program_objects(&self) -> impl Iterator<Item = &Object> {
        self.program.iter().flat_map(|entry| {
            let occupied = entry.occupied;
            entry
                .objects
                .iter()
                .flat_map(move |objects| (0..CHUNK).filter(move |place| occupied & (1 << place) != 0).map(move |place| &objects[place]))
        })
    }

    /// Every addressable object, resolving each id the way [`Self::get`] would: the resident realm's
    /// in id order, then the program's in place order. Place order is id order only until a place is
    /// given out again, since an id carries its place's generation in its high bits.
    ///
    /// Used by the residency census, which must see the EFFECTIVE object for each id: a promoted
    /// realm object's copy is what costs RAM, and its flash original costs none.
    pub(crate) fn iter(&self) -> impl Iterator<Item = &Object> {
        (0..self.resident.len())
            .map(move |index| {
                let slot = self.promoted[index];
                if slot == NOT_PROMOTED {
                    &self.resident[index]
                } else {
                    &self.copies[slot as usize]
                }
            })
            .chain(self.program_objects())
    }

    /// Every object that is in RAM, which is what a residency figure counts.
    ///
    /// NOTE: distinct from [`Self::iter`], and the distinction is the measurement -- `iter` walks all
    /// 462 objects whether they are resident or not, and this walks only what was paid for.
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn iter_ram(&self) -> impl Iterator<Item = &Object> {
        self.copies.iter().chain(self.program_objects())
    }

    /// Moves a realm that is entirely in RAM into leaked memory, and reopens this heap on top of it
    /// with **every id preserved**.
    ///
    /// # A TEST INSTRUMENT, AND IT DOES NOT MEASURE THE BYTE SAVING
    ///
    /// Leaking at run time does not put anything in flash: the objects are still in RAM, merely
    /// unreachable and unfreed. **So this proves the ADDRESSING and the BARRIER against the real
    /// 462-object realm, and says nothing about residency.** The bytes need the build-time tables,
    /// and a figure taken here would describe the instrument rather than the design.
    ///
    /// What it buys is the thing unit fixtures cannot. With no tables yet, `resident` is empty in
    /// every build anyone makes, so the promoting arm of [`Self::get_mut`] would otherwise be
    /// exercised only by two-object fixtures -- a guard running in no build anyone makes, with a
    /// silent-wrong-answer failure behind it. This runs REAL JavaScript through the resident path.
    ///
    /// **Ids are preserved because `program[i]` had id `i`** -- true only while `resident` is empty,
    /// which is asserted rather than assumed. Everything outside the heap that holds an `ObjectId`
    /// (the intrinsics table, every property value, the global scope) therefore needs no rewriting,
    /// and an id space that shifted here would silently alias one object onto another.
    ///
    /// **BOTH HALVES MUST BE LEAKED, BECAUSE A STRUCT IN FLASH WITH A `Vec` HANGING OFF IT IS TWO
    /// ALLOCATIONS** -- and where the struct lives says nothing about where the other one does.
    /// Leaking only the `Vec<Object>` leaves the whole property-store figure unmoved, and property
    /// stores are the dominant cause of the realm's size.
    /// See [`Object::make_stores_static_for_test`].
    #[cfg(test)]
    pub(crate) fn make_resident_by_leaking(&mut self) {
        assert!(self.resident.is_empty(), "the realm is already resident");
        assert!(self.copies.is_empty(), "there is nothing to promote from yet");
        let made = self.live;
        let dense = self.program.iter().enumerate().all(|(chunk, entry)| {
            let held = made.saturating_sub(chunk * CHUNK).min(CHUNK);
            let expected = if held == CHUNK { ALL_PLACES } else { (1u32 << held) - 1 };
            entry.occupied == expected && entry.generation.iter().all(|generation| *generation == 0)
        });
        assert!(dense, "a realm with a freed place cannot be made resident with its ids kept");
        let entries = core::mem::take(&mut self.program);
        let mut objects: Vec<Object> = entries
            .into_iter()
            .filter_map(|entry| entry.objects)
            .flat_map(|chunk| chunk.into_iter())
            .take(made)
            .collect();
        let count = objects.len();
        for object in &mut objects {
            object.make_stores_static_for_test();
        }
        let leaked: &'static [Object] = crate::Box::leak(objects.into_boxed_slice());
        *self = Self::with_resident(leaked);
        assert_eq!(self.len(), count, "an id was lost or invented");
        assert_eq!(self.ram_objects(), 0, "the realm is still in RAM");
    }
}

#[cfg(test)]
mod the_table_grows_a_chunk_at_a_time {
    use super::*;

    /// An object that says which id it was made for, through its prototype slot.
    fn tagged(index: usize) -> Object {
        Object::new(Some(ObjectId(index as u32)))
    }

    fn heap_of(count: usize) -> Heap {
        let mut heap = Heap::new(0);
        for index in 0..count {
            assert_eq!(heap.allocate(tagged(index)), ObjectId(index as u32), "ids are dense");
        }
        heap
    }

    /// **An object stays where it was made**, however many are made after it: the table never
    /// copies the objects it holds into a larger block.
    #[test]
    fn an_object_never_moves_once_it_is_made() {
        let mut heap = Heap::new(0);
        heap.allocate(tagged(0));
        let first = core::ptr::from_ref(heap.get(ObjectId(0)));
        for index in 1..CHUNK {
            heap.allocate(tagged(index));
        }
        let end_of_first_chunk = core::ptr::from_ref(heap.get(ObjectId(CHUNK as u32 - 1)));
        for index in CHUNK..10 * CHUNK + 3 {
            heap.allocate(tagged(index));
        }
        assert_eq!(core::ptr::from_ref(heap.get(ObjectId(0))), first, "the first object moved");
        assert_eq!(
            core::ptr::from_ref(heap.get(ObjectId(CHUNK as u32 - 1))),
            end_of_first_chunk,
            "the first chunk's last object moved"
        );
    }

    /// Every id finds the object made for it, on both sides of every chunk boundary.
    #[test]
    fn every_id_finds_its_own_object_across_chunk_boundaries() {
        let count = 4 * CHUNK + 1;
        let heap = heap_of(count);
        assert_eq!(heap.len(), count);
        assert_eq!(heap.ram_objects(), count);
        for index in 0..count {
            let id = ObjectId(index as u32);
            assert_eq!(heap.get(id).prototype, Some(id), "id {index}");
        }
        let walked: Vec<_> = heap.iter().map(|object| object.prototype).collect();
        let made: Vec<_> = (0..count).map(|index| Some(ObjectId(index as u32))).collect();
        assert_eq!(walked, made, "iteration is in place order, which is id order while no place was given out again");
    }

    /// A write through the last id of one chunk and the first of the next lands on that object and
    /// no other.
    #[test]
    fn a_write_at_a_chunk_boundary_sticks_to_its_own_object() {
        let mut heap = heap_of(2 * CHUNK + 1);
        let (last, next) = (ObjectId(CHUNK as u32 - 1), ObjectId(CHUNK as u32));
        heap.get_mut(last).extensible = false;
        assert!(!heap.get(last).extensible);
        assert!(heap.get(next).extensible, "the write reached the next chunk");
        assert!(heap.get(ObjectId(CHUNK as u32 - 2)).extensible, "the write reached a neighbor");
        heap.get_mut(next).is_array = true;
        assert!(heap.get(next).is_array);
        assert!(!heap.get(last).is_array, "the write through the next chunk reached the last one");
        assert!(!heap.get(ObjectId(0)).is_array, "the write reached the first chunk's first place");
        assert!(!heap.get(ObjectId(CHUNK as u32 + 1)).is_array, "the write reached a neighbor");
    }

    /// An id past the last object made reaches no object: the empty places of the last chunk are
    /// not objects.
    #[test]
    #[should_panic(expected = "no object has the id")]
    fn an_id_past_the_last_object_made_is_refused_when_read() {
        let heap = heap_of(1);
        let _ = heap.get(ObjectId(1));
    }

    #[test]
    #[should_panic(expected = "no object has the id")]
    fn an_id_past_the_last_object_made_is_refused_when_written() {
        let mut heap = heap_of(1);
        heap.get_mut(ObjectId(1)).extensible = false;
    }

    /// Every chunk is reserved at exactly [`CHUNK`] objects, and the bytes the table reports are those
    /// chunks plus the directory.
    #[test]
    fn every_chunk_is_reserved_at_one_chunk_and_the_table_reports_what_it_reserved() {
        let heap = heap_of(5 * CHUNK + 3);
        assert_eq!(heap.program.len(), 6, "one chunk per CHUNK objects begun");
        assert_eq!(
            heap.ram_table_bytes(),
            6 * CHUNK * core::mem::size_of::<Object>()
                + heap.program.capacity() * core::mem::size_of::<Entry>(),
        );
    }

    /// The empty objects that fill a chunk's unused places are not objects of the program: no id
    /// reaches them, and nothing that walks the table sees them.
    #[test]
    fn a_chunks_unused_places_are_not_objects() {
        let heap = heap_of(CHUNK + 1);
        assert_eq!(heap.len(), CHUNK + 1);
        assert_eq!(heap.iter().count(), CHUNK + 1, "a walk saw an unused place");
        assert_eq!(heap.iter_ram().count(), CHUNK + 1, "a RAM walk saw an unused place");
    }

    /// The directory is the table's one block that is not a chunk: one entry per chunk, so it is
    /// smaller than a chunk until the table has more chunks than a chunk has bytes per entry, and
    /// only then do the objects' storage and the largest block part company.
    #[test]
    fn the_directory_is_smaller_than_a_chunk_until_it_holds_a_chunks_worth_of_entries() {
        let chunk_bytes = CHUNK * core::mem::size_of::<Object>();
        let entry_bytes = core::mem::size_of::<Entry>();
        let chunks_before_it_outgrows_one = chunk_bytes / entry_bytes;
        let below = Heap::new((chunks_before_it_outgrows_one - 1) * CHUNK);
        assert!(below.program.capacity() * entry_bytes <= chunk_bytes, "the directory outgrew a chunk early");
        let above = Heap::new((chunks_before_it_outgrows_one + 1) * CHUNK);
        assert!(
            above.program.capacity() * entry_bytes > chunk_bytes,
            "past {chunks_before_it_outgrows_one} chunks the directory is the largest block, and the claim about chunks no longer bounds it"
        );
    }

    /// The hint sizes the directory so building a realm does not double it; it reserves no chunk.
    #[test]
    fn the_hint_reserves_the_directory_and_no_chunk() {
        let heap = Heap::new(512);
        assert!(heap.program.capacity() >= 512 / CHUNK);
        assert_eq!(heap.len(), 0);
        let directory = heap.program.capacity() * core::mem::size_of::<Entry>();
        assert_eq!(heap.ram_table_bytes(), directory, "the hint reserved a chunk");
    }
}

#[cfg(test)]
mod the_table_reuses_its_places {
    use super::*;

    /// An object that says which object it was made as, through its prototype slot.
    fn tagged(index: usize) -> Object {
        Object::new(Some(ObjectId(index as u32)))
    }

    /// The place an id names: its low 24 bits. The bits above them are the place's generation.
    fn place_of(id: ObjectId) -> u32 {
        id.0 & 0x00FF_FFFF
    }

    fn heap_of(count: usize) -> (Heap, Vec<ObjectId>) {
        let mut heap = Heap::new(0);
        let ids = (0..count).map(|index| heap.allocate(tagged(index))).collect();
        (heap, ids)
    }

    /// Objects made in order in an empty table get their places as their ids, 0, 1, 2 and so on:
    /// the realm's generated tables write the ids of its objects as those numbers.
    #[test]
    fn objects_made_in_order_in_an_empty_table_get_their_places_as_ids() {
        let (_, ids) = heap_of(3 * CHUNK + 1);
        let expected: Vec<_> = (0..3 * CHUNK as u32 + 1).map(ObjectId).collect();
        assert_eq!(ids, expected);
    }

    /// A freed place is given to the next object made, under an id that is not the freed object's.
    #[cfg(not(feature = "gc-stress"))]
    #[test]
    fn a_freed_place_is_given_to_the_next_object_under_a_new_id() {
        let (mut heap, ids) = heap_of(3 * CHUNK);
        let freed = ids[CHUNK + 5];
        heap.free(freed);
        let made = heap.allocate(tagged(999));
        assert_eq!(place_of(made), place_of(freed), "the freed place was not given out again");
        assert_ne!(made, freed, "the new object took the freed object's id");
        assert_eq!(heap.get(made).prototype, Some(ObjectId(999)));
        assert_eq!(heap.iter().count(), 3 * CHUNK, "a walk of the table counts the freed object");
    }

    /// Freeing one object leaves every other object under its id, and a walk of the table skips the
    /// freed place.
    #[test]
    fn freeing_one_object_leaves_every_other_under_its_own_id() {
        let (mut heap, ids) = heap_of(2 * CHUNK);
        heap.free(ids[CHUNK]);
        for (index, id) in ids.iter().enumerate() {
            if index != CHUNK {
                assert_eq!(heap.get(*id).prototype, Some(ObjectId(index as u32)), "id {index}");
            }
        }
        let walked: Vec<_> = heap.iter().map(|object| object.prototype).collect();
        let kept: Vec<_> =
            (0..2 * CHUNK).filter(|index| *index != CHUNK).map(|index| Some(ObjectId(index as u32))).collect();
        assert_eq!(walked, kept, "a walk of the table saw the freed place");
    }

    /// A walk of the table goes in place order, which is not id order once a place is given out
    /// again: the object made in a freed place is in a later generation of it, and so has the larger
    /// id.
    #[cfg(not(feature = "gc-stress"))]
    #[test]
    fn a_walk_of_the_table_goes_in_place_order() {
        let (mut heap, ids) = heap_of(3);
        heap.free(ids[0]);
        let made = heap.allocate(tagged(9));
        assert_eq!(place_of(made), 0, "the freed place was not given out again");
        assert!(made > ids[2], "the object made in the freed place does not have the larger id");
        let walked: Vec<_> = heap.iter().map(|object| object.prototype).collect();
        let by_place = [Some(ObjectId(9)), Some(ObjectId(1)), Some(ObjectId(2))];
        assert_eq!(walked, by_place, "the walk is not in place order");
    }

    /// An id kept after its object was freed reaches no object.
    #[test]
    #[should_panic(expected = "no object has the id")]
    fn an_id_kept_past_its_object_is_refused_when_read() {
        let (mut heap, ids) = heap_of(CHUNK);
        heap.free(ids[3]);
        let _ = heap.get(ids[3]);
    }

    /// Nor does it reach the object later made in its place.
    #[test]
    #[should_panic(expected = "no object has the id")]
    fn an_id_kept_past_its_object_is_refused_when_its_place_holds_another() {
        let (mut heap, ids) = heap_of(CHUNK);
        heap.free(ids[3]);
        let _ = heap.allocate(tagged(7));
        heap.get_mut(ids[3]).extensible = false;
    }

    /// An object is freed once.
    #[test]
    #[should_panic(expected = "no object has the id")]
    fn an_object_is_freed_once() {
        let (mut heap, ids) = heap_of(CHUNK);
        heap.free(ids[3]);
        heap.free(ids[3]);
    }

    /// A freed place is given out before any new chunk is opened, and asks the allocator for
    /// nothing: the table does not grow while it has a place to give. The lowest chunk with a free
    /// place gives first, though its place was freed before the other's.
    #[cfg(not(feature = "gc-stress"))]
    #[test]
    fn a_freed_place_is_given_out_before_a_new_chunk_is_opened() {
        let (mut heap, ids) = heap_of(2 * CHUNK);
        heap.free(ids[4]);
        heap.free(ids[CHUNK + 9]);
        assert_eq!(heap.growth_for_next(), 0, "a freed place needs no new room");
        let first = heap.allocate(tagged(100));
        let second = heap.allocate(tagged(101));
        assert_eq!(heap.program.len(), 2, "a chunk was opened while a freed place was free");
        assert_eq!(
            [place_of(first), place_of(second)],
            [4, CHUNK as u32 + 9],
            "the lowest chunk with a free place did not give first"
        );
        assert_ne!(heap.growth_for_next(), 0, "with every place held, the next object needs a chunk");
    }

    /// A new object takes the lowest free place of the lowest chunk with one, whatever order the
    /// places were freed in.
    #[cfg(not(feature = "gc-stress"))]
    #[test]
    fn a_new_object_takes_the_lowest_free_place_whatever_order_the_places_were_freed_in() {
        let (mut heap, ids) = heap_of(4 * CHUNK);
        for index in [2 * CHUNK + 1, 7, 3 * CHUNK + 30, CHUNK + 2, 5] {
            heap.free(ids[index]);
        }
        let given: Vec<_> = (0..5).map(|turn| place_of(heap.allocate(tagged(200 + turn)))).collect();
        let lowest_first = [5, 7, CHUNK as u32 + 2, 2 * CHUNK as u32 + 1, 3 * CHUNK as u32 + 30];
        assert_eq!(given, lowest_first, "a new object did not take the lowest free place");
        assert_eq!(heap.program.len(), 4, "a chunk was opened while a freed place was free");
    }

    /// A place's generation runs from 1 to 255 and then from 1 again: never back to 0, which is only
    /// a place's first generation.
    #[test]
    fn a_places_generation_never_comes_back_to_its_first() {
        assert_eq!(next_generation(0), 1);
        assert_eq!(next_generation(254), 255);
        assert_eq!(next_generation(255), 1);
        let mut generation = 0;
        for _ in 0..600 {
            generation = next_generation(generation);
            assert_ne!(generation, 0);
        }
    }

    /// An id kept past its object names none of the objects made in its place after it until the
    /// place's generation comes round to the id's, `u8::MAX` objects later, and the object made then
    /// gets the kept id: how far the check reaches, as `ObjectId`'s doc states it. An id of the
    /// place's first generation is never given out again.
    #[cfg(not(feature = "gc-stress"))]
    #[test]
    fn a_kept_id_names_no_later_object_until_its_places_generation_comes_round() {
        let (mut heap, ids) = heap_of(CHUNK);
        let first = ids[3];
        heap.free(first);
        let kept = heap.allocate(tagged(500));
        assert_eq!(place_of(kept), place_of(first), "the freed place was not given out again");
        heap.free(kept);
        for later in 1..u8::MAX {
            let made = heap.allocate(tagged(600));
            assert_ne!(made, kept, "the kept id was given out again {later} objects later");
            assert_ne!(made, first, "an id of the place's first generation was given out again");
            heap.free(made);
        }
        let made = heap.allocate(tagged(700));
        assert_eq!(made, kept, "the place's generation did not come round to the kept id's");
    }

    /// A place past the object table's index range has no id: asking for one stops the engine, where
    /// the place's high bits would have been taken for a generation, naming another place.
    #[test]
    #[should_panic(expected = "a place past the object table's index range has no id")]
    fn a_place_past_the_index_range_has_no_id() {
        let _ = ObjectId::at(ObjectId::PLACES, 0);
    }

    /// An id outside the object table's index range, or a place's id in the wrong generation, names
    /// no object.
    #[test]
    #[should_panic(expected = "no object has the id")]
    fn an_id_of_a_live_place_in_another_generation_is_refused() {
        let (heap, ids) = heap_of(CHUNK);
        let other = ObjectId::at(ids[5].place(), 7);
        let _ = heap.get(other);
    }

    /// In the stress build a freed place is never given out again, so the next object goes to a
    /// place no object has had.
    #[cfg(feature = "gc-stress")]
    #[test]
    fn in_the_stress_build_a_freed_place_is_never_given_out_again() {
        let (mut heap, ids) = heap_of(CHUNK);
        heap.free(ids[3]);
        let made = heap.allocate(tagged(100));
        assert_eq!(place_of(made), CHUNK as u32, "the stress build gave a freed place out again");
        assert_eq!(heap.program.len(), 2);
    }
}

#[cfg(test)]
mod a_sweep_frees_what_no_collection_reached {
    use super::*;

    /// An object that says which object it was made as, through its prototype slot.
    fn tagged(index: usize) -> Object {
        Object::new(Some(ObjectId(index as u32)))
    }

    /// The place an id names: its low 24 bits. The bits above them are the place's generation.
    fn place_of(id: ObjectId) -> u32 {
        id.0 & 0x00FF_FFFF
    }

    fn heap_of(count: usize) -> (Heap, Vec<ObjectId>) {
        let mut heap = Heap::new(0);
        let ids = (0..count).map(|index| heap.allocate(tagged(index))).collect();
        (heap, ids)
    }

    /// Marks the objects at `indexes` of `ids` as reached, as a collection would.
    fn reach(heap: &Heap, ids: &[ObjectId], indexes: impl IntoIterator<Item = usize>) {
        for index in indexes {
            assert!(heap.try_mark(ids[index]), "object {index} was reached twice");
        }
    }

    /// Which chunks hold their memory.
    fn held(heap: &Heap) -> Vec<bool> {
        heap.program.iter().map(|entry| entry.objects.is_some()).collect()
    }

    /// A sweep frees exactly the objects the collection did not reach, each reached one keeps its id
    /// and what it holds, and the marks are cleared for the next collection.
    #[test]
    fn a_sweep_frees_what_was_not_reached_and_keeps_what_was() {
        let (mut heap, ids) = heap_of(3 * CHUNK);
        let kept = [0, 5, CHUNK + 1, 2 * CHUNK + 31];
        reach(&heap, &ids, kept);
        assert_eq!(heap.sweep(0), 3 * CHUNK - kept.len(), "the sweep freed the wrong number of objects");
        assert_eq!(heap.len(), kept.len());
        for index in kept {
            assert_eq!(heap.get(ids[index]).prototype, Some(ObjectId(index as u32)), "object {index}");
        }
        assert_eq!(heap.sweep(0), kept.len(), "a mark outlived its collection");
        assert_eq!(heap.len(), 0);
    }

    /// An id the sweep freed names no object.
    #[test]
    #[should_panic(expected = "no object has the id")]
    fn an_id_the_sweep_freed_names_no_object() {
        let (mut heap, ids) = heap_of(CHUNK);
        reach(&heap, &ids, [0]);
        heap.sweep(0);
        let _ = heap.get(ids[1]);
    }

    /// Nothing below `keep_below` is freed, reached or not: the realm's objects.
    #[test]
    fn a_sweep_frees_nothing_below_its_bound() {
        let (mut heap, ids) = heap_of(2 * CHUNK);
        assert_eq!(heap.sweep(CHUNK + 3), CHUNK - 3);
        for (index, id) in ids.iter().enumerate().take(CHUNK + 3) {
            assert_eq!(heap.get(*id).prototype, Some(ObjectId(index as u32)), "object {index}");
        }
    }

    /// A table whose chunk 0 is empty and kept, as the one empty chunk kept for the next objects;
    /// whose chunk 1 is empty and gave its memory back; and whose chunk 2 holds all its objects but
    /// the one at its place 7.
    #[cfg(not(feature = "gc-stress"))]
    fn a_table_with_a_given_back_chunk_below_a_held_one() -> Heap {
        let (mut heap, ids) = heap_of(3 * CHUNK);
        reach(&heap, &ids, (2 * CHUNK..3 * CHUNK).filter(|index| *index != 2 * CHUNK + 7));
        heap.sweep(0);
        assert_eq!(held(&heap), [true, false, true], "the sweep kept the wrong chunks' memory");
        heap
    }

    /// Once the kept empty chunk is full, a new object takes the free place of a chunk that holds its
    /// memory, though a chunk below it with free places gave its memory back, and asks the allocator
    /// for nothing.
    #[cfg(not(feature = "gc-stress"))]
    #[test]
    fn a_held_chunks_free_place_is_given_before_a_chunk_that_gave_its_memory_back() {
        let mut heap = a_table_with_a_given_back_chunk_below_a_held_one();
        let first: Vec<_> = (0..CHUNK).map(|turn| place_of(heap.allocate(tagged(100 + turn)))).collect();
        assert_eq!(first, (0..CHUNK as u32).collect::<Vec<_>>(), "the kept empty chunk did not give first");
        assert_eq!(heap.growth_for_next(), 0, "the next object asked for room a held chunk had");
        let made = heap.allocate(tagged(200));
        assert_eq!(place_of(made), 2 * CHUNK as u32 + 7, "the held chunk's free place was not given next");
    }

    /// A chunk that gave its memory back is given it again when an object needs one of its places,
    /// and `growth_for_next` answers the chunk's bytes for it; both ways of asking.
    #[cfg(not(feature = "gc-stress"))]
    #[test]
    fn a_chunk_that_gave_its_memory_back_takes_an_object_again() {
        let chunk_bytes = CHUNK * core::mem::size_of::<Object>();
        for refusable in [false, true] {
            let mut heap = a_table_with_a_given_back_chunk_below_a_held_one();
            for turn in 0..=CHUNK {
                heap.allocate(tagged(100 + turn));
            }
            assert_eq!(heap.growth_for_next(), chunk_bytes, "the given-back chunk's room was mispriced");
            let made = if refusable {
                heap.try_allocate(tagged(300)).expect("a host heap gives a chunk")
            } else {
                heap.allocate(tagged(300))
            };
            assert_eq!(place_of(made), CHUNK as u32, "the given-back chunk did not take the object");
            assert_eq!(heap.get(made).prototype, Some(ObjectId(300)));
            assert_eq!(held(&heap), [true, true, true]);
        }
    }

    /// A place freed in a held chunk is listed before a chunk below it that gave its memory back, so
    /// the next object takes it and asks the allocator for nothing.
    #[cfg(not(feature = "gc-stress"))]
    #[test]
    fn a_freed_place_in_a_held_chunk_is_given_before_a_chunk_that_gave_its_memory_back() {
        let (mut heap, ids) = heap_of(4 * CHUNK);
        reach(&heap, &ids, 2 * CHUNK..4 * CHUNK);
        heap.sweep(0);
        assert_eq!(held(&heap), [true, false, true, true]);
        for turn in 0..CHUNK {
            heap.allocate(tagged(100 + turn));
        }
        heap.free(ids[3 * CHUNK + 4]);
        assert_eq!(heap.growth_for_next(), 0, "the freed place was listed after a chunk without memory");
        let made = heap.allocate(tagged(200));
        assert_eq!(place_of(made), 3 * CHUNK as u32 + 4);
    }

    /// In the stress build no freed place is given out again, so a chunk whose every place was freed
    /// gives its memory back, and the next object opens a new chunk.
    #[cfg(feature = "gc-stress")]
    #[test]
    fn in_the_stress_build_a_chunk_whose_every_place_was_freed_gives_its_memory_back() {
        let (mut heap, _) = heap_of(2 * CHUNK);
        assert_eq!(heap.sweep(0), 2 * CHUNK);
        assert_eq!(held(&heap), [false, false], "a chunk no place of which can hold an object kept its memory");
        let made = heap.allocate(tagged(100));
        assert_eq!(place_of(made), 2 * CHUNK as u32);
        assert_eq!(held(&heap), [false, false, true]);
    }

    /// An object recorded as still to be traced is found again, once, whichever chunk it is in, and
    /// a search with none left finds none.
    #[test]
    fn an_object_recorded_as_still_to_be_traced_is_found_once() {
        let (heap, ids) = heap_of(3 * CHUNK);
        for index in [2 * CHUNK + 9, 4, CHUNK + 30] {
            assert!(heap.try_mark(ids[index]));
            heap.set_grey(ids[index]);
        }
        let mut found: Vec<_> = core::iter::from_fn(|| heap.take_grey()).collect();
        found.sort_unstable();
        assert_eq!(found, [ids[4], ids[CHUNK + 30], ids[2 * CHUNK + 9]]);
        assert_eq!(heap.take_grey(), None);
        heap.set_grey(ids[1]);
        assert_eq!(heap.take_grey(), Some(ids[1]), "a record made after a search found none was missed");
    }
}

#[cfg(test)]
mod the_id_mapping {
    use super::*;
    use crate::object::{Property, PropertyKey};
    use crate::value::JsValue;

    /// A resident realm as a GENUINE `static`, which is exactly what a build-time table emits.
    ///
    /// # THIS IS THE EVIDENCE THAT THE TABLES ARE POSSIBLE AT ALL
    ///
    /// A `JsString` whose units are a `Vec` cannot appear in a `static` at all, so a fixture built
    /// on the heap can only assert that a borrowed arm BEHAVES like the one a `static` would
    /// produce. **This really is in `.rodata`**, and the assertions below read a realm out of it --
    /// which is what makes it evidence about flash residency rather than about borrowing.
    ///
    /// `KIND` is the key text as UTF-16 code units, because a property key is a String value. Writing
    /// it as bytes would build a key that compares equal to nothing -- which is why the constructor is
    /// named `from_static_units` rather than `from_static_str`.
    mod flash {
        use crate::object::{Property, PropertyKey, ResidentObject};
        use crate::value::{JsValue, ObjectId};

        const KIND: &[u16] = &[b'k' as u16, b'i' as u16, b'n' as u16, b'd' as u16];

        pub(super) static FIRST: [(PropertyKey, Property); 1] =
            [(PropertyKey::from_static_units(KIND), Property::data(JsValue::Number(1.0)))];
        pub(super) static SECOND: [(PropertyKey, Property); 1] =
            [(PropertyKey::from_static_units(KIND), Property::data(JsValue::Number(2.0)))];

        /// The two objects, built from the flash tables above.
        ///
        /// # WARNING: THE STRUCTS ARE BUILT HERE AND THE TABLES ARE NOT, AND THAT IS FORCED
        ///
        /// `static REALM: [Object; 2]` **does not compile**, and no amount of const-constructibility
        /// changes it: a `static` must be `Sync`, and an `Object` holds `arguments` and `generator`
        /// slots that reach a `Scope` -- an `Rc<RefCell<Environment>>`. `Rc` is not `Sync` and
        /// `RefCell` is not either, so the TYPE is not, whatever a particular object contains. Every
        /// realm object has `None` in both slots and it makes no difference; `Sync` is a property of
        /// the type.
        ///
        /// The property TABLES have no such problem -- a `PropertyKey` and a `Property` reach only
        /// `JsString`, `SymbolId` and `ObjectId`, all of which are `Sync` -- so **they are genuinely
        /// in `.rodata` above**, which is where the realm's bytes are. The structs are the cheap half.
        pub(super) fn realm() -> &'static [super::Object] {
            crate::Box::leak(crate::Box::new([
                super::Object::resident(&ResidentObject {
                    prototype: None,
                    named: &FIRST,
                    elements: &[],
                    callable: None,
                    is_array: false,
                    extensible: true,
                    primitive: None,
                    date: None,
                    error: false,
                }),
                super::Object::resident(&ResidentObject {
                    prototype: Some(ObjectId(0)),
                    named: &SECOND,
                    elements: &[],
                    callable: None,
                    is_array: false,
                    extensible: true,
                    primitive: None,
                    date: None,
                    error: false,
                }),
            ]))
        }
    }

    fn resident_realm() -> &'static [Object] {
        flash::realm()
    }

    /// A key built at run time must equal the same text read out of `.rodata`, or every lookup
    /// against a flash realm misses and the engine reports every built-in as absent.
    ///
    /// This is the assertion `Store`'s hand-written `PartialEq` exists for. A derived one compares
    /// the ARM first, so it would answer false here -- and the failure would look like "the realm has
    /// no such property" rather than like a broken comparison.
    #[test]
    fn a_key_from_flash_equals_the_same_key_built_at_run_time() {
        let built = PropertyKey::from_str("kind");
        let (from_flash, _) = &flash::FIRST[0];
        assert_eq!(&built, from_flash, "an arm-sensitive comparison would answer false here");

        let object = &resident_realm()[0];
        assert!(object.own(&built).is_some(), "a run-time key could not find a flash one");
        assert_eq!(object.property_store_bytes(), 0, "the table is in flash, not in the arena");
    }

    /// The realm's property text really is UTF-16 in `.rodata`, and a generator has to emit it that
    /// way -- six `u16`s for `"length"`, not six bytes.
    #[test]
    fn the_key_text_in_flash_is_utf16_code_units() {
        let (PropertyKey::String(text), _) = &flash::FIRST[0] else { panic!("not a string key") };
        assert_eq!(text.units(), &[0x6B, 0x69, 0x6E, 0x64], "k i n d as code units");
        assert_eq!(text.len(), 4);
        assert_eq!(text.units(), crate::string_value::JsString::from("kind").units());
    }

    /// The point of the whole design: a resident realm occupies no `Object` slot in RAM.
    #[test]
    fn a_resident_realm_costs_no_object_slots() {
        let heap = Heap::with_resident(resident_realm());
        assert_eq!(heap.len(), 2, "both objects are addressable");
        assert_eq!(heap.ram_objects(), 0, "and neither is in RAM");
        assert_eq!(heap.resident_len(), 2);
        assert_eq!(heap.promoted_len(), 0);
    }

    /// Reading resolves through the table and must not promote -- on any path.
    #[test]
    fn reading_a_resident_object_does_not_promote() {
        let heap = Heap::with_resident(resident_realm());
        assert!(heap.is_resident(ObjectId(0)));
        assert_eq!(
            heap.get(ObjectId(1)).own(&PropertyKey::from_str("kind")).unwrap().data_value(),
            Some(&JsValue::Number(2.0))
        );
        assert_eq!(heap.get(ObjectId(1)).prototype, Some(ObjectId(0)));
        assert_eq!(heap.iter().count(), 2);
        assert!(heap.is_resident(ObjectId(0)) && heap.is_resident(ObjectId(1)), "a read promoted");
        assert_eq!(heap.ram_objects(), 0);
    }

    /// THE FAILURE THIS EXISTS TO PREVENT, AND THE ONE `Store` DOES NOT COVER: a write to a
    /// slot that is not a property store. `prototype` is written through a `&mut Object`, and on a
    /// flash object with no barrier here it would be discarded in silence.
    #[test]
    fn writing_a_non_property_slot_promotes_and_the_write_sticks() {
        let mut heap = Heap::with_resident(resident_realm());
        heap.get_mut(ObjectId(1)).prototype = None;

        assert!(!heap.is_resident(ObjectId(1)), "the write did not promote");
        assert_eq!(heap.get(ObjectId(1)).prototype, None, "the store did not stick");
        assert_eq!(heap.promoted_len(), 1);
        assert!(heap.is_resident(ObjectId(0)), "promotion spread to a neighbour");
    }

    /// Every one of the nineteen non-property slots is reached the same way, so one is not evidence
    /// about the others by construction -- but a slot NOBODY promotes through is. This asserts the
    /// barrier for a spread of them rather than for the one that was convenient.
    #[test]
    fn the_other_slots_promote_too() {
        for (name, write) in [
            ("extensible", (|o: &mut Object| o.extensible = false) as fn(&mut Object)),
            ("primitive", |o: &mut Object| o.primitive = Some(JsValue::Number(7.0))),
            ("is_array", |o: &mut Object| o.is_array = true),
            ("error", |o: &mut Object| o.error = true),
            ("date", |o: &mut Object| o.date = Some(0.0)),
            ("callable", |o: &mut Object| {
                o.callable = Some(crate::object::Callable::Native(0));
            }),
        ] {
            let mut heap = Heap::with_resident(resident_realm());
            write(heap.get_mut(ObjectId(0)));
            assert!(!heap.is_resident(ObjectId(0)), "writing {name} did not promote");
        }
    }

    /// THE COMPOSITION WITH `Store`, AND IT IS THE DIFFERENCE BETWEEN PROMOTING AN OBJECT AND
    /// PROMOTING A REALM. A `prototype` write must not drag the property table into RAM with it:
    /// cloning a `Store::Static` copies the flash reference, not the properties.
    #[test]
    fn promotion_keeps_the_property_stores_in_flash() {
        let mut heap = Heap::with_resident(resident_realm());
        heap.get_mut(ObjectId(0)).extensible = false;

        let promoted = heap.get(ObjectId(0));
        assert_eq!(promoted.property_store_bytes(), 0, "promoting an object copied its properties");
        assert!(promoted.own(&PropertyKey::from_str("kind")).is_some());

        heap.get_mut(ObjectId(0))
            .set_own(PropertyKey::from_str("kind"), Property::data(JsValue::Number(9.0)));
        assert!(heap.get(ObjectId(0)).property_store_bytes() > 0);
    }

    /// IDENTITY SURVIVES PROMOTION, WHICH IS WHY THE TABLE IS AN INDIRECTION AND NOT A POINTER.
    /// `Array.prototype.values === Array.prototype[Symbol.iterator]` is the requirement: two
    /// properties holding one id must still resolve to ONE object afterwards.
    ///
    /// NOTE: the id comparison is the WEAK half and is trivially preserved -- the ids are never
    /// rewritten, which is the point of the indirection. **The substantive check is that both ids
    /// resolve to the same storage**, because a design promoting into two copies would keep `===`
    /// true and lose the write, which is the silent shape rather than the loud one.
    #[test]
    fn two_references_to_one_id_stay_one_object_across_promotion() {
        let mut heap = Heap::with_resident(resident_realm());
        let holder = heap.allocate(Object::new(None));
        for key in ["values", "iterator"] {
            heap.get_mut(holder)
                .set_own(PropertyKey::from_str(key), Property::data(JsValue::Object(ObjectId(0))));
        }
        let read = |heap: &Heap, key: &str| match heap
            .get(holder)
            .own(&PropertyKey::from_str(key))
            .unwrap()
            .data_value()
        {
            Some(JsValue::Object(id)) => *id,
            other => panic!("not an object: {other:?}"),
        };
        assert_eq!(read(&heap, "values"), read(&heap, "iterator"), "=== was false before");
        assert!(core::ptr::eq(heap.get(read(&heap, "values")), heap.get(read(&heap, "iterator"))));

        heap.get_mut(read(&heap, "values"))
            .set_own(PropertyKey::from_str("mark"), Property::data(JsValue::Number(5.0)));

        assert_eq!(read(&heap, "values"), read(&heap, "iterator"), "=== stopped holding");
        assert!(
            core::ptr::eq(heap.get(read(&heap, "values")), heap.get(read(&heap, "iterator"))),
            "one id resolved to two objects -- promotion split it in two"
        );
        let through_the_other = heap.get(read(&heap, "iterator"));
        assert!(
            through_the_other.own(&PropertyKey::from_str("mark")).is_some(),
            "the second reference still sees the FLASH object -- the write was lost through it"
        );
        assert_eq!(heap.promoted_len(), 1, "one object, one copy");
    }

    /// Promotion happens once. A second write must find the copy rather than re-clone from flash,
    /// which would be correct and would silently discard the first write.
    #[test]
    fn promotion_happens_once_and_the_first_write_survives_the_second() {
        let mut heap = Heap::with_resident(resident_realm());
        heap.get_mut(ObjectId(0)).extensible = false;
        heap.get_mut(ObjectId(0)).is_array = true;

        assert_eq!(heap.promoted_len(), 1, "the object was cloned twice");
        assert!(!heap.get(ObjectId(0)).extensible, "the first write was discarded by the second");
        assert!(heap.get(ObjectId(0)).is_array);
    }

    /// Program ids start ABOVE the resident realm, and the two spaces must not overlap -- an
    /// overlap would make one id name two objects, which is the id-mapping equivalent of one
    /// property having two homes.
    #[test]
    fn program_ids_start_above_the_resident_realm() {
        let mut heap = Heap::with_resident(resident_realm());
        let first = heap.allocate(Object::new(None));
        let second = heap.allocate(Object::new(None));
        assert_eq!(first, ObjectId(2), "a program object landed on a realm id");
        assert_eq!(second, ObjectId(3));
        assert_eq!(heap.len(), 4);
        assert_eq!(heap.ram_objects(), 2);
        assert!(!heap.is_realm(first));
        assert!(heap.is_realm(ObjectId(1)));

        heap.get_mut(ObjectId(0)).extensible = false;
        assert_eq!(heap.len(), 4, "promotion changed the addressable count");
        assert_eq!(heap.allocate(Object::new(None)), ObjectId(4));
    }

    /// A realm object has only its place's first generation, so an id of a realm object's place in
    /// any other generation names no object: it is neither resident nor the realm's.
    #[test]
    fn a_realm_places_id_in_another_generation_is_neither_resident_nor_the_realms() {
        let heap = Heap::with_resident(resident_realm());
        let other = ObjectId::at(0, 7);
        assert!(!heap.is_resident(other), "an id in another generation read as resident");
        assert!(!heap.is_realm(other), "an id in another generation read as the realm's");
        assert!(heap.is_resident(ObjectId(0)), "the realm's own id stopped reading as resident");
        assert!(heap.is_realm(ObjectId(0)), "the realm's own id stopped reading as the realm's");
    }

    /// With no resident realm this type behaves as a plain `Vec<Object>`: every id is a program id
    /// and nothing can promote.
    #[test]
    fn an_empty_resident_realm_behaves_as_a_plain_vec() {
        let mut heap = Heap::new(4);
        let first = heap.allocate(Object::new(None));
        assert_eq!(first, ObjectId(0));
        assert_eq!(heap.len(), 1);
        assert_eq!(heap.ram_objects(), 1);
        assert!(!heap.is_resident(first));
        assert!(!heap.is_realm(first));
        assert_eq!(heap.promoted_len(), 0);
        heap.get_mut(first).extensible = false;
        assert_eq!(heap.promoted_len(), 0, "a program object was promoted");
        assert!(!heap.get(first).extensible);
    }

    /// The census walks EFFECTIVE objects, and after a promotion the copy is the effective one.
    /// Reading the flash original there would report the realm as unwritten forever.
    #[test]
    fn iteration_yields_the_promoted_copy_rather_than_the_flash_original() {
        let mut heap = Heap::with_resident(resident_realm());
        heap.get_mut(ObjectId(0)).is_array = true;
        let arrays = heap.iter().filter(|object| object.is_array).count();
        assert_eq!(arrays, 1, "iteration read the flash original");
        assert_eq!(heap.iter().count(), 2);
        assert_eq!(heap.iter_ram().count(), 1);
    }

    /// The indirection is one `u32` per resident object, and that figure is the design's price.
    #[test]
    fn the_promotion_table_is_four_bytes_per_resident_object() {
        let heap = Heap::with_resident(resident_realm());
        assert_eq!(core::mem::size_of::<u32>(), 4);
        assert_eq!(heap.ram_table_bytes(), heap.promoted.capacity() * 4);
        assert!(heap.promoted.capacity() >= 2);
    }

    /// The trade this design makes, asserted rather than described: an id resolves through a table
    /// entry that is a small fraction of the slot it replaces. If `Object` ever shrank to near a
    /// `u32` the indirection would stop paying, and that is worth being told about.
    #[test]
    fn a_slot_costs_far_more_than_an_entry_in_the_table() {
        let slot = core::mem::size_of::<Object>();
        let entry = core::mem::size_of::<u32>();
        assert!(slot >= 32 * entry, "an Object is {slot} bytes and a table entry is {entry}");
    }
}

/// THE ADDRESSING AND THE BARRIER, AGAINST THE **REAL** REALM RATHER THAN A FIXTURE.
///
/// The module above tests two-object fixtures, and a two-object fixture has almost nothing for a
/// defect to damage. Worse, `resident` is empty in every build that exists, so without something
/// here the promoting arm of [`Heap::get_mut`] would run in NO build anyone makes while several
/// thousand tests reported green.
///
/// So these run real JavaScript through a realm made resident by leaking, and compare it against the
/// same programs on an ordinary interpreter. **The comparison is the instrument**: a differential
/// against the engine's own ordinary path, over programs chosen because they WRITE the realm.
///
/// It proves correctness and counts promotions. It does NOT measure bytes -- see
/// [`Heap::make_resident_by_leaking`].
#[cfg(test)]
mod a_resident_realm_runs_real_programs {
    use crate::interpreter::Interpreter;
    use crate::value::JsValue;

    /// An interpreter whose 462-object realm is resident, and whose ids are unchanged.
    fn resident() -> Interpreter {
        let mut interpreter = Interpreter::new();
        interpreter.make_realm_resident_by_leaking();
        interpreter
    }

    /// Programs whose ANSWER is a primitive, so the comparison is about the language rather than
    /// about object ids. Every one after the first four writes the realm.
    const PROBES: &[&str] = &[
        "var x = 1; x + 41",
        "[3,1,2].sort().join(',')",
        "'abc'.replace('b', '[$&]')",
        "JSON.stringify({ a: [1, 2], b: 'c' })",
        "Math.max(1, 2, 3)",
        "new Map([[1, 2]]).get(1)",
        "/a+/.exec('caaat')[0]",
        "[1,2,3].map(function (v) { return v * 2; }).join('')",
        "try { null.x } catch (e) { e.constructor.name }",
        "typeof Object.getOwnPropertyDescriptor(Array.prototype, 'join').value",
        "Array.prototype.values === Array.prototype[Symbol.iterator]",
        "Array.prototype.mine = 7; [].mine",
        "delete Object.prototype.toString; typeof ({}).toString",
        "Object.freeze(Math); Math.nope = 1; typeof Math.nope",
        "Object.defineProperty(Number.prototype, 'half', { get: function () { return 0.5; } }); (8).half",
        "Object.setPrototypeOf(Array.prototype, null); Object.getPrototypeOf(Array.prototype)",
        "Object.preventExtensions(Date.prototype); Object.isExtensible(Date.prototype)",
        "Array.prototype.x = 1; Array.prototype.values === Array.prototype[Symbol.iterator]",
    ];

    /// THE REALM STAYS INSIDE WHAT A FLASH DESCRIPTOR CAN EXPRESS, AND THIS IS THE GUARD FOR WORK
    /// THAT HAS NOT BEEN WRITTEN YET.
    ///
    /// `ResidentObject` names nine fields and deliberately cannot express the boxed exotic slots --
    /// an iterator's state, a collection, a promise, a proxy pair, a compiled pattern -- because a
    /// fresh realm has `None` in every one of them. **The day a built-in acquires one, a generator
    /// emitting descriptors would drop it in silence**, and the symptom would be a built-in that has
    /// lost its brand rather than a build that failed.
    ///
    /// The same holds for property VALUES: the emitter has to have an arm per `JsValue` variant, and a
    /// variant nobody knew was in the realm is a variant nobody wrote an arm for. Measured today --
    /// 462 objects, 1,429 properties, 1,389 string keys and 40 symbol keys, 465 object values, 452
    /// numbers, 452 strings, 31 accessors, 16 booleans, 12 symbols, 1 undefined, no nulls; 414
    /// callable objects, 3 with a boxed primitive, 1 array, 1 non-extensible, 2 with no prototype, and
    /// **no `date` and no `error`**.
    ///
    /// This asserts the part that would go wrong quietly rather than the counts, which move whenever a
    /// built-in lands and would make this a test about the calendar.
    #[test]
    fn no_realm_object_needs_a_slot_a_flash_descriptor_cannot_carry() {
        let interpreter = Interpreter::new();
        let count = interpreter.realm_census().objects;
        for id in 0..count {
            let object = interpreter.object(crate::value::ObjectId(id as u32));
            let unexpressable = [
                ("iterator_state", object.iterator_state.is_some()),
                ("collection", object.collection.is_some()),
                ("binary", object.binary.is_some()),
                ("promise", object.promise.is_some()),
                ("resolver", object.resolver.is_some()),
                ("combinator", object.combinator.is_some()),
                ("capability_parts", object.capability_parts.is_some()),
                ("arguments", object.arguments.is_some()),
                ("proxy", object.proxy.is_some()),
                ("generator", object.generator.is_some()),
                ("regexp", object.regexp.is_some()),
            ];
            for (slot, present) in unexpressable {
                assert!(
                    !present,
                    "realm object {id} holds `{slot}`, which a flash descriptor cannot carry -- \
                     widen `ResidentObject` before generating tables, or the slot is lost silently"
                );
            }
        }
    }

    /// A callable realm object reaches its body through an INDEX, never a function pointer, and that
    /// is what lets the descriptors be constant data at all.
    ///
    /// A `fn` pointer in a generated table would have to be a NAMEABLE path, and the engine's built-in
    /// bodies are items inside `builtins.rs` that no outside path reaches. `Callable::Native(u32)` is
    /// a number, so the descriptor carries it and the native TABLE stays something `install`
    /// registers. If a realm object ever carried a body directly, generation would stop being
    /// possible rather than become harder.
    #[test]
    fn a_callable_realm_object_carries_an_index_and_not_a_function_pointer() {
        use crate::object::Callable;
        let interpreter = Interpreter::new();
        let count = interpreter.realm_census().objects;
        let mut callables = 0;
        for id in 0..count {
            let Some(callable) = interpreter.object(crate::value::ObjectId(id as u32)).callable
            else {
                continue;
            };
            callables += 1;
            assert!(
                matches!(callable, Callable::Native(_) | Callable::Closure(_)),
                "realm object {id} is callable as {callable:?}, which a descriptor cannot express"
            );
        }
        assert!(callables > 400, "only {callables} callable objects -- the realm shrank");
    }

    /// The differential: a resident realm must compute exactly what a RAM realm computes.
    #[test]
    fn every_probe_answers_the_same_as_an_ordinary_realm() {
        for source in PROBES {
            let ordinary = Interpreter::new().eval_source(source);
            let resident = resident().eval_source(source);
            assert_eq!(
                format!("{ordinary:?}"),
                format!("{resident:?}"),
                "a resident realm answered differently for `{source}`"
            );
        }
    }

    /// AND THE DIFFERENTIAL ALONE IS NOT ENOUGH, BECAUSE TWO IDENTICAL FAILURES SCORE AS
    /// AGREEMENT. Every probe must also produce the answer the language specifies, or a resident
    /// realm that computed nothing at all would pass the test above against an ordinary realm that
    /// had broken the same way. Named rather than generated, so a wrong shared answer is visible.
    #[test]
    fn every_probe_answers_what_the_language_says() {
        let expected: &[&str] = &[
            "Ok(Number(42.0))",
            "Ok(String(JsString([49, 44, 50, 44, 51])))",
            "Ok(String(JsString([97, 91, 98, 93, 99])))",
            "Ok(String(JsString([123, 34, 97, 34, 58, 91, 49, 44, 50, 93, 44, 34, 98, 34, 58, 34, 99, 34, 125])))",
            "Ok(Number(3.0))",
            "Ok(Number(2.0))",
            "Ok(String(JsString([97, 97, 97])))",
            "Ok(String(JsString([50, 52, 54])))",
            "Ok(String(JsString([84, 121, 112, 101, 69, 114, 114, 111, 114])))",
            "Ok(String(JsString([102, 117, 110, 99, 116, 105, 111, 110])))",
            "Ok(Boolean(true))",
            "Ok(Number(7.0))",
            "Ok(String(JsString([117, 110, 100, 101, 102, 105, 110, 101, 100])))",
            "Ok(String(JsString([117, 110, 100, 101, 102, 105, 110, 101, 100])))",
            "Ok(Number(0.5))",
            "Ok(Null)",
            "Ok(Boolean(false))",
            "Ok(Boolean(true))",
        ];
        assert_eq!(PROBES.len(), expected.len(), "a probe was added without its expected answer");
        for (source, want) in PROBES.iter().zip(expected) {
            let got = format!("{:?}", resident().eval_source(source));
            assert_eq!(&got, want, "wrong answer for `{source}`");
        }
    }

    /// A fresh resident realm holds no `Object` in RAM at all, which is the state the whole design
    /// exists to reach.
    #[test]
    fn a_fresh_resident_realm_has_nothing_in_ram() {
        let interpreter = resident();
        let census = interpreter.realm_census();
        assert!(census.resident_objects > 400, "the realm is {} objects", census.resident_objects);
        assert_eq!(census.objects, census.resident_objects, "a realm object stayed in RAM");
        assert_eq!(census.promoted_objects, 0);
        assert_eq!(census.object_struct_bytes, 0, "an object slot was paid for");
        assert_eq!(census.property_store_bytes, 0, "a property store was paid for");
        assert_eq!(
            census.object_table_bytes,
            census.resident_objects * core::mem::size_of::<u32>(),
            "a resident realm costs the promotion table and nothing more"
        );
    }

    /// COUNTS PROMOTIONS RATHER THAN `&mut` HAND-OUTS, WHICH IS THE QUANTITY THAT ACTUALLY COSTS
    /// RAM. A `&mut` is not proof of a write, so counting hand-outs over-counts by construction; a
    /// promotion is the copy itself.
    ///
    /// **Every probe promotes 0 or 1, and the only ones that promote are the ones that write.** The
    /// bound is therefore 1 rather than a comfortable round number -- an assertion loose enough to
    /// pass whatever happens is not a measurement.
    #[test]
    fn no_probe_promotes_more_than_one_realm_object() {
        for source in PROBES {
            let mut interpreter = resident();
            interpreter.eval_source(source).expect("the probe runs");
            let promoted = interpreter.realm_census().promoted_objects;
            assert!(promoted <= 1, "`{source}` promoted {promoted} realm objects");
        }
    }

    /// WHAT `globalThis` BEING RAM BY CONSTRUCTION ACTUALLY COSTS, WHICH NOBODY HAD PRICED.
    ///
    /// The global is written by EVERY run -- declaring a variable writes it -- so it is never a
    /// candidate for the static side. **A constraint with no number beside it invites the reading
    /// that the global drags the realm into RAM with it.**
    ///
    /// **It does not.** `var x = 1` promotes exactly ONE object, and its property store is a small
    /// fraction of the realm's. The comparison is computed here rather than written down, so it
    /// cannot go stale as the realm grows.
    ///
    /// # THE BASELINE IS A REALM THE INSTALLERS BUILT
    ///
    /// `Interpreter::new` reports **zero** property-store bytes: a fresh realm's properties are
    /// read from the generated tables rather than allocated. So the quantity worth comparing
    /// against is what the realm costs when it IS built, which is what
    /// `Interpreter::with_installed_realm` produces.
    #[test]
    fn the_global_is_the_one_object_every_program_promotes_and_it_is_cheap() {
        let whole_realm =
            Interpreter::with_installed_realm().realm_census().property_store_bytes;
        assert!(whole_realm > 0, "a realm built by the installers holds its properties in RAM");
        assert_eq!(
            Interpreter::new().realm_census().property_store_bytes,
            0,
            "a table-built realm allocated property storage"
        );

        let mut interpreter = resident();
        interpreter.eval_source("var x = 1; x + 1").expect("the probe runs");
        let census = interpreter.realm_census();

        assert_eq!(census.promoted_objects, 1, "declaring a variable promoted more than the global");
        assert!(
            census.property_store_bytes * 10 < whole_realm,
            "the global's store is {} of the realm's {whole_realm} -- it is dragging the realm in",
            census.property_store_bytes
        );
    }

    /// Writing one realm object promotes ONE, rather than the realm. A design that promoted eagerly
    /// -- a whole prototype chain, say -- would be correct and would buy nothing.
    #[test]
    fn writing_one_realm_object_promotes_one() {
        let mut interpreter = resident();
        let before = interpreter.realm_census().promoted_objects;
        interpreter.eval_source("Array.prototype.mine = 7").expect("the probe runs");
        let after = interpreter.realm_census().promoted_objects;
        assert_eq!(after - before, 1, "promoted {} objects for one write", after - before);
    }

    /// Program objects land ABOVE the realm and at the SAME ids either way, which is what makes the
    /// leaked instrument a differential rather than an approximation.
    #[test]
    fn a_program_object_gets_the_same_id_on_both() {
        let ordinary = {
            let mut interpreter = Interpreter::new();
            interpreter.eval_source("({})").expect("runs")
        };
        let resident = {
            let mut interpreter = resident();
            interpreter.eval_source("({})").expect("runs")
        };
        match (ordinary, resident) {
            (JsValue::Object(a), JsValue::Object(b)) => {
                assert_eq!(a, b, "the id spaces diverged");
                assert!(a.0 > 400, "a program object landed inside the realm at {}", a.0);
            }
            other => panic!("not two objects: {other:?}"),
        }
    }
}
