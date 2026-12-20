//! Compare switch patterns on the same input and on the parts they read.

use super::{Binder, Domain, Literal, PatternGraph, Projection, Relation, SpecialType, TypeSymbol, ValueSet};
use crate::bound::MethodReference;
use crate::conversion::nullable_underlying;
use alloc::boxed::Box;
use alloc::collections::BTreeMap;
use alloc::rc::Rc;
use alloc::vec::Vec;

mod example;

/// A field and a getter use their declaring type so that an inherited
/// member and a new member with the same name have different paths.
#[derive(Clone, PartialEq, Eq)]
pub(crate) enum Component {
    Member(TypeSymbol, Box<str>),
    Tuple(usize),
    Output(Rc<MethodReference>, usize),
    Index(usize),
}

/// These facts belong to the binder. They describe a successful match
/// independently of the temporaries and assignments in the emitted test.
pub(crate) enum Coverage {
    Everything,
    Present,
    Type(TypeSymbol),
    Constant(TypeSymbol, Literal),
    Relation(Relation),
    Read(Box<(Component, TypeSymbol, Self)>),
    And(Vec<Self>),
    Or(Vec<Self>),
    Not(Box<Self>),
    /// An invalid or unrecognized test supplies no proof, even if negated.
    Nothing,
}

impl Coverage {
    pub(crate) fn and(self, other: Self) -> Self {
        match (self, other) {
            (Self::Everything, part) | (part, Self::Everything) => part,
            (Self::And(mut parts), part) => {
                parts.push(part);
                Self::And(parts)
            }
            (left, right) => Self::And(alloc::vec![left, right]),
        }
    }

    pub(crate) fn on(self, part: Component, ty: TypeSymbol) -> Self {
        match self {
            Self::Everything => self,
            _ => Self::Read(Box::new((part, ty, self))),
        }
    }
}

#[derive(PartialEq, Eq)]
enum Test {
    Present,
    Type(TypeSymbol),
    Number(TypeSymbol),
    Text,
}

const BIT: Domain = Domain { first: 0, last: 1 };

/// Path zero denotes the switch input. Each subsequent path extends an
/// earlier one. The decision graph splits a path only on tests that occur
/// in a pattern, so independent members need no table of combinations.
#[derive(Default)]
pub(crate) struct ProductCoverage {
    graph: PatternGraph,
    paths: Vec<(usize, Component, TypeSymbol)>,
    tests: Vec<(usize, Test)>,
    strings: BTreeMap<Box<[u16]>, i128>,
    impossible: ValueSet,
    covered: ValueSet,
    guarded: ValueSet,
    first_guard: ValueSet,
}

impl ProductCoverage {
    #[cfg(test)]
    pub(super) fn statistics(&self) -> (usize, usize) {
        (self.graph.nodes.len(), self.graph.hits)
    }

    fn component(&mut self, parent: usize, part: &Component, ty: &TypeSymbol) -> usize {
        if let Some(i) = self.paths.iter().position(|(p, c, t)| *p == parent && c == part && t == ty) {
            return i + 1;
        }
        self.paths.push((parent, part.clone(), ty.clone()));
        self.paths.len()
    }

    fn axis(&mut self, path: usize, test: Test) -> usize {
        if let Some(i) = self.tests.iter().position(|(p, t)| *p == path && *t == test) {
            return i;
        }
        self.tests.push((path, test));
        self.tests.len() - 1
    }

    fn present(&mut self, binder: &Binder, path: usize, input: &TypeSymbol) -> ValueSet {
        if binder.satisfies_value_type_constraint(input) {
            return ValueSet::FULL;
        }
        let index = self.axis(path, Test::Present);
        self.graph.pattern_leaf(Projection { path, index, domain: BIT }, 1, 1)
    }

    /// Relate a new runtime type test to earlier ones on this path.
    /// An implication rules out just one pair of answers. The graph keeps
    /// all four pairs when the binder cannot prove a relationship.
    fn type_test(
        &mut self,
        binder: &Binder,
        path: usize,
        input: &TypeSymbol,
        target: &TypeSymbol,
    ) -> ValueSet {
        let present = self.present(binder, path, input);
        if binder.pattern_type_covers(target, nullable_underlying(input).unwrap_or(input)) {
            return present;
        }
        let count = self.tests.len();
        let index = self.axis(path, Test::Type(target.clone()));
        let matches = self.graph.pattern_leaf(Projection { path, index, domain: BIT }, 1, 1);
        if index == count {
            for (i, (p, test)) in self.tests[..count].iter().enumerate() {
                let Test::Type(previous) = test else { continue };
                if *p != path {
                    continue;
                }
                let old = self.graph.pattern_leaf(Projection { path, index: i, domain: BIT }, 1, 1);
                let excluded = if binder.pattern_type_covers(previous, target) {
                    self.graph.difference(matches, old)
                } else if binder.pattern_type_covers(target, previous) {
                    self.graph.difference(old, matches)
                } else if binder.pattern_type_error(target, previous).is_some()
                    && binder.pattern_type_error(previous, target).is_some()
                {
                    self.graph.intersection(matches, old)
                } else {
                    continue;
                };
                self.impossible = self.graph.union(self.impossible, excluded);
            }
        }
        self.graph.intersection(present, matches)
    }

