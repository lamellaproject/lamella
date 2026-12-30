//! The root stack: what a run is working on that no field of the interpreter holds -- an operand
//! while the other is evaluated, a call's arguments while the next one is, a value on its way out
//! through a `finally`, the environment a body runs in -- so that a collection in the middle of a run
//! reaches it.
//!
//! Each value is put on the stack where it is made, at a few points every value passes through:
//! every object made ([`Interpreter::allocate`]), every object an expression completes with, every
//! call's and construction's result, every object a property read answers, and every environment
//! made. It is taken off at the boundaries of what made it: the stack goes back to where it stood
//! when a statement began, then takes the statement's completion value again; to where it stood
//! when a statement list began, after each of its statements, keeping only the list's value; and to
//! where it stood when a call or a construction began, keeping its result. So a value a later step
//! of the same statement still uses stays reached, and the stack holds what the statements, calls
//! and loops under way are working on.
//!
//! An object id is four bytes on the stack, and an environment is held by a count of its own: the
//! two are kept apart, and a place on the stack names a place in each. Room for what an ordinary
//! statement puts on them is reserved when the interpreter is made, as the collector's mark stack's
//! is, and each part keeps room free beyond what it holds, its headroom. A push that would leave its
//! part less than that first asks for more, in a way the heap can refuse, and only out of what the
//! heap probe says is free beyond the reserve ([`Interpreter::set_heap_probe`]). Where the heap
//! refuses, the push takes room the part still has, and the next one asks again.
//!
//! A push that finds its part full while the heap still refuses leaves its entry out, and no
//! collection runs until a cut-back has taken that entry off, with every entry put on after it: a
//! collection before then could free what the entry names. Only an object the collector reaches
//! without the stack, one of the realm's or the error made with the heap probe, is passed over
//! instead, since no collection can free it.
//!
//! So a refusal costs the run its collections for a while, and never an error. The run goes on, what
//! it makes meanwhile stays in the heap, and the program is told it is out of memory when its heap
//! is, at a safe point, by the rule that leaves its `catch` room to run in. An error thrown for the
//! stack's own room would leave it none: what fills the stack is what the frames around the `catch`
//! hold, so the stack is as full in the `catch` as it was in the `try`.
//!
//! Between runs the stack holds nothing a collection must keep: a run clears it when it begins and
//! when it ends, and [`Interpreter::collect`], which no run may be under way for, clears it too.
//!
//! The tests below check that a collection in the middle of a construct frees nothing the construct
//! still uses: each program runs in an interpreter that collects after every object it makes while
//! the run is under way, and must answer as it does without the collections.

use super::{Completion, Interpreter, Scope};
use crate::Vec;
use crate::promise::Job;
use crate::value::{JsValue, ObjectId};

/// How many objects the root stack has room for when the interpreter is made: what an ordinary
/// statement puts on it, and the headroom beyond it.
const ROOM_FOR_OBJECTS: usize = 64;

/// How many environments the root stack has room for when the interpreter is made: what an
/// ordinary statement puts on it, and the headroom beyond it.
const ROOM_FOR_SCOPES: usize = 24;

/// How many objects' room the root stack keeps free beyond what it holds, so that it asks for more
/// room while it still has some: a heap that refuses may give it at one of the next pushes.
const HEADROOM_FOR_OBJECTS: usize = 16;

/// How many environments' room the root stack keeps free beyond what it holds.
const HEADROOM_FOR_SCOPES: usize = 8;

/// What the runs under way are working on: the objects, and the environments, in the order they
/// were put on the stack.
pub(crate) struct Roots {
    objects: Part<ObjectId, HEADROOM_FOR_OBJECTS>,
    scopes: Part<Scope, HEADROOM_FOR_SCOPES>,
    /// The most entries put on the stack at once since [`Roots::reset_high_water`] last ran.
    #[cfg(test)]
    high_water: usize,
}

/// One part of the root stack, its objects or its environments, which keeps room free for
/// `HEADROOM` entries beyond what it holds, where the heap gives it.
struct Part<T, const HEADROOM: usize> {
    entries: Vec<T>,
    /// How many entries the part has left out. Each was put on it when it was full and the heap
    /// refused it more room, so each came after all it holds, and it holds no later one: it takes
    /// no entry until a cut-back has taken every entry left out off again.
    left_out: usize,
}

impl<T, const HEADROOM: usize> Part<T, HEADROOM> {
    /// An empty part with room for `room` entries.
    fn with_room(room: usize) -> Self {
        Self { entries: Vec::with_capacity(room), left_out: 0 }
    }

    /// Where the part stands: how many entries were put on it and not taken off, those it left out
    /// among them.
    fn place(&self) -> usize {
        self.entries.len() + self.left_out
    }

    /// Whether one more entry would leave the part its headroom.
    fn has_headroom(&self) -> bool {
        self.entries.capacity() - self.entries.len() > HEADROOM
    }

    /// Whether the part has no room for another entry.
    fn is_full(&self) -> bool {
        self.entries.len() == self.entries.capacity()
    }

    /// Puts `entry` on the part in the room it has, which asks the allocator for nothing, or leaves
    /// it out where the part is full.
    fn push(&mut self, entry: T) {
        if self.is_full() {
            self.left_out += 1;
        } else {
            self.entries.push(entry);
        }
    }

    /// Takes off every entry put on the part since it stood at `place`, those it left out among them.
    fn cut_back(&mut self, place: usize) {
        self.left_out = self.left_out.min(place.saturating_sub(self.entries.len()));
        self.entries.truncate(place);
    }

    /// The room the part asks for where it is short of its headroom: twice its room, or what it holds
    /// and twice the headroom, whichever is more.
    fn room_to_ask_for(&self) -> usize {
        self.entries.capacity().saturating_mul(2).max(self.entries.len().saturating_add(2 * HEADROOM))
    }
}

/// A place on the root stack, which a cut-back returns the stack to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct RootMark {
    objects: usize,
    scopes: usize,
}

impl RootMark {
    /// The bottom of the stack.
    pub(crate) const EMPTY: RootMark = RootMark { objects: 0, scopes: 0 };
}

impl Roots {
    /// An empty stack, with room for what an ordinary statement puts on it and its headroom.
    pub(crate) fn with_room() -> Self {
        Self {
            objects: Part::with_room(ROOM_FOR_OBJECTS),
            scopes: Part::with_room(ROOM_FOR_SCOPES),
            #[cfg(test)]
            high_water: 0,
        }
    }

    /// Where the stack stands now.
    pub(crate) fn mark(&self) -> RootMark {
        RootMark { objects: self.objects.place(), scopes: self.scopes.place() }
    }

    /// The objects on the stack.
    pub(crate) fn objects(&self) -> &[ObjectId] {
        &self.objects.entries
    }

    /// The environments on the stack.
    pub(crate) fn scopes(&self) -> &[Scope] {
        &self.scopes.entries
    }

    /// Whether the stack has left an entry out that no cut-back has taken off yet: a collection now
    /// could free what the entry names.
    pub(crate) fn has_left_out(&self) -> bool {
        self.objects.left_out > 0 || self.scopes.left_out > 0
    }

    #[cfg(test)]
    fn note_high_water(&mut self) {
        self.high_water = self.high_water.max(self.objects.place() + self.scopes.place());
    }

    /// The most entries put on the stack at once since [`Roots::reset_high_water`] last ran.
    #[cfg(test)]
    pub(crate) fn high_water(&self) -> usize {
        self.high_water
    }

    /// Starts a new measure of the most entries put on the stack at once.
    #[cfg(test)]
    pub(crate) fn reset_high_water(&mut self) {
        self.high_water = self.objects.place() + self.scopes.place();
    }

    /// Takes off everything put on the stack since `mark`.
    fn cut_back(&mut self, mark: RootMark) {
        self.objects.cut_back(mark.objects);
        self.scopes.cut_back(mark.scopes);
    }
}

impl Interpreter {
    /// Puts the object `id` names on the root stack.
    pub(crate) fn root_object(&mut self, id: ObjectId) {
        if self.roots.objects.has_headroom() {
            self.roots.objects.push(id);
        } else {
            self.root_object_on_a_short_stack(id);
        }
        #[cfg(test)]
        self.roots.note_high_water();
    }

    /// [`Self::root_object`] where the stack's objects are short of their headroom: asks for more room
    /// first. An object the collector reaches without the stack is not put on a full one: leaving it
    /// out would stop collections for an object none of them can free.
    #[cold]
    #[inline(never)]
    fn root_object_on_a_short_stack(&mut self, id: ObjectId) {
        self.make_root_room(|roots| &mut roots.objects);
        if self.roots.objects.is_full() && self.is_reached_without_the_stack(id) {
            return;
        }
        self.roots.objects.push(id);
    }

    /// Whether the collector reaches the object `id` names whatever the root stack holds: an object of
    /// the realm, or the error made when the heap probe was set.
    fn is_reached_without_the_stack(&self, id: ObjectId) -> bool {
        (id.0 as usize) < self.realm_places
            || matches!(self.heap_error, Some(JsValue::Object(error)) if error == id)
    }

    /// Puts `value` on the root stack, where it is an object.
    pub(crate) fn root_value(&mut self, value: &JsValue) {
        if let JsValue::Object(id) = value {
            self.root_object(*id);
        }
    }

    /// Puts the value a completion carries on the root stack, where it is an object: a normal
    /// value, a returned one or a thrown one.
    pub(crate) fn root_completion(&mut self, completion: &Completion) {
        if let Completion::Normal(JsValue::Object(id))
        | Completion::Return(JsValue::Object(id))
        | Completion::Throw(JsValue::Object(id)) = completion
        {
            self.root_object(*id);
        }
    }

    /// Puts an environment on the root stack.
    pub(crate) fn root_scope(&mut self, scope: &Scope) {
        if !self.roots.scopes.has_headroom() {
            self.make_root_room(|roots| &mut roots.scopes);
        }
        self.roots.scopes.push(Scope::clone(scope));
        #[cfg(test)]
        self.roots.note_high_water();
    }

    /// Asks the heap for more room on one part of the root stack in a way it can refuse, and only out
    /// of what the probe says is free beyond the reserve, whatever a `catch` has been given: the stack
    /// keeps the room while the run goes on, so room taken out of the reserve would be gone from the
    /// `catch` for good. A part that has left an entry out asks for nothing: room would not bring the
    /// entry back, and until a cut-back has taken it off the part takes no other.
    #[cold]
    #[inline(never)]
    fn make_root_room<T, const HEADROOM: usize>(&mut self, part: fn(&mut Roots) -> &mut Part<T, HEADROOM>) {
        let asking = part(&mut self.roots);
        if asking.left_out > 0 {
            return;
        }
        let room = asking.room_to_ask_for();
        let request = room.saturating_mul(core::mem::size_of::<T>());
        if self.heap_free().is_none_or(|free| free.saturating_sub(self.heap_reserve) >= request) {
            let growing = part(&mut self.roots);
            let _ = growing.entries.try_reserve_exact(room - growing.entries.len());
        }
    }

    /// Puts what a promise job holds on the root stack: a reaction's capability, handler and
    /// argument, or a thenable job's promise, thenable and `then` (ECMA-262 17th ed, 27.2.2.1 and
    /// 27.2.2.2).
    pub(crate) fn root_job(&mut self, job: &Job) {
        match job {
            Job::Reaction { reaction, argument } => {
                if let Some(capability) = &reaction.capability {
                    self.root_object(capability.promise);
                    self.root_value(&capability.resolve);
                    self.root_value(&capability.reject);
                }
                if let Some(handler) = &reaction.handler {
                    self.root_value(handler);
                }
                self.root_value(argument);
            }
            Job::Thenable { promise, thenable, then } => {
                self.root_object(*promise);
                self.root_value(thenable);
                self.root_value(then);
            }
        }
    }

