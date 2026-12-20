//! Find one value that can reach the end of a switch expression.

use super::{Binder, Component, Literal, ProductCoverage, SpecialType, Test, TypeSymbol, ValueSet};
use crate::bound::{pattern_space::decimal_rank, tuple_arity};
use crate::conversion::nullable_underlying;
use crate::diagnostic::DiagnosticKind;
use alloc::collections::BTreeMap;
use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec::Vec;
use lamella_syntax::ast::{BinaryOperator, ExprKind, Pattern, PatternForm, SwitchArm};
use lamella_syntax::lexer::{NullableOption, NullableSetting, NullableTarget};

/// Keep one route per node. An uncovered input warrants a warning (C# 8.0
/// proposal, Recursive Pattern Matching, Switch Expression). Give priority to a
/// route with no null component so the warning survives when nullable warnings
/// are disabled, as it does in .NET's compilers.
#[derive(Clone, Copy, Default)]
struct Choice {
    null: bool,
    unnamed: bool,
    steps: usize,
    first: i128,
    last: i128,
    next: ValueSet,
}

// A combined interval loses the order of its tests. Use the first
// comparison to choose which side of the interval to illustrate.
fn first_test(mut pattern: &Pattern) -> &Pattern {
    while let Pattern::Composite(tree) = pattern {
        match &tree.form {
            PatternForm::Parenthesized(inner) | PatternForm::Logical { left: inner, .. } => {
                pattern = inner;
            }
            _ => break,
        }
    }
    pattern
}

#[derive(Clone, Copy)]
struct ExampleOrder {
    negative: bool,
    specific: bool,
    leading_null: bool,
}

impl ExampleOrder {
    fn new(arms: &[SwitchArm], allows_null: bool) -> Self {
        let first = arms.first().map(|arm| first_test(&arm.pattern));
        let negative = matches!(first, Some(Pattern::Composite(tree))
            if matches!(tree.form, PatternForm::Relational {
                operator: BinaryOperator::GreaterThan | BinaryOperator::GreaterThanOrEqual, ..
            }));
        let leading_null = matches!(first, Some(Pattern::Constant(expr))
            if matches!(expr.kind, ExprKind::Literal(Literal::Null)));
        Self { negative, specific: !allows_null && !leading_null, leading_null }
    }
}

// A variable can force a member read even when the pattern places no
// restriction on that member. Keep the read visible in the example.
fn guard_pattern(arms: &[SwitchArm]) -> Option<String> {
    for arm in arms {
        if arm.guard.is_some()
            && let Pattern::Composite(tree) = first_test(&arm.pattern)
            && let PatternForm::Recursive { properties: Some(clause), .. } = &tree.form
        {
            for element in &clause.elements {
                if let Some(member) = &element.member
                    && let [name] = member.path.as_slice()
                    && let Pattern::Composite(child) = &element.pattern
                    && matches!(child.form, PatternForm::Var(..))
                {
                    return Some(format!("{{ {}: _ }}", name.text));
                }
            }
        }
    }
    None
}

