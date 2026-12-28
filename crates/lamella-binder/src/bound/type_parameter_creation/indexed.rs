//! Bind an object initializer with indexed targets to assignments and calls.
//! Keep each list of keys in scope until its last nested use.

use super::*;
use lamella_syntax::ast::IndexInitializer;
use lamella_syntax::parser::object_members::ObjectMembers;

fn contains_index_target(initializer: &Initializer) -> bool {
    let Initializer::Object(members) = initializer else {
        return false;
    };
    members.iter().any(|member| {
        member.index.is_some()
            || matches!(&member.value, MemberInitializerValue::Nested(inner) if contains_index_target(inner))
    })
}

// The first temporary always holds the object under construction. Saving
// keys opens a new scope. Carry the current value of the object into that
// scope so a store to a struct survives the next initializer.
pub(in crate::bound) struct IndexedInitializer {
    root: BoundExpr,
    keys: Vec<BoundExpr>,
    scopes: Vec<Vec<BoundExpr>>,
    effects: Vec<BoundExpr>,
}

fn temp(index: usize, ty: &TypeSymbol) -> BoundExpr {
    BoundExpr {
        kind: BoundExprKind::Temp(index as u32),
        ty: ty.clone(),
    }
}

impl IndexedInitializer {
    // For a nested target, evaluate the arguments before the getter
    // that supplies the receiver. The root is already in a temporary,
    // so a direct store to it can evaluate its arguments in the call.
    fn store_keys(
        &mut self,
        receiver: &BoundExpr,
        keys: Vec<BoundExpr>,
        ordered: Vec<BoundExpr>,
    ) -> Vec<BoundExpr> {
        if ordered.is_empty() && matches!(receiver.kind, BoundExprKind::Temp(0)) {
            keys
        } else {
            self.save_keys(keys, ordered)
        }
    }

    // The operands of a sequence can use the enclosing temporaries. Its
    // result can see only the slots for its own non-void operands.
    fn updated_root(&mut self) -> BoundExpr {
        let mut effects = core::mem::take(&mut self.effects);
        if effects.is_empty() {
            return self.root.clone();
        }
        let slot = effects.iter().filter(|effect| !effect.ty.is_void()).count();
        effects.push(self.root.clone());
        Binder::spilling(temp(slot, &self.root.ty), effects)
    }

    // The arguments run once, even when the nested list is empty. Only
    // the getter is repeated for each nested assignment (ECMA-334 6th ed
    // 11.7.15.3, Object initializers).
    fn save_keys(
        &mut self,
        indices: Vec<BoundExpr>,
        mut ordered: Vec<BoundExpr>,
    ) -> Vec<BoundExpr> {
        let root = self.updated_root();
        let mut operands = if ordered.is_empty() {
            let mut operands = alloc::vec![root];
            operands.extend_from_slice(&self.keys);
            operands
        } else {
            // Named arguments can put the receiver and arguments in
            // source order in a separate scope. Its receiver slot holds
            // the root here. The getter path runs only on a use.
            ordered[0] = root;
            let offset = ordered.len();
            ordered.extend_from_slice(&self.keys);
            self.scopes.push(ordered);
            let mut operands = alloc::vec![self.root.clone()];
            operands.extend(
                self.keys
                    .iter()
                    .enumerate()
                    .map(|(i, k)| temp(offset + i, &k.ty)),
            );
            operands
        };
        let saved: Vec<_> = indices
            .iter()
            .enumerate()
            .map(|(i, arg)| temp(operands.len() + i, &arg.ty))
            .collect();
        operands.extend(indices);
        self.scopes.push(operands);
        self.keys.extend_from_slice(&saved);
        saved
    }
}

impl Binder {
    pub(in crate::bound) fn prepare_initializer(
        &mut self,
        target: &TypeSymbol,
        syntax: &Initializer,
        span: Span,
        indexed: &mut Option<IndexedInitializer>,
    ) -> Option<BoundInitializer> {
        if !contains_index_target(syntax) {
            return Some(self.bind_initializer(target, syntax, span));
        }
        let receiver = temp(0, target);
        let mut list = IndexedInitializer {
            root: receiver.clone(),
            keys: Vec::new(),
            scopes: Vec::new(),
            effects: Vec::new(),
        };
        self.bind_indexed_members(&mut list, &receiver, syntax, span);
        *indexed = Some(list);
        None
    }

