//! Tuple expressions, and the conversions of tuples.
//!
//! A tuple expression converts to a tuple type element by element, so an element needs no type of its own there:
//! `(long, string) t = (1, null);` (ECMA-334 7th ed 12.8.6, Tuple expressions, and 10.2.13, Implicit tuple conversions). In every
//! other place it has the tuple type that its elements give it, if each of them has a type, and converts as a value of that type.

use super::arguments::needs_creation_target;
use super::{
    ArgumentConstant, Binder, BoundExpr, BoundExprKind, ConversionResult, Diagnostic, DiagnosticKind, LanguageVersion,
    MemberResolution, MethodReference, MethodSymbol, Span, SpecialType, TUPLE_CHUNK, TypeSymbol, Typeless, arg_applicable, argument_display,
    callback_tuple, error_expr, is_value_tuple, supplies_natural_type, tuple_element_has_type, tuple_elements, type_display,
    typeless_arm_types, typeless_kind, typeless_marker, without_parentheses,
};
use crate::conversion::{can_cast, nullable_underlying};
use alloc::boxed::Box;
use alloc::string::ToString;
use alloc::vec::Vec;
use lamella_syntax::ast::{Argument, Expr, ExprKind, Literal, TupleElementExpr};
use lamella_syntax::diagnostic::Severity;
use lamella_syntax::tuple::{TupleNameError, tuple_name_errors};

mod target_names;

/// A target that takes a tuple element by element: a tuple type, or the one that a nullable type wraps.
struct TupleTarget<'a> {
    tuple: &'a TypeSymbol,
    elements: Vec<&'a TypeSymbol>,
    wrapped: bool,
}

/// `target` as the target of a tuple of `count` elements, or `None` when it is no tuple type with as many.
fn tuple_target(target: &TypeSymbol, count: usize, version: LanguageVersion) -> Option<TupleTarget<'_>> {
    let underlying = nullable_underlying(target);
    let tuple = underlying.unwrap_or(target);
    let elements = tuple_elements(tuple, version)?;
    (elements.len() == count).then(|| TupleTarget { tuple, elements, wrapped: underlying.is_some() })
}

/// Whether `ty` stands for a tuple expression whose context has not converted it yet.
pub(crate) fn is_tuple_expression(ty: &TypeSymbol) -> bool {
    typeless_kind(ty) == Some(Typeless::Tuple)
}

/// The type that its elements give a tuple expression: their types, under the names that the expression has (ECMA-334 7th ed
/// 12.8.6, Tuple expressions). `None` when one of them has no type.
pub(crate) fn tuple_expression_type(ty: &TypeSymbol) -> Option<TypeSymbol> {
    let elements = typeless_arm_types(ty)?
        .iter()
        .map(|(element, _)| own_type(element).filter(tuple_element_has_type))
        .collect::<Option<Vec<_>>>()?;
    let tuple = crate::bind::value_tuple(&elements);
    Some(match ty.tuple_element_names() {
        Some(names) => tuple.with_tuple_element_names(names.to_vec()),
        None => tuple,
    })
}

/// The type that an expression has without a target, from the type it is bound with: the one its elements give a tuple expression,
/// and `None` for `null` and for every other expression that has none.
pub(super) fn own_type(ty: &TypeSymbol) -> Option<TypeSymbol> {
    if is_tuple_expression(ty) {
        return tuple_expression_type(ty);
    }
    supplies_natural_type(ty).then(|| ty.clone())
}

/// The types of a tuple expression's elements, each as the expression offers it to type inference. `None` for another argument.
pub(crate) fn tuple_expression_elements(ty: &TypeSymbol) -> Option<Vec<TypeSymbol>> {
    is_tuple_expression(ty)
        .then(|| typeless_arm_types(ty))
        .flatten()
        .map(|elements| elements.into_iter().map(|(element, _)| element).collect())
}

/// The element types of `parameter`, a tuple type of `count` elements or a nullable one over it.
pub(crate) fn tuple_parameter_elements(parameter: &TypeSymbol, count: usize, version: LanguageVersion) -> Option<Vec<&TypeSymbol>> {
    tuple_target(parameter, count, version).map(|target| target.elements)
}

/// How a message names the type of a tuple expression that has none: each element by its type, and `<null>` for a null literal.
pub(super) fn typeless_tuple_display(ty: &TypeSymbol) -> Option<Box<str>> {
    let elements = tuple_expression_elements(ty)?;
    let shown: Vec<_> = elements
        .iter()
        .map(|element| match element {
            TypeSymbol::Special(SpecialType::Null) => "<null>".into(),
            _ => argument_display(element),
        })
        .collect();
    Some(alloc::format!("({})", shown.join(", ")).into())
}

