//! Language-neutral Unicode Character Database properties, as compact range tables.
#![no_std]

#[cfg(feature = "normalization")]
extern crate alloc;

use core::cmp::Ordering;

#[allow(dead_code)]
mod tables;

#[cfg(feature = "char-names")]
pub mod char_names;
#[cfg(all(feature = "char-names", not(feature = "char-names-full")))]
mod char_names_table;
#[cfg(feature = "char-names-full")]
mod char_names_table_full;

/// The Unicode version these tables are generated from, the one Python 3.14 implements
/// (`unicodedata.unidata_version`).
pub const UNICODE_VERSION: &str = "16.0.0";

/// A Unicode general category, in `System.Globalization.UnicodeCategory` order so the C#
/// BCL can map by the discriminant. [`GeneralCategory::NotAssigned`] (`Cn`) is the value
/// for unassigned and out-of-range code points.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
#[repr(u8)]
pub enum GeneralCategory {
    /// `Lu` -- an uppercase letter.
    UppercaseLetter = 0,
    /// `Ll` -- a lowercase letter.
    LowercaseLetter = 1,
    /// `Lt` -- a digraph encoded as a single titlecase letter.
    TitlecaseLetter = 2,
    /// `Lm` -- a modifier letter.
    ModifierLetter = 3,
    /// `Lo` -- other letters, including ideographs.
    OtherLetter = 4,
    /// `Mn` -- a non-spacing combining mark (zero advance width).
    NonSpacingMark = 5,
    /// `Mc` -- a spacing combining mark (positive advance width).
    SpacingCombiningMark = 6,
    /// `Me` -- an enclosing combining mark.
    EnclosingMark = 7,
    /// `Nd` -- a decimal digit.
    DecimalDigitNumber = 8,
    /// `Nl` -- a letterlike numeric character.
    LetterNumber = 9,
    /// `No` -- a numeric character of other type.
    OtherNumber = 10,
    /// `Zs` -- a space separator.
    SpaceSeparator = 11,
    /// `Zl` -- a line separator (only U+2028).
    LineSeparator = 12,
    /// `Zp` -- a paragraph separator (only U+2029).
    ParagraphSeparator = 13,
    /// `Cc` -- a C0 or C1 control code.
    Control = 14,
    /// `Cf` -- a format control character.
    Format = 15,
    /// `Cs` -- a surrogate code point.
    Surrogate = 16,
    /// `Co` -- a private-use character.
    PrivateUse = 17,
    /// `Pc` -- a connector punctuation.
    ConnectorPunctuation = 18,
    /// `Pd` -- a dash or hyphen punctuation.
    DashPunctuation = 19,
    /// `Ps` -- an opening punctuation.
    OpenPunctuation = 20,
    /// `Pe` -- a closing punctuation.
    ClosePunctuation = 21,
    /// `Pi` -- an initial quote punctuation.
    InitialQuotePunctuation = 22,
    /// `Pf` -- a final quote punctuation.
    FinalQuotePunctuation = 23,
    /// `Po` -- other punctuation.
    OtherPunctuation = 24,
    /// `Sm` -- a math symbol.
    MathSymbol = 25,
    /// `Sc` -- a currency symbol.
    CurrencySymbol = 26,
    /// `Sk` -- a non-letterlike modifier symbol.
    ModifierSymbol = 27,
    /// `So` -- a symbol of other type.
    OtherSymbol = 28,
    /// `Cn` -- an unassigned, reserved, or noncharacter code point (the default).
    NotAssigned = 29,
}