    pub(in crate::bound) fn finish_initializer(
        creation: BoundExpr,
        indexed: Option<IndexedInitializer>,
    ) -> BoundExpr {
        let Some(mut list) = indexed else {
            return creation;
        };
        let mut result = list.updated_root();
        for operands in list.scopes.into_iter().rev() {
            result = Self::spilling(result, operands);
        }
        Self::spilling(result, alloc::vec![creation])
    }

    fn bind_indexed_members(
        &mut self,
        list: &mut IndexedInitializer,
        receiver: &BoundExpr,
        syntax: &Initializer,
        span: Span,
    ) {
        let Initializer::Object(members) = syntax else {
            let bound = self.bind_initializer(&receiver.ty, syntax, span);
            self.parameter_initializer_effects(receiver, bound, &mut list.effects);
            return;
        };
        self.check_initializer_names(members);
        for member in members {
            if let Some(index) = &member.index {
                let depth = list.keys.len();
                let before = self.diagnostics.len();
                self.bind_index_target(list, receiver, index, &member.value);
                for error in &mut self.diagnostics[before..] {
                    if error.span == index.span
                        && let DiagnosticKind::ArgumentConversion {
                            index: position, ..
                        } = error.kind
                        && let Some(argument) = index.arguments.get(position as usize - 1)
                    {
                        error.span = without_parentheses(&argument.value).span;
                    }
                }
                list.keys.truncate(depth);
                continue;
            }
            // Bind a named parent with an empty list to check its
            // accessibility and storage before visiting the children.
            let nested = matches!(member.value, MemberInitializerValue::Nested(_));
            let parent;
            let entry = if nested {
                parent = MemberInitializer {
                    name: member.name.clone(),
                    value: MemberInitializerValue::Nested(Initializer::Object(ObjectMembers { span: member.span, members: Vec::new() })),
                    span: member.span,
                    index: None,
                };
                &parent
            } else {
                member
            };
            let bound = if let Some(error) = self.misplaced_element(entry) {
                error
            } else if matches!(receiver.ty, TypeSymbol::Parameter(_)) {
                self.parameter_initializer_member(&receiver.ty, entry)
            } else {
                self.bind_member_initializer(&receiver.ty, entry)
            };
            if let MemberInitializerValue::Nested(inner) = &member.value {
                if let Some(child) = self.indexed_member_receiver(receiver, bound) {
                    self.bind_indexed_members(list, &child, inner, member.span);
                }
            } else {
                self.parameter_initializer_effects(
                    receiver,
                    BoundInitializer::Object(alloc::vec![bound]),
                    &mut list.effects,
                );
            }
        }
    }

    fn indexed_member_receiver(
        &self,
        receiver: &BoundExpr,
        member: BoundMemberInitializer,
    ) -> Option<BoundExpr> {
        Some(match member.target {
            BoundInitializerTarget::Field(field) => {
                let owner = if matches!(receiver.ty, TypeSymbol::Parameter(_)) {
                    self.convert(receiver.clone(), &field.declaring_type)
                } else {
                    receiver.clone()
                };
                BoundExpr {
                    ty: field.ty.clone(),
                    kind: BoundExprKind::FieldAccess {
                        receiver: Box::new(owner),
                        field: Some(field),
                        name: member.name,
                    },
                }
            }
            BoundInitializerTarget::Property {
                setter_declaring_type: owner,
                ty,
                instantiation,
            } => Self::property_access(
                receiver.clone(),
                owner.clone(),
                owner,
                instantiation,
                None,
                &member.name,
                ty,
            ),
            BoundInitializerTarget::Unresolved => return None,
        })
    }