fn into_elements(tuple: BoundExpr) -> Vec<BoundExpr> {
    match tuple.kind {
        BoundExprKind::ObjectCreation { arguments, .. } => arguments,
        _ => Vec::new(),
    }
}

impl Binder {
    pub(crate) fn static_tuple_element_error(&self, ty: &TypeSymbol, span: Span) -> Option<Diagnostic> {
        (self.language_version >= LanguageVersion::CSharp8 && self.is_static_class(ty)).then(|| {
            Diagnostic::new(DiagnosticKind::StaticTypeArgument(self.short_type_display(ty)), span)
        })
    }

    pub(crate) fn target_typed_element_has_type(value: &BoundExpr, syntax: &Expr) -> bool {
        !value.ty.is_error() && has_a_type_of_its_own(syntax)
    }

    pub(crate) fn tuple_source_has_type(&self, value: &BoundExpr) -> bool {
        // The binder uses the error type for a method group until a
        // conversion supplies the delegate type.
        if self.language_version >= LanguageVersion::CSharp8 && matches!(value.kind, BoundExprKind::MethodGroup { .. }) {
            return false;
        }
        own_type(&value.ty).is_some()
    }

    /// Binds a tuple expression as far as it binds without a target: its elements, in order. What converts the result finishes it
    /// ([`Binder::finish_tuple_expression`]), and where nothing does it takes its own type ([`Binder::tuple_value`]).
    pub(super) fn bind_tuple_expression(&mut self, written: &[TupleElementExpr]) -> BoundExpr {
        let values: Vec<BoundExpr> = written
            .iter()
            .enumerate()
            .map(|(index, element)| {
                let value = self.bind_argument_value(&element.value);
                let span = element.value.span;
                let not_a_value = match &value.kind {
                    BoundExprKind::TypeReference(ty) => DiagnosticKind::TypeUsedAsValue { type_name: ty.to_string().into() },
                    BoundExprKind::NamespaceReference(namespace) => {
                        DiagnosticKind::NamespaceUsedLikeVariable { namespace: namespace.clone() }
                    }
                    _ if self.fits_in_a_tuple(&value, span, index, written.len()) => return value,
                    _ => return error_expr(),
                };
                self.report(Diagnostic::new(not_a_value, span));
                error_expr()
            })
            .collect();
        let typed = values.iter().all(|value| self.tuple_source_has_type(value));
        if typed {
            for (element, value) in written.iter().zip(&values) {
                if let Some(error) = self.static_tuple_element_error(&value.ty, element.value.span) {
                    self.report(error);
                }
            }
        }
        self.report_invalid_tuple_names(written, typed);
        let failed = values
            .iter()
            .any(|value| value.ty.is_error() && !matches!(value.kind, BoundExprKind::MethodGroup { .. }));
        let ty = if failed {
            TypeSymbol::Error
        } else {
            typeless_marker(Typeless::Tuple, &values.iter().collect::<Vec<_>>(), |value| self.argument_constant(value))
                .with_tuple_element_names(crate::statement::tuple_expression_names(written, self.language_version))
        };
        BoundExpr {
            kind: BoundExprKind::ObjectCreation { arguments: values, constructor: None, initializer: None },
            ty,
        }
    }

    /// The element names that a tuple expression may not have. `typed` says whether the expression has a type, which is whether each
    /// of its elements has one before its context converts it: the names are part of that type then, and the names of a tuple type
    /// are distinct (ECMA-334 7th ed 12.8.6, Tuple expressions, and 8.3.11, Tuple types).
    fn invalid_tuple_names(&self, written: &[TupleElementExpr], typed: bool) -> Vec<(TupleNameError, Span)> {
        if !typed && self.language_version < LanguageVersion::CSharp8 {
            return Vec::new();
        }
        tuple_name_errors(written.iter().map(|element| element.name.as_ref()), self.language_version)
    }

    fn report_invalid_tuple_names(&mut self, written: &[TupleElementExpr], typed: bool) {
        for (error, span) in self.invalid_tuple_names(written, typed) {
            self.report(Diagnostic::new(DiagnosticKind::InvalidTupleElementName(error), span));
        }
    }

    /// Warns about each element name that the tuple type `target` has no equal of at its place (ECMA-334 7th ed 10.2.13, Implicit
    /// tuple conversions). The value takes the names of its target. An expression whose names are refused draws no warning beside that.
    pub(crate) fn report_ignored_tuple_names(&mut self, written: &[TupleElementExpr], typed: bool, target: &TypeSymbol) {
        if !self.invalid_tuple_names(written, typed).is_empty() {
            return;
        }
        for (index, element) in written.iter().enumerate() {
            let Some(name) = &element.name else { continue };
            let expected = target.tuple_element_names().and_then(|names| names.get(index)?.as_deref());
            if expected != Some(&*name.text) {
                self.report(Diagnostic::new(
                    self.ignored_tuple_name(name.text.clone(), target),
                    Span::new(name.span.start, element.value.span.end),
                ));
            }
        }
    }

