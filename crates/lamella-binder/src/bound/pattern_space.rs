//! Sets of pattern inputs, partitioned one component at a time.

use super::{BinaryOperator, Binder, BoundExpr, BoundExprKind, Literal, SpecialType, TypeSymbol};
use alloc::collections::BTreeMap;
use alloc::rc::Rc;
use alloc::vec::Vec;

mod products;
pub(crate) use products::{Component, Coverage, ProductCoverage};
mod values;
pub(super) use values::PatternValues;

/// The inclusive range of values that a single test can distinguish.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct Domain {
    first: i128,
    last: i128,
}

/// Keep all tests of one component together. Otherwise, a decision about
/// its type can stay open across every combination of the other fields.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct Projection {
    path: usize,
    index: usize,
    domain: Domain,
}

/// A handle belongs to one graph. The low bit complements the whole set,
/// so negation never copies the decisions below it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
struct ValueSet(usize);

impl ValueSet {
    const EMPTY: Self = Self(0);
    const FULL: Self = Self(1);

    fn complement(self) -> Self {
        Self(self.0 ^ 1)
    }
}

/// Each branch starts just after the previous one. The first starts at
/// the domain minimum, and the last ends at the domain maximum.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct Branch {
    last: i128,
    values: ValueSet,
}

#[derive(Debug, PartialEq, Eq, PartialOrd, Ord)]
struct Node {
    projection: Projection,
    branches: Vec<Branch>,
}

fn push_branch(branches: &mut Vec<Branch>, last: i128, values: ValueSet) {
    if let Some(previous) = branches.last_mut()
        && previous.values == values
    {
        previous.last = last;
    } else {
        branches.push(Branch { last, values });
    }
}

/// Decisions run from earlier projections to later ones. A path that
/// skips a projection places no restriction on that component.
#[derive(Default)]
struct PatternGraph {
    nodes: Vec<Rc<Node>>,
    unique: BTreeMap<Rc<Node>, ValueSet>,
    intersections: BTreeMap<(ValueSet, ValueSet), ValueSet>,
    #[cfg(test)]
    hits: usize,
}

impl PatternGraph {
    fn pattern_leaf(&mut self, projection: Projection, first: i128, last: i128) -> ValueSet {
        let domain = projection.domain;
        let first = first.max(domain.first);
        let last = last.min(domain.last);
        if first > last {
            return ValueSet::EMPTY;
        }
        let mut branches = Vec::with_capacity(3);
        if first > domain.first {
            branches.push(Branch { last: first - 1, values: ValueSet::EMPTY });
        }
        branches.push(Branch { last, values: ValueSet::FULL });
        if last < domain.last {
            branches.push(Branch { last: domain.last, values: ValueSet::EMPTY });
        }
        self.intern_pattern_node(projection, branches)
    }

    fn intern_pattern_node(&mut self, projection: Projection, mut branches: Vec<Branch>) -> ValueSet {
        debug_assert_eq!(branches.last().unwrap().last, projection.domain.last);
        if branches.len() == 1 {
            return branches[0].values;
        }
        // A node and its complement have the same boundaries. Store only
        // the one whose first outgoing edge has a clear complement bit.
        let flip = branches[0].values.0 & 1;
        if flip != 0 {
            for branch in &mut branches {
                branch.values = branch.values.complement();
            }
        }
        let node = Node { projection, branches };
        if let Some(known) = self.unique.get(&node) {
            return ValueSet(known.0 ^ flip);
        }
        let id = ValueSet((self.nodes.len() + 1) << 1);
        let node = Rc::new(node);
        self.nodes.push(Rc::clone(&node));
        self.unique.insert(node, id);
        ValueSet(id.0 ^ flip)
    }

    fn node(&self, values: ValueSet) -> &Node {
        &self.nodes[(values.0 >> 1) - 1]
    }

    fn branch(&self, values: ValueSet, projection: Projection, index: usize) -> Branch {
        let node = self.node(values);
        if node.projection != projection {
            return Branch { last: projection.domain.last, values };
        }
        let mut branch = node.branches[index];
        branch.values.0 ^= values.0 & 1;
        branch
    }

