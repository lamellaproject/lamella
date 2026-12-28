//! An indexed target can use both an obsolete indexer and an obsolete
//! accessor (ECMA-334 2nd ed 24.4.3, The Obsolete attribute, and
//! C# 8 proposal, Obsolete on property accessor).

use super::*;
use crate::symbols::ObsoleteSite;

impl Binder {
    pub(in crate::bound) fn report_obsolete_diagnostic(
        &mut self,
        kind: DiagnosticKind,
        span: Span,
    ) {
        if self.in_obsolete_type
            || self
                .obsolete_regions
                .iter()
                .any(|region| region.start <= span.start && span.start < region.end)
        {
            return;
        }
        // A second binding of the same expression can revisit the same
        // declaration. Check only diagnostics that survived speculative binding.
        if !self
            .diagnostics
            .iter()
            .rev()
            .any(|d| d.span == span && d.kind == kind)
        {
            self.report(Diagnostic::new(kind, span));
        }
    }

    pub(in crate::bound) fn check_obsolete_index_target(
        &mut self,
        method: &MethodReference,
        span: Span,
    ) {
        let Some((owner, mut value)) = self.obsolete_index_target(method) else {
            return;
        };
        let setter = method.name.starts_with("set_");
        let indices = &method.parameters[..method.parameters.len() - usize::from(setter)];
        let member = qualified_member(&owner, &indexer_display(indices));
        if let ObsoleteSite::Indexer { accessor } = &mut value.site {
            let accessor = accessor.take();
            self.report_obsolete_use(member.clone(), value, span);
            let Some(accessor) = accessor else { return };
            value = *accessor;
        }
        let suffix = if setter { "set" } else { "get" };
        self.report_obsolete_use(format!("{member}.{suffix}").into(), value, span);
    }

    fn obsolete_index_target(
        &self,
        reference: &MethodReference,
    ) -> Option<(TypeSymbol, ObsoleteUse)> {
        let owner = &reference.declaring_type;
        let info = self.type_info_of(owner)?;
        // Closing a generic type can give two indexers the same parameters.
        // The reference keeps the selected accessor's original signature.
        let index = if let Some(open) = &reference.declaring_instantiation {
            let (definition, _) = self.model.open_declaration(owner)?;
            definition.declared_method_index(&reference.name, 0, &open.parameters)?
        } else {
            info.declared_method_index(&reference.name, 0, &reference.parameters)?
        };
        let selected = info.methods.get(index)?;
        if selected.is_override {
            return self.obsolete_method(owner, selected, None, &|_, _| true);
        }
        let (_, value) = info
            .obsolete
            .iter()
            .find(|(target, _)| *target == ObsoleteTarget::Method(index))?;
        Some((owner.clone(), value.clone()))
    }
}