    /// [`Binder::report_ignored_tuple_names`] for `syntax`, when it is a tuple expression that converts to `target`, and for the tuple
    /// expressions inside it.
    pub(crate) fn report_ignored_names(&mut self, syntax: &Expr, target: &TypeSymbol) {
        let ExprKind::Tuple { elements: written } = &without_parentheses(syntax).kind else { return };
        let Some(to) = tuple_target(target, written.len(), self.language_version) else { return };
        self.report_ignored_tuple_names(written, has_a_type_of_its_own(syntax), to.tuple);
        for (element, ty) in written.iter().zip(&to.elements) {
            self.report_ignored_names(&element.value, ty);
        }
    }

    /// [`Binder::report_ignored_names`] for each argument of a call of `method`, against the parameter that takes it.
    pub(super) fn report_ignored_names_in_call(&mut self, method: &MethodSymbol, arguments: &[Argument]) {
        for (index, argument) in arguments.iter().enumerate() {
            let parameter = match &argument.name {
                Some(name) => {
                    (0..method.parameters.len()).find(|parameter| method.parameter_name(*parameter) == Some(&*name.text))
                }
                None => Some(index.min(method.parameters.len().saturating_sub(1))),
            };
            match parameter.and_then(|parameter| method.parameters.get(parameter)) {
                // No tuple converts to an array, so this one is an element of the parameter array.
                Some(TypeSymbol::Array { element, .. }) => self.report_ignored_names(&argument.value, element),
                Some(ty) => self.report_ignored_names(&argument.value, ty),
                None => {}
            }
        }
    }

    /// Binds a tuple expression that its context converts to `target`. Each element is bound for the element type it converts to,
    /// which gives a lambda, a `default` literal or an inner tuple expression its target.
    pub(super) fn bind_tuple_toward(&mut self, written: &[TupleElementExpr], target: &TypeSymbol, syntax: &Expr) -> BoundExpr {
        let version = self.language_version;
        match tuple_target(target, written.len(), version) {
            Some(to) if !to.wrapped || written.iter().any(|element| needs_a_target(&element.value)) => {
                let mut typed = true;
                // Only a tuple with a type of its own uses the original
                // element types as type arguments (ECMA-334 7th ed 12.8.6,
                // Tuple expressions). Save errors until we know that type.
                let mut static_errors = Vec::new();
                let elements: Vec<BoundExpr> = written
                    .iter()
                    .zip(&to.elements)
                    .enumerate()
                    .map(|(index, (element, ty))| {
                        if let Some(value) = self.bind_target_typed(&element.value, ty) {
                            typed &= Self::target_typed_element_has_type(&value, &element.value);
                            return value;
                        }
                        let value = self.bind_convertible(&element.value);
                        typed &= self.tuple_source_has_type(&value);
                        if typed && let Some(error) = self.static_tuple_element_error(&value.ty, element.value.span) {
                            static_errors.push(error);
                        }
                        if self.fits_in_a_tuple(&value, element.value.span, index, written.len()) {
                            self.convert_tuple_element(value, &element.value, ty)
                        } else {
                            error_expr()
                        }
                    })
                    .collect();
                if typed {
                    for error in static_errors {
                        self.report(error);
                    }
                }
                self.report_invalid_tuple_names(written, typed);
                self.report_ignored_tuple_names(written, typed, to.tuple);
                self.tuple_of(to, elements, target)
            }
            _ => {
                let tuple = self.bind_tuple_expression(written);
                if tuple.ty.is_error() { tuple } else { self.finish_tuple_expression(tuple, syntax, target) }
            }
        }
    }