    fn intersection(&mut self, a: ValueSet, b: ValueSet) -> ValueSet {
        let (a, b) = if a <= b { (a, b) } else { (b, a) };
        if a == ValueSet::EMPTY || a == b.complement() {
            return ValueSet::EMPTY;
        }
        if a == ValueSet::FULL || a == b {
            return b;
        }
        if let Some(known) = self.intersections.get(&(a, b)) {
            #[cfg(test)]
            {
                self.hits += 1;
            }
            return *known;
        }

        // Split only where either input changes its answer. Advancing
        // both cursors on a tie also works at the greatest possible value.
        let projection = self.node(a).projection.min(self.node(b).projection);
        let (mut i, mut j) = (0, 0);
        let mut branches = Vec::new();
        loop {
            let left = self.branch(a, projection, i);
            let right = self.branch(b, projection, j);
            let last = left.last.min(right.last);
            let common = self.intersection(left.values, right.values);
            push_branch(&mut branches, last, common);
            if last == projection.domain.last {
                break;
            }
            i += usize::from(left.last == last);
            j += usize::from(right.last == last);
        }
        let result = self.intern_pattern_node(projection, branches);
        self.intersections.insert((a, b), result);
        result
    }

    fn union(&mut self, a: ValueSet, b: ValueSet) -> ValueSet {
        self.intersection(a.complement(), b.complement()).complement()
    }

    fn difference(&mut self, a: ValueSet, b: ValueSet) -> ValueSet {
        self.intersection(a, b.complement())
    }
}

/// The two Boolean constants share one projection. A guard determines
/// whether a pattern contributes to the set at the call site.
#[derive(Default)]
pub(crate) struct BooleanCoverage {
    graph: PatternGraph,
    values: ValueSet,
}

impl BooleanCoverage {
    const BOOLEAN: Projection = Projection { path: 0, index: 0, domain: Domain { first: 0, last: 1 } };

    #[cfg(test)]
    fn contains(&mut self, value: bool) -> bool {
        let point = self.graph.pattern_leaf(Self::BOOLEAN, value.into(), value.into());
        self.graph.difference(point, self.values) == ValueSet::EMPTY
    }

    /// Return true only for the first test that covers the remaining values.
    pub(crate) fn insert(&mut self, value: bool) -> bool {
        if self.values == ValueSet::FULL {
            return false;
        }
        let point = self.graph.pattern_leaf(Self::BOOLEAN, value.into(), value.into());
        self.values = self.graph.union(self.values, point);
        self.values == ValueSet::FULL
    }
}

pub(super) fn boolean_pattern_value(binder: &Binder, test: &BoundExpr) -> Option<bool> {
    if let BoundExprKind::Binary { operator: BinaryOperator::Equal, right, .. } = &test.kind
        && let Some(Literal::Boolean(value)) = binder.constant_value(right)
    {
        return Some(value);
    }
    None
}

/// Count distinct positive decimals up to the given magnitude. At each
/// finer scale, multiples of ten already occur at a coarser scale. Each
/// count fits in 96 bits, so their sum fits in the interval coordinate.
fn decimal_rank(magnitude: i128, scale: u8) -> i128 {
    let max = (1i128 << 96) - 1;
    let mut total = 0;
    for places in 0..=28 {
        let count = if places < scale {
            magnitude / 10i128.pow(u32::from(scale - places))
        } else {
            magnitude
                .saturating_mul(10i128.pow(u32::from(places - scale)))
                .min(max)
        };
        total += if places == 0 {
            count
        } else {
            count - count / 10
        };
    }
    total
}