    /// Where the root stack stands now, for a later cut-back.
    pub(crate) fn roots_mark(&self) -> RootMark {
        self.roots.mark()
    }

    /// Takes off the root stack everything put on it since `mark`.
    pub(crate) fn cut_back(&mut self, mark: RootMark) {
        self.roots.cut_back(mark);
    }

    /// [`Self::cut_back`], then puts back the value `completion` carries, where it is an object.
    pub(crate) fn cut_back_keeping(&mut self, mark: RootMark, completion: &Completion) {
        self.roots.cut_back(mark);
        self.root_completion(completion);
    }

    /// [`Self::cut_back`], then puts back `value`, where it is an object.
    pub(crate) fn cut_back_keeping_value(&mut self, mark: RootMark, value: &JsValue) {
        self.roots.cut_back(mark);
        self.root_value(value);
    }
}

#[cfg(test)]
mod a_collection_in_the_middle_of_a_construct_frees_nothing_it_still_uses {
    use crate::interpreter::{Completion, Interpreter};
    use crate::object::Object;
    use crate::value::JsValue;

    /// Runs `source`, which must end normally and leave a global `said`, and answers `said` as
    /// [`Interpreter::describe`] renders it: once without collections, and once collecting after
    /// every object the run makes. The two must agree.
    #[track_caller]
    fn said(source: &str) -> String {
        let plain = said_in(&mut Interpreter::new(), source);
        let mut collecting = Interpreter::new();
        collecting.collect_at_every_allocation = true;
        let collected = said_in(&mut collecting, source);
        assert_eq!(collected, plain, "the run that collected after every object it made answered differently");
        plain
    }

    #[track_caller]
    fn said_in(interpreter: &mut Interpreter, source: &str) -> String {
        match interpreter.run_source(source) {
            Ok(Completion::Normal(_)) => {}
            Ok(Completion::Throw(value)) => panic!("the run ended uncaught: {}", interpreter.describe(&value)),
            Ok(other) => panic!("the run ended {other:?}"),
            Err(error) => panic!("`{source}` does not compile: {error}"),
        }
        match interpreter.global("said") {
            Some(value) => interpreter.describe(&value),
            None => "(unbound)".to_owned(),
        }
    }


    /// The left operand, whose value is taken before the right operand runs (ECMA-262 17th ed,
    /// 13.15.4 steps 2 and 3), and which the right operand unbinds before it makes an object: only
    /// the operand's own value still names it.
    #[test]
    fn an_operand_the_other_operand_unbinds() {
        assert_eq!(
            said("var said = (function () { var o = { valueOf() { return 40; } }; return o + (o = null, [0], 2); })();"),
            "42"
        );
    }

    /// An argument a later argument unbinds before it makes an object: the arguments are evaluated
    /// in order (ECMA-262 17th ed, 13.3.8.1).
    #[test]
    fn an_argument_a_later_argument_unbinds() {
        assert_eq!(
            said(
                "function f(a, b) { return a.x + b; }
                 var said = (function () { var o = { x: 40 }; return f(o, (o = null, [0], 2)); })();"
            ),
            "42"
        );
    }

    /// The function a call names, which its own argument unbinds before it makes an object: a call
    /// reads its function before it evaluates its arguments (ECMA-262 17th ed, 13.3.6.1 steps 4 and
    /// 5; 13.3.6.2).
    #[test]
    fn a_function_its_own_argument_unbinds() {
        assert_eq!(
            said("var said = (function () { var f = function (a) { return a + 2; }; return f((f = null, [0], 40)); })();"),
            "42"
        );
    }