    /// Converts a tuple expression, bound without a target, to `target`, and reports what does not convert: the element where
    /// `target` is a tuple type of as many elements, and the whole expression where it is anything else.
    pub(crate) fn finish_tuple_expression(&mut self, tuple: BoundExpr, syntax: &Expr, target: &TypeSymbol) -> BoundExpr {
        let syntax = without_parentheses(syntax);
        if target.is_error() {
            return BoundExpr { kind: tuple.kind, ty: TypeSymbol::Error };
        }
        let ExprKind::Tuple { elements: written } = &syntax.kind else {
            return self.apply_conversion(tuple, target, syntax.span);
        };
        let version = self.language_version;
        if let Some(to) = tuple_target(target, written.len(), version)
            && (!to.wrapped || self.elements_convert(&tuple, &to.elements))
        {
            let typed = own_type(&tuple.ty).is_some();
            let elements = into_elements(tuple)
                .into_iter()
                .zip(written)
                .zip(&to.elements)
                .map(|((value, element), ty)| self.convert_tuple_element(value, &element.value, ty))
                .collect();
            self.report_ignored_tuple_names(written, typed, to.tuple);
            return self.tuple_of(to, elements, target);
        }
        if self.assignable(&tuple, target) {
            return self.apply_conversion(tuple, target, syntax.span);
        }
        match tuple_expression_type(&tuple.ty) {
            Some(ty) => self.report_no_implicit_conversion(&ty, target, syntax.span),
            None => self.report_tuple_without_a_type(written.len(), target, syntax.span),
        }
        BoundExpr { kind: tuple.kind, ty: TypeSymbol::Error }
    }

    fn report_tuple_without_a_type(&mut self, count: usize, target: &TypeSymbol, span: Span) {
        self.report(Diagnostic::new(
            DiagnosticKind::TupleDoesNotConvert { count, target: target.to_string().into() },
            span,
        ));
    }

    /// Converts one element of a tuple expression to its element type and reports a failure where the element is written.
    fn convert_tuple_element(&mut self, value: BoundExpr, syntax: &Expr, ty: &TypeSymbol) -> BoundExpr {
        let group = matches!(value.kind, BoundExprKind::MethodGroup { .. });
        if ty.is_error() || (value.ty.is_error() && !group) {
            return value;
        }
        if typeless_kind(&value.ty).is_some() {
            return self.finish_typeless(value, syntax, ty);
        }
        let span = without_parentheses(syntax).span;
        if group || value.ty == TypeSymbol::Special(SpecialType::Null) || self.assignable(&value, ty) {
            let before = self.diagnostic_count();
            self.check_assignable(&value, ty, span);
            if self.errors_since(before) {
                return BoundExpr { kind: value.kind, ty: TypeSymbol::Error };
            }
            return self.apply_conversion(value, ty, span);
        }
        self.report(Diagnostic::new(
            DiagnosticKind::NoImplicitConversion { from: value.ty.to_string().into(), to: ty.to_string().into() },
            span,
        ));
        BoundExpr { kind: value.kind, ty: TypeSymbol::Error }
    }

    /// The tuple of `elements`, each converted already, as a value of `target`.
    fn tuple_of(&mut self, to: TupleTarget<'_>, elements: Vec<BoundExpr>, target: &TypeSymbol) -> BoundExpr {
        let value = self.tuple_creation(to.tuple, elements);
        if to.wrapped { self.convert(value, target) } else { value }
    }

    /// Creates a value of the tuple type `ty` from its elements. A tuple of more than seven has the others in an eighth field,
    /// `Rest`, which is a tuple again (ECMA-334 7th ed 8.3.11, Tuple types).
    pub(crate) fn tuple_creation(&self, ty: &TypeSymbol, mut elements: Vec<BoundExpr>) -> BoundExpr {
        let parameters = match ty {
            TypeSymbol::Instantiation { arguments, .. } => arguments.to_vec(),
            _ => Vec::new(),
        };
        if elements.len() > TUPLE_CHUNK && let Some(rest) = parameters.get(TUPLE_CHUNK) {
            let others = elements.split_off(TUPLE_CHUNK);
            elements.push(self.tuple_creation(rest, others));
        }
        let constructor = self.declaring_instantiation_of(ty, ".ctor", &parameters).map(|open| MethodReference {
            declaring_type: ty.clone(),
            name: ".ctor".into(),
            parameters,
            return_type: TypeSymbol::Special(SpecialType::Void),
            is_static: false,
            is_vararg: false,
            instantiation: None,
            declaring_instantiation: Some(open),
        });
        BoundExpr {
            kind: BoundExprKind::ObjectCreation { arguments: elements, constructor, initializer: None },
            ty: ty.clone(),
        }
    }

    /// The value of a tuple expression that nothing converts, of the type that its elements give it; the expression again when they
    /// give it none.
    fn tuple_value(&self, tuple: BoundExpr) -> Result<BoundExpr, BoundExpr> {
        let Some(ty) = tuple_expression_type(&tuple.ty) else {
            return Err(tuple);
        };
        let elements = into_elements(tuple)
            .into_iter()
            .map(|element| if is_tuple_expression(&element.ty) { self.tuple_value(element).unwrap_or_else(|same| same) } else { element })
            .collect();
        Ok(self.tuple_creation(&ty, elements))
    }

