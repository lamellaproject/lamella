//! An ECMAScript String value: **a sequence of UTF-16 code units, lone surrogates included.**

//! # THE UNITS MAY LIVE IN FLASH, AND THAT IS WHY THIS IS NOT A `Vec<u16>`

//! # A COPY OF A STRING SHARES ITS UNITS
//!
//! A String value is a sequence of code units (ECMA-262 17th ed, 6.1.4), and every string operation
//! of the language makes a new value rather than changing one, so a copy can be the same units:
//! reading a variable, passing an argument, converting a String with `ToString` (7.1.17 step 1) or
//! keeping the subject of a match costs a reference count, not the text. Only a value the engine is
//! still building is ever appended to, and an append to units another value still holds copies them
//! first, so no value a program has seen ever changes.
//!
//! A key the engine builds from a name or an index holds its units alone instead ([`KeyText`]), and
//! a copy of such a key copies them: most are built to look a property up and are dropped once
//! read, where a count would be one more allocation for nothing. Its text becomes a String value
//! only through [`KeyText::to_value`] or [`KeyText::into_value`], which put the units in a box that
//! every copy of the value then shares, so no String value holds its units alone.

use alloc::collections::TryReserveError;
use alloc::sync::Arc;
use core::sync::atomic::AtomicUsize;

use crate::{String, Vec};

/// The block an `Arc` takes to share a string's units: its two counts, then the vector.
type StringBox = (AtomicUsize, AtomicUsize, Vec<u16>);

/// What the box a string's units are shared from takes beside the units: 40 B on a 64-bit host,
/// 20 B on the board.
pub(crate) const STRING_BOX: usize = core::mem::size_of::<StringBox>();

/// Units in a box every copy of their value shares, or the allocator's refusal of the box.
///
/// An `Arc` cannot be asked for in a way the allocator can refuse: its constructor that can be is
/// not stable Rust, and this crate has no `unsafe`. So the allocator is first asked, in a way it can
/// refuse, for a block of the box's own size and alignment, which is given back at once; then the
/// box is made, with nothing asked between the two. On the board's heap that second request is
/// given the block just given back: the heap keeps a list of free blocks for each size and serves a
/// request from the head of its size's list. An allocator that could refuse it would still end the
/// host there.
fn share(units: Vec<u16>) -> Result<Arc<Vec<u16>>, TryReserveError> {
    let mut room: Vec<StringBox> = Vec::new();
    room.try_reserve_exact(1)?;
    drop(room);
    Ok(Arc::new(units))
}

/// A String value: UTF-16 code units, no well-formedness requirement (ECMA-262 17th ed, 6.1.4). A
/// copy of one is the same units: no arm it can be in copies them.
#[derive(Clone, Default)]
pub struct JsString(Units);

/// Where a String value's units are.
#[derive(Clone)]
enum Units {
    /// Emitted at build time and read where they lie. Never written; an append copies them first.
    Static(&'static [u16]),
    /// Made at run time, and shared by every copy of the value. An `Arc` rather than an `Rc`
    /// because the realm's tables are `static` items holding strings, and a `static` must be
    /// `Sync`; the engine runs on one thread, so the counts are never contended.
    Shared(Arc<Vec<u16>>),
}

impl Default for Units {
    fn default() -> Self {
        Units::Static(&[])
    }
}

impl Units {
    /// Units built at run time, shared by every copy. An empty string takes no allocation.
    fn held(units: Vec<u16>) -> Self {
        if units.is_empty() {
            Units::Static(&[])
        } else {
            Units::Shared(Arc::new(units))
        }
    }

    fn as_slice(&self) -> &[u16] {
        match self {
            Units::Static(units) => units,
            Units::Shared(units) => units,
        }
    }

