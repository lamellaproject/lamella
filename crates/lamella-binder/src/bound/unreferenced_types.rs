//! Reports the use of a member whose signature names a type that no reference defines (`CS0012`). An emitted
//! reference to the member would name the type, and nothing here knows which assembly to put it into.

use super::*;

impl Binder {
    /// Whether the signatures of `owner`'s members name types of its library alone. A type of the program can stand
    /// in the signature of the program's own member, and as a type argument in one of a library's generic type.
    fn names_library_types(&self, owner: &TypeSymbol) -> bool {
        matches!(owner, TypeSymbol::Named(_)) && self.type_is_external(owner)
    }

    /// The report of the first type in `ty` that an assembly outside the references defines. Such a type and one of
    /// the program can have the same name, and then it is the missing one only `of_library`.
    fn unreferenced_type(&self, ty: &TypeSymbol, of_library: bool) -> Option<DiagnosticKind> {
        match ty {
            TypeSymbol::Array { element, .. } | TypeSymbol::Pointer(element) | TypeSymbol::ByRef(element) => {
                self.unreferenced_type(element, of_library)
            }
            TypeSymbol::Named(_) | TypeSymbol::Instantiation { .. } => {
                let definition = definition_of(ty);
                let TypeSymbol::Named(parts) = &definition else { return None };
                if let Some(assembly) = self.model.unreferenced_types.get(parts.join(".").as_str())
                    && (of_library || self.model.get_by_symbol(&definition).is_none())
                    && let Some(name) = parts.last()
                {
                    let arity = crate::symbols::mangled_arity(name);
                    let mut name = unmangled_type_name(name);
                    if arity > 0 {
                        name = crate::resolve::quote_candidate(&name, arity, &[] as &[&str]);
                    }
                    return Some(DiagnosticKind::TypeNotReferenced { name, assembly: assembly.clone() });
                }
                match ty {
                    TypeSymbol::Instantiation { arguments, .. } => {
                        arguments.iter().find_map(|argument| self.unreferenced_type(argument, of_library))
                    }
                    _ => None,
                }
            }
            _ => None,
        }
    }

    fn report_unreferenced(&mut self, types: &[(TypeSymbol, bool)], span: Span) -> bool {
        let Some(kind) = types.iter().find_map(|(ty, of_library)| self.unreferenced_type(ty, *of_library)) else {
            return false;
        };
        // An expression can be bound more than once.
        if !self.diagnostics.iter().rev().any(|d| d.span == span && d.kind == kind) {
            self.report(Diagnostic::new(kind, span));
        }
        true
    }

    /// Checks a call before one of `candidates`, members of `owner`, is chosen for its arguments. `names` has one entry
    /// for each of them, with the name that it is written with. A parameter of such a type hides which candidate
    /// applies, so one that takes this number of arguments is enough. One that has no parameter for a written name is
    /// out before its types matter.
    pub(super) fn check_unreferenced_candidates(
        &mut self, owner: &TypeSymbol, candidates: &[MethodSymbol], names: &[Option<(&str, Span)>], span: Span,
    ) -> bool {
        if self.model.unreferenced_types.is_empty() {
            return false;
        }
        let of_library = self.names_library_types(owner);
        let types: Vec<_> = candidates.iter()
            .filter(|method| self.accepts_argument_count_at_version(method, names.len()))
            .filter(|method| names.iter().all(Option::is_none) || map_arguments(method, names).is_some())
            .flat_map(|method| {
                let closed = method.type_parameters.is_empty() && method.uninstantiated_parameters.is_none();
                method.parameters.iter().chain([&method.return_type]).map(move |ty| (ty.clone(), of_library && closed))
            })
            .collect();
        self.report_unreferenced(&types, span)
    }

    /// Checks the member that `bound`, the value of `expr`, uses: its own type and the type that declares it. The
    /// report is at the name of a field or a property, and at the start of a call.
    pub(super) fn check_unreferenced_member(&mut self, bound: BoundExpr, expr: &Expr) -> BoundExpr {
        if self.model.unreferenced_types.is_empty() {
            return bound;
        }
        let place = match &bound.kind {
            BoundExprKind::Dereference { operand } => operand.as_ref(),
            _ => &bound,
        };
        let (owner, closed) = match &place.kind {
            BoundExprKind::FieldAccess { field: Some(field), .. } => (Some(&field.declaring_type), true),
            BoundExprKind::PropertyAccess { declaring_type, .. } => (Some(declaring_type), true),
            BoundExprKind::Call { method: Some(method), .. } => {
                (Some(&method.declaring_type), method.instantiation.is_none())
            }
            _ => (None, false),
        };
        let span = match &expr.kind {
            ExprKind::MemberAccess { name, .. } => name.span,
            _ => expr.span,
        };
        let called = matches!(expr.kind, ExprKind::Invocation { .. } | ExprKind::ElementAccess { .. });
        if owner.is_none() && !called {
            return bound;
        }
        let of_library = closed && owner.is_some_and(|owner| self.names_library_types(owner));
        let types: Vec<_> = [(bound.ty.clone(), of_library)].into_iter()
            .chain(owner.map(|owner| (owner.clone(), false)))
            .collect();
        if self.report_unreferenced(&types, span) { error_expr() } else { bound }
    }

    /// Checks the enumerator that a `foreach` over a value of `collection` takes.
    pub(crate) fn check_unreferenced_enumerator(&mut self, collection: &TypeSymbol, enumerator: &TypeSymbol, span: Span) -> bool {
        let of_library = self.names_library_types(collection);
        self.report_unreferenced(&[(enumerator.clone(), of_library)], span)
    }
}