    /// The value of `syntax` when it is a tuple expression: of the type that its elements give it, or, when they give it none, how a
    /// message names the expression. `None` when it is no tuple expression.
    pub(crate) fn bind_typed_tuple(&mut self, syntax: &Expr) -> Option<Result<BoundExpr, Box<str>>> {
        let ExprKind::Tuple { elements } = &without_parentheses(syntax).kind else {
            return None;
        };
        let tuple = self.bind_tuple_expression(elements);
        if tuple.ty.is_error() {
            return Some(Ok(tuple));
        }
        Some(self.tuple_value(tuple).map_err(|tuple| argument_display(&tuple.ty)))
    }

    /// The value of a tuple expression where a type is needed and nothing gives it one.
    pub(super) fn require_tuple_type(&mut self, tuple: BoundExpr, span: Span) -> BoundExpr {
        self.tuple_value(tuple).unwrap_or_else(|tuple| {
            self.report(Diagnostic::new(
                DiagnosticKind::NoTargetTypeForTuple { tuple: argument_display(&tuple.ty) },
                span,
            ));
            BoundExpr { kind: tuple.kind, ty: TypeSymbol::Error }
        })
    }

    fn elements_convert(&self, tuple: &BoundExpr, types: &[&TypeSymbol]) -> bool {
        let BoundExprKind::ObjectCreation { arguments, .. } = &tuple.kind else {
            return false;
        };
        arguments.iter().zip(types).all(|(element, ty)| self.assignable(element, ty))
    }

    /// Whether a tuple expression converts to `target` implicitly: element by element, as its own type does, or by an operator whose
    /// parameter it converts to.
    pub(super) fn tuple_expression_assignable(&self, tuple: &BoundExpr, target: &TypeSymbol) -> bool {
        let BoundExprKind::ObjectCreation { arguments, .. } = &tuple.kind else {
            return false;
        };
        tuple_target(target, arguments.len(), self.language_version).is_some_and(|to| self.elements_convert(tuple, &to.elements))
            || tuple_expression_type(&tuple.ty).is_some_and(|ty| self.converts(&ty, target))
            || !matches!(self.implicit_user_conversion(tuple, target), Ok(None))
    }

    /// [`Binder::tuple_expression_assignable`] for an argument, which overload resolution sees by its type alone.
    pub(super) fn tuple_expression_applies(&self, tuple: &TypeSymbol, parameter: &TypeSymbol, version: LanguageVersion) -> bool {
        self.tuple_elements_apply(tuple, parameter, version)
            || tuple_expression_type(tuple)
                .is_some_and(|ty| arg_applicable(self, &ty, ArgumentConstant::default(), parameter, version))
            || !matches!(self.find_user_conversion(tuple, parameter, "op_Implicit", false, None), Ok(None))
    }

    fn tuple_elements_apply(&self, tuple: &TypeSymbol, target: &TypeSymbol, version: LanguageVersion) -> bool {
        let Some(elements) = typeless_arm_types(tuple) else {
            return false;
        };
        tuple_target(target, elements.len(), version).is_some_and(|to| {
            elements
                .iter()
                .zip(&to.elements)
                .all(|((element, constant), ty)| arg_applicable(self, element, *constant, ty, version))
        })
    }

    /// Whether a standard conversion takes a tuple expression to `to`, the parameter of a conversion operator.
    pub(super) fn tuple_expression_standard_conversion(&self, tuple: &TypeSymbol, to: &TypeSymbol) -> bool {
        self.tuple_elements_apply(tuple, to, self.language_version)
            || tuple_expression_type(tuple).is_some_and(|ty| self.standard_implicit_conversion(&ty, to))
    }

    /// Converts a tuple expression to `target`, to which it converts ([`Binder::tuple_expression_assignable`]).
    pub(super) fn convert_tuple_expression(&self, tuple: BoundExpr, target: &TypeSymbol) -> ConversionResult {
        if target.is_error() {
            return Ok(BoundExpr { kind: tuple.kind, ty: TypeSymbol::Error });
        }
        let count = match &tuple.kind {
            BoundExprKind::ObjectCreation { arguments, .. } => arguments.len(),
            _ => 0,
        };
        if let Some(to) = tuple_target(target, count, self.language_version)
            && self.elements_convert(&tuple, &to.elements)
        {
            let elements = into_elements(tuple)
                .into_iter()
                .zip(&to.elements)
                .map(|(element, ty)| self.convert_implicit(element, ty, true))
                .collect::<Result<Vec<_>, _>>()?;
            let value = self.tuple_creation(to.tuple, elements);
            return if to.wrapped { self.convert_implicit(value, target, false) } else { Ok(value) };
        }
        if tuple_expression_type(&tuple.ty).is_some_and(|ty| self.converts(&ty, target)) {
            return match self.tuple_value(tuple) {
                Ok(value) => self.convert_implicit(value, target, true),
                Err(tuple) => Ok(tuple),
            };
        }
        self.convert_by_operator(tuple, target)
    }