impl GeneralCategory {
    /// The category for a table discriminant `0..=29`; [`GeneralCategory::NotAssigned`] for
    /// any other value (so a malformed table can never produce an invalid enum).
    #[must_use]
    pub const fn from_u8(value: u8) -> GeneralCategory {
        use GeneralCategory::*;
        match value {
            0 => UppercaseLetter,
            1 => LowercaseLetter,
            2 => TitlecaseLetter,
            3 => ModifierLetter,
            4 => OtherLetter,
            5 => NonSpacingMark,
            6 => SpacingCombiningMark,
            7 => EnclosingMark,
            8 => DecimalDigitNumber,
            9 => LetterNumber,
            10 => OtherNumber,
            11 => SpaceSeparator,
            12 => LineSeparator,
            13 => ParagraphSeparator,
            14 => Control,
            15 => Format,
            16 => Surrogate,
            17 => PrivateUse,
            18 => ConnectorPunctuation,
            19 => DashPunctuation,
            20 => OpenPunctuation,
            21 => ClosePunctuation,
            22 => InitialQuotePunctuation,
            23 => FinalQuotePunctuation,
            24 => OtherPunctuation,
            25 => MathSymbol,
            26 => CurrencySymbol,
            27 => ModifierSymbol,
            28 => OtherSymbol,
            _ => NotAssigned,
        }
    }

    /// Whether this is one of the five letter categories (`Lu Ll Lt Lm Lo`).
    #[must_use]
    pub const fn is_letter(self) -> bool {
        matches!(
            self,
            GeneralCategory::UppercaseLetter
                | GeneralCategory::LowercaseLetter
                | GeneralCategory::TitlecaseLetter
                | GeneralCategory::ModifierLetter
                | GeneralCategory::OtherLetter
        )
    }
}

/// The general category of `cp` ([`GeneralCategory::NotAssigned`] when unassigned or out of
/// range).
#[must_use]
pub fn general_category(cp: u32) -> GeneralCategory {
    GeneralCategory::from_u8(lookup_triple(tables::GENERAL_CATEGORY, cp).unwrap_or(29))
}

/// Whether `cp` has the `White_Space` property (the C# lexer's whitespace, and the bulk of
/// Python's `str.isspace`).
#[must_use]
pub fn is_white_space(cp: u32) -> bool {
    in_ranges(tables::WHITE_SPACE, cp)
}

/// Whether `cp` has the `Alphabetic` derived property (Python `str.isalpha` -- a superset of
/// the letter categories, including e.g. `Other_Alphabetic` marks).
#[must_use]
pub fn is_alphabetic(cp: u32) -> bool {
    in_ranges(tables::ALPHABETIC, cp)
}

/// Whether `cp` has the `Uppercase` derived property.
#[must_use]
pub fn is_uppercase(cp: u32) -> bool {
    in_ranges(tables::UPPERCASE, cp)
}

/// Whether `cp` has the `Lowercase` derived property.
#[must_use]
pub fn is_lowercase(cp: u32) -> bool {
    in_ranges(tables::LOWERCASE, cp)
}

/// Whether `cp` has the `Cased` derived property (a character that participates in case --
/// Whether `cp` has the `ID_Start` derived property.
///
/// **`ID_Start` AND `XID_Start` ARE NOT INTERCHANGEABLE AND THE DIFFERENCE IS NOT ROUNDING.**
/// They disagree on 23 code points, and `ID_Continue`/`XID_Continue` on 19. Substituting one
/// for the other accepts identifiers a standard rejects AND rejects identifiers it accepts, in
/// both directions, on a small specific set -- which is why both pairs ship rather than one.
///
/// ECMAScript identifiers are built from `ID_Start`/`ID_Continue` (ECMA-262 12.7.1); the `X`
/// forms are the ones closed under NFKC, which is what other languages ask for.
#[must_use]
pub fn is_id_start(cp: u32) -> bool {
    in_ranges(tables::ID_START, cp)
}

/// Whether `cp` has the `ID_Continue` derived property. See [`is_id_start`].
#[must_use]
pub fn is_id_continue(cp: u32) -> bool {
    in_ranges(tables::ID_CONTINUE, cp)
}
/// uppercase, lowercase, or titlecase).
#[must_use]
pub fn is_cased(cp: u32) -> bool {
    in_ranges(tables::CASED, cp)
}

/// Whether `cp` has the `XID_Start` derived property (an identifier-start, NFC-closed).
#[must_use]
pub fn is_xid_start(cp: u32) -> bool {
    in_ranges(tables::XID_START, cp)
}

/// Whether `cp` has the `XID_Continue` derived property (an identifier-continuation,
/// NFC-closed).
#[must_use]
pub fn is_xid_continue(cp: u32) -> bool {
    in_ranges(tables::XID_CONTINUE, cp)
}

