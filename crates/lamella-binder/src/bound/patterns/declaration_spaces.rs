//! Keep the sites of nested declarations for checks against later declarations
//! in an enclosing block (ECMA-334 2nd ed 10.3, Declarations).

use super::{BTreeMap, BTreeSet, Binder, Box, Diagnostic, DiagnosticKind, LanguageVersion, ScopeId, Span};

pub(in crate::bound) type ClosedNames = BTreeMap<ScopeId, BTreeMap<Box<str>, BTreeSet<Span>>>;

impl Binder {
    // The parameter scope of a nested function is a boundary from C# 8
    // on (C# 8 proposal, Name shadowing in nested functions).
    fn enclosing_declaration_space(&self, scope: ScopeId) -> Option<ScopeId> {
        if self.is_method_body_scope(scope)
            || self.scope_is_function(scope) && self.language_version >= LanguageVersion::CSharp8
        {
            return None;
        }
        self.scope_parent(scope)
    }

    /// Save the location under the parent's id. A sibling never looks
    /// there. A name already reserved by a loop condition, for example,
    /// gets its diagnostic at the ordinary enclosing-name check.
    pub(super) fn remember_child_declaration(&mut self, name: &str, span: Span) {
        let Some(scope) = self.innermost_scope_id() else { return };
        let Some(parent) = self.enclosing_declaration_space(scope) else { return };
        if self.switch_scopes.arms.contains_key(&scope) || self.local_in_enclosing_scope(name) {
            return;
        }
        self.closed_names.entry(parent).or_default().entry(name.into()).or_default().insert(span);
    }

    /// Carry the names of deeper blocks to the next enclosing scope.
    /// The switch binder supplies its own direct declarations after
    /// separating them from the variables of the labels.
    pub(super) fn close_declaration_space(
        &mut self,
        scope: ScopeId,
        direct: Option<&BTreeMap<Box<str>, Span>>,
    ) {
        let nested = self.closed_names.remove(&scope);
        let Some(parent) = self.enclosing_declaration_space(scope) else { return };
        if let Some(nested) = nested {
            let outer = self.closed_names.entry(parent).or_default();
            for (name, sites) in nested {
                outer.entry(name).or_default().extend(sites);
            }
        }
        if let Some(direct) = direct {
            let outer = self.closed_names.entry(parent).or_default();
            for (name, span) in direct {
                outer.entry(name.clone()).or_default().insert(*span);
            }
        }
    }

    pub(super) fn check_closed_declarations(&mut self, name: &str) {
        let Some(scope) = self.innermost_scope_id() else { return };
        if let Some(names) = self.closed_names.get_mut(&scope)
            && let Some(sites) = names.remove(name)
        {
            for span in sites {
                self.report(Diagnostic::new(
                    DiagnosticKind::LocalShadowsEnclosing { name: name.into() }, span,
                ));
            }
        }
    }

    /// Field and property initializers have independent declaration spaces
    /// (ECMA-334 7th ed 7.3, Declarations). Keep their nested declarations
    /// separate when binding them as part of a constructor.
    pub(in crate::bound) fn with_initializer_declarations<T>(
        &mut self,
        bind: impl FnOnce(&mut Self) -> T,
    ) -> T {
        let outer = core::mem::take(&mut self.closed_names);
        let result = bind(self);
        self.closed_names = outer;
        result
    }
}
