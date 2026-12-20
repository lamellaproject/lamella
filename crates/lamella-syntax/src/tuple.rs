//! Validation of explicit tuple element names (ECMA-334 7th ed 8.3.11, Tuple types).

use crate::ast::Identifier;
use crate::span::Span;
use crate::version::{Feature, LanguageVersion};
use alloc::boxed::Box;
use alloc::collections::BTreeSet;
use alloc::vec::Vec;
use core::fmt;

/// The reason an explicit name cannot identify this element.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TupleNameError {
    /// An earlier element already has this name.
    Duplicate,
    /// The digits after `Item` specify a different position.
    WrongPosition(Box<str>),
}

impl TupleNameError {
    /// Returns the diagnostic number for this name error.
    #[must_use]
    pub fn code(&self) -> u16 {
        match self {
            Self::Duplicate => 8127,
            Self::WrongPosition(_) => 8125,
        }
    }
}

impl fmt::Display for TupleNameError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Duplicate => f.write_str("Tuple element names must be unique."),
            Self::WrongPosition(digits) => write!(
                f,
                "Tuple element name 'Item{digits}' is only allowed at position {digits}."
            ),
        }
    }
}

/// Returns the digits when the name specifies an element's position
/// (ECMA-334 7th ed 8.3.11, Tuple types).
#[must_use]
pub fn positional_element_digits(name: &str, version: LanguageVersion) -> Option<&str> {
    let digits = name.strip_prefix("Item")?;
    if digits.is_empty() || digits.starts_with('0') || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    if version >= LanguageVersion::CSharp8 && digits.parse::<i32>().is_err() {
        return None;
    }
    Some(digits)
}

/// Checks the names written on one tuple. Unnamed elements still count toward the position
/// of the next name (ECMA-334 7th ed 8.3.11, Tuple types).
pub fn tuple_name_errors<'a>(
    names: impl Iterator<Item = Option<&'a Identifier>>,
    version: LanguageVersion,
) -> Vec<(TupleNameError, Span)> {
    let mut errors = Vec::new();
    if !version.supports(Feature::Tuples) {
        return errors;
    }
    let mut seen = BTreeSet::new();
    for (index, name) in names.enumerate() {
        let Some(name) = name else { continue };
        if let Some(digits) = positional_element_digits(&name.text, version)
            && digits.parse::<usize>().ok() != Some(index + 1)
        {
            errors.push((TupleNameError::WrongPosition(digits.into()), name.span));
        } else if !seen.insert(&*name.text) {
            errors.push((TupleNameError::Duplicate, name.span));
        }
    }
    errors
}