    /// **The only way to obtain mutable access to the units.** Borrowed units are copied into RAM
    /// here, and shared ones are copied when another value still holds them, so an append never
    /// reaches a value anything else can read.
    fn owned(&mut self) -> &mut Vec<u16> {
        if let Units::Static(units) = self {
            *self = Units::Shared(Arc::new(units.to_vec()));
        }
        match self {
            Units::Shared(units) => Arc::make_mut(units),
            Units::Static(_) => unreachable!("a static string was just copied into RAM"),
        }
    }
}

/// Two strings are equal when their code units are (ECMA-262 17th ed, 7.2.11 step 4), whichever
/// arm holds them.
impl PartialEq for JsString {
    fn eq(&self, other: &Self) -> bool {
        self.units() == other.units()
    }
}

impl Eq for JsString {}

/// Hashing matches [`PartialEq`]: the units alone, so two equal strings hash alike.
impl core::hash::Hash for JsString {
    fn hash<H: core::hash::Hasher>(&self, state: &mut H) {
        self.units().hash(state);
    }
}

/// The units, and **never which arm holds them**.
///
/// # A DERIVE HERE PUTS A FALSE DISAGREEMENT INTO EVERY INSTRUMENT THAT COMPARES RENDERINGS
///
/// The derived form prints `JsString(Owned([104, 105]))` or `JsString(Static([104, 105]))` depending
/// on where the units came from -- so two strings that ARE equal render differently, and anything
/// diffing debug output reports a difference that is not one. This engine's differentials compare
/// renderings, and the realm's property values are exactly the strings that would come from flash on
/// one side and be built at run time on the other. The first pass at the flash tables produced that
/// disagreement on `[3,1,2].sort().join(',')`, which has no realm string in its answer at all.
///
/// It prints what the derive printed before the units could be borrowed, so nothing downstream had to
/// change. `a_borrowed_and_an_owned_string_render_identically` is the guard.
impl core::fmt::Debug for JsString {
    fn fmt(&self, formatter: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        formatter.debug_tuple("JsString").field(&self.units()).finish()
    }
}

impl JsString {
    #[must_use]
    pub fn new() -> Self {
        Self(Units::default())
    }

    /// Units emitted as constant data, borrowed where they lie.
    ///
    /// `pub(crate)` ON PURPOSE: the only caller is the realm's build-time tables, which are internal.
    /// A published constructor taking a `&'static [u16]` would widen the surface for no outside
    /// reader's benefit.
    #[must_use]
    pub(crate) const fn from_static_units(units: &'static [u16]) -> Self {
        Self(Units::Static(units))
    }

    /// Appends one code unit **verbatim**, surrogate or not.
    ///
    /// This is the operation `String` cannot express, and it is the one `\uD834` needs.
    pub fn push_code_unit(&mut self, unit: u16) {
        self.0.owned().push(unit);
    }

    /// Appends a code point, encoding it as one or two units.
    pub fn push_char(&mut self, ch: char) {
        let mut buffer = [0u16; 2];
        self.0.owned().extend_from_slice(ch.encode_utf16(&mut buffer));
    }

    pub fn push_str(&mut self, text: &str) {
        self.0.owned().extend(text.encode_utf16());
    }

    /// Appends another value's units unchanged. Used where a scratch buffer is folded into a
    /// template's cooked value; going via a Rust `String` would lose any lone surrogate on the way.
    pub fn extend_from(&mut self, other: &JsString) {
        let units = other.0.as_slice().to_vec();
        self.0.owned().extend_from_slice(&units);
    }

    /// Appends units held anywhere else, unchanged: a key's text into the name it gives a method,
    /// which is the key itself, after a prefix for an accessor (ECMA-262 17th ed, 15.4.5 steps 2
    /// and 8, through 10.2.9 step 5.a).
    pub fn extend_from_units(&mut self, units: &[u16]) {
        self.0.owned().extend_from_slice(units);
    }

    /// The code unit at an index, which is what `charAt`, `charCodeAt` and `s[i]` all read.
    ///
    /// INDEXING IS BY CODE UNIT, NOT BY CHARACTER. `'\u{1F600}'[0]` is a lone high surrogate, and
    /// an implementation that indexes by `char` returns the whole astral character instead --
    /// a different language, silently, in exactly the inputs that make it matter.
    #[must_use]
    pub fn unit_at(&self, index: usize) -> Option<u16> {
        self.0.as_slice().get(index).copied()
    }

    /// Builds a string from code units, which may include an unpaired surrogate.
    #[must_use]
    pub fn from_units(units: &[u16]) -> Self {
        JsString(Units::held(units.to_vec()))
    }

    /// A string made of units already built, without copying them.
    #[must_use]
    pub(crate) fn from_unit_vec(units: Vec<u16>) -> Self {
        JsString(Units::held(units))
    }