/// The numeric "strength" of `cp`: `3` = has a `Decimal` value (`Numeric_Type=Decimal`),
/// `2` = has a `Digit` value, `1` = has a `Numeric` value, `0` = non-numeric. The levels
/// nest (Decimal is a Digit is a Numeric), so Python derives `isdecimal` = `>= 3`,
/// `isdigit` = `>= 2`, `isnumeric` = `>= 1`.
#[must_use]
pub fn numeric_level(cp: u32) -> u8 {
    lookup_triple(tables::NUMERIC_LEVEL, cp).unwrap_or(0)
}

/// Whether `cp` falls in one of the sorted, non-overlapping `(start, end)` ranges.
fn in_ranges(table: &[(u32, u32)], cp: u32) -> bool {
    table
        .binary_search_by(|&(lo, hi)| {
            if cp < lo {
                Ordering::Greater
            } else if cp > hi {
                Ordering::Less
            } else {
                Ordering::Equal
            }
        })
        .is_ok()
}

/// The payload of the `(start, end, value)` range containing `cp`, or `None`.
fn lookup_triple(table: &[(u32, u32, u8)], cp: u32) -> Option<u8> {
    table
        .binary_search_by(|&(lo, hi, _)| {
            if cp < lo {
                Ordering::Greater
            } else if cp > hi {
                Ordering::Less
            } else {
                Ordering::Equal
            }
        })
        .ok()
        .map(|i| table[i].2)
}

#[cfg(feature = "normalization")]
pub use normalization::*;

/// Unicode normalization (UAX #15): NFC/NFD/NFKC/NFKD over the canonical/compatibility
/// decomposition, combining-class, and composition tables. The `normalization` feature tier --
/// a categories-only consumer drops it (and `alloc`) entirely.
#[cfg(feature = "normalization")]
mod normalization {
    use alloc::string::String;
    use alloc::vec::Vec;

    use super::{lookup_triple, tables};