    /// Whether a value of the tuple type `from` converts element by element to `to`, a tuple type of as many elements. A nullable
    /// target takes it too, and from a nullable source a null value stays null.
    pub(super) fn tuple_type_converts(&self, from: &TypeSymbol, to: &TypeSymbol) -> bool {
        self.tuple_types_relate(from, to, |source, target| source == target || self.converts(source, target))
    }

    /// Whether a cast converts a value of the tuple type `from` element by element to the tuple type `to` (ECMA-334 7th ed 10.3.6,
    /// Explicit tuple conversions).
    pub(super) fn tuple_type_casts(&self, from: &TypeSymbol, to: &TypeSymbol) -> bool {
        self.tuple_types_relate(from, to, |source, target| {
            source == target
                || self.converts(source, target)
                || can_cast(&self.model, source, target)
                || self.tuple_type_casts(source, target)
                || !matches!(self.find_user_conversion(source, target, "op_Explicit", true, None), Ok(None))
        })
    }

    fn tuple_types_relate(&self, from: &TypeSymbol, to: &TypeSymbol, relate: impl Fn(&TypeSymbol, &TypeSymbol) -> bool) -> bool {
        let version = self.language_version;
        if version < LanguageVersion::CSharp7 {
            return false;
        }
        let Some(elements) = tuple_elements(nullable_underlying(to).unwrap_or(to), version) else {
            return false;
        };
        let source = if nullable_underlying(to).is_some() { nullable_underlying(from).unwrap_or(from) } else { from };
        tuple_elements(source, version).is_some_and(|sources| {
            sources.len() == elements.len() && sources.into_iter().zip(elements).all(|(source, target)| relate(source, target))
        })
    }

    /// Converts a value of a tuple type to the tuple type `target` element by element. The value is evaluated once.
    pub(super) fn convert_tuple_value(&self, value: BoundExpr, target: &TypeSymbol) -> ConversionResult {
        self.tuple_from_fields(value, target, |element, ty| self.convert_implicit(element, ty, true))
    }

    /// The tuple of type `target` whose elements `convert` makes from the elements of `value`, which is evaluated once.
    fn tuple_from_fields(
        &self,
        value: BoundExpr,
        target: &TypeSymbol,
        mut convert: impl FnMut(BoundExpr, &TypeSymbol) -> ConversionResult,
    ) -> ConversionResult {
        let saved = BoundExpr { kind: BoundExprKind::Temp(0), ty: value.ty.clone() };
        let elements = tuple_elements(target, self.language_version)
            .unwrap_or_default()
            .into_iter()
            .enumerate()
            .map(|(index, ty)| convert(self.tuple_field(saved.clone(), index), ty))
            .collect::<Result<Vec<_>, _>>()?;
        Ok(Self::spilling(self.tuple_creation(target, elements), alloc::vec![value]))
    }

    /// Reads the field that holds the element at `index`. The eighth element and those after it are in the tuple of the field `Rest`.
    fn tuple_field(&self, tuple: BoundExpr, index: usize) -> BoundExpr {
        let name = if index < TUPLE_CHUNK { alloc::format!("Item{}", index + 1) } else { "Rest".into() };
        let MemberResolution::Field(field) = self.resolve_member(&tuple.ty, &name) else {
            return error_expr();
        };
        let value = BoundExpr {
            ty: field.ty.clone(),
            kind: BoundExprKind::FieldAccess { receiver: Box::new(tuple), name: field.name.clone(), field: Some(field) },
        };
        if index < TUPLE_CHUNK { value } else { self.tuple_field(value, index - TUPLE_CHUNK) }
    }