    #[must_use]
    pub fn units(&self) -> &[u16] {
        self.0.as_slice()
    }

    /// The `length` a program would observe: **code units, not characters.** An astral character is
    /// 2, which is the number the corpus checks.
    #[must_use]
    pub fn len(&self) -> usize {
        self.0.as_slice().len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.0.as_slice().is_empty()
    }

    /// A human-readable rendering for diagnostics, with unpaired surrogates replaced.
    ///
    /// **Lossy on purpose and named so.** Nothing that decides program behaviour may go through
    /// here -- the moment a value's meaning depends on this function, the type has stopped doing its
    /// job and the surrogate has been lost again somewhere new.
    #[must_use]
    pub fn to_lossy_string(&self) -> String {
        String::from_utf16_lossy(self.0.as_slice())
    }

    /// This String as source text for the parser: UTF-8 with U+FFFD in place of each lone
    /// surrogate, and a table of those places, by the byte offset of each U+FFFD, with the unit it
    /// stands for.
    ///
    /// Source text handed over as a String is that String's code points, and a lone surrogate is
    /// one of them (ECMA-262 17th ed, 11.1.6 step 1; 11.1.5). A `str` cannot hold it, so the text
    /// holds a U+FFFD where it stood and the table says which unit that was; a literal that holds
    /// one takes the unit back from the table. A U+FFFD the String itself held is not in the table.
    #[cfg(feature = "eval")]
    #[must_use]
    pub(crate) fn to_source_text(&self) -> (String, Vec<(usize, u16)>) {
        let units = self.0.as_slice();
        let mut text = String::with_capacity(units.len());
        let mut lone_surrogates = Vec::new();
        for decoded in char::decode_utf16(units.iter().copied()) {
            match decoded {
                Ok(ch) => text.push(ch),
                Err(lone) => {
                    lone_surrogates.push((text.len(), lone.unpaired_surrogate()));
                    text.push('\u{FFFD}');
                }
            }
        }
        (text, lone_surrogates)
    }
}

impl From<&str> for JsString {
    fn from(text: &str) -> Self {
        Self(Units::held(text.encode_utf16().collect()))
    }
}

/// The text of a property key: the units of the String value the key was made from, which it
/// shares, or units the key holds alone, when the engine built it from a name or an index.
///
/// **IT BECOMES A STRING VALUE ONLY AS A SHARED ONE.** There is no way from a key's text to a
/// [`JsString`] but [`Self::to_value`] and [`Self::into_value`], and both put units the key holds
/// alone in a box every copy of the value shares, asked of the allocator in a way it can refuse. A
/// key built to look a property up is read once and dropped, so it takes no box of its own; it
/// takes one only when it becomes a value the program can read and pass on, as when
/// `Reflect.ownKeys` lists it (ECMA-262 17th ed, 28.1.10 step 3) or a proxy's trap is handed it
/// (10.5.8 step 7).
#[derive(Clone)]
pub struct KeyText(KeyUnits);

/// Where a key's units are.
#[derive(Clone)]
enum KeyUnits {
    /// A String value's units: a copy of the key shares them.
    Value(JsString),
    /// Built at run time from a name or an index, held by this key alone and copied with it. It
    /// keeps no count, so it takes no allocation beside its units.
    Alone(Vec<u16>),
}

impl KeyText {
    /// The text of a key built from a name or an index, held by the key alone. An empty name takes
    /// no allocation.
    #[must_use]
    pub(crate) fn alone(text: &str) -> Self {
        let units: Vec<u16> = text.encode_utf16().collect();
        if units.is_empty() {
            KeyText(KeyUnits::Value(JsString::new()))
        } else {
            KeyText(KeyUnits::Alone(units))
        }
    }

    /// Units emitted as constant data, borrowed where they lie.
    #[must_use]
    pub(crate) const fn from_static_units(units: &'static [u16]) -> Self {
        KeyText(KeyUnits::Value(JsString::from_static_units(units)))
    }

    #[must_use]
    pub fn units(&self) -> &[u16] {
        match &self.0 {
            KeyUnits::Value(text) => text.units(),
            KeyUnits::Alone(units) => units,
        }
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.units().len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.units().is_empty()
    }

