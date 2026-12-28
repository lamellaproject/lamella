//! Supply caller information to the Dispose method selected for a ref
//! struct (C# 8 proposal, "pattern-based using" and "using declarations").

use super::super::{Binder, MethodSymbol};
use super::{LanguageVersion, Span};
use alloc::borrow::Cow;

impl Binder {
    // The binder closes the using scope just before it binds disposal.
    // Scope ids increase as scopes open, so the last recorded span belongs
    // to the using statement or a scope inside its body. Walk back to the
    // direct child of the enclosing scope, even for a using declaration
    // whose body includes the rest of the block.
    fn caller_using_site(&self) -> Option<Span> {
        let mut scope = *self.scope_spans.last_key_value()?.0;
        let enclosing = self.innermost_scope_id();
        loop {
            let parent = self.scope_parent(scope);
            if parent == enclosing {
                return self.scope_span(scope);
            }
            scope = parent?;
        }
    }

    pub(in crate::bound) fn caller_dispose_defaults(&self, method: MethodSymbol) -> MethodSymbol {
        if self.language_version() < LanguageVersion::CSharp8
            || !method.parameter_info.iter().any(|p| p.caller.is_some())
        {
            return method;
        }
        let Some(site) = self.caller_using_site() else {
            return method;
        };
        match self.caller_defaults(&method, &[], &[], site, site.start, |_| None) {
            Cow::Owned(updated) => updated,
            Cow::Borrowed(_) => method,
        }
    }
}