    /// A Unicode normalization form (UAX #15).
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum NormalizationForm {
        /// NFC -- canonical decomposition, then canonical composition.
    Nfc,
    /// NFD -- canonical decomposition.
    Nfd,
    /// NFKC -- compatibility decomposition, then canonical composition.
    Nfkc,
    /// NFKD -- compatibility decomposition.
    Nfkd,
}

const S_BASE: u32 = 0xAC00;
const L_BASE: u32 = 0x1100;
const V_BASE: u32 = 0x1161;
const T_BASE: u32 = 0x11A7;
const L_COUNT: u32 = 19;
const V_COUNT: u32 = 21;
const T_COUNT: u32 = 28;
const N_COUNT: u32 = V_COUNT * T_COUNT;
const S_COUNT: u32 = L_COUNT * N_COUNT;

/// The canonical combining class of `cp` (0 for a starter / non-combining character).
#[must_use]
pub fn combining_class(cp: u32) -> u8 {
    lookup_triple(tables::COMBINING_CLASS, cp).unwrap_or(0)
}

/// The `(is_compatibility, mapping)` one-level decomposition of `cp`, or `None` when `cp` has
/// no decomposition mapping. (Hangul is decomposed algorithmically and also returns `None`.)
#[must_use]
pub fn decomposition(cp: u32) -> Option<(bool, &'static [u32])> {
    let i = tables::DECOMP_INDEX
        .binary_search_by(|&(c, _, _, _)| c.cmp(&cp))
        .ok()?;
    let (_, offset, len, is_compat) = tables::DECOMP_INDEX[i];
    let start = offset as usize;
    Some((is_compat != 0, &tables::DECOMP_DATA[start..start + len as usize]))
}

/// Simple case folding: the `C` and `S` rows of `CaseFolding.txt`.
///
/// # THE STATUSES ARE SEPARATE TABLES, AND THAT IS THE DESIGN RATHER THAN AN ACCIDENT
///
/// `CaseFolding.txt` defines four statuses and **no single fold is correct for every caller**.
/// Simple folding is `C`+`S` and full folding is `C`+`F`, and they genuinely disagree: U+1E9E
/// folds to `ss` under full and to U+00DF under simple, and **both answers are right for the
/// standard that asks for them.** A crate exposing one `fold()` would be correct for one
/// consumer and wrong for another on part of its own table.
///
/// So the statuses ship as data and each caller selects. That also decides the cost: a consumer
/// linking only this function never pays for the `F` tables, because they are separate statics.
///
/// `None` means the code point folds to itself; the caller keeps what it had.
#[must_use]
pub fn simple_case_fold(cp: u32) -> Option<u32> {
    fold_run(tables::FOLD_COMMON, cp).or_else(|| fold_run(tables::FOLD_SIMPLE, cp))
}

/// What a full case fold produced.
///
/// # TWO SHAPES, BECAUSE A FULL FOLD MAY BE LONGER THAN ITS INPUT
///
/// Most folds are one code point to one; 104 of them expand, and U+1E9E folding to `ss` is the
/// reason this type exists rather than a bare slice. A crate reaching a microcontroller cannot
/// return an owned buffer, and the single case has nothing `'static` to borrow from -- so the
/// distinction is carried by the type instead of by a convention the caller has to remember.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FullFold {
    /// The fold is one code point.
    Single(u32),
    /// The fold is several, in order.
    Several(&'static [u32]),
}

/// Full case folding: the `C` and `F` rows of `CaseFolding.txt`.
///
/// See [`simple_case_fold`] for why the statuses are separate tables. `None` means the code
/// point folds to itself.
#[must_use]
pub fn full_case_fold(cp: u32) -> Option<FullFold> {
    if let Ok(i) = tables::FOLD_FULL_INDEX.binary_search_by(|&(c, _, _)| c.cmp(&cp)) {
        let (_, offset, len) = tables::FOLD_FULL_INDEX[i];
        let start = offset as usize;
        return Some(FullFold::Several(&tables::FOLD_FULL_DATA[start..start + len as usize]));
    }
    fold_run(tables::FOLD_COMMON, cp).map(FullFold::Single)
}
/// The one-to-one fold `cp` has in `runs`, if any.
///
/// The runs are `(start, count, delta)` with a stride of one, and **the delta is `i32` because it
/// does not fit a narrower field**: it ranges over roughly -42,561..35,267. A narrower one would
/// truncate into a plausible wrong code point rather than failing.
fn fold_run(runs: &[(u32, u32, i32)], cp: u32) -> Option<u32> {
    let i = runs.partition_point(|&(start, _, _)| start <= cp).checked_sub(1)?;
    let (start, count, delta) = runs[i];
    if cp < start || cp >= start + count {
        return None;
    }
    Some((cp as i64 + i64::from(delta)) as u32)
}

/// Normalizes `s` to `form` (UAX #15). Allocates the result.
#[must_use]
pub fn normalize(s: &str, form: NormalizationForm) -> String {
    let compat = matches!(form, NormalizationForm::Nfkc | NormalizationForm::Nfkd);
    let mut cps: Vec<u32> = Vec::new();
    for ch in s.chars() {
        decompose_into(ch as u32, compat, &mut cps);
    }
    canonical_order(&mut cps);
    if matches!(form, NormalizationForm::Nfc | NormalizationForm::Nfkc) {
        cps = compose(&cps);
    }
    cps.into_iter().filter_map(char::from_u32).collect()
}

/// Recursively decomposes `cp` (canonical always; compatibility too when `compat`) into `out`.
fn decompose_into(cp: u32, compat: bool, out: &mut Vec<u32>) {
    if (S_BASE..S_BASE + S_COUNT).contains(&cp) {
        let si = cp - S_BASE;
        out.push(L_BASE + si / N_COUNT);
        out.push(V_BASE + (si % N_COUNT) / T_COUNT);
        let ti = si % T_COUNT;
        if ti != 0 {
            out.push(T_BASE + ti);
        }
        return;
    }
    if let Some((is_compat, mapping)) = decomposition(cp) {
        if !is_compat || compat {
            for &c in mapping {
                decompose_into(c, compat, out);
            }
            return;
        }
    }
    out.push(cp);
}

/// Reorders each run of combining marks by canonical combining class (a stable sort).
fn canonical_order(cps: &mut [u32]) {
    let n = cps.len();
    let mut i = 0;
    while i < n {
        if combining_class(cps[i]) == 0 {
            i += 1;
            continue;
        }
        let start = i;
        while i < n && combining_class(cps[i]) != 0 {
            i += 1;
        }
        for j in (start + 1)..i {
            let mut k = j;
            while k > start && combining_class(cps[k - 1]) > combining_class(cps[k]) {
                cps.swap(k - 1, k);
                k -= 1;
            }
        }
    }
}

/// Canonical composition (UAX #15): folds combining marks back into the preceding starter.
fn compose(cps: &[u32]) -> Vec<u32> {
    let mut out: Vec<u32> = Vec::with_capacity(cps.len());
    let mut starter: Option<usize> = None;
    let mut last_ccc: u8 = 0;
    for &cp in cps {
        let cc = combining_class(cp);
        if let Some(si) = starter {
            if last_ccc == 0 || last_ccc < cc {
                if let Some(composed) = primary_composite(out[si], cp) {
                    out[si] = composed;
                    continue;
                }
            }
        }
        out.push(cp);
        if cc == 0 {
            starter = Some(out.len() - 1);
            last_ccc = 0;
        } else {
            last_ccc = cc;
        }
    }
    out
}

/// The primary composite of starter `a` and following `b` (Hangul algorithmic, then the
/// canonical-composition table), or `None`.
fn primary_composite(a: u32, b: u32) -> Option<u32> {
    if (L_BASE..L_BASE + L_COUNT).contains(&a) && (V_BASE..V_BASE + V_COUNT).contains(&b) {
        return Some(S_BASE + (a - L_BASE) * N_COUNT + (b - V_BASE) * T_COUNT);
    }
    if (S_BASE..S_BASE + S_COUNT).contains(&a)
        && (a - S_BASE) % T_COUNT == 0
        && (T_BASE + 1..T_BASE + T_COUNT).contains(&b)
    {
        return Some(a + (b - T_BASE));
    }
    let i = tables::COMPOSITION
        .binary_search_by(|&(x, y, _)| (x, y).cmp(&(a, b)))
        .ok()?;
    Some(tables::COMPOSITION[i].2)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn spot_checks_match_the_ucd() {
        assert_eq!(UNICODE_VERSION, "16.0.0");
        assert_eq!(general_category(0x41), GeneralCategory::UppercaseLetter);
        assert_eq!(general_category(0x61), GeneralCategory::LowercaseLetter);
        assert_eq!(general_category(0x30), GeneralCategory::DecimalDigitNumber);
        assert_eq!(general_category(0x20), GeneralCategory::SpaceSeparator);
        assert_eq!(general_category(0x4E00), GeneralCategory::OtherLetter);
        assert_eq!(general_category(0x10_FFFF), GeneralCategory::NotAssigned);
        assert!(general_category(0x41).is_letter() && !general_category(0x30).is_letter());
        assert!(is_white_space(0x20) && is_white_space(0xA0) && !is_white_space(0x41));
        assert!(!is_white_space(0x1C));
        assert_eq!(numeric_level(0x30), 3);
        assert_eq!(numeric_level(0xB2), 2);
        assert_eq!(numeric_level(0xBD), 1);
        assert_eq!(numeric_level(0x4E00), 1);
        assert_eq!(numeric_level(0x41), 0);
        assert!(is_uppercase(0x41) && is_cased(0x41) && !is_lowercase(0x41));
        assert!(is_lowercase(0x61) && is_cased(0x61));
        assert!(!is_cased(0x35));
        assert!(is_xid_start(0x41) && is_xid_continue(0x41));
        assert!(!is_xid_start(0x30) && is_xid_continue(0x30));
    }

    #[cfg(feature = "normalization")]
    #[test]
    fn normalization_spot_checks() {
        use NormalizationForm::{Nfc, Nfd, Nfkc};
        assert_eq!(normalize("\u{00c0}", Nfd), "A\u{0300}");
        assert_eq!(normalize("A\u{0300}", Nfc), "\u{00c0}");
        assert_eq!(normalize("\u{00b2}", Nfkc), "2");
        assert_eq!(normalize("\u{00b2}", Nfc), "\u{00b2}");
        assert_eq!(normalize("\u{fb01}", Nfkc), "fi");
        assert_eq!(normalize("\u{212b}", Nfc), "\u{00c5}");
        assert_eq!(normalize("\u{ac01}", Nfd), "\u{1100}\u{1161}\u{11a8}");
        assert_eq!(normalize("\u{1100}\u{1161}\u{11a8}", Nfc), "\u{ac01}");
        assert_eq!(normalize("D\u{0307}\u{0323}", Nfc), "\u{1e0c}\u{0307}");
        assert_eq!(combining_class(0x0300), 230);
        assert_eq!(combining_class(0x0041), 0);
    }
}

#[cfg(test)]
mod case_folding {
    use super::*;