impl ProductCoverage {
    pub(crate) fn gap_warning(
        &mut self,
        binder: &Binder,
        input: &TypeSymbol,
        arms: &[SwitchArm],
        position: u32,
    ) -> Option<DiagnosticKind> {
        // A guard can explain a missing value without proving coverage
        // (C# 8.0 proposal, Recursive Pattern Matching, Switch Expression).
        let missing = self.graph.union(self.covered, self.impossible).complement();
        let unguarded = self.graph.difference(missing, self.guarded);
        let mut choices = BTreeMap::new();
        let null = self.present(binder, 0, input).complement();
        let allows_null = self.graph.intersection(missing, null) != ValueSet::EMPTY;
        let order = ExampleOrder::new(arms, allows_null);
        let mut values = unguarded;
        let mut guarded = false;
        if unguarded == ValueSet::EMPTY
            || self.route(binder, unguarded, order, &mut choices).null
                && !self.route(binder, missing, order, &mut choices).null
        {
            values = missing;
            guarded = true;
        }
        let choice = self.route(binder, values, order, &mut choices);
        if choice.null && !switch_nullable_warnings(binder, position) {
            return None;
        }
        // Choose the warning from the whole gap before picking a sample
        // from one guard. That guard might itself only match null.
        if guarded && missing == ValueSet::FULL {
            values = self.first_guard;
            self.route(binder, values, order, &mut choices);
        }
        let mut example = self.render(binder, input, values, &choices, allows_null);
        if guarded && allows_null && !choice.null && unguarded != ValueSet::EMPTY
            && matches!(example.as_str(), "_" | "not null")
            && self.graph.difference(unguarded, null) == ValueSet::EMPTY
            && nullable_underlying(input).is_none()
        {
            example = guard_pattern(arms).unwrap_or_else(|| "null".into());
        } else if guarded && choice.null && example == "null"
            && nullable_underlying(input).is_none()
            && arms.first().is_some_and(|arm| matches!(arm.pattern, Pattern::Declaration { .. }))
        {
            example = "not null".into();
        } else if order.leading_null && nullable_underlying(input).is_some()
            && example != "not null" && !choice.null
        {
            example = "_".into();
        }
        let example = example.into_boxed_str();
        Some(match (choice.null, guarded, choice.unnamed) {
            (true, true, _) => DiagnosticKind::SwitchGuardedNull(example),
            (true, false, _) => DiagnosticKind::SwitchMissingNull(example),
            (false, true, _) => DiagnosticKind::SwitchGuardedCase(example),
            (false, false, true) => DiagnosticKind::SwitchMissingEnumValue(example),
            _ => DiagnosticKind::SwitchMissingCase(example),
        })
    }

    fn route(
        &self,
        binder: &Binder,
        values: ValueSet,
        order: ExampleOrder,
        choices: &mut BTreeMap<ValueSet, Choice>,
    ) -> Choice {
        if values == ValueSet::FULL {
            return Choice::default();
        }
        if let Some(choice) = choices.get(&values) {
            return *choice;
        }
        let node = self.graph.node(values);
        let axis = node.projection;
        let test = &self.tests[axis.index].1;
        let mut best = None;
        let mut first = axis.domain.first;
        for i in 0..node.branches.len() {
            let branch = self.graph.branch(values, axis, i);
            if branch.values != ValueSet::EMPTY {
                let child = self.route(binder, branch.values, order, choices);
                let mut choice = Choice {
                    first,
                    last: branch.last,
                    next: branch.values,
                    steps: child.steps + 1,
                    ..child
                };
                let mut rank = 0.clamp(first, branch.last);
                match test {
                    Test::Present => choice.null |= branch.last == 0,
                    Test::Number(ty) if binder.is_enum_type(ty) => {
                        choice.unnamed |= named_enum(binder, ty, first, branch.last).is_none();
                    }
                    Test::Number(TypeSymbol::Special(SpecialType::Boolean)) | Test::Type(_) => {
                        rank = 1 - branch.last;
                    }
                    _ => {}
                }
                let other_side = if order.negative && axis.path == 0 {
                    rank > 0
                } else {
                    rank < 0
                };
                let skip_type = order.specific && axis.path == 0
                    && matches!(test, Test::Type(_)) && branch.last == 0;
                let key = (choice.null, choice.unnamed, skip_type, choice.steps, other_side, rank.abs());
                if best.is_none_or(|(score, _)| key < score) {
                    best = Some((key, choice));
                }
            }
            first = branch.last.saturating_add(1);
        }
        let (_, choice) = best.expect("a nonempty set has a nonempty branch");
        choices.insert(values, choice);
        choice
    }