    /// How many units the key holds alone, or `None` when they are a String value's.
    #[must_use]
    pub(crate) fn units_held_alone(&self) -> Option<usize> {
        match &self.0 {
            KeyUnits::Value(_) => None,
            KeyUnits::Alone(units) => Some(units.len()),
        }
    }

    /// The text as a String value whose copies share its units, or the allocator's refusal. Units
    /// the key holds alone are copied into a box of their own, the copy and the box each asked for
    /// in a way the allocator can refuse; a String value's are shared.
    pub fn to_value(&self) -> Result<JsString, TryReserveError> {
        match &self.0 {
            KeyUnits::Value(text) => Ok(text.clone()),
            KeyUnits::Alone(units) => {
                let mut copy = Vec::new();
                copy.try_reserve_exact(units.len())?;
                copy.extend_from_slice(units);
                Ok(JsString(Units::Shared(share(copy)?)))
            }
        }
    }

    /// The text as a String value whose copies share its units, or the allocator's refusal. Units
    /// the key holds alone move into a box asked for in a way the allocator can refuse, not copied;
    /// a String value's are the value.
    pub fn into_value(self) -> Result<JsString, TryReserveError> {
        match self.0 {
            KeyUnits::Value(text) => Ok(text),
            KeyUnits::Alone(units) => Ok(JsString(Units::Shared(share(units)?))),
        }
    }

    /// A human-readable rendering for diagnostics, with unpaired surrogates replaced. Lossy on
    /// purpose, as [`JsString::to_lossy_string`] is.
    #[must_use]
    pub fn to_lossy_string(&self) -> String {
        String::from_utf16_lossy(self.units())
    }
}

/// A String value as a key's text: the key shares its units.
impl From<JsString> for KeyText {
    fn from(text: JsString) -> Self {
        KeyText(KeyUnits::Value(text))
    }
}

/// Two keys' texts are equal when their code units are, whichever arm holds them: a property key
/// is a String (ECMA-262 17th ed, 6.1.7), and two Strings are equal when their code units are
/// (7.2.11 step 4).
impl PartialEq for KeyText {
    fn eq(&self, other: &Self) -> bool {
        self.units() == other.units()
    }
}

impl Eq for KeyText {}

/// Hashing matches [`PartialEq`]: the units alone.
impl core::hash::Hash for KeyText {
    fn hash<H: core::hash::Hasher>(&self, state: &mut H) {
        self.units().hash(state);
    }
}

/// The units, rendered as a [`JsString`] renders them: a key's text printed so before it had a type
/// of its own, and anything that compares renderings must see no change.
impl core::fmt::Debug for KeyText {
    fn fmt(&self, formatter: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        formatter.debug_tuple("JsString").field(&self.units()).finish()
    }
}

/// A string a program is building, its units already in the box its value will be shared from.
///
/// The box is made with the first room the units ask for, and before the units, each asked of the
/// allocator in a way it can refuse ([`share`]), so a heap that gave the units has given everything
/// the value needs: making the value from them takes nothing more. It is held by this builder alone
/// until then, so an append never copies it.
pub(crate) struct JsStringBuilder(Option<Arc<Vec<u16>>>);

impl JsStringBuilder {
    /// An empty string: no box, and no room yet.
    pub(crate) const fn new() -> Self {
        JsStringBuilder(None)
    }

    pub(crate) fn len(&self) -> usize {
        self.0.as_ref().map_or(0, |units| units.len())
    }

    /// How many units it has room for without asking again.
    pub(crate) fn capacity(&self) -> usize {
        self.0.as_ref().map_or(0, |units| units.capacity())
    }

    /// Whether its box is made.
    pub(crate) fn is_boxed(&self) -> bool {
        self.0.is_some()
    }

    /// Room for `additional` more units, asked of the allocator in a way it can refuse. Without a
    /// box yet, the box is asked for first, the same way; a refusal of either leaves the string as
    /// it was, and releases a box this made.
    pub(crate) fn try_reserve_exact(&mut self, additional: usize) -> Result<(), TryReserveError> {
        match &mut self.0 {
            Some(units) => Arc::make_mut(units).try_reserve_exact(additional),
            None => {
                let mut units = share(Vec::new())?;
                Arc::make_mut(&mut units).try_reserve_exact(additional)?;
                self.0 = Some(units);
                Ok(())
            }
        }
    }

