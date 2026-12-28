//! Bind each reference iteration variable inside the loop that advances its
//! enumerator (ECMA-334 7th ed 13.9.5, The foreach statement).

use super::*;

struct ReferenceEnumerator {
    declaration: BoundStmt,
    receiver: BoundExpr,
    condition: BoundExpr,
    over_span: bool,
}

impl Binder {
    pub(super) fn bind_reference_foreach(&mut self, statement: &Stmt) -> BoundStmtKind {
        let StmtKind::ForEach { ty, name, name_span, collection, body } = &statement.kind else {
            unreachable!()
        };
        let TypeRefKind::ByRef { referent, is_readonly } = &ty.kind else { unreachable!() };
        let source = self.bind_statement_operand(collection, || DiagnosticKind::ForEachAnonymousMethod);
        self.gate_async_ref_local(*name_span);
        self.gate_iterator_ref_or_unsafe(*name_span);
        let (enumerator, element) = match &source.ty {
            TypeSymbol::Array { element, .. } => {
                self.report(Diagnostic::new(
                    DiagnosticKind::RefOperandNotAssignable,
                    collection.span,
                ));
                (None, (**element).clone())
            }
            _ if source.ty.is_error() => (None, TypeSymbol::Error),
            _ => {
                let enumerator = self.reference_enumerator(source, ty.span, statement.span, collection.span);
                let element = enumerator.as_ref().map_or(TypeSymbol::Error, |(_, current)| current.ty.clone());
                (enumerator, element)
            }
        };
        let variable = self.bind_iteration_reference_type(referent, element);
        let (enumerator, initializer) = enumerator.and_then(|(state, current)| {
            let value = self.reference_iteration_initializer(current, &variable, *is_readonly, collection)?;
            Some((state, value))
        }).unzip();

        // Even an invalid initializer introduces the name and a loop for jumps in the body.
        self.enter_scope_at(statement.span);
        self.check_variable_name_available(name, *name_span);
        self.declare_iteration_alias(name, variable.clone(), *is_readonly, initializer.as_ref());
        self.remember_iteration_value(name, enumerator.as_ref().map(|e| &e.declaration));
        self.enter_loop();
        let body = self.bind_statement(body);
        self.exit_loop();
        self.exit_scope();

        let Some(ReferenceEnumerator { declaration, receiver, condition, over_span }) = enumerator else {
            return BoundStmtKind::Block(Vec::new());
        };
        let alias = BoundStmt {
            kind: BoundStmtKind::Local {
                ty: TypeSymbol::ByRef(Box::new(variable)),
                declarators: alloc::vec![BoundDeclarator {
                    name: name.clone(),
                    name_span: *name_span,
                    initializer,
                }],
            },
            span: ty.span,
        };
        let loop_stmt = self.reference_foreach_loop(receiver, condition, over_span, alias, body, statement.span, collection.span);
        BoundStmtKind::Block(alloc::vec![declaration, loop_stmt])
    }

    fn bind_iteration_reference_type(&mut self, ty: &TypeRef, element: TypeSymbol) -> TypeSymbol {
        if self.is_implicitly_typed(ty) {
            self.gate_feature(Feature::ImplicitlyTypedLocalVariable, ty.span);
            return element;
        }
        let declared = self.resolve_type_ref(ty);
        if self.language_version() < LanguageVersion::CSharp8 {
            self.check_static_local(ty, &declared);
        }
        declared
    }

    fn reference_enumerator(
        &mut self,
        source: BoundExpr,
        span: Span,
        statement: Span,
        site: Span,
    ) -> Option<(ReferenceEnumerator, BoundExpr)> {
        let Some((collection, get)) = self.foreach_collection(source.clone(), span) else {
            if self.extension_answers(&source, "GetEnumerator", site) {
                self.gate_feature(Feature::ExtensionGetEnumerator, site);
            } else {
                self.report_unsuitable_extension(&source, "GetEnumerator", site, site);
                self.report(Diagnostic::new(
                    DiagnosticKind::ForEachNotEnumerable { ty: format!("{}", source.ty).into() },
                    site,
                ));
            }
            return None;
        };
        if self.check_unreferenced_enumerator(&collection.ty, &get.return_type, site) {
            return None;
        }
        let collection = self.prepare_enumerable(collection, &get, site);
        let over_span = crate::bound::span_element_type(&collection.ty).is_some();
        let ty = get.return_type.clone();
        let Some((advance, current)) = self.quietly(|binder| binder.foreach_enumerator_members(&ty, span)) else {
            self.report(Diagnostic::new(
                DiagnosticKind::ForEachInvalidEnumerator {
                    enumerator: format!("{ty}").into(),
                    collection: format!("{}", collection.ty).into(),
                },
                site,
            ));
            return None;
        };
        let name: Box<str> = format!("<enumerator>{}", span.start).into();
        let receiver = BoundExpr { kind: BoundExprKind::Local(name.clone()), ty: ty.clone() };
        let declaration = BoundStmt {
            kind: BoundStmtKind::Local {
                ty,
                declarators: alloc::vec![BoundDeclarator {
                    name,
                    name_span: span,
                    initializer: Some(self.foreach_call(collection, get, statement)),
                }],
            },
            span,
        };
        let condition = self.foreach_call(receiver.clone(), advance, statement);
        let element = self.foreach_call(receiver.clone(), current, statement);
        Some((ReferenceEnumerator { declaration, receiver, condition, over_span }, element))
    }

    fn reference_foreach_loop(
        &mut self,
        receiver: BoundExpr,
        condition: BoundExpr,
        over_span: bool,
        alias: BoundStmt,
        body: BoundStmt,
        statement: Span,
        site: Span,
    ) -> BoundStmt {
        let span = alias.span;
        let loop_stmt = BoundStmt {
            kind: BoundStmtKind::While {
                condition,
                body: Box::new(BoundStmt {
                    kind: BoundStmtKind::Block(alloc::vec![alias, body]),
                    span,
                }),
            },
            span,
        };
        let Some(finally) = self.dispose_enumerator(receiver, over_span, span, statement, site) else {
            return loop_stmt;
        };
        BoundStmt {
            kind: BoundStmtKind::Try {
                body: Box::new(loop_stmt),
                catches: Vec::new(),
                finally: Some(Box::new(finally)),
            },
            span,
        }
    }
}
