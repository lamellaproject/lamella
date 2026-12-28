use super::{Binder, BoundExpr, BoundExprKind, MethodReference, error_expr};
use crate::diagnostic::{Diagnostic, DiagnosticKind};
use crate::flow::InitializerCall;
use crate::types::TypeSymbol;
use alloc::boxed::Box;
use alloc::string::ToString;
use alloc::vec::Vec;
use lamella_syntax::ast::ConstructorInitializer;
use lamella_syntax::version::LanguageVersion;

/// A constructor's parameter types, and those of the constructor of the same class that its
/// `this(...)` initializer calls.
pub(super) type ConstructorCall = (Vec<TypeSymbol>, Vec<TypeSymbol>);

impl Binder {
    /// Gives the next [`Binder::bind_method`] the call that its constructor's initializer makes: the
    /// constructor called, its arguments and the operands evaluated before them. `None` is an
    /// initializer that did not bind.
    pub(crate) fn set_next_initializer_call(
        &mut self,
        call: Option<(MethodReference, Vec<BoundExpr>, Vec<BoundExpr>)>,
        initializer: &ConstructorInitializer,
    ) {
        self.select_initializer_locals(initializer);
        self.next_initializer_call = Some(match call {
            Some((called, arguments, spilled)) => {
                let call = BoundExpr {
                    ty: called.return_type.clone(),
                    kind: BoundExprKind::Call {
                        callee: Box::new(error_expr()),
                        arguments,
                        method: Some(called),
                    },
                };
                InitializerCall::Bound(Self::spilling(call, spilled), initializer.span)
            }
            None => InitializerCall::InError,
        });
    }

    /// Records the constructor that `initializer`, a `this(...)`, selected, and reports a constructor
    /// that calls itself: in its own initializer at every language version (ECMA-334 2nd ed 17.10.1,
    /// Constructor initializers), and from C# 5 through the initializers of other constructors too
    /// (ECMA-334 5th ed 15.11.2, Constructor initializers).
    ///
    /// A longer cycle is reported at the initializer that closes it, the last one to be bound. The calls
    /// are kept by class, so that the parts of a partial class are followed as one.
    pub(crate) fn check_constructor_call(
        &mut self,
        class: &TypeSymbol,
        caller: &[TypeSymbol],
        called: &[TypeSymbol],
        constructor: Box<str>,
        initializer: &ConstructorInitializer,
    ) {
        let outer = self.replace_current_type(Some(class.clone()));
        let caller: Vec<TypeSymbol> = caller.iter().map(|ty| self.canonicalize(ty)).collect();
        self.replace_current_type(outer);
        let before = self.diagnostic_count();
        if caller == called {
            self.report(Diagnostic::new(
                DiagnosticKind::ConstructorCallsItself { constructor },
                initializer.span,
            ));
        } else {
            let calls = self.constructor_calls.entry(class.to_string()).or_default();
            calls.push((caller.clone(), called.to_vec()));
            if self.language_version >= LanguageVersion::CSharp5 && reaches(calls, called, &caller) {
                self.report(Diagnostic::new(
                    DiagnosticKind::ConstructorInitializerCycle { constructor },
                    initializer.call_span,
                ));
            }
        }
        // As the errors of the call itself are.
        self.mark_body_phase(before);
    }
}

/// Whether the chain of calls that starts at the constructor `from` comes to `to`. A constructor has
/// one initializer at most, so the chain does not branch, and it ends or repeats within `calls`.
fn reaches(calls: &[ConstructorCall], from: &[TypeSymbol], to: &[TypeSymbol]) -> bool {
    let mut current = from;
    for _ in calls {
        if current == to {
            return true;
        }
        let Some((_, called)) = calls.iter().find(|(caller, _)| caller == current) else {
            return false;
        };
        current = called;
    }
    false
}
