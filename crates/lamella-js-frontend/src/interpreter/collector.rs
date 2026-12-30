//! The collector: a precise, non-moving mark and sweep over the object table, which frees every
//! object the program can no longer reach.
//!
//! **Mark** starts from the roots -- the realm's objects, the global environment, the job queue and
//! the interpreter's other fields that hold values -- and follows every object and environment they
//! hold. It works from a mark stack of a fixed size, made with the interpreter, and asks the
//! allocator for nothing: where the stack is full, an object reached is recorded as still to be
//! traced (grey), and the table is scanned for those once the stack has drained. Nothing in it
//! recurses on the depth of the program's data.
//!
//! **Sweep** frees each object no root reached, and each closure or bound function no reached
//! object names; an environment goes when the last thing holding it does.

use core::cell::Cell;
use core::ops::{Index, IndexMut};

use super::{Interpreter, Scope};
use crate::{Box, Vec};
use crate::iterator::IteratorState;
use crate::object::{BinaryData, Callable, PromiseCapability, PromiseReaction, PropertyKind};
use crate::promise::Job;
use crate::value::{JsValue, ObjectId};

/// How many entries the mark stack holds. Its room is reserved when the interpreter is made, so a
/// collection asks the allocator for nothing.
pub(super) const MARK_STACK: usize = 128;

/// An entry of the mark stack: an object reached and not yet traced, or an environment to trace.
pub(super) enum Grey {
    Object(ObjectId),
    Scope(Scope),
}

/// How many entries a row of a [`Table`] holds.
const ROW: usize = 8;

/// A table of entries that objects name by index, as a function object names its closure. An entry
/// never moves. A place freed by the collector is given to a later entry, the lowest free place first,
/// except in the stress build, which never gives a freed place out again.
///
/// The entries stand in rows, each in memory of its own, as the object table's objects stand in chunks.
/// So the table grows by a row, and never asks for one block that holds all of it, and a row that a
/// collection leaves with no entry gives its memory back.
pub(crate) struct Table<T> {
    rows: Vec<Row<T>>,
    /// No row below this one has a free place.
    first_with_room: usize,
    live: usize,
}

/// A row of a [`Table`]: its entries, and what the table knows about each of its places.
struct Row<T> {
    /// The row's places; `None` while its memory is given back.
    entries: Option<Box<[Option<T>; ROW]>>,
    /// One bit for each place that holds an entry.
    occupied: u8,
    /// One bit for each place the stress build freed and never gives out again. Always 0 outside it.
    retired: u8,
    /// One bit for each entry the collection under way has reached.
    marked: Cell<u8>,
}

/// A row's memory, every place in it free.
fn free_places<T>() -> Box<[Option<T>; ROW]> {
    let places: Vec<Option<T>> = (0..ROW).map(|_| None).collect();
    match places.into_boxed_slice().try_into() {
        Ok(places) => places,
        Err(_) => unreachable!("a row is collected from exactly ROW places"),
    }
}

impl<T> Table<T> {
    pub(crate) const fn new() -> Self {
        Self { rows: Vec::new(), first_with_room: 0, live: 0 }
    }

    /// Adds `entry` and answers its index: the lowest free place's.
    pub(crate) fn push(&mut self, entry: T) -> u32 {
        while self.rows.get(self.first_with_room).is_some_and(|row| row.occupied | row.retired == u8::MAX) {
            self.first_with_room += 1;
        }
        let number = self.first_with_room;
        if number == self.rows.len() {
            self.rows.push(Row { entries: None, occupied: 0, retired: 0, marked: Cell::new(0) });
        }
        let row = &mut self.rows[number];
        let place = (row.occupied | row.retired).trailing_ones() as usize;
        row.entries.get_or_insert_with(free_places)[place] = Some(entry);
        row.occupied |= 1 << place;
        self.live += 1;
        (number * ROW + place) as u32
    }

    /// How many entries the table holds.
    pub(crate) fn len(&self) -> usize {
        self.live
    }

    /// Whether the collection under way has reached the entry at `index`.
    fn is_marked(&self, index: u32) -> bool {
        let index = index as usize;
        self.rows[index / ROW].marked.get() & (1 << (index % ROW)) != 0
    }

    /// Marks the entry at `index` as reached.
    fn mark(&self, index: u32) {
        let index = index as usize;
        let marked = &self.rows[index / ROW].marked;
        marked.set(marked.get() | 1 << (index % ROW));
    }