    /// The old value of a compound assignment, read before its right-hand side runs (ECMA-262 17th
    /// ed, 13.15.2 steps 3 and 4), which unbinds it before it makes an object.
    #[test]
    fn the_old_value_of_a_compound_assignment_its_right_side_unbinds() {
        assert_eq!(
            said(
                "var said = (function () {
                     var o = { valueOf() { return 40; } }; var x = o;
                     x += (x = null, o = null, [0], 2);
                     return x;
                 })();"
            ),
            "42"
        );
    }

    /// A value a built-in read with a property read, which the next read's getter deletes from where
    /// it was read and then makes an object: `reverse` reads the lower end, then the upper end, and
    /// writes the lower end's value at the upper (ECMA-262 17th ed, 23.1.3.26 step 5).
    #[test]
    fn a_value_a_built_in_read_while_the_next_reads_getter_deletes_it() {
        assert_eq!(
            said(
                "var stored;
                 var a = [{ x: 42 }, 0];
                 Object.defineProperty(a, 1, {
                     get: function () { delete a[0]; [0]; return 2; },
                     set: function (v) { stored = v; },
                     configurable: true
                 });
                 a.reverse();
                 var said = stored.x;"
            ),
            "42"
        );
    }

    /// A value on its way out of a function through a `finally` that unbinds it and makes an
    /// object: a `finally` that completes normally leaves the `return` as it was (ECMA-262 17th ed,
    /// 14.15.3).
    #[test]
    fn a_returned_value_on_its_way_out_through_a_finally() {
        assert_eq!(
            said("function f() { var o = { x: 42 }; try { return o; } finally { o = null; [0]; } } var said = f().x;"),
            "42"
        );
    }

    /// A value a `catch` returns, on its way out through a `finally` that makes an object (ECMA-262
    /// 17th ed, 14.15.3).
    #[test]
    fn a_value_a_catch_returns_on_its_way_out_through_a_finally() {
        assert_eq!(
            said("function f() { try { throw 1; } catch (e) { return { x: 42 }; } finally { [0]; } } var said = f().x;"),
            "42"
        );
    }

    /// A thrown object while the `catch` parameter's pattern takes it apart (ECMA-262 17th ed, 14.15.2
    /// step 5; 14.3.3.3): nothing but the `try`'s completion holds it, and one property's default makes
    /// an object before the next property is read.
    #[test]
    fn a_thrown_value_a_catch_parameters_pattern_takes_apart() {
        assert_eq!(said("var said; try { throw { x: 42 }; } catch ({ missing = [0], x }) { said = x; }"), "42");
    }

    /// A value thrown out of a call, on its way to a `catch` whose pattern makes an object (the
    /// iterator it destructures with: ECMA-262 17th ed, 14.15.2 step 5; 8.6.2) before it binds the
    /// value.
    #[test]
    fn a_thrown_value_on_its_way_out_of_a_call_to_its_catch() {
        assert_eq!(said("function f() { throw [{ x: 42 }]; } var said; try { f(); } catch ([e]) { said = e.x; }"), "42");
    }

    /// An array literal, while each of its elements makes an object (ECMA-262 17th ed, 13.2.4.2).
    #[test]
    fn an_array_literal_while_its_elements_are_made() {
        assert_eq!(said("var a = [[40], [0], [2]]; var said = a[0][0] + a[2][0];"), "42");
    }

    /// An object literal, while each of its values makes an object (ECMA-262 17th ed, 13.2.5.5).
    #[test]
    fn an_object_literal_while_its_values_are_made() {
        assert_eq!(said("var o = { a: [40], b: [0], c: [2] }; var said = o.a[0] + o.c[0];"), "42");
    }

    /// The values a spread gathers from a generator, which nothing but the spread's list holds once
    /// each step's result is let go (ECMA-262 17th ed, 13.3.8.1).
    #[test]
    fn the_values_a_spread_gathers_from_a_generator() {
        assert_eq!(
            said(
                "function* g() { yield { x: 10 }; yield { x: 12 }; yield { x: 20 }; }
                 function f(a, b, c) { return a.x + b.x + c.x; }
                 var said = f(...g());"
            ),
            "42"
        );
    }

    /// A value a generator's array pattern gathered into its rest element, in a pattern a `yield`
    /// makes a sequence of steps, which only the pattern's list holds while the next step makes an
    /// object.
    #[test]
    fn a_value_a_generators_rest_element_gathered_while_the_next_step_makes_an_object() {
        assert_eq!(
            said(
                "function* g() {
                     var x, rest;
                     [x = yield, ...rest] = (function* () { yield 0; yield { v: 40 }; yield { v: 2 }; })();
                     return rest[0].v + rest[1].v;
                 }
                 var said = g().next().value;"
            ),
            "42"
        );
    }

    /// The values an array pattern's rest element gathers from a generator (ECMA-262 17th ed,
    /// 8.6.3), which nothing but the pattern's list holds once each step's result is let go, until
    /// the list becomes an array.
    #[test]
    fn the_values_a_rest_element_gathers_from_a_generator() {
        assert_eq!(
            said(
                "var [first, ...rest] = (function* () { yield 0; yield { x: 10 }; yield { x: 32 }; })();
                 var said = rest[0].x + rest[1].x;"
            ),
            "42"
        );
    }

    /// A value `Object.groupBy` gathered from a generator (ECMA-262 17th ed, 20.1.2.13; 7.3.35),
    /// which only its groups hold while the generator's next step makes an object.
    #[test]
    fn a_value_group_by_gathered_while_the_next_step_makes_an_object() {
        assert_eq!(
            said(
                "var said = (function () {
                     var groups = Object.groupBy((function* () { yield { x: 40 }; yield { x: 2 }; })(),
                                                 function () { return 'k'; });
                     return groups.k[0].x + groups.k[1].x;
                 })();"
            ),
            "42"
        );
    }

    /// A `for`-`of` loop's iterator, between its steps, which only the loop holds (ECMA-262 17th
    /// ed, 14.7.5.7).
    #[test]
    fn a_for_of_loops_iterator_between_its_steps() {
        assert_eq!(
            said("var said = 0; for (var o of (function* () { yield { x: 1 }; yield { x: 41 }; })()) { [0]; said += o.x; }"),
            "42"
        );
    }

    /// The elements `sort` read out of its array, which the comparator empties and then makes an
    /// object: `sort` writes back what it read (ECMA-262 17th ed, 23.1.3.30.1, SortIndexedProperties).
    #[test]
    fn the_elements_a_comparator_empties_out_of_its_array() {
        assert_eq!(
            said(
                "var a = [{ v: 2 }, { v: 1 }, { v: 3 }];
                 a.sort(function (x, y) { a.length = 0; [0]; return x.v - y.v; });
                 var said = a.map(function (e) { return e.v; }).join();"
            ),
            "1,2,3"
        );
    }

    /// A group's array `Map.groupBy` made, which only its list holds until it makes the map, while
    /// it makes the next group's array.
    #[test]
    fn a_group_map_group_by_made_while_it_makes_the_next() {
        assert_eq!(
            said(
                "var said = (function () {
                     var m = Map.groupBy([40, 2], function (x) { return x; });
                     return m.get(40)[0] + m.get(2)[0];
                 })();"
            ),
            "42"
        );
    }

    /// A generator's local, when the generator is resumed and makes an object (ECMA-262 17th ed,
    /// 27.5.3.3).
    #[test]
    fn a_generators_local_when_it_is_resumed() {
        assert_eq!(
            said("function* g() { var o = { x: 40 }; yield 1; [0]; yield o.x + 2; } var it = g(); it.next(); var said = it.next().value;"),
            "42"
        );
    }

    /// A key `Map.groupBy`'s callback made (ECMA-262 17th ed, 24.1.2.1; 7.3.35), which only the
    /// groups hold while the next step makes an object.
    #[test]
    fn a_key_map_group_by_made_while_the_next_step_makes_an_object() {
        assert_eq!(
            said(
                "var said = (function () {
                     var m = Map.groupBy([40, 2], function (x) { return { v: x }; });
                     var total = 0;
                     m.forEach(function (values, key) { total += key.v; });
                     return total;
                 })();"
            ),
            "42"
        );
    }

    /// The thenable a promise job hands to its `then`, which only the job held once it left the
    /// queue, while the job makes the promise's resolving functions (ECMA-262 17th ed, 27.2.2.2).
    #[test]
    fn the_thenable_a_promise_job_hands_to_its_then() {
        assert_eq!(
            said(
                "var said = 0;
                 Promise.resolve().then(function () {
                     return { then: function (resolve) { said = 42; resolve(); } };
                 });"
            ),
            "42"
        );
    }

    /// The value a promise reaction job hands its handler (ECMA-262 17th ed, 27.2.2.1), which only
    /// the job held once it left the queue, while the handler's call makes its `arguments` object
    /// (10.2.11 step 22).
    #[test]
    fn the_value_a_reaction_job_hands_its_handler() {
        assert_eq!(
            said("var said; Promise.resolve({ x: 40 }).then(function (v) { arguments; [0]; said = v.x + 2; });"),
            "42"
        );
    }

    /// The promise a reaction job settles with its handler's answer, which only the job held once it
    /// left the queue, while the handler makes an object: a `then` on a promise already settled queues
    /// its job at once (ECMA-262 17th ed, 27.2.5.4.1, PerformPromiseThen).
    #[test]
    fn the_promise_a_reaction_job_settles_while_its_handler_makes_an_object() {
        assert_eq!(
            said(
                "var said;
                 Promise.resolve(1).then(function () { [0]; return 41; }).then(function (x) { said = x + 1; });"
            ),
            "42"
        );
    }

    /// The values `Promise.all` gathered (ECMA-262 17th ed, 27.2.4.1.2), which only its record held
    /// once their promises were let go, while it makes the array it resolves with: `new_array`
    /// makes the array before it stores them.
    #[test]
    fn the_values_promise_all_gathered_while_it_makes_their_array() {
        assert_eq!(
            said(
                "var said;
                 Promise.all([Promise.resolve({ x: 40 }), Promise.resolve({ x: 2 })])
                     .then(function (values) { said = values[0].x + values[1].x; });"
            ),
            "42"
        );
    }

    /// The records `Promise.allSettled` made (ECMA-262 17th ed, 27.2.4.2.1), which only its record
    /// held, while it makes their array.
    #[test]
    fn the_records_promise_all_settled_made_while_it_makes_their_array() {
        assert_eq!(
            said(
                "var said;
                 Promise.allSettled([Promise.resolve({ x: 40 }), Promise.reject({ x: 2 })])
                     .then(function (records) { said = records[0].value.x + records[1].reason.x; });"
            ),
            "42"
        );
    }

    /// A proxy's target, which the proxy's trap getter revokes the proxy from, and then makes an
    /// object: the proxy goes on using the target it read before it asked for the trap (for
    /// `ownKeys`, the invariant checks: ECMA-262 17th ed, 10.5.11 steps 2, 5 and 11).
    #[test]
    fn a_proxys_target_its_own_trap_revokes_it_from() {
        assert_eq!(
            said(
                "var said = (function () {
                     var r = Proxy.revocable({ a: 1 }, { get ownKeys() { r.revoke(); [0]; return function () { return ['a']; }; } });
                     return Reflect.ownKeys(r.proxy).join();
                 })();"
            ),
            "a"
        );
    }

    /// An array iterator's array, which a step re-entered from the array's `length` latches the
    /// iterator away from, and then makes an object: the outer step goes on reading the array
    /// (ECMA-262 17th ed, 23.1.5.2.1 steps 4, 9 and 14; the latch, step 10.a).
    #[test]
    fn an_array_iterators_array_a_reentered_step_lets_go_of() {
        assert_eq!(
            said(
                "var said = (function () {
                     var reentered = false;
                     var it = Array.prototype.values.call({
                         0: { x: 42 },
                         length: { valueOf: function () {
                             if (!reentered) { reentered = true; it.next(); it.next(); [0]; }
                             return 1;
                         } }
                     });
                     var step = it.next();
                     return step.done ? 'done' : step.value.x;
                 })();"
            ),
            "42"
        );
    }

    /// A string match iterator's regular expression, which a step re-entered from its own `exec`
    /// latches the iterator away from: the outer step's match converts to an empty string, making an
    /// object as it does, so the step goes on to read and advance the expression's `lastIndex`
    /// (ECMA-262 17th ed, 22.2.9.2.1 steps 5, 9, 12 and 13).
    #[test]
    fn a_match_iterators_regular_expression_a_reentered_step_lets_go_of() {
        assert_eq!(
            said(
                "var said = (function () {
                     var it;
                     var depth = 0;
                     class R extends RegExp {
                         exec(s) {
                             var mine = ++depth;
                             if (mine !== 1) { return null; }
                             it.next();
                             return { 0: { toString: function () { [0]; return ''; } }, index: 0 };
                         }
                     }
                     it = 'aa'.matchAll(new R('', 'g'));
                     var step = it.next();
                     return step.done ? 'done' : 'a match at ' + step.value.index;
                 })();"
            ),
            "a match at 0"
        );
    }

    /// The value a `Map`'s `forEach` hands a built-in callback directly, which the callback's own
    /// conversion of the key clears from the map before it makes an object and writes to the value:
    /// `Reflect.set(value, key, map)` converts the key before it writes (ECMA-262 17th ed, 28.1.12).
    #[test]
    fn the_value_a_maps_for_each_hands_a_built_in_that_clears_the_map() {
        assert_eq!(
            said(
                "var said = (function () {
                     var m = new Map([[{ toString: function () { m.clear(); [0]; return 'x'; } }, { x: 0 }]]);
                     m.forEach(Reflect.set);
                     return 'done';
                 })();"
            ),
            "done"
        );
    }

    /// The accumulator `reduce` carries from one turn to the next (ECMA-262 17th ed, 23.1.3.24), a
    /// callback's result only the walk holds, while the next element's getter makes an object.
    #[test]
    fn the_accumulator_reduce_carries_while_the_next_elements_getter_makes_an_object() {
        assert_eq!(
            said(
                "var said = (function () {
                     var a = [1, 0];
                     Object.defineProperty(a, 1, { get: function () { [0]; return 1; } });
                     return a.reduce(function (acc, x) { return { s: acc.s + x }; }, { s: 40 }).s;
                 })();"
            ),
            "42"
        );
    }

    /// An element `copyWithin` copies (ECMA-262 17th ed, 23.1.3.4), which a later element's getter
    /// deletes from the array before it makes an object.
    #[test]
    fn an_element_copy_within_copied_while_the_next_elements_getter_deletes_it() {
        assert_eq!(
            said(
                "var said = (function () {
                     var a = [0, 0, { x: 40 }, 0];
                     Object.defineProperty(a, 3, { get: function () { delete a[2]; [0]; return 2; } });
                     a.copyWithin(0, 2);
                     return a[0].x + a[1];
                 })();"
            ),
            "42"
        );
    }

    /// The array `flatMap`'s callback made, a proxy only the walk holds, while the walk asks it for
    /// each element through a `has` trap that makes an object (ECMA-262 17th ed, 23.1.3.13.1). A
    /// trap is handed the proxy's target and the key, not the proxy (10.5.7 step 7), as a getter
    /// would be handed the array it is read from (10.1.8.1 step 7).
    #[test]
    fn the_array_flat_map_walks_while_its_has_trap_makes_an_object() {
        assert_eq!(
            said(
                "var said = (function () {
                     var flat = [1].flatMap(function () {
                         return new Proxy([{ x: 40 }, 0, { x: 2 }], { has: function (t, k) { [0]; return k in t; } });
                     });
                     return flat[0].x + flat[1] + flat[2].x;
                 })();"
            ),
            "42"
        );
    }

    /// A value `apply` read out of an array-like (ECMA-262 17th ed, 20.2.3.1; 7.3.19), a getter's
    /// result only the list of arguments holds, while the next index's getter makes an object.
    #[test]
    fn a_value_apply_read_while_the_next_indexs_getter_makes_an_object() {
        assert_eq!(
            said(
                "var said = (function () {
                     var list = { length: 2, get 0() { return { x: 40 }; }, get 1() { [0]; return { x: 2 }; } };
                     return (function (a, b) { return a.x + b.x; }).apply(null, list);
                 })();"
            ),
            "42"
        );
    }

    /// A pair `Object.entries` made (ECMA-262 17th ed, 20.1.2.5; 7.3.23), which only its list
    /// holds, while the next key's getter makes an object.
    #[test]
    fn a_pair_object_entries_made_while_the_next_keys_getter_makes_an_object() {
        assert_eq!(
            said(
                "var said = (function () {
                     var entries = Object.entries({ a: 40, get b() { [0]; return 2; } });
                     return entries[0][1] + entries[1][1];
                 })();"
            ),
            "42"
        );
    }

    /// The proxy `__lookupGetter__` asks next, which another proxy's `getPrototypeOf` trap made and
    /// only the walk holds, while its own `getOwnPropertyDescriptor` trap makes an object: the walk
    /// then asks it for its prototype (ECMA-262 17th ed, 20.1.3.9.3).
    #[test]
    fn the_proxy_a_getter_lookup_asks_while_its_own_trap_makes_an_object() {
        assert_eq!(
            said(
                "var said = (function () {
                     var holder = { get x() { return 42; } };
                     var inner = {
                         getOwnPropertyDescriptor: function () { [0]; return undefined; },
                         getPrototypeOf: function () { return holder; }
                     };
                     var start = new Proxy({}, { getPrototypeOf: function () { return new Proxy({}, inner); } });
                     return Object.prototype.__lookupGetter__.call(start, 'x')();
                 })();"
            ),
            "42"
        );
    }

    /// The getter a descriptor's own getter made, which only `Object.defineProperties`' list holds
    /// until it is defined, while the next descriptor's getter makes an object: every descriptor is
    /// read before any property is defined (ECMA-262 17th ed, 20.1.2.3.1).
    #[test]
    fn a_getter_define_properties_read_while_the_next_descriptors_getter_makes_an_object() {
        assert_eq!(
            said(
                "var said = (function () {
                     var o = Object.defineProperties({}, {
                         a: { get get() { return function () { return 40; }; } },
                         b: { get value() { [0]; return 2; } }
                     });
                     return o.a + o.b;
                 })();"
            ),
            "42"
        );
    }

    /// A match `replace` collected, which only its list holds while the next match's result is made:
    /// `replace` collects every match before it substitutes any (ECMA-262 17th ed, 22.2.6.11).
    #[test]
    fn a_match_replace_collected_while_the_next_is_made() {
        assert_eq!(said("var said = 'xaya'.replace(/a/g, '-');"), "x-y-");
    }

    /// The pieces a split added from a match's captures (ECMA-262 17th ed, 22.2.6.14), which only
    /// the split's list holds: a later capture's getter deletes an object capture from the match
    /// and makes an object, and the split asks for a match again, which makes one too.
    #[test]
    fn a_capture_a_split_added_while_later_captures_and_matches_make_objects() {
        assert_eq!(
            said(
                "var said = (function () {
                     class R extends RegExp {
                         exec(s) {
                             var at = this.lastIndex;
                             var made = [at];
                             if (at !== 1) { return null; }
                             this.lastIndex = 2;
                             var found = { 0: 'b', 1: { x: 38 }, length: 3, index: 1 };
                             Object.defineProperty(found, 2, { get: function () { delete found[1]; [0]; return 'z'; } });
                             return found;
                         }
                     }
                     var parts = new R('b')[Symbol.split]('abc');
                     return parts[1].x + parts.length;
                 })();"
            ),
            "42"
        );
    }

    /// The constructor `super(...)` calls, read before its arguments (ECMA-262 17th ed, 13.3.7.1 step
    /// 3, GetSuperConstructor), which only the class's own prototype link holds until an argument
    /// re-parents the class and makes an object.
    #[test]
    fn the_constructor_a_super_call_reads_while_its_argument_re_parents_the_class() {
        assert_eq!(
            said(
                "var said = (function () {
                     class C extends Object {
                         constructor() { super((Object.setPrototypeOf(C, null), [0], 42)); }
                     }
                     Object.setPrototypeOf(C, function (x) { this.x = x; });
                     return new C().x;
                 })();"
            ),
            "42"
        );
    }

    /// The object `super.x = ...` writes to, read before the right side (ECMA-262 17th ed, 13.3.7.3,
    /// MakeSuperPropertyReference), which only the home object's prototype link holds until the
    /// right side re-parents the home object and makes an object.
    #[test]
    fn the_base_a_super_property_reads_while_the_right_side_re_parents_the_home_object() {
        assert_eq!(
            said(
                "var said = (function () {
                     var stored = 0;
                     var o = { m() { super.x = (Object.setPrototypeOf(o, null), [0], 42); } };
                     Object.setPrototypeOf(o, { set x(v) { stored = v; } });
                     o.m();
                     return stored;
                 })();"
            ),
            "42"
        );
    }

    /// The prototype `bind` gives the function it makes, which is the target's as `bind` finds it
    /// (ECMA-262 17th ed, 20.2.3.2 step 3; 10.4.1.3 steps 1 and 4): only the target's own link holds it
    /// until the target's `length` getter (20.2.3.2 step 6.a) re-parents the target and makes an
    /// object.
    #[test]
    fn the_prototype_bind_reads_while_the_targets_length_getter_re_parents_the_target() {
        assert_eq!(
            said(
                "var said = (function () {
                     function f() {}
                     Object.setPrototypeOf(f, { tag: 42 });
                     Object.defineProperty(f, 'length', {
                         get: function () { Object.setPrototypeOf(f, null); [0]; return 0; }
                     });
                     return Function.prototype.bind.call(f).tag;
                 })();"
            ),
            "42"
        );
    }

    /// The value `++x` reads out of its binding before it converts it (ECMA-262 17th ed, 13.4.4.1 step
    /// 3): the conversion's trap getter unbinds it and then makes an object, and a proxy's internal
    /// method puts the proxy's target and handler on the stack, not the proxy.
    #[test]
    fn the_value_an_update_read_while_its_conversion_unbinds_it() {
        assert_eq!(
            said(
                "var said = (function () {
                     var x = new Proxy({ n: 41 }, {
                         get get() {
                             x = null;
                             [0];
                             return function (t, k, r) { return k === 'valueOf' ? function () { return r.n; } : t[k]; };
                         }
                     });
                     return ++x;
                 })();"
            ),
            "42"
        );
    }

    /// A block's own environment, while the block runs and makes an object (ECMA-262 17th ed,
    /// 14.2.2).
    #[test]
    fn a_blocks_environment_while_the_block_runs() {
        assert_eq!(said("var said; { let o = { x: 40 }; [0]; said = o.x + 2; }"), "42");
    }

    /// A value a typed array's `from` gathered from an iterator, which only its list holds while the
    /// iterator's next step makes an object: it converts the values after the walk (ECMA-262 17th
    /// ed, 23.2.2.1 step 6).
    #[test]
    fn a_value_a_typed_arrays_from_gathered_while_the_next_step_makes_an_object() {
        assert_eq!(
            said(
                "var said = (function () {
                     function* g() { yield { valueOf: function () { return 40; } }; yield 2; }
                     var t = Uint8Array.from(g());
                     return t[0] + t[1];
                 })();"
            ),
            "42"
        );
    }

    /// A function's own environment, while its body runs and makes an object (ECMA-262 17th ed,
    /// 10.2.1.1 step 7).
    #[test]
    fn a_functions_environment_while_its_body_runs() {
        assert_eq!(said("var said = (function () { var o = { x: 40 }; [0]; return o.x + 2; })();"), "42");
    }

    /// An element `JSON.parse` read into an array, which only the reader's list holds while the next
    /// element, an object, is made.
    #[test]
    fn an_element_json_parse_read_while_the_next_is_made() {
        assert_eq!(said(r#"var a = JSON.parse('[{"x":40},{"x":2}]'); var said = a[0].x + a[1].x;"#), "42");
    }

    /// A `with` statement's object, while its body runs and makes an object (ECMA-262 17th ed,
    /// 14.11.2).
    #[test]
    fn a_with_statements_object_while_its_body_runs() {
        assert_eq!(said("var said; with ({ x: 40 }) { [0]; said = x + 2; }"), "42");
    }

    /// A host function's own object, which nothing but the host holds when it hands it to
    /// `array_from`: `array_from` makes the array, and the array then holds it.
    fn wrap(interpreter: &mut Interpreter, _this: JsValue, _arguments: &[JsValue]) -> Completion {
        let held_by_the_host_alone = JsValue::Object(interpreter.heap.allocate(Object::new(None)));
        Completion::Normal(interpreter.array_from(vec![held_by_the_host_alone]))
    }

    #[test]
    fn a_value_a_host_hands_to_array_from() {
        let source = "var w = wrap(); var said = typeof w[0];";
        let mut plain = Interpreter::new();
        plain.define_host_function("wrap", 0, wrap);
        assert_eq!(said_in(&mut plain, source), "object");
        let mut collecting = Interpreter::new();
        collecting.define_host_function("wrap", 0, wrap);
        collecting.collect_at_every_allocation = true;
        assert_eq!(said_in(&mut collecting, source), "object");
    }

    /// A `for`-`in` loop's key holders: the loop takes each level's keys before its body runs and
    /// asks each key's holder again before it visits the key, since a key deleted before it is
    /// visited is not visited (ECMA-262 17th ed, 14.7.5.9); the body here re-parents the object
    /// away from the prototype holding the next key, unbinds that prototype and makes an object.
    #[test]
    fn a_for_in_loops_key_holders_when_its_body_re_parents_the_object() {
        assert_eq!(
            said(
                "var said = (function () {
                     var p = { a: 1 };
                     var o = Object.create(p); o.b = 2;
                     var keys = [];
                     for (var k in o) { keys.push(k); Object.setPrototypeOf(o, null); p = null; [0]; }
                     return keys.join();
                 })();"
            ),
            "b,a"
        );
    }

    /// The object a `for`-`in` loop is taking keys from, a proxy that the `getPrototypeOf` trap of the
    /// level before made and nothing else holds, while its own traps make objects: a trap is handed
    /// the proxy's target, not the proxy (ECMA-262 17th ed, 10.5.5 step 7; 10.5.11 step 7).
    #[test]
    fn the_level_a_for_in_loop_takes_its_keys_from_while_its_traps_make_objects() {
        assert_eq!(
            said(
                "var said = (function () {
                     var traps = {
                         ownKeys: function (t) { [0]; return Reflect.ownKeys(t); },
                         getOwnPropertyDescriptor: function (t, k) { [0]; return Reflect.getOwnPropertyDescriptor(t, k); }
                     };
                     var last = { b: 2 }; Object.setPrototypeOf(last, null);
                     var first = new Proxy({ a: 1 }, { getPrototypeOf: function () { return new Proxy(last, traps); } });
                     var keys = [];
                     for (var k in first) { keys.push(k); }
                     return keys.join();
                 })();"
            ),
            "a,b"
        );
    }

    /// The values `Array.from` maps from an array-like (ECMA-262 17th ed, 23.1.2.1), each a call's
    /// result that only the built-in's list holds while it maps the next one, which makes objects.
    #[test]
    fn the_values_array_from_maps_while_it_maps_the_next() {
        assert_eq!(
            said(
                "var said = (function () {
                     var mapped = Array.from({ length: 2 }, function (_, i) { [0]; return { x: 20 + i * 2 }; });
                     return mapped[0].x + mapped[1].x;
                 })();"
            ),
            "42"
        );
    }

    /// The object a `toJSON` method answers (ECMA-262 17th ed, 25.5.4.2 step 2), a call's result
    /// that only the call's cut-back keeps, while `JSON.stringify` asks that object, a proxy, for
    /// its keys through a trap that makes an object. A trap is handed the proxy's target, not the
    /// proxy (10.5.11 step 7).
    #[test]
    fn the_proxy_a_to_json_method_answers_while_its_own_keys_trap_makes_an_object() {
        assert_eq!(
            said(
                "var said = JSON.stringify({ toJSON: function () {
                     return new Proxy({ a: 42 }, { ownKeys: function (t) { [0]; return Reflect.ownKeys(t); } });
                 } });"
            ),
            r#"{"a":42}"#
        );
    }

    /// The array `map` makes with its receiver's species constructor before it calls the callback
    /// (ECMA-262 17th ed, 23.1.3.21 step 4; 10.4.2.3), a construction's result that only the
    /// built-in holds while the callback runs and makes objects.
    #[test]
    fn the_array_map_constructs_while_its_callback_makes_objects() {
        assert_eq!(
            said(
                "var said = (function () {
                     class Mine extends Array {}
                     var source = Mine.of(1, 2);
                     var mapped = source.map(function (x) { [0]; return x * 20 + 1; });
                     return (mapped instanceof Mine) + ':' + (mapped[0] + mapped[1]);
                 })();"
            ),
            "true:62"
        );
    }

    /// The value a statement list completes with, while a later statement of it that completes with
    /// none (a declaration, ECMA-262 17th ed, 14.3.2.1) makes an object: the script's completion is
    /// that value (14.2.2).
    #[test]
    fn a_statement_lists_value_while_a_later_declaration_makes_an_object() {
        for collect in [false, true] {
            let mut interpreter = Interpreter::new();
            interpreter.collect_at_every_allocation = collect;
            let completion = interpreter.run_source("({ x: 42 }); var later = [0];").expect("compiles");
            let Completion::Normal(value) = completion else { panic!("the run ended {completion:?}") };
            let JsValue::Object(id) = value else { panic!("the script completed with {value:?}") };
            let x = interpreter.object(id).own(&crate::object::PropertyKey::from_str("x")).cloned();
            assert!(
                matches!(x.and_then(|p| p.data_value().cloned()), Some(JsValue::Number(n)) if n == 42.0),
                "the script's completion lost its object (collecting: {collect})"
            );
        }
    }
}

