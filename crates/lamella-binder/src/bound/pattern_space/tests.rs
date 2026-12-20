use super::*;
use crate::{BoundStmtKind, BoundSwitchLabel, SpecialType, TypeSymbol};
use lamella_syntax::version::LanguageVersion;
use lamella_syntax::parser::{parse_expression, parse_statement};

fn boolean_inputs(version: LanguageVersion) -> Vec<bool> {
    let mut binder = Binder::new();
    binder.set_language_version(version);
    binder.enter_scope();
    binder.declare_local("x", TypeSymbol::Special(SpecialType::Boolean));
    binder.declare_local("b", TypeSymbol::Special(SpecialType::Boolean));
    let mut values = Vec::new();
    for value in ["false", "true"] {
        let written = parse_expression(&format!("x is {value}"));
        assert!(written.diagnostics.is_empty());
        let test = binder.bind_expression(&written.expr);
        values.push(boolean_pattern_value(&binder, &test).unwrap());

        let label = parse_statement(&format!(
            "switch (x) {{ case {value} when b: break; default: break; }}"
        ));
        assert!(label.diagnostics.is_empty());
        let stmt = binder.bind_statement(&label.statement);
        let BoundStmtKind::Switch { sections, .. } = stmt.kind else { panic!() };
        let BoundSwitchLabel::Pattern { test: Some(test), .. } = &sections[0].labels[0]
        else { panic!() };
        values.push(boolean_pattern_value(&binder, test).unwrap());

        if version >= LanguageVersion::CSharp8 {
            let arm = parse_expression(&format!("x switch {{ {value} when b => 1, _ => 0 }}"));
            assert!(arm.diagnostics.is_empty());
            let expr = binder.bind_expression(&arm.expr);
            let BoundExprKind::SwitchExpression { arms, .. } = expr.kind else { panic!() };
            values.push(boolean_pattern_value(&binder, arms[0].test.as_ref().unwrap()).unwrap());
        }
    }
    assert!(binder.diagnostics().is_empty(), "{:?}", binder.diagnostics());
    values
}

#[test]
fn boolean_sets() {
    for version in LanguageVersion::ALL_SELECTABLE {
        if version < LanguageVersion::CSharp7 {
            continue;
        }
        let values = boolean_inputs(version);
        let half = values.len() / 2;
        assert_eq!(half, if version < LanguageVersion::CSharp8 { 2 } else { 3 });
        for reverse in [false, true] {
            let mut set = BooleanCoverage::default();
            for (index, &value) in values.iter().enumerate() {
                assert_eq!(value, index >= half);
                let point = value ^ reverse;
                assert_eq!(set.contains(point), index % half != 0);
                assert_eq!(set.insert(point), index == half);
                assert_eq!(set.values == ValueSet::FULL, index >= half);
                assert!(set.contains(point));
            }
        }
    }
}

fn point_at(graph: &PatternGraph, mut set: ValueSet, input: &[i128]) -> bool {
    while set != ValueSet::EMPTY && set != ValueSet::FULL {
        let node = graph.node(set);
        let x = input[node.projection.index];
        let branches = &node.branches;
        assert_eq!(branches.last().unwrap().last, node.projection.domain.last);
        assert!(branches.windows(2).all(|pair| {
            pair[0].last < pair[1].last && pair[0].values != pair[1].values
        }));
        let branch = branches.iter().find(|b| x <= b.last).unwrap();
        set = ValueSet(branch.values.0 ^ (set.0 & 1));
    }
    set == ValueSet::FULL
}

#[test]
fn finite_domains() {
    let domain = Domain { first: -2, last: 2 };
    let mut graph = PatternGraph::default();
    let mut sets = Vec::new();
    let mut canonical = BTreeMap::new();
    for index in 0..2 {
        let projection = Projection { path: 0, index, domain };
        for first in -3..=3 {
            for last in -3..=3 {
                let set = graph.pattern_leaf(projection, first, last);
                let mut mask = 0u32;
                for i in 0..25 {
                    let input = [i % 5 - 2, i / 5 - 2];
                    let hit = (first..=last).contains(&input[index]);
                    assert_eq!(point_at(&graph, set, &input), hit);
                    if hit {
                        mask |= 1 << i;
                    }
                }
                if let Some(old) = canonical.insert(mask, set) {
                    assert_eq!(old, set);
                } else {
                    sets.push((set, mask));
                }
            }
        }
    }

    // Compare every pair of intervals against an explicit grid of points.
    for &(a, left) in &sets {
        for &(b, right) in &sets {
            for (result, expected) in [
                (graph.union(a, b), left | right),
                (graph.intersection(a, b), left & right),
                (graph.difference(a, b), left & !right),
                (a.complement(), !left & ((1 << 25) - 1)),
            ] {
                for i in 0..25 {
                    let input = [i % 5 - 2, i / 5 - 2];
                    assert_eq!(point_at(&graph, result, &input), expected & (1 << i) != 0);
                }
                if let Some(old) = canonical.insert(expected, result) {
                    assert_eq!(old, result);
                }
            }
        }
    }
}