    /// Frees every entry the collection did not reach and clears every mark. A row left with no entry
    /// gives its memory back.
    fn sweep(&mut self) -> usize {
        let mut freed = 0;
        for row in &mut self.rows {
            let dying = row.occupied & !row.marked.replace(0);
            let Some(entries) = row.entries.as_mut().filter(|_| dying != 0) else { continue };
            for (place, entry) in entries.iter_mut().enumerate() {
                if dying & (1 << place) != 0 {
                    *entry = None;
                    freed += 1;
                }
            }
            row.occupied &= !dying;
            if cfg!(feature = "gc-stress") {
                row.retired |= dying;
            }
            if row.occupied == 0 {
                row.entries = None;
            }
        }
        self.first_with_room = 0;
        self.live -= freed;
        freed
    }
}

impl<T> Index<usize> for Table<T> {
    type Output = T;

    fn index(&self, index: usize) -> &T {
        let row = self.rows.get(index / ROW).and_then(|row| row.entries.as_deref());
        match row.and_then(|places| places[index % ROW].as_ref()) {
            Some(entry) => entry,
            None => panic!("no entry has the index {index}"),
        }
    }
}

impl<T> IndexMut<usize> for Table<T> {
    fn index_mut(&mut self, index: usize) -> &mut T {
        let row = self.rows.get_mut(index / ROW).and_then(|row| row.entries.as_deref_mut());
        match row.and_then(|places| places[index % ROW].as_mut()) {
            Some(entry) => entry,
            None => panic!("no entry has the index {index}"),
        }
    }
}

/// One collection's marking: the interpreter it reads, its mark stack, and its number.
struct Tracer<'a> {
    interpreter: &'a Interpreter,
    stack: &'a mut Vec<Grey>,
    stamp: u16,
}