#[cfg(test)]
mod a_finished_part_of_a_statement_keeps_nothing {
    use crate::interpreter::{Completion, Interpreter};
    use crate::value::JsValue;

    /// `freed()`, for a program to call: collects, and answers how many objects that freed.
    fn freed(interpreter: &mut Interpreter, _this: JsValue, _arguments: &[JsValue]) -> Completion {
        let freed = interpreter.collect_now();
        Completion::Normal(JsValue::Number(freed as f64))
    }

    /// The parts of a `try` statement run one after another (ECMA-262 17th ed, 14.15.3), and what only
    /// a finished part held is garbage while the next one runs: here an object each part's own `let`
    /// held, in the block before a `catch`, the block before a `finally` and the `catch` before one.
    #[test]
    fn what_only_a_finished_part_of_a_try_held_is_garbage_in_the_next() {
        let mut interpreter = Interpreter::new();
        interpreter.define_host_function("freed", 0, freed);
        let source = "
            var block_to_catch = 0, block_to_finally = 0, catch_to_finally = 0;
            freed();
            try { let held = {}; throw 1; } catch (e) { block_to_catch = freed(); }
            freed();
            try { let held = {}; } finally { block_to_finally = freed(); }
            freed();
            try { throw 1; } catch (e) { let held = {}; } finally { catch_to_finally = freed(); }";
        let completion = interpreter.run_source(source).expect("the program compiles");
        assert!(matches!(completion, Completion::Normal(_)), "the run ended {completion:?}");
        let mut answers = Vec::new();
        for name in ["block_to_catch", "block_to_finally", "catch_to_finally"] {
            answers.push((name, interpreter.global(name)));
        }
        let one = Some(JsValue::Number(1.0));
        assert!(answers.iter().all(|(_, freed)| *freed == one), "each part's object, freed in the next: {answers:?}");
    }
}