#[test]
fn full_width() {
    let mut graph = PatternGraph::default();
    let projection = Projection {
        path: 0,
        index: 0,
        domain: Domain { first: i128::MIN, last: i128::MAX },
    };
    let first = graph.pattern_leaf(projection, i128::MIN, i128::MIN);
    let last = graph.pattern_leaf(projection, i128::MAX, i128::MAX);
    let middle = graph.pattern_leaf(projection, i128::MIN + 1, i128::MAX - 1);
    assert_eq!(graph.union(first, last), middle.complement());
    assert_eq!(graph.intersection(first, last), ValueSet::EMPTY);
    assert!(point_at(&graph, first, &[i128::MIN]));
    assert!(point_at(&graph, last, &[i128::MAX]));
    assert!(point_at(&graph, middle, &[0]));
}

#[test]
fn overlapping_projections() {
    let mut graph = PatternGraph::default();
    let domain = Domain { first: 0, last: 255 };
    let parts: Vec<_> = (0..8).map(|index| Projection { path: 0, index, domain }).collect();
    let mut suffix = ValueSet::FULL;
    for &p in parts[1..].iter().rev() {
        let half = graph.pattern_leaf(p, 128, 255);
        suffix = graph.intersection(half, suffix);
    }
    let mut total = ValueSet::EMPTY;
    for first in 0..=255 {
        let band = graph.pattern_leaf(parts[0], first, first + 1);
        let term = graph.intersection(band, suffix);
        total = graph.union(total, term);
    }
    assert_eq!(total, suffix);
    assert!(point_at(&graph, total, &[128; 8]));
    assert!(!point_at(&graph, total, &[255, 128, 200, 200, 127, 150, 240, 255]));
    let before = (graph.nodes.len(), graph.intersections.len());
    let first = graph.pattern_leaf(parts[0], 0, 1);
    let forward = graph.intersection(first, suffix);
    let backward = graph.intersection(suffix, first);
    assert_eq!(forward, backward);
    assert_eq!(before, (graph.nodes.len(), graph.intersections.len()));
}

#[test]
fn boolean_cube() {
    // Three components give eight inputs. A byte can describe every
    // subset independently of the way the graph partitions it.
    let mut graph = PatternGraph::default();
    let mut points = [ValueSet::FULL; 8];
    for (bits, point) in points.iter_mut().enumerate() {
        for index in 0..3 {
            let axis = Projection { path: 0, index, domain: Domain { first: 0, last: 1 } };
            let bit = ((bits >> index) & 1) as i128;
            let test = graph.pattern_leaf(axis, bit, bit);
            *point = graph.intersection(*point, test);
        }
    }
    let mut sets = [ValueSet::EMPTY; 256];
    for (mask, set) in sets.iter_mut().enumerate() {
        for (bits, &point) in points.iter().enumerate() {
            if mask & (1 << bits) != 0 {
                *set = graph.union(*set, point);
            }
        }
        for bits in 0..8 {
            let input = [bits & 1, (bits >> 1) & 1, (bits >> 2) & 1];
            assert_eq!(point_at(&graph, *set, &input), mask & (1 << bits) != 0);
        }
    }
    for (i, &left) in sets.iter().enumerate() {
        assert_eq!(left.complement(), sets[255 ^ i]);
        for (j, &right) in sets.iter().enumerate() {
            assert_eq!(graph.intersection(left, right), sets[i & j]);
            assert_eq!(graph.union(left, right), sets[i | j]);
            assert_eq!(graph.difference(left, right), sets[i & !j]);
        }
    }
    // Each nonconstant set and its complement share one decision.
    assert_eq!(graph.nodes.len(), 127);
}