impl Tracer<'_> {
    /// Reaches the object `id` names: marked, and pushed to be traced, or recorded as still to be
    /// traced where the stack is full.
    fn object(&mut self, id: ObjectId) {
        let heap = &self.interpreter.heap;
        if heap.try_mark(id) {
            if self.stack.len() < self.stack.capacity() {
                self.stack.push(Grey::Object(id));
            } else {
                heap.set_grey(id);
            }
        }
    }

    fn value(&mut self, value: &JsValue) {
        if let JsValue::Object(id) = value {
            self.object(*id);
        }
    }

    /// Reaches an environment: pushed to be traced unless this collection traced it already.
    /// Answers false where the stack has no room, and the caller traces its holder again later.
    fn scope(&mut self, scope: &Scope) -> bool {
        let traced = scope.try_borrow().is_ok_and(|environment| environment.stamp.get() == self.stamp);
        if traced {
            return true;
        }
        if self.stack.len() == self.stack.capacity() {
            return false;
        }
        self.stack.push(Grey::Scope(scope.clone()));
        true
    }

    /// Reaches the closure at `index`: its environment first, so a full stack leaves the closure
    /// unmarked for its holder's second trace, then what else it captured.
    fn closure(&mut self, index: u32) -> bool {
        let interpreter = self.interpreter;
        if interpreter.closures.is_marked(index) {
            return true;
        }
        let closure = &interpreter.closures[index as usize];
        if !self.scope(&closure.scope) {
            return false;
        }
        interpreter.closures.mark(index);
        if let Some(value) = &closure.captured_this {
            self.value(value);
        }
        if let Some(cell) = &closure.captured_this_cell
            && let Some(value) = &*cell.borrow()
        {
            self.value(value);
        }
        if let Some(value) = &closure.captured_new_target {
            self.value(value);
        }
        if let Some(home) = closure.home_object {
            self.object(home);
        }
        if let Some(class) = closure.class_object {
            self.object(class);
        }
        true
    }

    fn bound(&mut self, index: u32) {
        let interpreter = self.interpreter;
        if interpreter.bounds.is_marked(index) {
            return;
        }
        interpreter.bounds.mark(index);
        let bound = &interpreter.bounds[index as usize];
        self.object(bound.target);
        self.value(&bound.this);
        bound.arguments.iter().for_each(|value| self.value(value));
    }

    fn capability(&mut self, capability: &PromiseCapability) {
        self.object(capability.promise);
        self.value(&capability.resolve);
        self.value(&capability.reject);
    }

    fn reaction(&mut self, reaction: &PromiseReaction) {
        if let Some(capability) = &reaction.capability {
            self.capability(capability);
        }
        if let Some(handler) = &reaction.handler {
            self.value(handler);
        }
    }

    fn job(&mut self, job: &Job) {
        match job {
            Job::Reaction { reaction, argument } => {
                self.reaction(reaction);
                self.value(argument);
            }
            Job::Thenable { promise, thenable, then } => {
                self.object(*promise);
                self.value(thenable);
                self.value(then);
            }
        }
    }

    /// Follows everything the object `id` holds. Answers false where an environment it holds found
    /// the stack full: the caller records the object as still to be traced, and its second trace,
    /// from an empty stack, follows the rest.
    fn trace_object(&mut self, id: ObjectId) -> bool {
        let interpreter = self.interpreter;
        let object = interpreter.heap.get(id);
        let mut whole = true;
        if let Some(prototype) = object.prototype {
            self.object(prototype);
        }
        object.each_property(|property| match &property.kind {
            PropertyKind::Data { value, .. } => self.value(value),
            PropertyKind::Accessor { get, set } => {
                get.iter().chain(set).for_each(|function| self.object(*function));
            }
        });
        match object.callable {
            Some(Callable::Closure(index)) => whole &= self.closure(index),
            Some(Callable::Bound(index)) => self.bound(index),
            Some(Callable::Resolver { promise, pair, .. }) => {
                self.object(promise);
                self.object(pair);
            }
            Some(
                Callable::Combinator { state, .. }
                | Callable::CapabilityExecutor { state }
                | Callable::FinallyThunk { state, .. },
            ) => self.object(state),
            Some(Callable::FinallyHandler { constructor, on_finally, .. }) => {
                self.object(constructor);
                self.object(on_finally);
            }
            Some(Callable::ProxyRevoker { proxy }) => self.object(proxy),
            Some(Callable::Native(_) | Callable::Proxy) | None => {}
        }
        if let Some(primitive) = &object.primitive {
            self.value(primitive);
        }
        if let Some(state) = &object.iterator_state {
            match &**state {
                IteratorState::Array { target, .. } | IteratorState::Collection { target, .. } => {
                    target.iter().for_each(|target| self.object(*target));
                }
                IteratorState::RegExpString { pattern, .. } => pattern.iter().for_each(|pattern| self.object(*pattern)),
                IteratorState::String { .. } => {}
            }
        }
        if let Some(collection) = &object.collection {
            for entry in collection.entries() {
                self.value(&entry.key);
                self.value(&entry.value);
            }
        }
        if let Some(promise) = &object.promise {
            self.value(&promise.value);
            promise.fulfill_reactions.iter().chain(&promise.reject_reactions).for_each(|reaction| self.reaction(reaction));
        }
        if let Some(resolver) = &object.resolver {
            self.object(resolver.promise);
            self.object(resolver.pair);
        }
        if let Some(combinator) = &object.combinator {
            self.capability(&combinator.capability);
            combinator.values.iter().for_each(|value| self.value(value));
        }
        if let Some(parts) = &object.capability_parts {
            self.value(&parts.0);
            self.value(&parts.1);
        }
        if let Some(binary) = &object.binary {
            match &**binary {
                BinaryData::View { buffer, .. } | BinaryData::TypedArray { buffer, .. } => self.object(*buffer),
                BinaryData::Buffer { .. } => {}
            }
        }
        if let Some(scope) = object.arguments.as_ref().and_then(|arguments| arguments.scope.as_ref()) {
            whole &= self.scope(scope);
        }
        if let Some(proxy) = &object.proxy {
            proxy.target.iter().chain(&proxy.handler).for_each(|part| self.object(*part));
        }
        if let Some(context) = object.generator.as_ref().and_then(|generator| generator.context.as_ref()) {
            whole &= self.closure(context.closure);
            whole &= self.scope(&context.scope);
            whole &= self.scope(&context.body_scope);
            self.value(&context.this);
            self.object(context.frame);
        }
        whole
    }

    /// Follows an environment's bindings, its `with` object and its parent. The parent is pushed
    /// first: the environment was just taken off the stack, so there is room for it.
    fn trace_scope(&mut self, scope: &Scope) {
        let Ok(environment) = scope.try_borrow() else {
            panic!("an environment was being written while the collector traced it");
        };
        if environment.stamp.get() == self.stamp {
            return;
        }
        environment.stamp.set(self.stamp);
        if let Some(parent) = &environment.parent {
            let pushed = self.scope(parent);
            debug_assert!(pushed, "an environment taken off the stack leaves room for its parent");
        }
        if let Some(object) = environment.with_object() {
            self.object(object);
        }
        environment.bindings.values().for_each(|binding| self.value(&binding.value));
    }

    /// Traces what the stack holds until it is empty.
    fn drain(&mut self) {
        while let Some(grey) = self.stack.pop() {
            match grey {
                Grey::Object(id) => {
                    if !self.trace_object(id) {
                        self.interpreter.heap.set_grey(id);
                    }
                }
                Grey::Scope(scope) => self.trace_scope(&scope),
            }
        }
    }

    /// Reaches an environment from a root, then traces until the stack is empty again.
    fn root_scope(&mut self, scope: &Scope) {
        let pushed = self.scope(scope);
        debug_assert!(pushed, "a root environment is reached with the stack empty");
        self.drain();
    }

    /// Reaches every root, tracing as it goes, then traces whatever the stack had no room for.
    fn mark(&mut self) {
        let interpreter = self.interpreter;
        for place in 0..interpreter.realm_places {
            let id = ObjectId::at(place, 0);
            if interpreter.heap.is_realm(id) {
                if !self.trace_object(id) {
                    self.drain();
                    let whole = self.trace_object(id);
                    debug_assert!(whole, "a resident object's second trace starts from an empty stack");
                }
            } else {
                self.object(id);
            }
            if self.stack.len() == self.stack.capacity() {
                self.drain();
            }
        }
        self.drain();
        self.root_scope(&interpreter.global);
        for value in interpreter.this_stack.iter().chain(&interpreter.new_target_stack) {
            self.value(value);
            self.drain();
        }
        for cell in interpreter.derived_this.iter().flatten() {
            if let Some(value) = &*cell.borrow() {
                self.value(value);
            }
            self.drain();
        }
        // A tagged template's strings object is kept for as long as its site's program: the realm's
        // template map holds it (ECMA-262 17th ed, 13.2.8.4), here `template_objects`.
        let held = interpreter
            .home_stack
            .iter()
            .chain(&interpreter.class_stack)
            .flatten()
            .chain(&interpreter.pending_instance_prototype)
            .chain(&interpreter.pending_callee)
            .chain(&interpreter.generator_frame_prototype)
            .chain(&interpreter.pending_arguments)
            .chain(interpreter.template_objects.values());
        for id in held {
            self.object(*id);
            self.drain();
        }
        #[cfg(feature = "eval")]
        if let Some(id) = interpreter.pending_construct_new_target {
            self.object(id);
            self.drain();
        }
        let values = interpreter
            .pending_new_target
            .iter()
            .chain(interpreter.pending_generator_frame.iter().map(|(_, value)| value))
            .chain(&interpreter.heap_error)
            .chain(&interpreter.job_error);
        for value in values {
            self.value(value);
            self.drain();
        }
        if let Some(scope) = &interpreter.pending_generator_body_scope {
            self.root_scope(scope);
        }
        for job in &interpreter.jobs {
            self.job(job);
            self.drain();
        }
        for id in interpreter.roots.objects() {
            self.object(*id);
            self.drain();
        }
        for scope in interpreter.roots.scopes() {
            self.root_scope(scope);
        }
        while let Some(id) = interpreter.heap.take_grey() {
            if !self.trace_object(id) {
                interpreter.heap.set_grey(id);
            }
            self.drain();
        }
    }
}