    fn render(
        &self,
        binder: &Binder,
        input: &TypeSymbol,
        mut values: ValueSet,
        choices: &BTreeMap<ValueSet, Choice>,
        allows_null: bool,
    ) -> String {
        let mut parts: Vec<Part> = (0..=self.paths.len()).map(|_| Part::default()).collect();
        while values != ValueSet::FULL {
            let axis = self.graph.node(values).projection;
            let choice = choices[&values];
            let part = &mut parts[axis.path];
            match &self.tests[axis.index].1 {
                Test::Present if choice.last == 0 => part.value = Some("null".into()),
                Test::Present => part.present = true,
                Test::Type(ty) if choice.first == 1 => part.ty = binder.short_type_display(ty).into(),
                Test::Type(_) if allows_null || axis.path != 0 => part.present = false,
                Test::Type(_) => {}
                Test::Number(ty) => part.value = Some(number(binder, ty, choice.first, choice.last)),
                Test::Text => part.value = Some(self.text(choice.first, choice.last)),
            }
            values = choice.next;
        }
        // A child path always has a higher index than its parent. Fold
        // children into their parent before printing the parent's pattern.
        for (parent, component, _) in self.paths.iter().rev() {
            let child = parts.pop().unwrap();
            let Some(pattern) = child.pattern() else { continue };
            let part = &mut parts[*parent];
            let parent_type = if *parent == 0 { input } else { &self.paths[*parent - 1].2 };
            let (index, count) = match component {
                Component::Member(_, name) => {
                    part.properties.push(format!("{name}: {pattern}"));
                    continue;
                }
                Component::Tuple(index) => {
                    let ty = nullable_underlying(parent_type).unwrap_or(parent_type);
                    (*index, tuple_arity(ty).unwrap_or(0))
                }
                Component::Output(method, index) => (*index, method.parameters.len()),
                Component::Index(index) => (*index, 0),
            };
            let count = count.max(index + 1);
            if part.elements.len() < count {
                part.elements.resize_with(count, || "_".into());
            }
            part.elements[index] = pattern;
        }
        parts.pop().unwrap().pattern().unwrap_or_else(|| "_".into())
    }

    fn text(&self, first: i128, last: i128) -> String {
        let mut value = Vec::new();
        loop {
            let rank = self.strings.get(value.as_slice()).copied().unwrap_or(self.strings.len() as i128);
            if (first..=last).contains(&rank) {
                return format!("\"{}\"", String::from_utf16_lossy(&value));
            }
            if last < self.strings.len() as i128 {
                if let Some((text, _)) = self.strings.iter().find(|(_, r)| (first..=last).contains(*r)) {
                    return format!("{:?}", String::from_utf16_lossy(text));
                }
                return "_".into();
            }
            // Generate the empty string, then A through Z, then AA and
            // longer strings. Only named constants can exclude a candidate.
            let mut carry = true;
            for letter in value.iter_mut().rev() {
                if *letter < u16::from(b'Z') {
                    *letter += 1;
                    carry = false;
                    break;
                }
                *letter = u16::from(b'A');
            }
            if carry {
                value.push(u16::from(b'A'));
            }
        }
    }
}

#[derive(Default)]
struct Part {
    present: bool,
    ty: String,
    value: Option<String>,
    elements: Vec<String>,
    properties: Vec<String>,
}

impl Part {
    fn pattern(mut self) -> Option<String> {
        if let Some(value) = self.value {
            return Some(value);
        }
        if !self.elements.is_empty() {
            self.ty.push_str(&format!("({})", self.elements.join(", ")));
        }
        if !self.properties.is_empty() {
            self.properties.reverse();
            self.ty.push_str(&format!("{{ {} }}", self.properties.join(",  ")));
        }
        if !self.ty.is_empty() {
            Some(self.ty)
        } else {
            self.present.then(|| "not null".into())
        }
    }
}

fn switch_nullable_warnings(binder: &Binder, position: u32) -> bool {
    let context = &binder.nullable_context;
    let enabled = matches!(context.option, NullableOption::Enable | NullableOption::Warnings);
    let directive = context.directives.iter().rev().find(|d| {
        d.position <= position && matches!(d.target, NullableTarget::Both | NullableTarget::Warnings)
    });
    match directive.map(|d| d.setting) {
        Some(NullableSetting::Enable) => true,
        Some(NullableSetting::Disable) => false,
        _ => enabled,
    }
}