    fn relation(
        &mut self,
        binder: &Binder,
        path: usize,
        input: &TypeSymbol,
        range: &Relation,
    ) -> ValueSet {
        let matches = self.type_test(binder, path, input, &range.target);
        let index = self.axis(path, Test::Number(range.target.clone()));
        let values = self.graph.relation_set(path, index, range);
        self.graph.intersection(matches, values)
    }

    fn set_of(
        &mut self,
        binder: &Binder,
        path: usize,
        input: &TypeSymbol,
        coverage: &Coverage,
    ) -> Option<ValueSet> {
        Some(match coverage {
            Coverage::Nothing => return None,
            Coverage::Everything => ValueSet::FULL,
            Coverage::Present => self.present(binder, path, input),
            Coverage::Type(target) => self.type_test(binder, path, input, target),
            Coverage::Constant(_, Literal::Null) => self.present(binder, path, input).complement(),
            Coverage::Constant(_, Literal::String(text)) => {
                let matches = if binder.is_char_span(input) {
                    ValueSet::FULL
                } else {
                    self.type_test(binder, path, input, &TypeSymbol::Special(SpecialType::String))
                };
                // Leave room for every other string, including constants
                // first encountered in a later arm.
                let next = self.strings.len() as i128;
                let value = *self.strings.entry(text.clone()).or_insert(next);
                let index = self.axis(path, Test::Text);
                let domain = Domain { first: 0, last: i128::MAX };
                let point = self.graph.pattern_leaf(Projection { path, index, domain }, value, value);
                self.graph.intersection(matches, point)
            }
            Coverage::Constant(ty, value) => {
                let point = Relation::point(binder, ty, value)?;
                self.relation(binder, path, input, &point)
            }
            Coverage::Relation(range) => self.relation(binder, path, input, range),
            Coverage::Read(read) => {
                let (part, ty, child) = &**read;
                let member = self.component(path, part, ty);
                self.set_of(binder, member, ty, child)?
            }
            Coverage::Not(child) => self.set_of(binder, path, input, child)?.complement(),
            Coverage::And(parts) => {
                let mut result = ValueSet::FULL;
                for part in parts {
                    let values = self.set_of(binder, path, input, part)?;
                    result = self.graph.intersection(result, values);
                }
                result
            }
            Coverage::Or(parts) => {
                let mut result = ValueSet::EMPTY;
                for part in parts {
                    let values = self.set_of(binder, path, input, part)?;
                    result = self.graph.union(result, values);
                }
                result
            }
        })
    }

    pub(crate) fn guard(&mut self, binder: &Binder, input: &TypeSymbol, coverage: &Coverage) {
        if let Some(values) = self.set_of(binder, 0, input, coverage) {
            if self.guarded == ValueSet::EMPTY {
                self.first_guard = values;
            }
            self.guarded = self.graph.union(self.guarded, values);
        }
    }

    pub(crate) fn covers(&mut self, binder: &Binder, input: &TypeSymbol, coverage: &Coverage) -> bool {
        let Some(candidate) = self.set_of(binder, 0, input, coverage) else {
            return false;
        };
        let fresh = self.graph.difference(candidate, self.covered);
        self.graph.difference(fresh, self.impossible) == ValueSet::EMPTY
    }

    pub(crate) fn complete(&mut self, binder: &Binder, input: &TypeSymbol, range: &Relation) -> bool {
        let values = self.relation(binder, 0, input, range);
        let total = self.graph.union(self.covered, values);
        self.graph.union(total, self.impossible) == ValueSet::FULL
    }

    pub(crate) fn add(&mut self, binder: &Binder, input: &TypeSymbol, coverage: &Coverage) -> bool {
        if let Some(values) = self.set_of(binder, 0, input, coverage) {
            self.covered = self.graph.union(self.covered, values);
        }
        self.graph.union(self.covered, self.impossible) == ValueSet::FULL
    }
}