impl Interpreter {
    /// Frees every object the program can no longer reach, at a point where no run is under way, and
    /// answers how many it freed: what the interpreter's roots reach (the realm's objects, its global
    /// environment, its job queue and the values its other fields hold) is kept, and every other
    /// object's place is given back to the table, with the closures and bound functions only freed
    /// objects named.
    ///
    /// A value the host holds from an earlier run still names its object after this call only where
    /// a root reaches that object, as a global's value does. An object only the host held is freed,
    /// and the host's id of it then names no object.
    ///
    /// # Panics
    ///
    /// Where a run is under way: a host function the program called may not collect, since what it
    /// is working on itself is held where the collector cannot see it.
    pub fn collect(&mut self) -> usize {
        assert!(self.stack_base.is_none(), "a collection runs only where no run is under way");
        self.cut_back(super::roots::RootMark::EMPTY);
        self.collect_now()
    }

    /// Collects as [`Self::collect`] does, where a run may be under way: what the runs under way are
    /// working on is reached through the root stack.
    ///
    /// No collection runs while the root stack has left an entry out, and this answers 0: what the
    /// entry names could be freed under the run working on it. The stack takes the entry off at a
    /// cut-back below its place, and collections run again from then on.
    pub(crate) fn collect_now(&mut self) -> usize {
        if self.roots.has_left_out() {
            return 0;
        }
        self.collections = match self.collections.wrapping_add(1) {
            0 => 1,
            next => next,
        };
        let mut stack = core::mem::take(&mut self.mark_stack);
        stack.clear();
        Tracer { interpreter: self, stack: &mut stack, stamp: self.collections }.mark();
        self.mark_stack = stack;
        let freed = self.heap.sweep(self.realm_places);
        self.closures.sweep();
        self.bounds.sweep();
        freed
    }
}