/// Use signed magnitudes for floating-point values. Both zeros map to
/// zero. The position after positive infinity stands for all NaNs.
fn ordered_real(value: f64, single: bool) -> (i128, i128) {
    let (magnitude, infinity) = if single {
        (
            i128::from((value as f32).abs().to_bits()),
            i128::from(f32::INFINITY.to_bits()),
        )
    } else {
        (
            i128::from(value.abs().to_bits()),
            i128::from(f64::INFINITY.to_bits()),
        )
    };
    let rank = if value.is_nan() {
        infinity + 1
    } else if value.is_sign_negative() {
        -magnitude
    } else {
        magnitude
    };
    (rank, infinity)
}

fn ordered_domain(kind: SpecialType) -> Option<Domain> {
    if let Some((width, signed)) = crate::integral_constant::layout(kind) {
        let size = 1i128 << width;
        let first = if signed { -size / 2 } else { 0 };
        return Some(Domain {
            first,
            last: first + size - 1,
        });
    }
    let last = match kind {
        SpecialType::Boolean => return Some(Domain { first: 0, last: 1 }),
        SpecialType::Single | SpecialType::Double => {
            let (_, infinity) = ordered_real(0.0, kind == SpecialType::Single);
            return Some(Domain {
                first: -infinity,
                last: infinity + 1,
            });
        }
        SpecialType::Decimal => decimal_rank((1i128 << 96) - 1, 0),
        _ => return None,
    };
    Some(Domain { first: -last, last })
}

fn ordered_endpoint(kind: SpecialType, value: &Literal) -> Option<i128> {
    match (kind, value) {
        (SpecialType::Boolean, Literal::Boolean(value)) => Some(i128::from(*value)),
        (SpecialType::Single | SpecialType::Double, Literal::Real { bits, .. }) => {
            Some(ordered_real(f64::from_bits(*bits), kind == SpecialType::Single).0)
        }
        (
            SpecialType::Decimal,
            Literal::Decimal {
                lo,
                mid,
                hi,
                scale,
                negative,
            },
        ) => {
            let magnitude = (i128::from(*hi) << 64) | (i128::from(*mid) << 32) | i128::from(*lo);
            let rank = decimal_rank(magnitude, *scale);
            Some(if *negative { -rank } else { rank })
        }
        _ => crate::integral_constant::value(value, kind),
    }
}

/// Keep the tested type with its intervals. Equal coordinates on two
/// different boxed types describe disjoint inputs.
#[derive(Clone)]
pub(crate) struct Relation {
    pub(crate) target: TypeSymbol,
    kind: SpecialType,
    domain: Domain,
    intervals: Vec<(i128, i128)>,
}

impl Relation {
    pub(crate) fn point(binder: &Binder, ty: &TypeSymbol, value: &Literal) -> Option<Self> {
        let kind = match ty {
            TypeSymbol::Special(kind) => *kind,
            _ => binder.integral_constant_type(ty)?,
        };
        Self::interval_for_relation(ty.clone(), kind, BinaryOperator::Equal, value)
    }

    pub(super) fn interval_for_relation(
        target: TypeSymbol,
        kind: SpecialType,
        operator: BinaryOperator,
        value: &Literal,
    ) -> Option<Self> {
        let domain = ordered_domain(kind)?;
        let limit = ordered_endpoint(kind, value)?;
        let floating = matches!(kind, SpecialType::Single | SpecialType::Double);
        let maximum = domain.last - i128::from(floating);
        let (first, last) = match operator {
            BinaryOperator::Equal => (limit, limit),
            BinaryOperator::LessThan => (domain.first, limit - 1),
            BinaryOperator::LessThanOrEqual => (domain.first, limit),
            BinaryOperator::GreaterThan => (limit + 1, maximum),
            BinaryOperator::GreaterThanOrEqual => (limit, maximum),
            _ => return None,
        };
        Some(Self {
            target,
            kind,
            domain,
            intervals: (first <= last).then_some((first, last)).into_iter().collect(),
        })
    }