    fn bind_index_target(
        &mut self,
        list: &mut IndexedInitializer,
        receiver: &BoundExpr,
        index: &IndexInitializer,
        value: &MemberInitializerValue,
    ) {
        let span = index.span;
        let syntax = index.arguments.as_slice();
        self.input_indexer = self.has_input_indexer(&receiver.ty);
        let (indices, pending) = self.collect_index_operands(&receiver.ty, syntax);
        if receiver.ty.is_error() || pending.index_error(&indices) {
            return;
        }
        if self.implicit_initializer_index(&receiver.ty, &indices, span) {
            return;
        }
        if let TypeSymbol::Array { element, rank } = &receiver.ty {
            self.bind_array_target(list, receiver, index, indices, element, *rank, value);
            return;
        }
        let write = matches!(value, MemberInitializerValue::Expression(_));
        let Some((lookup, name)) = self.initializer_indexer(&receiver.ty, syntax.len()) else {
            self.diagnostics
                .push(pending.missing_indexer(self, &receiver.ty, span));
            return;
        };
        let mut target = receiver.clone();
        target.ty = lookup;
        self.index_operands = pending;
        let names = argument_names(syntax);
        if let MemberInitializerValue::Expression(expr) = value {
            let before = self.diagnostic_count();
            if let Some((setter, keys, saved)) = self.resolve_indexer_accessor(
                &mut target,
                &format!("set_{name}"),
                indices.clone(),
                &names,
                span,
            ) {
                let Some(ty) = setter.parameters.last() else {
                    return;
                };
                self.check_obsolete_index_target(&setter, span);
                let mut arguments = list.store_keys(receiver, keys, saved);
                arguments.push(self.index_initializer_value(expr, ty));
                list.effects
                    .push(parameter_initializer_call(receiver, setter, arguments));
                return;
            }
            if self.errors_since(before) {
                return;
            }
        }
        // A getter that returns a variable can supply a store as well
        // as a read (ECMA-334 7th ed 15.9.1, General (Indexers)).
        let Some((getter, keys, saved)) = self.resolve_indexer_accessor(
            &mut target,
            &format!("get_{name}"),
            indices,
            &names,
            span,
        ) else {
            return;
        };
        self.check_obsolete_index_target(&getter, span);
        let declared = getter.return_type.clone();
        let keys = if write {
            list.store_keys(receiver, keys, saved)
        } else {
            list.save_keys(keys, saved)
        };
        let read = Self::indexer_get(receiver.clone(), getter, keys);
        let target = Self::deref_ref_return(read, &declared);
        match value {
            MemberInitializerValue::Expression(expr) => {
                if !matches!(declared, TypeSymbol::ByRef(_)) {
                    self.report(Diagnostic::new(
                        DiagnosticKind::PropertyCannotBeAssigned {
                            property: format!("{}.{}", receiver.ty, name).into(),
                        },
                        span,
                    ));
                    return;
                }
                if !self.reject_readonly_write(&target, span, false, WriteUse::Assign) {
                    list.effects.push(self.bind_index_store(target, expr));
                }
            }
            MemberInitializerValue::Nested(nested) => {
                if self.is_value_type(&target.ty)
                    || self.satisfies_value_type_constraint(&target.ty)
                {
                    self.report(Diagnostic::new(
                        DiagnosticKind::ValueTypePropertyInitializer {
                            member: format!("{}.{}", receiver.ty, name).into(),
                            type_name: target.ty.to_string().into(),
                        },
                        span,
                    ));
                    return;
                }
                self.bind_indexed_members(list, &target, nested, span);
            }
        }
    }

    fn initializer_indexer(&self, ty: &TypeSymbol, count: usize) -> Option<(TypeSymbol, Box<str>)> {
        // Select the accessor name before overload resolution. A type
        // parameter can acquire its indexer from an interface constraint.
        let mut fallback = None;
        for (owner, info) in self.receiver_member_walk(ty) {
            for method in &info.methods {
                let Some((_, _)) = hiding::indexer_signature(method) else {
                    continue;
                };
                let Some((_, name)) = method.name.split_once('_') else {
                    continue;
                };
                let lookup =
                    if matches!(ty, TypeSymbol::Parameter(_)) && info.kind == TypeKind::Interface {
                        &owner
                    } else {
                        ty
                    };
                let candidate = || (lookup.clone(), Box::<str>::from(name));
                if self.accepts_argument_count_at_version(
                    method,
                    count + usize::from(method.name.starts_with("set_")),
                ) {
                    return Some(candidate());
                }
                fallback.get_or_insert_with(candidate);
            }
        }
        fallback
    }