#[cfg(test)]
mod a_table_keeps_its_entries_places {
    use super::{ROW, Table};
    use crate::Vec;

    /// A table of the numbers below `made`, whose last collection reached the ones `reached` says.
    fn swept(made: u32, reached: impl Fn(u32) -> bool) -> Table<u32> {
        let mut table = Table::new();
        for number in 0..made {
            assert_eq!(table.push(number), number, "the entries were not given their places in order");
        }
        (0..made).filter(|index| reached(*index)).for_each(|index| table.mark(index));
        table.sweep();
        table
    }

    /// Whether each of the table's rows holds memory.
    fn held(table: &Table<u32>) -> Vec<bool> {
        table.rows.iter().map(|row| row.entries.is_some()).collect()
    }

    #[test]
    fn an_entry_a_collection_reached_stays_where_it_was() {
        let table = swept(100, |index| index % 3 == 0);
        assert_eq!(table.len(), 34);
        for index in (0..100).step_by(3) {
            assert_eq!(table[index], index as u32);
        }
    }

    #[test]
    #[should_panic(expected = "no entry has the index 1")]
    fn an_entry_a_collection_freed_is_gone() {
        let table = swept(100, |index| index % 3 == 0);
        let _ = table[1];
    }

    /// A second collection frees what only the first one reached.
    #[test]
    fn a_collections_marks_are_its_own() {
        let mut table = swept(20, |index| index < 10);
        assert_eq!(table.sweep(), 10);
        assert_eq!(table.len(), 0);
    }

    #[cfg(not(feature = "gc-stress"))]
    #[test]
    fn a_freed_place_is_given_to_a_later_entry_the_lowest_first() {
        let mut table = swept(100, |index| index != 40 && index != 7);
        assert_eq!((table.push(1), table.push(2), table.push(3)), (7, 40, 100));
        assert_eq!((table[7], table[40], table[100], table[99]), (1, 2, 3, 99));
    }

    #[cfg(feature = "gc-stress")]
    #[test]
    fn in_the_stress_build_a_freed_place_is_never_given_out_again() {
        let mut table = swept(100, |index| index != 40 && index != 7);
        assert_eq!(table.push(1), 100);
    }

    /// A row with no entry left gives its memory back, whatever the rows after it hold, and has memory
    /// again when an entry is put in it.
    #[test]
    fn a_row_with_no_entry_left_gives_its_memory_back() {
        let mut table = swept(3 * ROW as u32, |index| index as usize >= 2 * ROW);
        assert_eq!(held(&table), [false, false, true]);
        assert_eq!(table[2 * ROW], 2 * ROW as u32);
        let index = table.push(5) as usize;
        assert_eq!(table[index], 5);
        assert_eq!(index, if cfg!(feature = "gc-stress") { 3 * ROW } else { 0 });
    }
}

#[cfg(test)]
mod nothing_is_let_go_recursively {
    /// An environment holding the last count of a chain of parents lets them go in a loop: a chain
    /// far deeper than a small stack could recurse through is dropped on one.
    #[test]
    fn a_deep_chain_of_environments_is_dropped_on_a_small_stack() {
        let dropped = std::thread::Builder::new()
            .stack_size(64 * 1024)
            .spawn(|| {
                let mut scope = super::super::make_environment(None, super::super::EnvironmentKind::Declarative);
                for _ in 0..100_000 {
                    scope = super::super::make_environment(Some(scope), super::super::EnvironmentKind::Declarative);
                }
                drop(scope);
            })
            .expect("a thread for the drop")
            .join();
        assert!(dropped.is_ok(), "dropping the chain failed");
    }
}

#[cfg(test)]
mod a_queued_job_is_a_root {
    use crate::interpreter::Interpreter;
    use crate::object::{Object, PromiseReaction};
    use crate::promise::Job;
    use crate::value::JsValue;