fn named_enum(binder: &Binder, ty: &TypeSymbol, first: i128, last: i128) -> Option<String> {
    let kind = binder.integral_constant_type(ty)?;
    let info = binder.model().get_by_symbol(ty)?;
    info.fields.iter().find_map(|field| {
        let n = crate::integral_constant::value(field.constant.as_ref()?, kind)?;
        (first..=last).contains(&n).then(|| format!("{}.{}", binder.short_type_display(ty), field.name))
    })
}

fn number(binder: &Binder, ty: &TypeSymbol, first: i128, last: i128) -> String {
    let rank = 0.clamp(first, last);
    let TypeSymbol::Special(kind) = ty else {
        return named_enum(binder, ty, first, last)
            .unwrap_or_else(|| format!("({}){rank}", binder.short_type_display(ty)));
    };
    match kind {
        SpecialType::Boolean => (rank != 0).to_string(),
        SpecialType::Char => character(rank as u16),
        SpecialType::Single | SpecialType::Double => real(rank, *kind == SpecialType::Single),
        SpecialType::Decimal => decimal(rank),
        SpecialType::UInt32 => format!("{rank}U"),
        SpecialType::Int64 => format!("{rank}L"),
        SpecialType::UInt64 => format!("{rank}UL"),
        _ => rank.to_string(),
    }
}

fn character(value: u16) -> String {
    let escape = match value {
        0 => "\\0",
        7 => "\\a",
        8 => "\\b",
        9 => "\\t",
        10 => "\\n",
        11 => "\\v",
        12 => "\\f",
        13 => "\\r",
        39 => "\\'",
        92 => "\\\\",
        _ => return match char::from_u32(u32::from(value)) {
            Some(c) if !c.is_control() => format!("'{c}'"),
            _ => format!("'\\u{value:04x}'"),
        },
    };
    format!("'{escape}'")
}

fn real(rank: i128, single: bool) -> String {
    let (name, suffix, value, digits) = if single {
        let value = f32::from_bits(rank.unsigned_abs() as u32);
        ("float", "F", f64::from(value), format!("{value:E}"))
    } else {
        let value = f64::from_bits(rank.unsigned_abs() as u64);
        ("double", "D", value, format!("{value:E}"))
    };
    let sign = if rank < 0 { "-" } else { "" };
    if value.is_nan() {
        format!("{name}.NaN")
    } else if value.is_infinite() {
        let direction = if rank < 0 { "Negative" } else { "Positive" };
        format!("{name}.{direction}Infinity")
    } else if value == 0.0 || (0.0001..if single { 1e9 } else { 1e17 }).contains(&value) {
        if single {
            format!("{sign}{}{suffix}", value as f32)
        } else {
            format!("{sign}{value}{suffix}")
        }
    } else {
        let (mantissa, exponent) = digits.split_once('E').unwrap();
        let exponent = exponent.parse::<i32>().unwrap();
        format!("{sign}{mantissa}E{exponent:+03}{suffix}")
    }
}

fn decimal(rank: i128) -> String {
    // Find the finest scale that can hold this rank. At that scale
    // each step advances the coefficient by one until it reaches 96 bits.
    let max = (1i128 << 96) - 1;
    let mut scale = 28;
    let mut coefficient = rank.abs();
    while coefficient > max && scale > 0 {
        scale -= 1;
        coefficient = max - (decimal_rank(max, scale) - rank.abs());
    }
    let sign = if rank < 0 { "-" } else { "" };
    if scale == 0 {
        return format!("{sign}{coefficient}M");
    }
    let divisor = 10i128.pow(u32::from(scale));
    let width = usize::from(scale);
    format!("{sign}{}.{:0width$}M", coefficient / divisor, coefficient % divisor)
}