    fn index_initializer_value(&mut self, expr: &Expr, ty: &TypeSymbol) -> BoundExpr {
        if let Some(value) = self.bind_target_typed(expr, ty) {
            return value;
        }
        self.parameter_initializer_assignment(ty, expr)
    }

    fn bind_index_store(&mut self, target: BoundExpr, expr: &Expr) -> BoundExpr {
        let value = self.index_initializer_value(expr, &target.ty);
        BoundExpr {
            ty: target.ty.clone(),
            kind: BoundExprKind::Assignment {
                operator: AssignmentOperator::Assign,
                target: Box::new(target),
                value: Box::new(value),
                checked: self.checked_context,
            },
        }
    }

    fn implicit_initializer_index(
        &mut self,
        ty: &TypeSymbol,
        indices: &[BoundExpr],
        span: Span,
    ) -> bool {
        let [index] = indices else { return false };
        if index.ty != type_symbol_in("System", "Index")
            && index.ty != type_symbol_in("System", "Range")
        {
            return false;
        }
        if let Some((lookup, name)) = self.initializer_indexer(ty, 1) {
            let accessor = format!("get_{name}");
            let walk = self.receiver_member_walk(&lookup);
            if self
                .declaration_tiers(&lookup, &accessor, None, walk, true)
                .iter()
                .any(|(owner, methods)| {
                    methods.iter().any(|method| {
                        self.is_accessible(owner, method.accessibility)
                            && is_applicable_at(
                                self,
                                method,
                                core::slice::from_ref(&index.ty),
                                &[self.argument_constant(index)],
                                self.language_version,
                            )
                    })
                })
            {
                return false;
            }
        }
        self.report(Diagnostic::new(
            DiagnosticKind::FeatureRequiresLaterVersion {
                feature: "implicit indexer initializer".into(),
                required: "13.0".into(),
                current: self.language_version,
            },
            span,
        ));
        true
    }

    #[allow(clippy::too_many_arguments)]
    fn bind_array_target(
        &mut self,
        list: &mut IndexedInitializer,
        receiver: &BoundExpr,
        index: &IndexInitializer,
        indices: Vec<BoundExpr>,
        element: &TypeSymbol,
        rank: u32,
        value: &MemberInitializerValue,
    ) {
        // Array access and indexer access are separate cases. An
        // initializer target requires an indexer (ECMA-334 6th ed
        // 11.7.10.1, General, and 11.7.15.3, Object initializers).
        if self.language_version < LanguageVersion::CSharp8 {
            self.report(Diagnostic::new(
                DiagnosticKind::ArrayInitializerRequiresIndexer(receiver.ty.to_string().into()),
                index.span,
            ));
        }
        if index.arguments.iter().any(|arg| arg.name.is_some()) {
            self.report(Diagnostic::new(
                DiagnosticKind::ArrayIndexNamedArgument,
                index.span,
            ));
        }
        if indices.len() != rank as usize {
            self.report(Diagnostic::new(
                DiagnosticKind::WrongIndexCount { rank },
                index.span,
            ));
        }
        // Even after a target error, bind the assignment so flow analysis
        // sees the reads of the array, the indices and the assigned value.
        let keys = indices
            .into_iter()
            .zip(&index.arguments)
            .map(|(key, arg)| {
                let key = self.require_type(key, &arg.value);
                self.coerce_index_or_length(key, &Self::ARRAY_INDEX_TYPES, arg.value.span)
            })
            .collect();
        let indices = list.save_keys(keys, Vec::new());
        let target = BoundExpr {
            ty: element.clone(),
            kind: BoundExprKind::ElementAccess {
                receiver: Box::new(receiver.clone()),
                indices,
            },
        };
        match value {
            MemberInitializerValue::Expression(expr) => {
                list.effects.push(self.bind_index_store(target, expr))
            }
            MemberInitializerValue::Nested(inner) => {
                self.bind_indexed_members(list, &target, inner, index.span)
            }
        }
    }
}