    /// Casts a tuple expression to `target`. An element is converted explicitly to the element type (ECMA-334 7th ed 10.3.6,
    /// Explicit tuple conversions), and a target that is no such tuple type takes the value of the expression's own type.
    pub(super) fn bind_tuple_expression_cast(
        &mut self,
        tuple: BoundExpr,
        syntax: &Expr,
        target: &TypeSymbol,
        span: Span,
    ) -> BoundExpr {
        let syntax = without_parentheses(syntax);
        let ExprKind::Tuple { elements: written } = &syntax.kind else {
            return self.apply_conversion(tuple, target, span);
        };
        if target.is_error() {
            return BoundExpr { kind: tuple.kind, ty: TypeSymbol::Error };
        }
        let version = self.language_version;
        if let Some(to) = tuple_target(target, written.len(), version) {
            let typed = own_type(&tuple.ty).is_some();
            let elements = into_elements(tuple)
                .into_iter()
                .zip(written)
                .zip(&to.elements)
                .map(|((value, element), ty)| self.cast_tuple_element(value, &element.value, ty))
                .collect();
            self.report_ignored_tuple_names(written, typed, to.tuple);
            return self.tuple_of(to, elements, target);
        }
        match self.tuple_value(tuple) {
            Ok(value) => self.bind_cast(value, target.clone(), span),
            Err(tuple) if self.assignable(&tuple, target) => self.apply_conversion(tuple, target, syntax.span),
            Err(tuple) => {
                self.report_tuple_without_a_type(written.len(), target, syntax.span);
                BoundExpr { kind: tuple.kind, ty: TypeSymbol::Error }
            }
        }
    }

    fn cast_tuple_element(&mut self, value: BoundExpr, syntax: &Expr, ty: &TypeSymbol) -> BoundExpr {
        let span = without_parentheses(syntax).span;
        if is_tuple_expression(&value.ty) {
            return self.bind_tuple_expression_cast(value, syntax, ty, span);
        }
        if typeless_kind(&value.ty).is_some() {
            return self.finish_typeless(value, syntax, ty);
        }
        if !self.check_constant_cast_range(&value, ty, span) {
            return BoundExpr { kind: BoundExprKind::Error, ty: ty.clone() };
        }
        self.bind_cast(value, ty.clone(), span)
    }

    /// `(T)value` for two tuple types of as many elements, neither of them nullable: each element is converted explicitly. `None`
    /// when the types are not that, or have an element that does not convert.
    pub(super) fn bind_tuple_value_cast(&mut self, value: &BoundExpr, target: &TypeSymbol, span: Span) -> Option<BoundExpr> {
        if nullable_underlying(target).is_some() || value.ty == *target || !self.tuple_type_casts(&value.ty, target) {
            return None;
        }
        let saved = BoundExpr { kind: BoundExprKind::Temp(0), ty: value.ty.clone() };
        let types: Vec<TypeSymbol> =
            tuple_elements(target, self.language_version).unwrap_or_default().into_iter().cloned().collect();
        let elements = types
            .into_iter()
            .enumerate()
            .map(|(index, ty)| {
                let element = self.tuple_field(saved.clone(), index);
                self.bind_cast(element, ty, span)
            })
            .collect();
        Some(Self::spilling(self.tuple_creation(target, elements), alloc::vec![value.clone()]))
    }

    /// `(T)(e1, e2, ...)` where an element of the tuple expression is a lambda or, from C# 9, a `new()`: each element converts
    /// explicitly to the element of `T` at its place. `None` for every other expression.
    pub(super) fn bind_tuple_lambda_cast(&mut self, expr: &Expr) -> Option<BoundExpr> {
        let ExprKind::Cast { target, operand } = &expr.kind else { return None };
        let operand = without_parentheses(operand);
        let ExprKind::Tuple { elements } = &operand.kind else { return None };
        if !callback_tuple(operand) && !(self.language_version >= LanguageVersion::CSharp9 && needs_creation_target(operand)) {
            return None;
        }
        let ty = self.resolve_type_ref(target);
        Some(self.bind_tuple_conversion(elements, &ty, operand, expr.span, true))
    }

    /// Binds a tuple expression toward `target` where an element has no type for the tuple's constructor to be chosen by: a lambda,
    /// or, from C# 9, a `new()`. Each element converts to the element type at its place before the tuple is created, explicitly
    /// when a cast converts the tuple (ECMA-334 7th ed 10.2.13, Implicit tuple conversions, and 10.3.6, Explicit tuple conversions).
    /// Any other tuple expression binds as [`Binder::bind_tuple_toward`] binds it. `span` is where a target that is no tuple type
    /// of as many elements is reported.
    pub(super) fn bind_tuple_conversion(
        &mut self,
        written: &[TupleElementExpr],
        target: &TypeSymbol,
        syntax: &Expr,
        span: Span,
        explicit: bool,
    ) -> BoundExpr {
        let version = self.language_version;
        let callback = written.iter().any(|element| {
            self.needs_callback_target(&element.value)
                || (version >= LanguageVersion::CSharp9 && needs_creation_target(&element.value))
        });
        if !callback && !explicit {
            return self.bind_tuple_toward(written, target, syntax);
        }
        if target.is_error() {
            return error_expr();
        }
        let to = tuple_target(target, written.len(), version).filter(|to| !to.wrapped || version >= LanguageVersion::CSharp8);
        let Some(to) = to else {
            self.report(Diagnostic::new(
                DiagnosticKind::TupleDoesNotConvert { count: written.len(), target: self.tuple_target_display(target, true) },
                span,
            ));
            return error_expr();
        };
        let before = self.diagnostics.len();
        let elements: Vec<BoundExpr> = written
            .iter()
            .zip(&to.elements)
            .map(|(element, ty)| self.bind_tuple_element(&element.value, ty, explicit))
            .collect();
        let typed = !callback && has_a_type_of_its_own(syntax);
        self.report_invalid_tuple_names(written, typed);
        self.report_ignored_tuple_names(written, typed, to.tuple);
        if self.diagnostics[before..].iter().any(|diagnostic| {
            diagnostic.severity() == Severity::Error
                && !matches!(diagnostic.kind, DiagnosticKind::ConditionalNeedsTargetTyping { .. })
        }) {
            // Keep the target for the call trial. A refusal to emit a lambda does not make a different overload applicable.
            return BoundExpr { kind: BoundExprKind::Error, ty: to.tuple.clone() };
        }
        self.tuple_of(to, elements, target)
    }