    /// THE WITNESS THAT DECIDED THE SHAPE OF THIS TABLE.
    ///
    /// U+1E9E LATIN CAPITAL LETTER SHARP S has BOTH an `F` row and an `S` row, and they
    /// disagree: full folding gives `ss` and simple folding gives U+00DF. **Both are correct**,
    /// for the standards that ask for them -- which is why one `fold()` could not serve every
    /// caller and the statuses ship as data instead.
    #[test]
    fn one_code_point_has_two_correct_folds() {
        assert_eq!(simple_case_fold(0x1E9E), Some(0x00DF), "simple: capital sharp s -> sharp s");
        assert_eq!(
            full_case_fold(0x1E9E),
            Some(FullFold::Several(&[0x0073, 0x0073])),
            "full: capital sharp s -> ss"
        );
    }

    /// The common rows are the overwhelming majority and both folds must read them.
    #[test]
    fn the_common_rows_serve_both_folds() {
        assert_eq!(simple_case_fold(0x0041), Some(0x0061), "A -> a, simple");
        assert_eq!(full_case_fold(0x0041), Some(FullFold::Single(0x0061)), "A -> a, full");
        assert_eq!(simple_case_fold(0x03C2), Some(0x03C3), "final sigma -> sigma");
        assert_eq!(simple_case_fold(0x03A3), Some(0x03C3), "capital sigma -> sigma");
    }