    /// What a queued job holds is reached through the queue alone, and a collection keeps it: a
    /// reaction's handler and argument, and a thenable job's promise, thenable and `then` (what the
    /// jobs of ECMA-262 17th ed, 27.2.2.1 and 27.2.2.2 hold). Only the object nothing holds is freed.
    #[test]
    fn what_a_queued_job_holds_outlives_a_collection() {
        let mut interpreter = Interpreter::new();
        let held: Vec<_> = (0..5).map(|_| interpreter.allocate(Object::new(None))).collect();
        interpreter.jobs.push(Job::Reaction {
            reaction: PromiseReaction { capability: None, handler: Some(JsValue::Object(held[0])), rejects: false },
            argument: JsValue::Object(held[1]),
        });
        interpreter.jobs.push(Job::Thenable {
            promise: held[2],
            thenable: JsValue::Object(held[3]),
            then: JsValue::Object(held[4]),
        });
        let _unheld = interpreter.allocate(Object::new(None));
        assert_eq!(interpreter.collect(), 1, "the collection did not free exactly the object nothing holds");
        for id in held {
            assert!(interpreter.object(id).prototype.is_none(), "object {} changed", id.0);
        }
    }
}

#[cfg(test)]
mod every_field_is_a_root_or_holds_no_object {
    /// The interpreter's fields whose values, objects or environments the collector traces as roots.
    const ROOTS: &[&str] = &[
        "global",
        "jobs",
        "roots",
        "this_stack",
        "derived_this",
        "home_stack",
        "class_stack",
        "new_target_stack",
        "pending_new_target",
        "pending_instance_prototype",
        "pending_construct_new_target",
        "pending_callee",
        "pending_generator_frame",
        "pending_generator_body_scope",
        "generator_frame_prototype",
        "pending_arguments",
        "template_objects",
        "heap_error",
        "job_error",
    ];

    /// The tables whose entries the collector reaches through the objects that name them, and the
    /// object table itself.
    const TABLES: &[&str] = &["heap", "closures", "bounds"];

    /// Fields that name only realm objects, which are roots by their range.
    const REALM: &[&str] = &["intrinsics"];

    /// Fields that never hold an object, a value that can be one, or an environment.
    const HOLD_NO_OBJECT: &[&str] = &[
        "programs",
        "current_program",
        "nested_walked",
        "nested_refused",
        "nested_by_tag",
        "natives",
        "host_prints",
        "host_clock",
        "entropy",
        "replay",
        "realm_boundary",
        "mutated_realm_objects",
        "symbols",
        "symbol_registry",
        "pending_params_simple",
        "strict",
        "depth",
        "stack_base",
        "stack_budget",
        "host_poll",
        "terminating",
        "heap_probe",
        "heap_reserve",
        "heap_floor",
        "accesses_since_poll",
        "host_print",
        "counters",
        "realm_objects",
        "touched_realm",
        "mark_stack",
        "collections",
        "realm_places",
        "collect_at_every_allocation",
    ];

    /// The names of `Interpreter`'s fields, read from its declaration.
    fn declared_fields() -> Vec<String> {
        let source = include_str!("../interpreter.rs");
        let start = source.find("\npub struct Interpreter {\n").expect("the declaration of `Interpreter`");
        let body = &source[start..];
        let end = body.find("\n}\n").expect("the end of `Interpreter`'s declaration");
        body[..end]
            .lines()
            .skip(2)
            .filter_map(|line| {
                let line = line.strip_prefix("    ")?;
                if line.starts_with(' ') || line.starts_with('/') || line.starts_with('#') {
                    return None;
                }
                let line = line.strip_prefix("pub(crate) ").or_else(|| line.strip_prefix("pub ")).unwrap_or(line);
                let (name, _) = line.split_once(':')?;
                name.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_').then(|| name.to_owned())
            })
            .collect()
    }

    /// Every field is named in exactly one of the lists above, and every name in them is a field: a
    /// field added to `Interpreter` that holds an object fails here until the collector traces it.
    #[test]
    fn every_field_of_the_interpreter_is_named_once() {
        let fields = declared_fields();
        assert!(fields.len() > 40, "read only {} fields: {fields:?}", fields.len());
        let listed: Vec<&str> = ROOTS.iter().chain(TABLES).chain(REALM).chain(HOLD_NO_OBJECT).copied().collect();
        for field in &fields {
            let count = listed.iter().filter(|name| *name == field).count();
            assert_eq!(count, 1, "the field `{field}` is named {count} times in the collector's lists");
        }
        for name in &listed {
            assert!(fields.iter().any(|field| field == name), "`{name}` is no field of `Interpreter`");
        }
    }
}
