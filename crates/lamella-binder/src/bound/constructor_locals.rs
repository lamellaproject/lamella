//! A constructor initializer can declare local variables in its arguments
//! (ECMA-334 7th ed 7.3, Declarations).

use super::{
    Argument, Binder, Diagnostic, DiagnosticKind, ExprKind, InputSite, LocalDeclaration, ScopeId,
    Span, TypeSymbol, without_parentheses,
};
use alloc::boxed::Box;
use alloc::string::String;
use alloc::vec::Vec;
use lamella_syntax::ast::ConstructorInitializer;

/// Reserve each output name before binding the list. An implicitly typed
/// variable gets its type from the selected parameter, even in a call with
/// no other arguments (ECMA-334 7th ed 12.17, Declaration expressions).
pub(super) fn declares_output(argument: &Argument) -> bool {
    matches!(&argument.value.kind, ExprKind::RefArgument { out: true, operand, .. }
        if matches!(operand.kind, ExprKind::DeclarationExpression { .. }))
}

/// The binder closes the initializer's scope before it opens the body.
/// Preserve the declarations that the body can see, including the types
/// inferred by overload resolution.
#[derive(Clone, Debug)]
pub(super) struct InitializerLocals {
    span: Span,
    scope: ScopeId,
    declarations: Vec<(String, LocalDeclaration)>,
    selected: bool,
}

impl Binder {
    /// The initializer has a declaration space inside the parameter space
    /// (ECMA-334 7th ed 7.3, Declarations). The binder stores both in one
    /// map, so distinguish a parameter conflict from a duplicate local.
    pub(super) fn shadows_constructor_parameter(&mut self, name: &str, span: Span) -> bool {
        if self.in_constructor_initializer && self.chain_scope == self.innermost_scope_id()
            && self.chain_context.as_ref().is_some_and(|context| {
                context.parameter_names.iter().any(|p| p.as_ref() == name)
            })
        {
            self.report(Diagnostic::new(
                DiagnosticKind::LocalShadowsEnclosing { name: name.into() }, span,
            ));
            return true;
        }
        false
    }

    pub(super) fn save_initializer_locals(
        &mut self,
        initializer: &ConstructorInitializer,
        parameters: &[(Box<str>, TypeSymbol)],
    ) {
        self.initializer_locals = None;
        let (Some(scope), Some(locals)) = (self.innermost_scope_id(), self.scopes.last()) else {
            return;
        };
        let declarations: Vec<_> = locals.iter()
            .filter(|(name, _)| !name.starts_with('<')
                && !parameters.iter().any(|(p, _)| p.as_ref() == name.as_str()))
            .map(|(name, local)| (name.clone(), local.clone()))
            .collect();
        if !declarations.is_empty() {
            self.initializer_locals = Some(InitializerLocals {
                span: initializer.span, scope, declarations, selected: false,
            });
        }
    }

    /// Only the caller that binds a body can select an initializer for it.
    /// An external constructor can bind its arguments without a body.
    pub fn select_initializer_locals(&mut self, initializer: &ConstructorInitializer) {
        if let Some(locals) = &mut self.initializer_locals {
            locals.selected = locals.span == initializer.span && Some(locals.scope) == self.chain_scope;
        }
    }

    /// The body is nested inside the initializer's declaration space
    /// (ECMA-334 7th ed 7.3, Declarations). Restore the names outside the
    /// body block so a local in that block cannot hide one of them.
    pub(super) fn declare_initializer_locals(&mut self, method: &str) {
        if let Some(locals) = self.initializer_locals.take()
            && locals.selected && method == ".ctor"
            && let Some(scope) = self.scopes.last_mut()
        {
            scope.extend(locals.declarations);
        }
    }

    /// Keep the position of an initializer variable passed by value. Flow
    /// analysis can then point to the read if a pattern failed to match or
    /// a short-circuit operator skipped the assignment.
    pub(super) fn record_initializer_inputs(&mut self, arguments: &[Argument]) {
        let Some(method) = &self.current_method else { return };
        if method.name.as_ref() != ".ctor" || self.in_constructor_initializer || self.in_nameof {
            return;
        }
        for argument in arguments {
            let value = without_parentheses(&argument.value);
            let ExprKind::Name { name, .. } = &value.kind else { continue };
            // The constructor's outer scope contains only the parameters
            // and the declarations restored from the initializer.
            if let Some((depth, _)) = self.lookup_local_depth(name)
                && self.scope_ids.get(depth).copied() == self.method_root
                && !method.parameter_names.contains(name)
            {
                self.input_sites.insert(value.span, InputSite { name: name.clone(), field: false });
            }
        }
    }
}