    /// Binds `syntax`, an element of a tuple expression or an arm of a conditional expression, toward `target`, explicitly when a cast
    /// converts it. A lambda or a method group that converts to `target` only by its function type is that type's feature, gated by
    /// the version (C# 10.0 proposal, Lambda improvements, Conversions).
    pub(super) fn bind_tuple_element(&mut self, syntax: &Expr, target: &TypeSymbol, explicit: bool) -> BoundExpr {
        let element = without_parentheses(syntax);
        if let ExprKind::Tuple { elements } = &element.kind {
            if callback_tuple(element) || is_value_tuple(target) {
                return self.bind_tuple_conversion(elements, target, element, element.span, explicit);
            }
        } else if matches!(element.kind, ExprKind::Lambda { .. }) && self.tuple_inferred_delegate(element, target, None) {
            return error_expr();
        } else if !(explicit && matches!(element.kind, ExprKind::Conditional { .. } | ExprKind::SwitchExpression { .. }))
            && let Some(bound) = self.bind_target_typed(element, target)
        {
            return bound;
        }
        let value = self.bind_convertible(syntax);
        if matches!(value.kind, BoundExprKind::MethodGroup { .. }) && self.tuple_inferred_delegate(element, target, Some(&value)) {
            return error_expr();
        }
        if !explicit || typeless_kind(&value.ty).is_some() {
            return self.convert_at(value, syntax, target);
        }
        if !self.check_constant_cast_range(&value, target, element.span) {
            return error_expr();
        }
        self.bind_function_cast(value, target.clone(), element.span, element.span)
    }

    /// How a message names `ty` as the target of a tuple: a tuple type by its element types in parentheses, and a nullable one
    /// with `?` after them. `short` names a type without its namespace.
    pub(super) fn tuple_target_display(&self, ty: &TypeSymbol, short: bool) -> Box<str> {
        if let Some(inner) = nullable_underlying(ty)
            && is_value_tuple(inner)
        {
            return alloc::format!("{}?", self.tuple_target_display(inner, short)).into();
        }
        if let Some(elements) = tuple_elements(ty, self.language_version) {
            let names: Vec<_> = elements.iter().map(|element| self.tuple_target_display(element, short)).collect();
            return alloc::format!("({})", names.join(", ")).into();
        }
        if short { self.short_type_display(ty) } else { type_display(ty) }
    }
}

/// Whether an expression that is bound for a target has a type without one. A null literal has none, nor has a lambda, an anonymous
/// method, a `default` literal, a `new()` or a tuple expression with one of these in it.
fn has_a_type_of_its_own(syntax: &Expr) -> bool {
    match &without_parentheses(syntax).kind {
        ExprKind::Literal(Literal::Null) | ExprKind::DefaultValue(None) => false,
        ExprKind::Tuple { elements } => elements.iter().all(|element| has_a_type_of_its_own(&element.value)),
        _ => !needs_a_target(syntax),
    }
}

/// Whether an element of a tuple expression binds only with a target: a lambda, an anonymous method or a `new()`, alone or inside
/// another tuple expression.
fn needs_a_target(syntax: &Expr) -> bool {
    match &without_parentheses(syntax).kind {
        ExprKind::Lambda { .. } | ExprKind::AnonymousMethod { .. } | ExprKind::ObjectCreation { target: None, .. } => true,
        ExprKind::Tuple { elements } => elements.iter().any(|element| needs_a_target(&element.value)),
        _ => false,
    }
}