#[cfg(test)]
mod between_runs_the_root_stack_holds_nothing {
    use crate::interpreter::Interpreter;

    /// A run leaves nothing on the root stack, however it ends.
    #[test]
    fn a_run_leaves_the_root_stack_empty() {
        let mut interpreter = Interpreter::new();
        for source in ["var o = { a: [1, { b: 2 }] }; o.a[1];", "(function () { throw { x: 1 }; })();"] {
            let _ = interpreter.run_source(source).expect("compiles");
            assert_eq!(interpreter.roots.objects().len(), 0, "objects left on the root stack after `{source}`");
            assert_eq!(interpreter.roots.scopes().len(), 0, "environments left on the root stack after `{source}`");
        }
    }
}

#[cfg(test)]
mod the_root_stack_asks_for_its_room_in_a_way_the_heap_can_refuse {
    use super::{HEADROOM_FOR_OBJECTS, HEADROOM_FOR_SCOPES, ROOM_FOR_OBJECTS, ROOM_FOR_SCOPES, RootMark};
    use crate::interpreter::{Completion, Interpreter, NativeFn, Scope};
    use crate::object::Object;
    use crate::value::{JsValue, ObjectId};
    use std::cell::Cell;

    /// The reserve the heap probes below keep.
    const RESERVE: usize = 1024;

    std::thread_local! {
        /// How many bytes beyond the reserve [`probed`] says the heap has free.
        static BEYOND_THE_RESERVE: Cell<usize> = const { Cell::new(0) };
    }

    /// A heap with its reserve free and [`BEYOND_THE_RESERVE`] more.
    fn probed() -> (usize, usize) {
        (0, RESERVE + BEYOND_THE_RESERVE.with(Cell::get))
    }

    /// An interpreter whose heap the probe reports, with `beyond` bytes free beyond the reserve, its
    /// root stack empty, and an object no root holds.
    fn interpreter_with(beyond: usize) -> (Interpreter, ObjectId) {
        BEYOND_THE_RESERVE.with(|room| room.set(beyond));
        let mut interpreter = Interpreter::new();
        interpreter.set_heap_probe(probed, RESERVE);
        interpreter.cut_back(RootMark::EMPTY);
        let object = interpreter.allocate(Object::new(None));
        (interpreter, object)
    }

    /// Puts `object` on the root stack until it holds `objects` of them.
    fn fill(interpreter: &mut Interpreter, object: ObjectId, objects: usize) {
        while interpreter.roots.objects().len() < objects {
            interpreter.root_object(object);
        }
    }

    /// A push that leaves the stack less than its headroom asks for more room, and a heap with room
    /// to spare gives it.
    #[test]
    fn a_push_into_the_headroom_grows_the_stack_where_the_heap_has_room() {
        let (mut interpreter, object) = interpreter_with(1 << 20);
        fill(&mut interpreter, object, ROOM_FOR_OBJECTS - HEADROOM_FOR_OBJECTS + 1);
        assert!(interpreter.roots.objects.entries.capacity() > ROOM_FOR_OBJECTS, "the stack did not grow");
        assert!(!interpreter.heap_is_exhausted(), "a program was told of room the heap gave");
    }

    /// The program is not told of room the heap refuses the stack, its headroom or an entry's: it is
    /// told it is out of memory when its heap is ([`Interpreter::set_heap_probe`]), and this heap has
    /// its reserve free.
    #[test]
    fn a_program_is_not_told_of_room_the_heap_refuses_the_stack() {
        let (mut interpreter, object) = interpreter_with(0);
        fill(&mut interpreter, object, ROOM_FOR_OBJECTS - HEADROOM_FOR_OBJECTS + 1);
        assert_eq!(interpreter.roots.objects.entries.capacity(), ROOM_FOR_OBJECTS, "the stack grew beyond what the probe allowed");
        assert!(!interpreter.heap_is_exhausted(), "the program was told of the headroom the heap refused");
        fill(&mut interpreter, object, ROOM_FOR_OBJECTS);
        interpreter.root_object(object);
        assert_eq!(interpreter.roots.objects().len(), ROOM_FOR_OBJECTS, "an object was pushed onto a full stack");
        assert!(interpreter.roots.has_left_out(), "the object the stack had no room for was not left out");
        assert!(!interpreter.heap_is_exhausted(), "the program was told of the object left out");
        interpreter.cut_back(RootMark { objects: ROOM_FOR_OBJECTS - 1, scopes: 0 });
        assert!(!interpreter.roots.has_left_out(), "a cut-back below the object's place did not take it off");
    }

    /// A safe point that finds room in the heap again ends what the last `catch` was given, though the
    /// stack has left an object out: the program's next request is held to the whole reserve.
    #[test]
    fn a_safe_point_that_finds_room_in_the_heap_again_forgets_the_last_catch() {
        let (mut interpreter, object) = interpreter_with(0);
        interpreter.heap_floor = Some(1);
        fill(&mut interpreter, object, ROOM_FOR_OBJECTS);
        interpreter.root_object(object);
        assert!(interpreter.roots.has_left_out(), "the object found room on a full stack");
        BEYOND_THE_RESERVE.with(|room| room.set(RESERVE / 2));
        let _ = interpreter.heap_is_exhausted();
        assert_eq!(interpreter.heap_floor, None, "a request may still take the heap down to the last `catch`'s floor");
    }

    /// `held_now()`, for a program to call: how many objects the root stack holds.
    fn objects_held(interpreter: &mut Interpreter, _this: JsValue, _arguments: &[JsValue]) -> Completion {
        Completion::Normal(JsValue::Number(interpreter.roots.objects().len() as f64))
    }

    /// `held_now()`, for a program to call: how many environments the root stack holds.
    fn environments_held(interpreter: &mut Interpreter, _this: JsValue, _arguments: &[JsValue]) -> Completion {
        Completion::Normal(JsValue::Number(interpreter.roots.scopes().len() as f64))
    }

    /// `report()` asks for a string its heap refuses, and answers what the `catch` and the `finally`
    /// then did. The first thing each does is a call, and the `catch` goes on to call in a loop.
    /// `filled` is what the root stack held in the `try`, but for what the call that asks puts there.
    const REPORT: &str = "
        var held = {}, three = { name: 3 }, answer = 'nothing', filled = 0;
        var idle = held_now();
        function name(e) { return e.name; }
        function report() {
            var said = 'nothing', calls = 0;
            try { filled = held_now() - idle; 'x'.repeat(100000); said = 'repeated'; }
            catch (e) {
                said = name(e);
                for (var i = 0; i < 3; i++) { if (name(e) === said) calls++; }
            } finally {
                if (name(three) === 3) calls++;
            }
            return said + ' ' + calls;
        }";

    /// What `report()` answers where its `catch` and its `finally` ran whole.
    const REPORTED: &str = "RangeError 4";

    /// Bytes beyond the reserve with room for the stack to grow, and none for `report()`'s string.
    const ROOM_TO_GROW: usize = 64 * 1024;

    /// The host stack of the thread the sweeps run on: more than the deepest of their programs takes
    /// in a debug build.
    const SWEEP_STACK: usize = 8 * 1024 * 1024;

    /// Runs `program`, which leaves what `report()` answers in `answer`, on a heap with `beyond`
    /// bytes free beyond its reserve. Answers `filled` and `answer`, or how the run ended where
    /// nothing caught what it threw.
    fn reported(beyond: usize, held_now: NativeFn, program: &str) -> (usize, String) {
        let (mut interpreter, _) = interpreter_with(1 << 20);
        interpreter.set_stack_budget(SWEEP_STACK / 2);
        interpreter.define_host_function("held_now", 0, held_now);
        let ready = interpreter.run_source(REPORT).expect("the setup compiles");
        assert!(matches!(ready, Completion::Normal(_)), "the setup ended {ready:?}");
        BEYOND_THE_RESERVE.with(|room| room.set(beyond));
        let answer = match interpreter.run_source(program).expect("the program compiles") {
            Completion::Normal(_) => interpreter.global("answer").expect("`answer` is declared"),
            Completion::Throw(value) => return (0, format!("uncaught, {}", interpreter.describe(&value))),
            other => panic!("the run ended {other:?}"),
        };
        let filled = match interpreter.global("filled") {
            Some(JsValue::Number(filled)) => filled as usize,
            other => panic!("`filled` is {other:?}"),
        };
        (filled, interpreter.describe(&answer))
    }

    /// Runs each program twice: on a heap with room for the stack to grow, which says what the stack
    /// holds in the `try`, and on one `beyond` bytes past its reserve, too few for that growth, where
    /// the program must answer the same. A failure names every fill it fails at.
    #[track_caller]
    fn reported_at_every_fill(beyond: usize, held_now: NativeFn, programs: Vec<String>) {
        let sweep = move || {
            let mut failed = Vec::new();
            for program in programs {
                let (filled, answer) = reported(ROOM_TO_GROW, held_now, &program);
                assert_eq!(answer, REPORTED, "on a heap with room: `{program}`");
                let (_, answer) = reported(beyond, held_now, &program);
                if answer != REPORTED {
                    failed.push(format!("{filled} ({answer})"));
                }
            }
            failed
        };
        let thread = std::thread::Builder::new().stack_size(SWEEP_STACK).spawn(sweep).expect("a thread for the sweep");
        let failed = thread.join().expect("each program answers on a heap with room");
        assert!(failed.is_empty(), "failed with this many entries on the stack in the `try`: {}", failed.join("; "));
    }

    /// A `catch` and a `finally` call and loop however many objects the frames around their `try`
    /// hold, on a heap that refuses the stack's objects more room: from a stack that holds almost
    /// nothing to one that is full before the `try` begins. Each operand of the comma expression
    /// stays on the stack while the last one runs.
    #[test]
    fn a_catch_calls_and_loops_however_many_objects_the_frames_around_it_hold() {
        let beyond = 2 * ROOM_FOR_OBJECTS * core::mem::size_of::<ObjectId>() - 1;
        let programs = (0..=ROOM_FOR_OBJECTS)
            .map(|operands| format!("(function (o) {{ ({}answer = report()); }})(held);", "o, ".repeat(operands)))
            .collect();
        reported_at_every_fill(beyond, objects_held, programs);
    }

    /// The same, for the environments of the blocks around the `try`.
    #[test]
    fn a_catch_calls_and_loops_however_many_environments_the_blocks_around_it_hold() {
        let beyond = 2 * ROOM_FOR_SCOPES * core::mem::size_of::<Scope>() - 1;
        let programs = (0..=ROOM_FOR_SCOPES + 2)
            .map(|blocks| {
                let opened: String = (0..blocks).map(|block| format!("{{ let v{block} = {block}; ")).collect();
                format!("{opened}answer = report();{}", " }".repeat(blocks))
            })
            .collect();
        reported_at_every_fill(beyond, environments_held, programs);
    }

    /// `live_bytes()`, for a program to call: what the live objects take, their places in the object
    /// table and their own properties' stores.
    fn live_bytes(interpreter: &mut Interpreter, _this: JsValue, _arguments: &[JsValue]) -> Completion {
        let census = interpreter.realm_census();
        Completion::Normal(JsValue::Number((census.object_struct_bytes + census.property_store_bytes) as f64))
    }