    /// Combine all the alternatives in one pass after sorting the endpoints.
    /// A gap between two intervals must remain available to a later arm.
    pub(super) fn alternatives(mut ranges: Vec<Self>) -> Option<Self> {
        let mut result = ranges.pop()?;
        for range in ranges {
            if range.target != result.target || range.kind != result.kind {
                return None;
            }
            result.intervals.extend(range.intervals);
        }
        result.intervals.sort_unstable();
        let mut merged: Vec<(i128, i128)> = Vec::new();
        for (first, last) in result.intervals {
            if let Some((_, end)) = merged.last_mut()
                && first <= *end + 1
            {
                *end = (*end).max(last);
            } else {
                merged.push((first, last));
            }
        }
        result.intervals = merged;
        Some(result)
    }

    /// The two lists are sorted and disjoint within each list. Once an
    /// interval ends, it cannot overlap a later interval in the other list.
    pub(super) fn intersect(mut self, other: Self) -> Option<Self> {
        if self.target != other.target || self.kind != other.kind {
            return None;
        }
        let mut intervals = Vec::new();
        let (mut left, mut right) = (0, 0);
        while let (Some(&(a, b)), Some(&(c, d))) =
            (self.intervals.get(left), other.intervals.get(right))
        {
            let first = a.max(c);
            let last = b.min(d);
            if first <= last {
                intervals.push((first, last));
            }
            if b <= d {
                left += 1;
            }
            if d <= b {
                right += 1;
            }
        }
        self.intervals = intervals;
        Some(self)
    }

    /// Return the gaps in the sorted intervals. The domain includes the extra
    /// endpoint for NaN, which no ordered comparison accepts (ECMA-334 2nd ed 14.9.2,
    /// Floating-point comparison operators, and C# 9.0 proposal, Pattern-matching
    /// changes for C# 9.0, Relational Patterns).
    pub(super) fn complement(mut self) -> Self {
        let mut first = self.domain.first;
        let mut gaps = Vec::new();
        for (start, end) in self.intervals {
            if first < start {
                gaps.push((first, start - 1));
            }
            first = end + 1;
        }
        if first <= self.domain.last {
            gaps.push((first, self.domain.last));
        }
        self.intervals = gaps;
        self
    }

    pub(super) fn full(target: TypeSymbol, kind: SpecialType) -> Option<Self> {
        let domain = ordered_domain(kind)?;
        Some(Self {
            target,
            kind,
            domain,
            intervals: alloc::vec![(domain.first, domain.last)],
        })
    }

    pub(super) fn is_empty(&self) -> bool {
        self.intervals.is_empty()
    }

    pub(super) fn is_full(&self) -> bool {
        self.intervals.as_slice() == [(self.domain.first, self.domain.last)]
    }

    pub(super) fn matches(&self, value: &Literal) -> Option<bool> {
        let rank = ordered_endpoint(self.kind, value)?;
        Some(self.intervals.iter().any(|&(a, b)| (a..=b).contains(&rank)))
    }
}

#[derive(Default)]
pub(crate) struct RelationCoverage {
    graph: PatternGraph,
    covered: Vec<(TypeSymbol, ValueSet)>,
}

impl RelationCoverage {
    fn projected(&mut self, relation: &Relation) -> (usize, ValueSet) {
        let index = self
            .covered
            .iter()
            .position(|(ty, _)| ty == &relation.target)
            .unwrap_or_else(|| {
                self.covered
                    .push((relation.target.clone(), ValueSet::EMPTY));
                self.covered.len() - 1
            });
        (index, self.graph.relation_set(0, index, relation))
    }

    pub(crate) fn covers(&mut self, relation: &Relation) -> bool {
        let (index, set) = self.projected(relation);
        self.graph.difference(set, self.covered[index].1) == ValueSet::EMPTY
    }

    pub(crate) fn covers_type(&self, ty: &TypeSymbol) -> bool {
        self.covered
            .iter()
            .any(|(target, set)| target == ty && *set == ValueSet::FULL)
    }

    pub(crate) fn is_full(&mut self, relation: &Relation) -> bool {
        let (index, set) = self.projected(relation);
        let previous = self.covered[index].1;
        previous != ValueSet::FULL && self.graph.union(previous, set) == ValueSet::FULL
    }