#[test]
fn decimal_coordinates() {
    let max = (1i128 << 96) - 1;
    assert_eq!(decimal_rank(0, 28), 0);
    assert_eq!(decimal_rank(1, 28), 1);
    assert_eq!(decimal_rank(1, 0), 10i128.pow(28));
    for scale in 0..=28 {
        assert_eq!(decimal_rank(max - 1, scale) + 1, decimal_rank(max, scale));
        assert_eq!(
            decimal_rank(10i128.pow(scale.into()), scale),
            decimal_rank(1, 0)
        );
        if scale < 28 {
            // The next distinct value after the largest 96-bit coefficient uses a coarser
            // scale (ECMA-334 2nd ed 11.1.6, The decimal type). Trailing zeros add no new
            // value.
            assert_eq!(
                decimal_rank(max, scale + 1) + 1,
                decimal_rank(max / 10 + 1, scale)
            );
            assert_eq!(
                decimal_rank(max / 10 * 10, scale + 1),
                decimal_rank(max / 10, scale)
            );
        }
    }
}

#[test]
fn floating_coordinates() {
    for (kind, tiny, max) in [
        (
            SpecialType::Single,
            f64::from(f32::from_bits(1)),
            f64::from(f32::MAX),
        ),
        (SpecialType::Double, f64::from_bits(1), f64::MAX),
    ] {
        let rank = |x| ordered_real(x, kind == SpecialType::Single).0;
        let domain = ordered_domain(kind).unwrap();
        assert_eq!(rank(-0.0), rank(0.0));
        assert_eq!(rank(-tiny), -1);
        assert_eq!(rank(tiny), 1);
        assert_eq!(rank(f64::NEG_INFINITY), domain.first);
        assert_eq!(rank(-max), domain.first + 1);
        assert_eq!(rank(max) + 1, rank(f64::INFINITY));
        assert_eq!(rank(f64::INFINITY) + 1, domain.last);
        assert_eq!(rank(f64::NAN), domain.last);
        assert_eq!(rank(-f64::NAN), domain.last);
    }
}

#[test]
fn relation_coverage() {
    let mut coverage = RelationCoverage::default();
    for kind in [SpecialType::Int64, SpecialType::UInt64, SpecialType::Char] {
        let target = TypeSymbol::Special(kind);
        let limit = crate::integral_constant::literal(2, kind).unwrap();
        let pattern =
            |op| Relation::interval_for_relation(target.clone(), kind, op, &limit).unwrap();
        let less = pattern(BinaryOperator::LessThan);
        let greater = pattern(BinaryOperator::GreaterThan);
        let at_least = pattern(BinaryOperator::GreaterThanOrEqual);
        assert!(!coverage.covers(&less));
        assert!(!coverage.insert(&less));
        assert!(coverage.covers(&less));
        assert!(!coverage.is_full(&greater));
        assert!(!coverage.insert(&greater));
        assert!(!coverage.covers(&at_least));
        assert!(!coverage.covers_type(&target));
        assert!(coverage.is_full(&at_least));
        assert!(coverage.insert(&at_least));
        assert!(coverage.covers_type(&target));
        assert!(coverage.covers(&at_least));
        assert!(!coverage.insert(&at_least));
    }
}

#[test]
fn related_axes() {
    let mut binder = Binder::new();
    binder.set_language_version(LanguageVersion::CSharp11);
    let object = TypeSymbol::Special(SpecialType::Object);
    for width in [2, 4, 8, 12] {
        let input = crate::bind::value_tuple(&vec![object.clone(); width]);
        let mut covered = ProductCoverage::default();
        let mut previous = Coverage::Everything;
        let mut candidate = Coverage::Everything;
        for index in 0..width {
            let string = Coverage::Type(TypeSymbol::Special(SpecialType::String));
            let integer = Coverage::Type(TypeSymbol::Special(SpecialType::Int32));
            let part = Component::Tuple(index);
            previous = previous.and(Coverage::Not(Box::new(string)).on(part.clone(), object.clone()));
            candidate = candidate.and(integer.on(part, object.clone()));
        }
        assert!(!covered.add(&binder, &input, &previous));
        assert!(covered.covers(&binder, &input, &candidate));
        let (nodes, hits) = covered.statistics();
        println!("type tests {width} {nodes} {hits}");
        assert!(nodes < 32 * width * width, "{width} components use {nodes} nodes");
    }
}