    /// While an object is left out no collection runs: the run finds every object it still uses, and
    /// what it makes meanwhile stays in the heap. Once the call whose arguments filled the stack has
    /// returned, the next collection gives all of it back. The interpreter here collects after every
    /// object it makes; the arguments are objects only the call's own list holds until it is made.
    #[test]
    fn what_a_run_makes_while_an_object_is_left_out_is_given_back_once_the_stack_is_shorter() {
        const ARGUMENTS: usize = 40;
        const MADE: usize = 200;
        let (mut interpreter, _) = interpreter_with(ROOM_TO_GROW);
        interpreter.define_host_function("live_bytes", 0, live_bytes);
        let setup = "
            var before = 0, during = 0, after = 0, total = 0;
            function make(n) { for (var i = 0; i < n; i++) { ({}); } during = live_bytes(); return { x: 0 }; }
            function sum() { var s = 0; for (var i = 0; i < arguments.length; i++) s += arguments[i].x; return s; }";
        let ready = interpreter.run_source(setup).expect("the setup compiles");
        assert!(matches!(ready, Completion::Normal(_)), "the setup ended {ready:?}");
        BEYOND_THE_RESERVE.with(|room| room.set(2 * ROOM_FOR_OBJECTS * core::mem::size_of::<ObjectId>() - 1));
        interpreter.collect_at_every_allocation = true;
        let arguments: String = (0..ARGUMENTS).map(|x| format!("{{ x: {x} }}, ")).collect();
        let program =
            format!("({{}}); before = live_bytes(); total = sum({arguments}make({MADE})); ({{}}); after = live_bytes();");
        match interpreter.run_source(&program).expect("the program compiles") {
            Completion::Normal(_) => {}
            Completion::Throw(value) => panic!("the run ended uncaught: {}", interpreter.describe(&value)),
            other => panic!("the run ended {other:?}"),
        }
        let number = |name: &str| match interpreter.global(name) {
            Some(JsValue::Number(number)) => number as usize,
            other => panic!("`{name}` is {other:?}"),
        };
        assert_eq!(number("total"), ARGUMENTS * (ARGUMENTS - 1) / 2, "an argument was lost");
        let made = MADE * core::mem::size_of::<Object>();
        let kept = number("during") - number("before");
        assert!(kept >= made, "a collection ran while an object was left out: `make` made {made} B, and {kept} B were left");
        assert_eq!(number("after"), number("before"), "what the call made was not given back after it");
    }

    /// An environment is left out as an object is: the stack's environments have room and headroom
    /// of their own.
    #[test]
    fn an_environment_is_left_out_where_the_heap_refuses_its_room() {
        let (mut interpreter, _) = interpreter_with(0);
        let scope = Scope::clone(&interpreter.global);
        while interpreter.roots.scopes().len() < ROOM_FOR_SCOPES {
            interpreter.root_scope(&scope);
        }
        assert_eq!(interpreter.roots.scopes.entries.capacity(), ROOM_FOR_SCOPES, "the environments grew beyond what the probe allowed");
        assert!(!interpreter.roots.has_left_out(), "an environment was left out with room on the stack");
        interpreter.root_scope(&scope);
        assert_eq!(interpreter.roots.scopes().len(), ROOM_FOR_SCOPES, "an environment was pushed onto a full stack");
        assert!(interpreter.roots.has_left_out(), "the environment the stack had no room for was not left out");
        interpreter.cut_back(RootMark { objects: 0, scopes: ROOM_FOR_SCOPES - HEADROOM_FOR_SCOPES });
        assert!(!interpreter.roots.has_left_out(), "a cut-back below the environment's place left it out");
    }

    /// Each part of the stack asks for its own room: a heap that has too little for the objects still
    /// gives the environments theirs.
    #[test]
    fn each_part_of_the_root_stack_asks_for_its_own_room() {
        let for_environments = 2 * ROOM_FOR_SCOPES * core::mem::size_of::<Scope>();
        assert!(for_environments < 2 * ROOM_FOR_OBJECTS * core::mem::size_of::<ObjectId>());
        let (mut interpreter, object) = interpreter_with(for_environments);
        fill(&mut interpreter, object, ROOM_FOR_OBJECTS - HEADROOM_FOR_OBJECTS + 1);
        let scope = Scope::clone(&interpreter.global);
        for _ in 0..=ROOM_FOR_SCOPES {
            interpreter.root_scope(&scope);
        }
        assert!(!interpreter.roots.has_left_out(), "an environment was left out for want of the objects' room");
        assert_eq!(interpreter.roots.scopes().len(), ROOM_FOR_SCOPES + 1);
    }

    /// A cut-back takes off what was put on the stack after its mark was taken, the entries left out
    /// among it, and no entry left out before.
    #[test]
    fn a_cut_back_takes_off_the_entries_left_out_after_its_mark_and_no_others() {
        let (mut interpreter, object) = interpreter_with(0);
        fill(&mut interpreter, object, ROOM_FOR_OBJECTS);
        let full = interpreter.roots_mark();
        interpreter.root_object(object);
        let one_left_out = interpreter.roots_mark();
        interpreter.root_object(object);
        interpreter.cut_back(one_left_out);
        assert!(interpreter.roots.has_left_out(), "a cut-back took off an object left out before its mark");
        interpreter.cut_back(full);
        assert!(!interpreter.roots.has_left_out(), "a cut-back kept an object left out after its mark");
    }

    /// A stack that has left an entry out takes no other until a cut-back has taken that entry off,
    /// though the heap has room again by then: an entry put on after it would give the stack a mark
    /// that says nothing is left out below it.
    #[test]
    fn a_stack_that_has_left_an_object_out_takes_no_other_though_the_heap_has_room_again() {
        let (mut interpreter, object) = interpreter_with(0);
        fill(&mut interpreter, object, ROOM_FOR_OBJECTS);
        interpreter.root_object(object);
        BEYOND_THE_RESERVE.with(|room| room.set(1 << 20));
        interpreter.root_object(object);
        let after_both = interpreter.roots_mark();
        interpreter.root_object(object);
        interpreter.cut_back(after_both);
        assert!(interpreter.roots.has_left_out(), "the stack forgot the object it left out");
        assert_eq!(interpreter.roots.objects().len(), ROOM_FOR_OBJECTS, "the stack took an object after the one it left out");
    }

    /// An object the collector reaches without the stack needs no place on it: one of the realm's, or
    /// the error thrown where the heap has no room for a new one. A full stack leaves neither out.
    #[test]
    fn a_full_stack_leaves_out_no_object_the_collector_reaches_without_it() {
        let (mut interpreter, object) = interpreter_with(0);
        fill(&mut interpreter, object, ROOM_FOR_OBJECTS);
        let of_the_realm = interpreter.intrinsics.array_prototype;
        interpreter.root_object(of_the_realm);
        assert!(!interpreter.roots.has_left_out(), "an object of the realm was left out");
        let error = interpreter.heap_error.clone().expect("the error is made with the probe");
        interpreter.root_value(&error);
        assert!(!interpreter.roots.has_left_out(), "the error made with the probe was left out");
        interpreter.root_object(object);
        assert!(interpreter.roots.has_left_out(), "an object of the program was not left out");
    }

    /// A push that finds the stack full asks for room once more before it leaves its entry out, so a
    /// heap that has room again by then gives it.
    #[test]
    fn a_full_stack_asks_again_before_it_leaves_an_entry_out() {
        let (mut interpreter, object) = interpreter_with(0);
        fill(&mut interpreter, object, ROOM_FOR_OBJECTS);
        BEYOND_THE_RESERVE.with(|room| room.set(1 << 20));
        interpreter.root_object(object);
        assert_eq!(interpreter.roots.objects().len(), ROOM_FOR_OBJECTS + 1, "the object was left out");
        assert!(!interpreter.roots.has_left_out(), "the stack left an entry out with room given");
    }

    /// No collection runs while the stack has left an entry out: the object only the entry would
    /// have held is still there after one is asked for, and once a cut-back has taken the stack below
    /// the entry's place, a collection frees it.
    #[test]
    fn no_collection_runs_while_the_root_stack_has_left_an_entry_out() {
        let (mut interpreter, filler) = interpreter_with(0);
        fill(&mut interpreter, filler, ROOM_FOR_OBJECTS);
        let left_out = interpreter.allocate(Object::new(None));
        assert!(interpreter.roots.has_left_out(), "the new object found room on a full stack");
        assert_eq!(interpreter.collect_now(), 0, "a collection ran while the stack had left an entry out");
        let _ = interpreter.object(left_out);
        interpreter.cut_back(RootMark::EMPTY);
        assert!(interpreter.collect_now() >= 2, "the objects only the stack held were not freed after the cut-back");
    }
}

#[cfg(test)]
mod each_loop_keeps_the_root_stack_within_a_bound {
    use crate::interpreter::{Completion, Interpreter};
    use crate::value::JsValue;

    /// The most entries the root stack may hold while one of the walks below runs: far more than one
    /// turn of any loop below needs, and far fewer than any walk's elements.
    const BOUND: usize = 100;

    #[track_caller]
    fn run(interpreter: &mut Interpreter, source: &str) {
        match interpreter.run_source(source) {
            Ok(Completion::Normal(_)) => {}
            Ok(Completion::Throw(value)) => panic!("`{source}` ended uncaught: {}", interpreter.describe(&value)),
            Ok(other) => panic!("`{source}` ended {other:?}"),
            Err(error) => panic!("`{source}` does not compile: {error}"),
        }
    }

    /// Runs `setup`, then `walk` in the same interpreter, and checks that the root stack held no
    /// more than [`BOUND`] entries while `walk` ran: each turn of its loop gives back what the turn
    /// put on the stack, but for what the loop keeps.
    #[track_caller]
    fn bounded(setup: &str, walk: &str) {
        bounded_in(Interpreter::new(), setup, walk, 0);
    }

    /// [`bounded`], for a walk that holds `held` entries by design besides: the values a built-in
    /// gathers into a list before it makes the list an array, or a call's own arguments.
    #[track_caller]
    fn bounded_holding(setup: &str, walk: &str, held: usize) {
        bounded_in(Interpreter::new(), setup, walk, held);
    }

    #[track_caller]
    fn bounded_in(mut interpreter: Interpreter, setup: &str, walk: &str, held: usize) {
        run(&mut interpreter, setup);
        interpreter.roots.reset_high_water();
        run(&mut interpreter, walk);
        let high = interpreter.roots.high_water();
        assert!(
            high <= held + BOUND,
            "the root stack held {high} entries during `{walk}`, which holds {held} by design"
        );
    }

    /// An array of a hundred thousand numbers, `a`.
    const NUMBERS: &str = "var a = []; for (var i = 0; i < 100000; i++) a.push(i);";

    /// An object of two thousand properties, `o`, each holding an object: fewer than the arrays'
    /// hundred thousand elements, since adding a property and walking an object's keys each take time
    /// that grows with how many keys the object has, and twenty times the bound is enough to see a
    /// loop that keeps a turn's entries.
    const PROPERTIES: &str = "var o = {}; for (var i = 0; i < 2000; i++) o['k' + i] = { i: i };";

    #[test]
    fn a_for_loop_with_a_let_head() {
        bounded("", "for (let i = 0; i < 100000; i++) { [i]; }");
    }

    #[test]
    fn a_for_loop_with_a_var_head() {
        bounded("", "for (var i = 0; i < 100000; i++) { [i]; }");
    }

    #[test]
    fn a_while_loop() {
        bounded("", "var i = 0; while (i < 100000) { [i]; i++; }");
    }

    #[test]
    fn a_do_while_loop() {
        bounded("", "var i = 0; do { [i]; i++; } while (i < 100000);");
    }

    #[test]
    fn a_for_in_loop() {
        bounded(PROPERTIES, "for (var k in o) { [k]; }");
    }