    /// A code point that folds to itself answers `None` in both, and a caller keeps what it had.
    #[test]
    fn a_code_point_with_no_fold_answers_none() {
        for cp in [0x0061_u32, 0x0030, 0x65E5, 0x1F600] {
            assert_eq!(simple_case_fold(cp), None, "U+{cp:04X} simple");
            assert_eq!(full_case_fold(cp), None, "U+{cp:04X} full");
        }
    }

    /// THE RUN DECODING, CHECKED AT ITS EDGES RATHER THAN IN THE MIDDLE.
    ///
    /// A `(start, count, delta)` run is decoded by arithmetic, so the failure to look for is one
    /// code point past either end being folded as though it were inside.
    #[test]
    fn a_run_does_not_leak_past_its_ends() {
        assert_eq!(simple_case_fold(0x0041), Some(0x0061), "first of the run");
        assert_eq!(simple_case_fold(0x005A), Some(0x007A), "last of the run");
        assert_eq!(simple_case_fold(0x0040), None, "one before the run");
        assert_eq!(simple_case_fold(0x005B), None, "one after the run");
    }

    /// Every emitted fold target is a legal scalar value, which a truncated delta would break.
    ///
    /// The deltas do not fit a narrower field than `i32` -- they span roughly -42,561..35,267 --
    /// and a truncation would land on a plausible wrong code point rather than failing, so the
    /// whole table is walked rather than sampled.
    #[test]
    fn every_fold_lands_on_a_real_code_point() {
        let mut folded = 0usize;
        for cp in 0..=0x10FFFF_u32 {
            if let Some(target) = simple_case_fold(cp) {
                folded += 1;
                assert!(char::from_u32(target).is_some(), "U+{cp:04X} folds outside the scalars");
            }
            if let Some(FullFold::Several(seq)) = full_case_fold(cp) {
                for target in seq {
                    assert!(char::from_u32(*target).is_some(), "a full fold left the scalars");
                }
            }
        }
        assert_eq!(folded, 1484, "the C+S rows are 1,453 + 31");
    }
}