    /// A complete interval union covers the input only when the input already has the
    /// tested type. A nullable input can still be null, in which case the comparison
    /// fails (ECMA-334 4th ed 11.4, Nullable types, and C# 9.0 proposal,
    /// Pattern-matching changes for C# 9.0, Relational Patterns).
    pub(crate) fn insert(&mut self, relation: &Relation) -> bool {
        let (index, set) = self.projected(relation);
        let previous = self.covered[index].1;
        let union = self.graph.union(previous, set);
        self.covered[index].1 = union;
        previous != ValueSet::FULL && union == ValueSet::FULL
    }
}

impl PatternGraph {
    fn relation_set(&mut self, path: usize, index: usize, relation: &Relation) -> ValueSet {
        let projection = Projection { path, index, domain: relation.domain };
        if let &[(first, last)] = relation.intervals.as_slice() {
            return self.pattern_leaf(projection, first, last);
        }
        let mut branches = Vec::new();
        let mut next = projection.domain.first;
        for &(first, last) in &relation.intervals {
            if next < first {
                push_branch(&mut branches, first - 1, ValueSet::EMPTY);
            }
            push_branch(&mut branches, last, ValueSet::FULL);
            next = last + 1;
        }
        if next <= projection.domain.last {
            push_branch(&mut branches, projection.domain.last, ValueSet::EMPTY);
        }
        self.intern_pattern_node(projection, branches)
    }
}

impl Binder {
    /// Keep the type of a boxed constant. A comparison can promote both
    /// operands, but an integral or enum input determines the converted
    /// value of its pattern (ECMA-334 7th ed 11.2.3, Constant pattern).
    pub(crate) fn switch_pattern_constant(
        &self,
        input: &TypeSymbol,
        test: &BoundExpr,
    ) -> Option<(TypeSymbol, Literal)> {
        let null = || (TypeSymbol::Special(SpecialType::Null), Literal::Null);
        if matches!(test.kind, BoundExprKind::Unary { .. })
            && crate::conversion::nullable_underlying(input).is_some()
        {
            // A null pattern on a nullable value tests `!HasValue` (ECMA-334 7th ed 11.2.3,
            // Constant pattern, and ECMA-334 4th ed 11.4, Nullable types).
            return Some(null());
        }
        let mut value = constant_in_comparison(test)?;
        if let BoundExprKind::Conversion { operand, .. } = &value.kind
            && value.ty == TypeSymbol::Special(SpecialType::Object)
        {
            value = operand;
        }
        let literal = self.constant_value(value)?;
        if literal == Literal::Null {
            return Some(null());
        }
        let input = crate::conversion::nullable_underlying(input).unwrap_or(input);
        let target = if self.integral_constant_type(input).is_some() {
            input
        } else {
            &value.ty
        };
        Some((target.clone(), literal))
    }
}

/// Follow the comparison of a bound constant pattern to the value it
/// tests. A lifted comparison checks presence, and a boxed comparison
/// checks the runtime type. Neither check supplies the constant.
fn constant_in_comparison(test: &BoundExpr) -> Option<&BoundExpr> {
    use BoundExprKind as E;
    match &test.kind {
        E::PatternTest(pattern) => constant_in_comparison(&pattern.predicate),
        E::Binary { operator: BinaryOperator::LogicalAnd, right, .. } => constant_in_comparison(right),
        E::Binary { operator: BinaryOperator::BitwiseAnd, left, .. } => constant_in_comparison(left),
        E::Binary { operator: BinaryOperator::Equal, right, .. } => Some(right),
        E::Conditional { when_true, .. } => constant_in_comparison(when_true),
        E::Sequence { spilled, .. } => spilled.get(1),
        E::Call { method: Some(method), arguments, .. } => match method.name.as_ref() {
            "Equals" | "op_Equality" => arguments.get(1),
            "SequenceEqual" => match &arguments.get(1)?.kind {
                E::Call { arguments, .. } => arguments.first(),
                _ => None,
            },
            _ => None,
        },
        _ => None,
    }
}

#[cfg(test)]
mod tests;