    #[test]
    fn a_for_of_loop() {
        bounded(NUMBERS, "for (var v of a) { [v]; }");
    }

    /// A `for`-`in` loop taking a proxy's keys: each key's enumerable test is the proxy's own
    /// `[[GetOwnProperty]]` (ECMA-262 17th ed, 14.7.5.9).
    #[test]
    fn a_for_in_loop_over_a_proxy() {
        bounded(PROPERTIES, "for (var k in new Proxy(o, {})) {}");
    }

    /// A `for`-`in` loop walking a chain of proxies that give it no key (ECMA-262 17th ed, 14.7.5.9):
    /// it asks none of them again, so it keeps none.
    #[test]
    fn a_for_in_loop_over_a_chain_of_proxies_with_no_keys() {
        bounded(PROXY_CHAIN, "for (var k in chain) {}");
    }

    /// A `for`-`in` loop walking a chain of proxies that each give it a key. The loop asks each proxy
    /// again before it visits its key, since a key deleted by then is not visited (ECMA-262 17th ed,
    /// 14.7.5.9), so it keeps every one, an entry each.
    #[test]
    fn a_for_in_loop_over_a_chain_of_proxies_with_a_key_each() {
        bounded_holding(
            "var made = 0;
             function link() { var target = {}; target['k' + made] = made; return new Proxy(target, handler); }
             var handler = { getPrototypeOf: function () { return ++made < 2000 ? link() : null; } };
             var chain = link();",
            "for (var k in chain) {}",
            2000,
        );
    }

    /// The body of a `for`-`in` loop runs with nothing of the loop's walk over the keys on the root
    /// stack but the objects it asks again: a proxy whose traps end the walk leaves no more there than
    /// an object with the same key and no prototype.
    #[test]
    fn a_for_in_loops_body_runs_with_the_walks_entries_given_back() {
        fn held_now(interpreter: &mut Interpreter, _this: JsValue, _arguments: &[JsValue]) -> Completion {
            Completion::Normal(JsValue::Number(interpreter.roots.objects().len() as f64))
        }
        let mut interpreter = Interpreter::new();
        interpreter.define_host_function("held_now", 0, held_now);
        run(
            &mut interpreter,
            "var plain = Object.create(null); plain.a = 1;
             var proxy = new Proxy({ a: 1 }, { getPrototypeOf: function () { return null; } });
             var over_plain = 0, over_proxy = 0;
             for (var k in plain) { over_plain = held_now(); }
             for (var k in proxy) { over_proxy = held_now(); }",
        );
        assert!(matches!(interpreter.global("over_plain"), Some(JsValue::Number(held)) if held > 0.0));
        assert_eq!(interpreter.global("over_proxy"), interpreter.global("over_plain"));
    }

    /// A `for`-`in` loop whose body deletes every key but the first, so one turn passes over all the
    /// deleted ones, which are not visited (ECMA-262 17th ed, 14.7.5.9), asking the proxy for each.
    #[test]
    fn a_for_in_loop_passing_over_deleted_keys() {
        bounded(
            &format!("{PROPERTIES} var p = new Proxy(o, {{}});"),
            "var first = true;
             for (var k in p) { if (first) { first = false; for (var j = 1; j < 2000; j++) delete o['k' + j]; } }",
        );
    }

    #[test]
    fn a_spread_into_an_array() {
        bounded(NUMBERS, "var b = [...a];");
    }

    #[test]
    fn a_spread_into_a_call() {
        bounded(NUMBERS, "function f() { return 0; } f(...a);");
    }

    #[test]
    fn an_array_patterns_rest_element() {
        bounded(NUMBERS, "var [...rest] = a;");
    }

    #[test]
    fn an_object_spread() {
        bounded(PROPERTIES, "var c = { ...o };");
    }

    #[test]
    fn an_object_patterns_rest_property() {
        bounded(PROPERTIES, "var { ...r } = o;");
    }

    #[test]
    fn a_delegated_yield() {
        bounded(NUMBERS, "function* g() { yield* a; } for (var v of g()) {}");
    }


    /// Two thousand numbers in an array, `n`: twenty times the bound, and few enough that a walk
    /// through a proxy over them stays quick.
    const NUMBER_LIST: &str = "var n = []; for (var i = 0; i < 2000; i++) n.push(i);";

    /// Two thousand objects in an array, `a`: reading one puts it on the root stack.
    const OBJECT_LIST: &str = "var a = []; for (var i = 0; i < 2000; i++) a.push({ i: i });";

    /// Two thousand numbers in an array, `n`, and `p`, a proxy over it with no traps: each of the
    /// proxy's internal methods puts its target and its handler on the root stack.
    const PROXIED_NUMBERS: &str =
        "var n = []; for (var i = 0; i < 2000; i++) n.push(i); var p = new Proxy(n, {});";

    /// An object, `v`, whose conversion to a number or to a string runs its own method (ECMA-262
    /// 17th ed, 7.1.1.1), which the conversion reads and so puts on the root stack; and an array,
    /// `vs`, holding it two thousand times.
    const CONVERTIBLES: &str = "var v = { valueOf: function () { return 65; }, toString: function () { return 'x'; } };
                                var vs = []; for (var i = 0; i < 2000; i++) vs.push(v);";

    /// The entries a call holds by design when it is handed [`CONVERTIBLES`]' `vs` by a spread:
    /// each argument twice, once in the spread's list and once as the call's own.
    const SPREAD_ARGUMENTS: usize = 4000;

    /// A chain of two thousand proxies, `chain`: each one's `getPrototypeOf` trap makes the next,
    /// and the last answers `null`.
    const PROXY_CHAIN: &str = "var made = 0;
                               var handler = { getPrototypeOf: function () { return ++made < 2000 ? new Proxy({}, handler) : null; } };
                               var chain = new Proxy({}, handler);";

    #[test]
    fn array_push() {
        bounded(PROXIED_NUMBERS, "p.push(...n);");
    }

    #[test]
    fn array_join() {
        bounded(OBJECT_LIST, "a.join();");
    }

    #[test]
    fn array_to_locale_string() {
        bounded(OBJECT_LIST, "a.toLocaleString();");
    }

    #[test]
    fn array_index_of() {
        bounded(OBJECT_LIST, "a.indexOf(null);");
    }

    #[test]
    fn array_slice() {
        bounded(OBJECT_LIST, "a.slice();");
    }

    /// `concat` appending numbers to an array its receiver's species makes: a proxy (ECMA-262 17th
    /// ed, 23.1.3.2 step 2; 10.4.2.3).
    #[test]
    fn array_concat_appending_its_arguments() {
        bounded(
            &format!(
                "{NUMBER_LIST} var c = []; c.constructor = {{}};
                 c.constructor[Symbol.species] = function () {{ return new Proxy([], {{}}); }};"
            ),
            "c.concat(...n);",
        );
    }

    #[test]
    fn array_concat_spreading_an_array() {
        bounded(OBJECT_LIST, "a.concat();");
    }

    #[test]
    fn array_last_index_of() {
        bounded(OBJECT_LIST, "a.lastIndexOf(null);");
    }

    #[test]
    fn array_shift() {
        bounded(OBJECT_LIST, "a.shift();");
    }

    #[test]
    fn array_unshift_moving_the_elements() {
        bounded(OBJECT_LIST, "a.unshift(0);");
    }

    #[test]
    fn array_unshift_inserting_its_arguments() {
        bounded(&format!("{NUMBER_LIST} var q = new Proxy([], {{}});"), "q.unshift(...n);");
    }

    /// `splice` collecting what it deletes, then deleting the tail it left (ECMA-262 17th ed,
    /// 23.1.3.31 steps 14 and 16).
    #[test]
    fn array_splice_deleting_everything() {
        bounded(PROXIED_NUMBERS, "p.splice(0);");
    }

    #[test]
    fn array_splice_moving_the_tail_down() {
        bounded(OBJECT_LIST, "a.splice(0, 1);");
    }

    #[test]
    fn array_splice_moving_the_tail_up() {
        bounded(OBJECT_LIST, "a.splice(0, 0, 0);");
    }

    #[test]
    fn array_splice_inserting_its_arguments() {
        bounded(&format!("{NUMBER_LIST} var q = new Proxy([], {{}});"), "q.splice(0, 0, ...n);");
    }

    #[test]
    fn array_fill() {
        bounded(PROXIED_NUMBERS, "p.fill(0);");
    }

    /// `sort` reading its receiver's elements and writing them back (ECMA-262 17th ed, 23.1.3.30;
    /// 23.1.3.30.1), over equal elements, which take one comparison each.
    #[test]
    fn array_sort_reading_and_writing_back() {
        bounded(
            "var z = []; for (var i = 0; i < 2000; i++) z.push(0); var pz = new Proxy(z, {});",
            "pz.sort();",
        );
    }

    #[test]
    fn array_sort_deleting_its_holes() {
        bounded("var h = []; h.length = 2000; var ph = new Proxy(h, {});", "ph.sort();");
    }

    /// `sort`'s comparisons, each a call answering an object that converts to a number (ECMA-262
    /// 17th ed, 23.1.3.30.2 step 4).
    #[test]
    fn array_sort_comparing() {
        bounded(
            &format!("{NUMBER_LIST} var r = {{ valueOf: function () {{ return 0; }} }};"),
            "n.sort(function () { return r; });",
        );
    }

    #[test]
    fn array_includes() {
        bounded(OBJECT_LIST, "a.includes(null);");
    }

    /// `copyWithin` reading each element it copies and writing it (ECMA-262 17th ed, 23.1.3.4).
    #[test]
    fn array_copy_within() {
        bounded(PROXIED_NUMBERS, "p.copyWithin(0, 0);");
    }

    #[test]
    fn array_reverse() {
        bounded(OBJECT_LIST, "a.reverse();");
    }

    #[test]
    fn array_to_reversed() {
        bounded(OBJECT_LIST, "a.toReversed();");
    }

    #[test]
    fn array_to_spliced_copying_the_head() {
        bounded(OBJECT_LIST, "a.toSpliced(2000);");
    }

    #[test]
    fn array_to_spliced_copying_the_tail() {
        bounded(OBJECT_LIST, "a.toSpliced(0, 0);");
    }

    #[test]
    fn array_with() {
        bounded(OBJECT_LIST, "a.with(0, 0);");
    }

    #[test]
    fn array_reduce() {
        bounded(NUMBER_LIST, "n.reduce(function () { return {}; }, 0);");
    }

    #[test]
    fn array_for_each() {
        bounded(NUMBER_LIST, "n.forEach(function () { return {}; });");
    }

    #[test]
    fn array_flat() {
        bounded(OBJECT_LIST, "a.flat();");
    }

    /// The list `apply` makes from an array-like, here a proxy (ECMA-262 17th ed, 7.3.19).
    #[test]
    fn a_list_made_from_an_array_like() {
        bounded(PROXIED_NUMBERS, "(function () {}).apply(null, p);");
    }

    #[test]
    fn object_is_prototype_of() {
        bounded(PROXY_CHAIN, "Object.prototype.isPrototypeOf.call({}, chain);");
    }

    #[test]
    fn object_from_entries() {
        bounded("var e = []; for (var i = 0; i < 2000; i++) e.push(['k', {}]);", "Object.fromEntries(e);");
    }

    /// `Object.assign` over numbers, each of which it wraps in an object (ECMA-262 17th ed,
    /// 20.1.2.1 step 3.a.i).
    #[test]
    fn object_assign_over_its_sources() {
        bounded(NUMBER_LIST, "Object.assign({}, ...n);");
    }

    #[test]
    fn object_assign_over_a_sources_keys() {
        bounded(PROPERTIES, "Object.assign({}, o);");
    }