    /// Appends units room was asked for. Room is asked before a unit is appended, so the box is
    /// made by then: an append asks the allocator for nothing.
    pub(crate) fn extend_from_slice(&mut self, units: &[u16]) {
        if units.is_empty() {
            return;
        }
        let Some(out) = self.0.as_mut() else {
            unreachable!("units appended to a string no room was asked for");
        };
        let out = Arc::make_mut(out);
        debug_assert!(out.capacity() - out.len() >= units.len(), "units appended with no room asked for them");
        out.extend_from_slice(units);
    }

    /// The value: the units in their box, shared from here on. It asks for nothing.
    pub(crate) fn finish(self) -> JsString {
        match self.0 {
            Some(units) if !units.is_empty() => JsString(Units::Shared(units)),
            _ => JsString::new(),
        }
    }
}

impl From<String> for JsString {
    fn from(text: String) -> Self {
        Self::from(text.as_str())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// An FNV-1a, because this crate is `no_std` and there is no `DefaultHasher` to borrow. Any
    /// hasher answers the only question asked of it: whether two equal values hash alike.
    #[derive(Default)]
    struct Fnv(u64);

    impl core::hash::Hasher for Fnv {
        fn finish(&self) -> u64 {
            self.0
        }

        fn write(&mut self, bytes: &[u8]) {
            for byte in bytes {
                self.0 = (self.0 ^ u64::from(*byte)).wrapping_mul(0x0100_0000_01b3);
            }
        }
    }

    fn hash_of<T: core::hash::Hash>(value: &T) -> u64 {
        use core::hash::Hasher;
        let mut hasher = Fnv::default();
        value.hash(&mut hasher);
        hasher.finish()
    }

    /// THE DEFECT THIS TYPE EXISTS FOR: a Rust `String` cannot hold this, so a scanner built on one
    /// rejects a legal program.
    #[test]
    fn a_lone_surrogate_is_a_value_not_an_error() {
        let mut value = JsString::new();
        value.push_code_unit(0xD834);
        assert_eq!(value.units(), &[0xD834]);
        assert_eq!(value.len(), 1);
    }

    /// The number a program observes for an astral character is TWO. A length counted in `char`s
    /// reports 1, which is the observable difference between the two languages.
    #[test]
    fn length_counts_code_units_so_an_astral_character_is_two() {
        let value = JsString::from("\u{1D306}");
        assert_eq!(value.len(), 2, "one character, two code units");
        assert_eq!(value.units(), &[0xD834, 0xDF06]);
    }

    #[test]
    fn a_surrogate_pair_built_from_units_equals_the_same_text() {
        let mut built = JsString::new();
        built.push_code_unit(0xD834);
        built.push_code_unit(0xDF06);
        assert_eq!(built, JsString::from("\u{1D306}"), "the pair IS the character");
    }

    /// The units may be borrowed from `.rodata` or owned in the arena, and **a String value is its
    /// contents**. Every observable has to agree with that: equality, hashing and the debug rendering
    /// the differentials compare.
    #[test]
    fn a_borrowed_and_an_owned_string_are_the_same_value() {
        let borrowed = JsString::from_static_units(&[0x68, 0x69]);
        let owned = JsString::from("hi");
        let alone = KeyText::alone("hi");
        let shared = KeyText::from(owned.clone());

        assert_eq!(borrowed, owned, "`\"hi\" === \"hi\"` would be FALSE across the arms");
        assert_eq!(owned, borrowed, "and equality is symmetric");
        assert_eq!(alone, shared, "a key's text equals the same text held any other way");
        assert_eq!(KeyText::from_static_units(&[0x68, 0x69]), alone);
        assert_eq!(borrowed.units(), owned.units());
        assert_eq!(alone.units(), owned.units());
        assert_eq!(borrowed.len(), owned.len());

        assert_eq!(hash_of(&borrowed), hash_of(&owned), "equal strings hashed differently");
        assert_eq!(hash_of(&alone), hash_of(&shared), "equal keys hashed differently");
    }

    /// Borrowing or sharing the units must cost NOTHING: a String value sits in every
    /// string-valued property, and a key's text in every property key, of the realm -- 1,429 of
    /// them. A value is one borrowed slice wide, the shared arm beside it; a key's text is a
    /// vector wide, a value beside it. If an arm ever stops fitting, every one of those grows by a
    /// word.
    #[test]
    fn borrowing_or_sharing_the_units_costs_no_space() {
        use core::mem::size_of;
        assert_eq!(
            size_of::<JsString>(),
            size_of::<&'static [u16]>(),
            "the shared arm stopped fitting beside the borrowed one"
        );
        assert_eq!(size_of::<KeyText>(), size_of::<Vec<u16>>(), "a value stopped fitting beside a key's own units");
    }

    /// Renderings are compared by the differentials, so the arm must not show through one, and a
    /// key's text renders as the value with its units does.
    #[test]
    fn a_borrowed_and_an_owned_string_render_identically() {
        let borrowed = JsString::from_static_units(&[0x68, 0x69]);
        let owned = JsString::from("hi");
        let alone = KeyText::alone("hi");
        assert_eq!(format!("{borrowed:?}"), format!("{owned:?}"));
        assert_eq!(format!("{alone:?}"), format!("{owned:?}"));
        assert_eq!(format!("{owned:?}"), "JsString([104, 105])", "the rendering changed shape");
    }

    /// A copy of a value made at run time is the same units, not a second copy of them.
    #[test]
    fn a_copy_of_a_string_shares_its_units() {
        let made = JsString::from("a value");
        let copy = made.clone();
        assert_eq!(copy, made);
        assert!(core::ptr::eq(made.units().as_ptr(), copy.units().as_ptr()), "the copy copied the text");
    }

    /// Appending to one copy copies the units first, so every other copy keeps the text it had.
    #[test]
    fn an_append_to_a_shared_string_leaves_every_other_copy_as_it_was() {
        let made = JsString::from("hi");
        let mut built = made.clone();
        built.push_str("!");
        assert_eq!(made, JsString::from("hi"), "the append reached another copy");
        assert_eq!(built, JsString::from("hi!"));
        assert!(!core::ptr::eq(made.units().as_ptr(), built.units().as_ptr()));
    }

    /// A key built from text holds its units alone, and a copy of it copies them.
    #[test]
    fn a_key_built_from_text_holds_its_units_alone() {
        let key = KeyText::alone("name");
        let copy = key.clone();
        assert_eq!(copy, key);
        assert!(!core::ptr::eq(key.units().as_ptr(), copy.units().as_ptr()), "the key's units were shared");
    }

    /// A key's text becomes a value whose copies share its units: moved into a box when the key is
    /// given up, copied into one when it is kept.
    #[test]
    fn a_keys_text_becomes_a_shared_value() {
        let key = KeyText::alone("name");
        assert_eq!(key.units_held_alone(), Some(4));
        let kept = key.to_value().expect("the heap gave the copy and its box");
        assert_eq!(kept, JsString::from("name"));
        assert!(!core::ptr::eq(key.units().as_ptr(), kept.units().as_ptr()), "a kept key gave its units away");
        let units = key.units().as_ptr();
        let value = key.into_value().expect("the heap gave the box");
        assert!(core::ptr::eq(units, value.units().as_ptr()), "the units were copied, not moved");
        let copy = value.clone();
        assert!(core::ptr::eq(value.units().as_ptr(), copy.units().as_ptr()), "a copy of the value copied the text");
        let from_value = KeyText::from(JsString::from("name"));
        assert_eq!(from_value.units_held_alone(), None);
        assert_eq!(from_value.to_value().expect("a shared value's text takes nothing"), value);
    }

    /// A borrowed string PROMOTES when appended to, exactly as a property store does -- so building
    /// a value out of a flash one cannot write through the flash.
    #[test]
    fn appending_to_a_borrowed_string_promotes_it() {
        let mut value = JsString::from_static_units(&[0x68]);
        value.push_str("i");
        assert_eq!(value, JsString::from("hi"));
        assert_eq!(value.units(), &[0x68, 0x69]);
    }

    #[test]
    fn the_lossy_rendering_is_for_diagnostics_only() {
        let mut value = JsString::new();
        value.push_code_unit(0xD834);
        assert_eq!(value.to_lossy_string().chars().next(), Some('\u{FFFD}'));
        assert_eq!(value.len(), 1, "and the value itself is untouched by having been rendered");
    }
}