    #[test]
    fn object_get_own_property_descriptors() {
        bounded(PROPERTIES, "Object.getOwnPropertyDescriptors(o);");
    }

    #[test]
    fn object_values() {
        bounded(
            "var q = {}; for (var i = 0; i < 2000; i++) q['k' + i] = i; var pq = new Proxy(q, {});",
            "Object.values(pq);",
        );
    }

    #[test]
    fn object_lookup_getter() {
        bounded(PROXY_CHAIN, "Object.prototype.__lookupGetter__.call(chain, 'x');");
    }

    #[test]
    fn object_define_properties_reading_the_descriptors() {
        bounded(
            "var d = {}; for (var i = 0; i < 2000; i++) d['k' + i] = { value: i };",
            "Object.defineProperties({}, d);",
        );
    }

    #[test]
    fn object_define_properties_defining_them() {
        bounded(
            "var d = {}; for (var i = 0; i < 2000; i++) d['k' + i] = { value: i };",
            "Object.defineProperties(new Proxy({}, {}), d);",
        );
    }

    #[test]
    fn object_freeze() {
        bounded(PROPERTIES, "Object.freeze(new Proxy(o, {}));");
    }

    #[test]
    fn object_is_frozen() {
        bounded(&format!("{PROPERTIES} Object.freeze(o);"), "Object.isFrozen(new Proxy(o, {}));");
    }

    #[test]
    fn string_from_char_code() {
        bounded_holding(CONVERTIBLES, "String.fromCharCode(...vs);", SPREAD_ARGUMENTS);
    }

    #[test]
    fn string_from_code_point() {
        bounded_holding(CONVERTIBLES, "String.fromCodePoint(...vs);", SPREAD_ARGUMENTS);
    }

    #[test]
    fn string_raw() {
        bounded(OBJECT_LIST, "String.raw({ raw: a });");
    }

    #[test]
    fn string_concat() {
        bounded_holding(CONVERTIBLES, "''.concat(...vs);", SPREAD_ARGUMENTS);
    }

    #[test]
    fn string_replace_all_with_a_function() {
        bounded(
            &format!("{CONVERTIBLES} var s = 'a'.repeat(2000);"),
            "s.replaceAll('a', function () { return v; });",
        );
    }

    #[test]
    fn math_hypot() {
        bounded_holding(CONVERTIBLES, "Math.hypot(...vs);", SPREAD_ARGUMENTS);
    }

    #[test]
    fn math_max() {
        bounded_holding(CONVERTIBLES, "Math.max(...vs);", SPREAD_ARGUMENTS);
    }

    #[test]
    fn typed_array_of() {
        bounded_holding(CONVERTIBLES, "Uint8Array.of(...vs);", SPREAD_ARGUMENTS);
    }

    #[test]
    fn typed_array_from_an_iterable() {
        bounded(NUMBER_LIST, "Uint8Array.from(n);");
    }

    #[test]
    fn typed_array_from_an_array_like_with_a_mapper() {
        bounded(CONVERTIBLES, "Uint8Array.from({ length: 2000 }, function () { return v; });");
    }

    /// A typed array made from an iterable, whose values the constructor's list holds, one entry
    /// each.
    #[test]
    fn typed_array_made_from_a_list() {
        bounded_holding(CONVERTIBLES, "new Uint8Array(vs);", 2000);
    }

    #[test]
    fn typed_array_set_from_an_array_like() {
        bounded(CONVERTIBLES, "new Uint8Array(2000).set(vs);");
    }

    #[test]
    fn typed_array_to_locale_string() {
        bounded("", "new Uint8Array(2000).toLocaleString();");
    }

    #[test]
    fn typed_array_for_each() {
        bounded("", "new Uint8Array(2000).forEach(function () { return {}; });");
    }

    #[test]
    fn typed_array_reduce() {
        bounded("", "new Uint8Array(2000).reduce(function () { return {}; }, 0);");
    }

    #[test]
    fn typed_array_sort_comparing() {
        bounded(
            "var r = { valueOf: function () { return 0; } };",
            "new Uint8Array(2000).sort(function () { return r; });",
        );
    }

    #[test]
    fn json_stringify_with_a_list_of_keys() {
        bounded(OBJECT_LIST, "JSON.stringify({}, a);");
    }

    #[test]
    fn json_parse_an_object() {
        bounded(r#"var text = '{' + '"a":{},'.repeat(1999) + '"a":{}}';"#, "JSON.parse(text);");
    }

    /// An array whose elements are arrays, each holding an object: the parse keeps each element,
    /// one entry each, until it makes their array, which puts them on the stack once more.
    #[test]
    fn json_parse_an_array() {
        bounded_holding("var text = '[' + '[{}],'.repeat(1999) + '[{}]]';", "JSON.parse(text);", 4000);
    }

    #[test]
    fn json_parse_reviving_an_array() {
        bounded(
            "var r = {}; var text = '[' + '0,'.repeat(1999) + '0]';",
            "JSON.parse(text, function () { return r; });",
        );
    }

    #[test]
    fn json_parse_reviving_an_object() {
        bounded(
            r#"var r = {}; var parts = []; for (var i = 0; i < 2000; i++) parts.push('"k' + i + '":0');
               var text = '{' + parts.join() + '}';"#,
            "JSON.parse(text, function () { return r; });",
        );
    }

    #[test]
    fn json_stringify_an_array() {
        bounded(OBJECT_LIST, "JSON.stringify(a);");
    }

    #[test]
    fn json_stringify_an_object() {
        bounded(PROPERTIES, "JSON.stringify(o);");
    }

    /// An expression of two thousand named groups, executed with match indices: the result keeps
    /// each group's pair of indices, one entry each, until it makes their array, which puts them
    /// on the stack once more.
    #[test]
    fn regexp_exec_with_named_groups_and_indices() {
        bounded_holding(
            "var source = ''; for (var i = 0; i < 2000; i++) source += '(?<g' + i + '>a)';
             var re = new RegExp(source, 'd'); var s = 'a'.repeat(2000);",
            "re.exec(s);",
            4000,
        );
    }

    #[test]
    fn string_match_with_a_global_expression() {
        bounded("var s = 'a'.repeat(2000);", "s.match(/a/g);");
    }

    /// `replace` with a global expression, which keeps each match until it substitutes them all
    /// (ECMA-262 17th ed, 22.2.6.11).
    #[test]
    fn string_replace_with_a_global_expression() {
        bounded_holding("var s = 'a'.repeat(2000);", "s.replace(/a/g, 'b');", 2000);
    }

    #[test]
    fn string_replace_with_a_global_expression_and_a_function() {
        bounded_holding(
            &format!("{CONVERTIBLES} var s = 'a'.repeat(2000);"),
            "s.replace(/a/g, function () { return v; });",
            2000,
        );
    }

    /// A replacement reading a match whose two thousand captures each convert to a string (ECMA-262
    /// 17th ed, 22.2.6.11).
    #[test]
    fn a_replacement_reading_many_captures() {
        bounded(
            &format!(
                "{CONVERTIBLES} var m = {{ index: 0, 0: 'a', length: 2001 }};
                 for (var i = 1; i <= 2000; i++) m[i] = v;
                 var rx = {{ flags: '', exec: function () {{ return m; }} }};"
            ),
            "RegExp.prototype[Symbol.replace].call(rx, 'a', 'b');",
        );
    }

    /// A replacement template naming a group two thousand times.
    #[test]
    fn a_replacement_template_naming_many_groups() {
        bounded(
            &format!(
                "{CONVERTIBLES} var rx = {{ flags: '', exec: function () {{
                     return {{ 0: 'a', index: 0, length: 1, groups: {{ x: v }} }};
                 }} }};
                 var template = '$<x>'.repeat(2000);"
            ),
            "RegExp.prototype[Symbol.replace].call(rx, 'a', template);",
        );
    }

    #[test]
    fn string_split_with_an_expression() {
        bounded("var s = 'a'.repeat(2000);", "s.split(/a/);");
    }

    /// A split reading a match of two thousand captures through a proxy (ECMA-262 17th ed,
    /// 22.2.6.14).
    #[test]
    fn a_split_reading_many_captures() {
        bounded(
            "var hit = { length: 2001, 0: 'a' }; for (var i = 1; i <= 2000; i++) hit[i] = 'c';
             var proxied = new Proxy(hit, {});
             class R extends RegExp {
                 exec(s) { if (this.lastIndex === 0) { this.lastIndex = 1; return proxied; } return null; }
             }
             var r = new R('a');",
            "r[Symbol.split]('ab');",
        );
    }

    #[test]
    fn map_for_each() {
        bounded(
            "var m = new Map(); for (var i = 0; i < 2000; i++) m.set(i, i);",
            "m.forEach(function () { return {}; });",
        );
    }

    #[test]
    fn set_from_an_iterable() {
        bounded(NUMBER_LIST, "new Set(n);");
    }

    #[test]
    fn promise_race() {
        bounded(NUMBER_LIST, "Promise.race(n);");
    }

    #[test]
    fn promise_all() {
        bounded(NUMBER_LIST, "Promise.all(n);");
    }

    /// A proxy's `ownKeys` answer, checked against a target that is itself a proxy (ECMA-262 17th
    /// ed, 10.5.11).
    #[test]
    fn proxy_own_keys_checked_against_a_proxy_target() {
        bounded(
            PROPERTIES,
            "Reflect.ownKeys(new Proxy(new Proxy(o, {}), { ownKeys: function (t) { return Reflect.ownKeys(t); } }));",
        );
    }

    #[test]
    fn object_group_by_into_one_group() {
        bounded(NUMBER_LIST, "Object.groupBy(n, function () { return 'k'; });");
    }

    #[test]
    fn object_group_by_into_many_groups() {
        bounded(NUMBER_LIST, "Object.groupBy(n, function (x) { return 'k' + x; });");
    }

    /// `Map.groupBy` keeps each object it groups, one entry each, and each group's array until it
    /// makes the map, one entry each.
    #[test]
    fn map_group_by() {
        bounded_holding(OBJECT_LIST, "Map.groupBy(a, function (x) { return x.i; });", 4000);
    }

    #[test]
    fn array_from_an_iterable() {
        bounded(NUMBER_LIST, "Array.from(n);");
    }

    #[test]
    fn array_from_an_array_like() {
        bounded("var al = new Proxy({ length: 2000 }, {});", "Array.from(al);");
    }

    /// `Array.of` through a constructor that makes a proxy (ECMA-262 17th ed, 23.1.2.4).
    #[test]
    fn array_of_through_a_constructor() {
        bounded(NUMBER_LIST, "Array.of.call(function () { return new Proxy([], {}); }, ...n);");
    }

    #[test]
    fn instanceof_over_a_chain_of_proxies() {
        bounded(&format!("{PROXY_CHAIN} function F() {{}}"), "chain instanceof F;");
    }

    /// An array pattern's rest element in a generator, in a pattern a `yield` makes a sequence of
    /// steps.
    #[test]
    fn a_generators_array_patterns_rest_element() {
        bounded(NUMBER_LIST, "function* g() { var x, rest; [x = yield, ...rest] = n; } g().next();");
    }

    #[test]
    fn object_keys_of_a_proxy() {
        bounded(PROPERTIES, "Object.keys(new Proxy(o, {}));");
    }

    #[test]
    fn the_hosts_print() {
        let mut interpreter = Interpreter::new();
        interpreter.install_print(|_| {});
        bounded_in(interpreter, CONVERTIBLES, "print(...vs);", SPREAD_ARGUMENTS);
    }

    #[cfg(feature = "eval")]
    #[test]
    fn the_function_constructor() {
        bounded_holding(CONVERTIBLES, "Function(...vs, '');", SPREAD_ARGUMENTS);
    }
}
