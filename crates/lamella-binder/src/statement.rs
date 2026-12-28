//! Statement binding (ECMA-334 1st ed, clause 15).

use crate::bind::bind_type;
use crate::bound::pattern_space::{Coverage, ProductCoverage, Relation};
use crate::bound::{Binder, BoundExpr, BoundExprKind, MethodReference};
use crate::diagnostic::{Diagnostic, DiagnosticKind};
use lamella_syntax::version::{Feature, LanguageVersion};
use crate::special::SpecialType;
use crate::types::TypeSymbol;
use alloc::boxed::Box;
use alloc::collections::{BTreeMap, BTreeSet};
use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;
use lamella_syntax::ast::{
    AssignmentOperator, CatchClause, Expr, ExprKind, ForInitializer, Literal, Pattern, Stmt,
    StmtKind, SwitchLabel, SwitchSection, TupleElementExpr, TypeRef, TypeRefKind, UnaryOperator,
    UsingResource, VariableDeclarator,
};
use lamella_syntax::span::Span;

mod foreach_reference;

/// A constant-only switch reaches pattern binding after the binder
/// has checked the governing conversions. Keep that value so that
/// binding the labels does not bind the input a second time.
enum PatternSwitchInput<'a> {
    Expression(&'a Expr),
    Governing(Span, BoundExpr),
}

/// A bound statement (15).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BoundStmt {
    /// What the statement is, after binding.
    pub kind: BoundStmtKind,
    /// The source range the statement came from, retained so code emission can
    /// attach sequence points (CIL offset to source line) for the debugger.
    pub span: Span,
}

impl BoundStmt {
    /// Replaces a jump's index in the binder's pending list with its destination section.
    /// Nested switches resolve their own lists, and a nested function has its own body.
    fn resolve_switch_jumps(&mut self, destinations: &[Option<usize>]) {
        use BoundStmtKind as Kind;
        match &mut self.kind {
            Kind::GotoSwitch(id) => match destinations[*id] {
                Some(section) => *id = section,
                None => self.kind = Kind::Error,
            },
            Kind::Block(statements) => {
                for statement in statements {
                    statement.resolve_switch_jumps(destinations);
                }
            }
            Kind::If { then_branch, else_branch, .. } => {
                then_branch.resolve_switch_jumps(destinations);
                if let Some(other) = else_branch {
                    other.resolve_switch_jumps(destinations);
                }
            }
            Kind::While { body, .. }
            | Kind::DoWhile { body, .. }
            | Kind::ForEach { body, .. }
            | Kind::Lock { body, .. }
            | Kind::Fixed { body, .. }
            | Kind::Labeled { body, .. }
            | Kind::Checked(body)
            | Kind::Unchecked(body) => body.resolve_switch_jumps(destinations),
            Kind::For { initializer, body, .. } | Kind::Using { resource: initializer, body } => {
                for statement in initializer {
                    statement.resolve_switch_jumps(destinations);
                }
                body.resolve_switch_jumps(destinations);
            }
            Kind::Try { body, catches, finally } => {
                body.resolve_switch_jumps(destinations);
                for catch in catches {
                    catch.body.resolve_switch_jumps(destinations);
                }
                if let Some(handler) = finally {
                    handler.resolve_switch_jumps(destinations);
                }
            }
            Kind::Switch { .. }
            | Kind::LocalFunction(_)
            | Kind::Empty
            | Kind::Local { .. }
            | Kind::Expression(_)
            | Kind::Return(_)
            | Kind::Yield(..)
            | Kind::Break
            | Kind::Continue
            | Kind::Throw(_)
            | Kind::Goto(_)
            | Kind::Error => {}
        }
    }

    /// The statements this one holds directly, in source order: a block's statements, both
    /// branches of an `if`, the body of a loop, of a `lock`, `using` or `fixed`, of a label and of
    /// a `checked` or `unchecked` block, a `for`'s initializers and iterators, a `using`'s resources, every
    /// switch section's statements, and a `try`'s body, catch bodies and `finally`.
    ///
    /// The one list of which statements hold statements, so a walker over a bound body states only
    /// its own question of each node. The match names every kind, so a new kind that holds a body
    /// cannot compile until it is listed here.
    #[must_use]
    pub fn children(&self) -> Vec<&BoundStmt> {
        use BoundStmtKind as Kind;
        match &self.kind {
            Kind::Block(statements) => statements.iter().collect(),
            Kind::If {
                then_branch,
                else_branch,
                ..
            } => core::iter::once(&**then_branch).chain(else_branch.as_deref()).collect(),
            Kind::While { body, .. }
            | Kind::DoWhile { body, .. }
            | Kind::ForEach { body, .. }
            | Kind::Lock { body, .. }
            | Kind::Fixed { body, .. }
            | Kind::Labeled { body, .. } => core::iter::once(&**body).collect(),
            Kind::For {
                initializer, iterators, body, ..
            } => initializer.iter().chain(iterators).chain(core::iter::once(&**body)).collect(),
            Kind::Using { resource, body } => {
                resource.iter().chain(core::iter::once(&**body)).collect()
            }
            Kind::Checked(inner) | Kind::Unchecked(inner) => core::iter::once(&**inner).collect(),
            Kind::Switch { sections, .. } => sections
                .iter()
                .flat_map(|section| section.statements.iter())
                .collect(),
            Kind::Try {
                body,
                catches,
                finally,
            } => core::iter::once(&**body)
                .chain(catches.iter().map(|catch| &*catch.body))
                .chain(finally.as_deref())
                .collect(),
            Kind::LocalFunction(_)
            | Kind::Empty
            | Kind::Local { .. }
            | Kind::Expression(_)
            | Kind::Return(_)
            | Kind::Yield(..)
            | Kind::Break
            | Kind::Continue
            | Kind::Throw(_)
            | Kind::Goto(_)
            | Kind::GotoSwitch(_)
            | Kind::Error => Vec::new(),
        }
    }
}

/// A branch target's identity, retaining its spelling for diagnostics. Source labels with the
/// same name in disjoint blocks have different identities (ECMA-334 15.4).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct BoundLabel {
    name: Box<str>,
    scope: Option<usize>,
}

impl BoundLabel {
    /// Creates a compiler-generated target. Its name must be unique within the generated method.
    #[must_use]
    pub fn generated(name: impl Into<Box<str>>) -> Self {
        Self { name: name.into(), scope: None }
    }

    /// The source spelling, or the generated name, without its scope identity.
    #[must_use]
    pub fn name(&self) -> &str {
        &self.name
    }
}

/// Label spaces follow source blocks and switch blocks, independently of local-variable scopes
/// and blocks introduced by lowering. The floor limits the search for a jump target.
#[derive(Debug, Clone, Default)]
pub(crate) struct LabelScopes {
    scopes: Vec<BTreeMap<Box<str>, BoundLabel>>,
    /// The outermost active block depth for each label after a using declaration.
    /// These names participate in conflict checks without becoming jump targets.
    labels_after_using: BTreeMap<Box<str>, usize>,
    pub(crate) next_scope: usize,
    floor: usize,
    switches: Vec<SwitchLabels>,
}

#[derive(Debug, Clone, Default)]
struct SwitchLabels {
    scope: usize,
    function_floor: usize,
    targets: BTreeMap<SwitchTarget, usize>,
    constant_types: Vec<TypeSymbol>,
    jumps: Vec<(SwitchTarget, Span, JumpBoundary)>,
}

#[derive(Debug, Clone)]
enum JumpBoundary {
    SameRegion,
    LeavesFinally,
    LeavesFunction,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum SwitchTarget {
    Integer(i128),
    Character(u16),
    Boolean(bool),
    Real(u64),
    Decimal(Box<str>),
    String(Box<[u16]>),
    Typed(usize, Box<SwitchTarget>),
    Null,
    Default,
}

impl SwitchTarget {
    pub(crate) fn integer(value: i64, ty: Option<SpecialType>) -> Self {
        match ty {
            Some(SpecialType::Char) => Self::Character(value as u16),
            Some(SpecialType::Boolean) => Self::Boolean(value != 0),
            Some(SpecialType::UInt64) => Self::Integer(i128::from(value as u64)),
            _ => Self::Integer(i128::from(value)),
        }
    }

    fn label(&self) -> Box<str> {
        match self {
            Self::Integer(value) => format!("case {value}:").into(),
            Self::Character(unit) => format!("case {}:", String::from_utf16_lossy(&[*unit])).into(),
            Self::Boolean(value) => if *value { "case True:" } else { "case False:" }.into(),
            Self::Real(bits) => format!("case {}:", f64::from_bits(*bits)).into(),
            Self::Decimal(value) => format!("case {value}:").into(),
            Self::String(text) => format!("case {}:", String::from_utf16_lossy(text)).into(),
            Self::Typed(_, value) => value.label(),
            Self::Null => "case :".into(),
            Self::Default => "default:".into(),
        }
    }
}

fn goto_keyword(span: Span) -> Span {
    Span::new(span.start, span.start.saturating_add(4).min(span.end))
}

fn goto_leaves_finally(span: Span) -> Diagnostic {
    Diagnostic::new(DiagnosticKind::ControlLeavesFinally, goto_keyword(span))
}

impl LabelScopes {
    /// Label spaces follow exactly the source blocks and switch blocks
    /// (ECMA-334 2nd ed 10.3, Declarations). Count the two separately
    /// because the binder opens their local scopes in different orders.
    pub(crate) fn source_block_depths(&self) -> (usize, usize) {
        (self.scopes.len() - self.switches.len(), self.switches.len())
    }

    pub(crate) fn enter_block(&mut self, mut statements: &[Stmt]) {
        self.enter(statements.iter());
        // The parser wraps the rest of the source block in the declaration's body.
        // Follow those wrappers only. A braced using statement has its own labels.
        while let Some(StmtKind::Using { declaration: true, body, .. }) =
            statements.last().map(|statement| &statement.kind)
        {
            let StmtKind::Block(rest) = &body.kind else { break };
            statements = rest;
            for statement in rest {
                let mut current = statement;
                while let StmtKind::Labeled { label, statement } = &current.kind {
                    self.labels_after_using.entry(label.clone()).or_insert(self.scopes.len());
                    current = statement;
                }
            }
        }
    }

    pub(crate) fn enter<'a>(&mut self, statements: impl Iterator<Item = &'a Stmt>) {
        let scope = self.next_scope;
        self.next_scope += 1;
        let mut declared = BTreeMap::new();
        for statement in statements {
            let mut current = statement;
            while let StmtKind::Labeled { label, statement } = &current.kind {
                // Overlapping declarations share an identity so the duplicate-label check
                // reports them even when the enclosing declaration follows the nested block.
                let target = self.find(label).cloned().unwrap_or_else(|| BoundLabel {
                    name: label.clone(),
                    scope: Some(scope),
                });
                declared.insert(label.clone(), target);
                current = statement;
            }
        }
        self.scopes.push(declared);
    }

    pub(crate) fn exit(&mut self) {
        self.scopes.pop();
        self.labels_after_using.retain(|_, depth| *depth <= self.scopes.len());
    }

    pub(crate) fn enter_switch(&mut self, sections: &[SwitchSection]) {
        self.switches.push(SwitchLabels {
            scope: self.next_scope,
            function_floor: self.floor,
            ..SwitchLabels::default()
        });
        self.enter(sections.iter().flat_map(|section| &section.statements));
    }

    fn declare_switch_target(&mut self, target: SwitchTarget, section: usize) -> bool {
        let switch = self.switches.last_mut().expect("switch label outside a switch");
        switch.targets.insert(target, section).is_none()
    }

    /// Gives constants of the same bound type the same index within this switch.
    pub(crate) fn typed_switch_target(&mut self, ty: &TypeSymbol, value: SwitchTarget) -> SwitchTarget {
        let switch = self.switches.last_mut().expect("constant pattern outside a switch");
        let types = &mut switch.constant_types;
        let index = types.iter().position(|existing| existing == ty).unwrap_or_else(|| {
            types.push(ty.clone());
            types.len() - 1
        });
        SwitchTarget::Typed(index, Box::new(value))
    }

    fn switch_jump(
        &mut self,
        target: SwitchTarget,
        span: Span,
        finally_floor: usize,
    ) -> BoundStmtKind {
        let switch = self.switches.last_mut().expect("switch jump outside a switch");
        let boundary = if switch.function_floor != self.floor {
            JumpBoundary::LeavesFunction
        } else if switch.scope < finally_floor {
            JumpBoundary::LeavesFinally
        } else {
            JumpBoundary::SameRegion
        };
        let id = switch.jumps.len();
        switch.jumps.push((target, span, boundary));
        BoundStmtKind::GotoSwitch(id)
    }

    /// Resolves each jump once all sections have bound, so a later label can be its target
    /// (ECMA-334 2nd ed 15.9.3, The goto statement).
    pub(crate) fn exit_switch(&mut self, sections: &mut [BoundSwitchSection]) -> Vec<Diagnostic> {
        self.exit();
        let switch = self.switches.pop().expect("leaving an unopened switch");
        let mut diagnostics = Vec::new();
        let mut destinations = Vec::with_capacity(switch.jumps.len());
        for (target, span, boundary) in switch.jumps {
            let section = switch.targets.get(&target).copied();
            destinations.push(section);
            match (section, boundary) {
                (Some(index), JumpBoundary::SameRegion) => sections[index].has_incoming_jump = true,
                (Some(_), JumpBoundary::LeavesFinally) => diagnostics.push(goto_leaves_finally(span)),
                (Some(_), JumpBoundary::LeavesFunction) => {
                    let label = if target == SwitchTarget::Default {
                        "default".into()
                    } else {
                        target.label()
                    };
                    diagnostics.push(Diagnostic::new(
                        DiagnosticKind::UndefinedLabel { label },
                        goto_keyword(span),
                    ));
                }
                (None, _) => diagnostics.push(Diagnostic::new(
                    DiagnosticKind::UndefinedLabel { label: target.label() }, span,
                )),
            }
        }
        if !destinations.is_empty() {
            for statement in sections.iter_mut().flat_map(|section| &mut section.statements) {
                statement.resolve_switch_jumps(&destinations);
            }
        }
        diagnostics
    }

    /// Labels below the function's floor still conflict with declarations in nested blocks
    /// (ECMA-334 4th ed 10.3, Declarations). Flow analysis checks duplicates within each function.
    fn conflicts_with_enclosing_label(&self, name: &str) -> bool {
        self.scopes[..self.floor].iter().any(|scope| scope.contains_key(name))
            || self.labels_after_using.get(name).is_some_and(|&depth| depth <= self.floor)
    }

    fn find(&self, name: &str) -> Option<&BoundLabel> {
        self.scopes[self.floor..].iter().rev().find_map(|scope| scope.get(name))
    }

    fn resolve(&self, name: &str) -> BoundLabel {
        self.find(name).cloned().unwrap_or_else(|| BoundLabel { name: name.into(), scope: None })
    }

    pub(crate) fn enter_function(&mut self) -> usize {
        core::mem::replace(&mut self.floor, self.scopes.len())
    }

    pub(crate) fn exit_function(&mut self, outer_floor: usize) {
        debug_assert_eq!(self.scopes.len(), self.floor);
        self.floor = outer_floor;
    }
}

/// The kind of a [`BoundStmt`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BoundStmtKind {
    /// A local function's declaration (C# 7.0, 13.6.4): it runs nothing where it stands, and the
    /// lowering moves its body to the method it becomes, replacing this statement with nothing.
    LocalFunction(Box<crate::local_function::BoundLocalFunction>),
    /// A block; its own scope has already been applied (15.2).
    Block(Vec<BoundStmt>),
    /// The empty statement (15.3).
    Empty,
    /// A local-variable declaration (15.5.1).
    Local {
        /// The declared type, shared by every declarator.
        ty: TypeSymbol,
        /// The declared variables, with bound initializers.
        declarators: Vec<BoundDeclarator>,
    },
    /// An expression statement (15.6).
    Expression(BoundExpr),
    /// An `if` statement (15.7.1).
    If {
        /// The (boolean) condition.
        condition: BoundExpr,
        /// The then branch.
        then_branch: Box<BoundStmt>,
        /// The else branch, if any.
        else_branch: Option<Box<BoundStmt>>,
    },
    /// A `while` statement (15.8.1).
    While {
        /// The (boolean) condition.
        condition: BoundExpr,
        /// The loop body.
        body: Box<BoundStmt>,
    },
    /// A `return` statement (15.9.4).
    Return(Option<BoundExpr>),
    /// A value suspends the iterator. An absent value ends the iteration
    /// (ECMA-334 4th ed 15.14, The yield statement). The span locates
    /// the yielded expression, when present, for assignment diagnostics.
    Yield(Option<BoundExpr>, Span),
    /// A `do ... while` statement (15.8.2).
    DoWhile {
        /// The loop body.
        body: Box<BoundStmt>,
        /// The (boolean) condition tested after each iteration.
        condition: BoundExpr,
    },
    /// A loop with optional initialization, condition and iteration clauses
    /// (ECMA-334 2nd ed 15.8.3, The for statement).
    For {
        /// The initializer statements.
        initializer: Vec<BoundStmt>,
        /// The (boolean) loop condition, if any.
        condition: Option<BoundExpr>,
        /// The iterator statements. A null-conditional call can expand to a
        /// receiver declaration and an `if` (ECMA-334 6th ed 11.7.9, Null
        /// Conditional Invocation Expression).
        iterators: Vec<BoundStmt>,
        /// The loop body.
        body: Box<BoundStmt>,
    },
    /// A `foreach` statement over a single-dimension array (15.8.4); the iteration variable is in
    /// the body's scope. Every other collection binds as the enumerator pattern instead.
    ForEach {
        /// The iteration variable's name.
        name: Box<str>,
        /// The iteration variable's declared type.
        element_type: TypeSymbol,
        /// The collection iterated over.
        collection: BoundExpr,
        /// The conversion from the array's element type to the iteration variable's type, written
        /// over [`BoundExprKind::Temp`]`(0)` as the element just read; `None` when the two types are
        /// the same. It is the explicit conversion 15.8.4 applies: a cast that can throw
        /// `InvalidCastException`, a numeric conversion, or a user-defined operator.
        element_conversion: Option<Box<BoundExpr>>,
        /// The loop body.
        body: Box<BoundStmt>,
    },
    /// A `break` statement (15.9.1).
    Break,
    /// A `continue` statement (15.9.2).
    Continue,
    /// A `throw` statement (15.9.5), with the thrown expression if any.
    Throw(Option<BoundExpr>),
    /// A `switch` statement (15.7.2): the governing expression and the sections,
    /// each carrying its bound `case`/`default` labels and statements.
    Switch {
        /// The governing expression.
        expression: BoundExpr,
        /// The sections, in order.
        sections: Vec<BoundSwitchSection>,
        /// For a switch holding a PATTERN label (C# 7.0), the unspeakable local the governing
        /// value is spilled into, which every label's test reads by this name; `None` for a switch
        /// of constants, whose labels compare against a temporary the emitter reserves.
        subject: Option<Box<str>>,
    },
    /// A `try` statement (15.10).
    Try {
        /// The protected block.
        body: Box<BoundStmt>,
        /// The catch clauses.
        catches: Vec<BoundCatch>,
        /// The finally block, if any.
        finally: Option<Box<BoundStmt>>,
    },
    /// A `lock` statement (15.12).
    Lock {
        /// The object locked on.
        expression: BoundExpr,
        /// The guarded statement.
        body: Box<BoundStmt>,
    },
    /// A `using` statement (15.13); the resource declaration/expression is bound
    /// in the body's scope.
    Using {
        /// The resource acquisition, as bound statements.
        resource: Vec<BoundStmt>,
        /// The guarded statement.
        body: Box<BoundStmt>,
    },
    /// A `fixed` statement (unsafe, 15.7): `name` is bound to a pointer to the first
    /// element of the pinned `init` (an array/string of `element` type) for the body.
    Fixed {
        /// The pointer variable bound for the body.
        name: Box<str>,
        /// The pointed-to (and array element) type, for `ldelema` and the pointer width.
        element: TypeSymbol,
        /// The pinned source array/string.
        init: BoundExpr,
        /// The guarded statement.
        body: Box<BoundStmt>,
    },
    /// A `checked` block (15.11).
    Checked(Box<BoundStmt>),
    /// An `unchecked` block (15.11).
    Unchecked(Box<BoundStmt>),
    /// A labeled statement (15.4).
    Labeled {
        /// The label's identity within its declaration space.
        label: BoundLabel,
        /// The labeled statement.
        body: Box<BoundStmt>,
    },
    /// A `goto` statement (15.9.3), naming the label to branch to.
    Goto(BoundLabel),
    /// A case or default jump to the section at this index in the enclosing switch.
    GotoSwitch(usize),
    /// A statement form not yet bound, for recovery.
    Error,
}

/// A bound `switch` section (15.7.2): its labels and statements.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BoundSwitchSection {
    /// The `case`/`default` labels introducing the section.
    pub labels: Vec<BoundSwitchLabel>,
    /// Whether a case or default jump in this switch names a label of this section.
    pub has_incoming_jump: bool,
    /// The variables that the labels and guards introduce in this section's declaration space
    /// (ECMA-334 7th ed 7.3, Declarations).
    pub label_variables: BTreeSet<Box<str>>,
    /// The statements run when a label matches.
    pub statements: Vec<BoundStmt>,
}

/// A bound `switch` label (15.7.2): a case constant (an integral/char value as
/// `i64`) or the default.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BoundSwitchLabel {
    /// `case constant:` -- an integral/char/enum constant's value.
    Case(i64),
    /// `case "string":` -- a string constant (UTF-16), matched by value.
    CaseString(Box<[u16]>),
    /// `case null:` -- the null reference, matched against a `string` governing value.
    CaseNull,
    /// A label of a PATTERN switch (C# 7.0): the governing value's `test` -- `None` for a pattern
    /// that matches everything -- and the `when` guard, each a `bool`, run in that order. A
    /// constant label in such a switch is one of these too, a constant pattern.
    Pattern {
        /// The pattern's test of the switch's subject.
        test: Option<BoundExpr>,
        /// The `when` guard.
        guard: Option<BoundExpr>,
        /// The label as a fall-through diagnostic quotes it.
        text: Box<str>,
        /// Flow analysis uses this flag when this case and the preceding
        /// cases cover every input. Only absent and constant true guards
        /// count (ECMA-334 7th ed 13.8.3, The switch statement).
        catch_all: bool,
    },
    /// `default:`.
    Default,
}

/// Render a section label as the fall-through diagnostics quote it: `case 5:`,
/// `case "hi":`, `case null:` or `default:`.
///
/// A bound label retains its constant value rather than its source spelling, so
/// named constants and expressions render as their folded values.
fn switch_label_text(label: &BoundSwitchLabel) -> Box<str> {
    match label {
        BoundSwitchLabel::Case(value) => format!("case {value}:").into(),
        BoundSwitchLabel::CaseString(text) => {
            format!("case \"{}\":", String::from_utf16_lossy(text)).into()
        }
        BoundSwitchLabel::CaseNull => Box::from("case null:"),
        BoundSwitchLabel::Pattern { text, .. } => text.clone(),
        BoundSwitchLabel::Default => Box::from("default:"),
    }
}

/// A bound lambda's body (14.5.11).
///
/// **THE TWO ARMS ARE NOT INTERCHANGEABLE AT THE EMITTER EITHER.** An expression body's value IS
/// the return, so the synthesized method is `<expr>; ret`; a block body already contains its
/// `return` statements and is emitted as a body. Folding them into one would mean synthesizing a
/// `return` around an expression that may be `void` -- `() => Console.WriteLine(1)` converted to
/// `Action` has a body whose expression has no value to return.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BoundLambdaBody {
    /// `x => expr`.
    Expression(BoundExpr),
    /// `x => { statements }`.
    Block(BoundStmt),
}

/// A bound `catch` clause (15.10): the caught type, the bound exception variable
/// (in the handler's scope), and the handler body.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BoundCatch {
    /// The caught exception type, or `None` for a general `catch`.
    pub exception_type: Option<TypeSymbol>,
    /// The exception variable's name, if any.
    pub name: Option<Box<str>>,
    /// The exception filter's bound condition -- `catch (E e) when (cond)` -- else `None`. Bound in
    /// the SAME scope as the handler, so the exception variable is visible to it.
    pub filter: Option<BoundExpr>,
    /// The handler body.
    pub body: Box<BoundStmt>,
    /// The `catch (...)` clause header's span, for a debug build's sequence point on it
    /// (a breakpoint on the catch clause).
    pub span: Span,
}

/// One bound variable declarator (15.5.1).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BoundDeclarator {
    /// The variable's name.
    pub name: Box<str>,
    /// Where the name is written: where csc reports what is wrong with the variable itself, an
    /// unused local's warning among them. A local the compiler makes has the span of the
    /// construct that made it.
    pub name_span: Span,
    /// The bound initializer, if present.
    pub initializer: Option<BoundExpr>,
}

/// The names that the type of a tuple expression has: the ones its elements are written with, and from C# 7.1, the release
/// that introduced it, the ones that the other elements infer (ECMA-334 7th ed 12.8.6, Tuple expressions).
pub(crate) fn tuple_expression_names(
    elements: &[TupleElementExpr],
    version: LanguageVersion,
) -> Vec<Option<Box<str>>> {
    element_names(elements, (version >= LanguageVersion::CSharp7_1).then_some(version))
}

/// At C# 7.0, the names a tuple literal would infer at C# 7.1, which csc refuses to read by with CS8306; empty at
/// any other version. At C# 7.0 there is no inference for the edition to govern, so a name is one only if csc infers
/// it, which excludes the names its tuple members use; and only if it is not a position, which the edition decides
/// for every `Item` name at the levels it covers, since that is a rule of tuples and C# 7.0 has them.
pub(crate) fn tuple_literal_unavailable_names(expr: &Expr, version: LanguageVersion) -> Vec<Option<Box<str>>> {
    if version != LanguageVersion::CSharp7 {
        return Vec::new();
    }
    let by_csc = literal_tuple_names(expr, Some(LanguageVersion::CSharp8));
    let by_edition = literal_tuple_names(expr, Some(LanguageVersion::CSharp7_1));
    let written = literal_tuple_names(expr, None);
    let unavailable: Vec<Option<Box<str>>> = by_csc
        .into_iter()
        .enumerate()
        .map(|(index, name)| {
            name.filter(|name| {
                by_edition.get(index).is_some_and(|edition| edition.as_deref() == Some(&**name))
                    && written.get(index).is_none_or(Option::is_none)
            })
        })
        .collect();
    if unavailable.iter().any(Option::is_some) { unavailable } else { Vec::new() }
}

/// The names of a tuple literal's elements: each written name, and with `inference` the name each other element
/// infers under that version's rules; empty when there are none.
fn literal_tuple_names(expr: &Expr, inference: Option<LanguageVersion>) -> Vec<Option<Box<str>>> {
    match &expr.kind {
        ExprKind::Parenthesized(inner) => literal_tuple_names(inner, inference),
        ExprKind::Tuple { elements } => element_names(elements, inference),
        _ => Vec::new(),
    }
}

fn element_names(elements: &[TupleElementExpr], inference: Option<LanguageVersion>) -> Vec<Option<Box<str>>> {
    let mut counts = BTreeMap::new();
    let candidates: Vec<_> = elements
        .iter()
        .map(|element| {
            let name = match &element.name {
                Some(explicit) => Some(explicit.text.as_ref()),
                None if inference.is_some() => projected_tuple_name(&element.value),
                None => None,
            };
            if let Some(name) = name {
                *counts.entry(name).or_insert(0usize) += 1;
            }
            name
        })
        .collect();
    if counts.is_empty() {
        return Vec::new();
    }
    candidates
        .into_iter()
        .enumerate()
        .map(|(index, candidate)| {
            let name = candidate?;
            let explicit = elements[index].name.is_some();
            let inferred = inference.is_some_and(|version| can_infer_tuple_name(name, index + 1, version));
            (explicit || (counts[name] == 1 && inferred))
                .then(|| name.into())
        })
        .collect()
}

fn projected_tuple_name(mut expr: &Expr) -> Option<&str> {
    while let ExprKind::ConditionalAccess { access, .. } = &expr.kind {
        expr = access;
    }
    match &expr.kind {
        ExprKind::Name { name, .. } => Some(name),
        ExprKind::MemberAccess { name, .. } => Some(&name.text),
        _ => None,
    }
}

fn can_infer_tuple_name(name: &str, position: usize, version: LanguageVersion) -> bool {
    if version >= LanguageVersion::CSharp8
        && matches!(
            name,
            "Rest" | "CompareTo" | "Deconstruct" | "Equals" | "GetHashCode" | "ToString"
        )
    {
        return false;
    }
    let Some(digits) = name.strip_prefix("Item") else {
        return true;
    };
    if digits.is_empty() || digits.starts_with('0') || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return true;
    }
    if version >= LanguageVersion::CSharp8 && digits.parse::<i32>().is_err() {
        return true;
    }
    digits.parse::<usize>() == Ok(position)
}

/// Lowers a monitor on a reference to a single evaluation, Enter, and try/finally Exit.
/// The caller checks that `held` is a reference and gives nested guards distinct spans.
/// Enter precedes the try so a failed acquisition never executes Exit (ECMA-334 15.12).
pub fn lower_monitor(held: BoundExpr, bound_body: BoundStmt, span: Span) -> BoundStmtKind {
    let object_ty = TypeSymbol::Special(SpecialType::Object);
    let void_ty = TypeSymbol::Special(SpecialType::Void);
    let monitor: TypeSymbol = {
        let parts: alloc::vec::Vec<Box<str>> =
            alloc::vec!["System".into(), "Threading".into(), "Monitor".into()];
        TypeSymbol::Named(parts.into_boxed_slice())
    };
    let lock_obj: Box<str> = format!("<lock>{}", span.start).into();
    let monitor_call = |name: &str| BoundStmt {
        kind: BoundStmtKind::Expression(BoundExpr {
            kind: BoundExprKind::Call {
                callee: Box::new(BoundExpr {
                    kind: BoundExprKind::MethodGroup {
                        receiver_is_explicit: false,
                        receiver: Box::new(BoundExpr {
                            kind: BoundExprKind::TypeReference(monitor.clone()),
                            ty: monitor.clone(),
                        }),
                        name: name.into(),
                    },
                    ty: TypeSymbol::Error,
                }),
                arguments: alloc::vec![BoundExpr {
                    kind: BoundExprKind::Local(lock_obj.clone()),
                    ty: object_ty.clone(),
                }],
                method: Some(MethodReference {
                    declaring_type: monitor.clone(),
                    name: name.into(),
                    parameters: alloc::vec![object_ty.clone()],
                    return_type: void_ty.clone(),
                    is_static: true,
                    is_vararg: false,
                    instantiation: None,
                    declaring_instantiation: None,
                }),
            },
            ty: void_ty.clone(),
        }),
        span,
    };
    let lock_decl = BoundStmt {
        kind: BoundStmtKind::Local {
            ty: object_ty.clone(),
            declarators: alloc::vec![BoundDeclarator {
                name: lock_obj.clone(),
                name_span: span,
                initializer: Some(held),
            }],
        },
        span,
    };
    let guarded = BoundStmt {
        kind: BoundStmtKind::Try {
            body: Box::new(bound_body),
            catches: Vec::new(),
            finally: Some(Box::new(BoundStmt {
                kind: BoundStmtKind::Block(alloc::vec![monitor_call("Exit")]),
                span: Span::HIDDEN,
            })),
        },
        span,
    };
    BoundStmtKind::Block(alloc::vec![lock_decl, monitor_call("Enter"), guarded])
}

impl Binder {
    /// Binds a statement (ECMA-334 2nd ed 15, 4th ed 15, C# 3.0 spec, 8,
    /// C# 4.0 spec, 8, ECMA-334 5th ed 13, 6th ed 12, and 7th ed 13).
    pub fn bind_statement(&mut self, stmt: &Stmt) -> BoundStmt {
        if let Some(bound) = self.bind_statement_spaces(stmt) { return bound; }
        let kind = match &stmt.kind {
            StmtKind::Block(statements) => {
                self.label_scopes.enter_block(statements);
                self.enter_scope_at(stmt.span);
                self.declare_local_functions(statements);
                let contexts = self.take_body_statement_contexts();
                let initializers = self.take_body_initializer_statements();
                let bound = statements
                    .iter()
                    .enumerate()
                    .map(|(index, s)| {
                        let context =
                            contexts.iter().find(|context| context.statements.contains(&index));
                        let bind = |binder: &mut Binder| match context {
                            Some(context) => binder.bind_statement_in_file_context(context, s),
                            None => binder.bind_statement(s),
                        };
                        if index < initializers {
                            self.with_method_locals_hidden(bind)
                        } else {
                            bind(self)
                        }
                    })
                    .collect();
                self.exit_scope();
                self.label_scopes.exit();
                BoundStmtKind::Block(bound)
            }
            StmtKind::Empty => BoundStmtKind::Empty,
            StmtKind::Expression(expr) => {
                // A method's expression body that is a throw expression, `void M() => throw e;`,
                // which only the parser builds, is the throw statement it means. Through C# 7.3 the
                // body of a method whose effective return type is void shall be a statement
                // expression (ECMA-334 7th ed 15.6.11, Method body), and a throw expression is not
                // one (13.7, Expression statements).
                if let ExprKind::Throw(operand) = &expr.kind {
                    if self.language_version() < LanguageVersion::CSharp8 && self.method_returns_effectively_void() {
                        self.report(Diagnostic::new(DiagnosticKind::IllegalStatementExpression, expr.span));
                    }
                    let bound = self.bind_thrown_value(operand);
                    self.check_thrown_operand(&bound, operand.span);
                    return BoundStmt { kind: BoundStmtKind::Throw(Some(bound)), span: stmt.span };
                }
                // A member's expression body is an expression, so from C# 8 a deconstruction there declares nothing.
                if self.language_version() >= LanguageVersion::CSharp8
                    && Self::is_deconstruction_body(stmt.span, expr)
                    && let Some(kind) = self.bind_unused_deconstruction(expr)
                {
                    return BoundStmt { kind, span: stmt.span };
                }
                if let Some(kind) = self.bind_deconstruction_statement(expr) {
                    return BoundStmt { kind, span: stmt.span };
                }
                if let Some(kind) = self.bind_conditional_access_statement(expr) {
                    return BoundStmt { kind, span: stmt.span };
                }
                let assigned = match &expr.kind {
                    ExprKind::Assignment {
                        operator: AssignmentOperator::Assign,
                        value,
                        ..
                    } => Some(&**value),
                    _ => None,
                };
                self.with_csharp73_stackallocs(assigned, |binder| binder.bind_statement_expression(expr))
            }
            StmtKind::LocalDeclaration {
                ty,
                declarators,
                is_const,
            } => {
                if let Some(name) = crate::program::restricted_array_element(self, ty) {
                    self.report(Diagnostic::new(
                        DiagnosticKind::RestrictedTypeArrayElement { ty: name },
                        ty.span,
                    ));
                }
                if *is_const {
                    if let Some(spans) = &mut self.constant_declaration_spans {
                        spans.insert(stmt.span);
                    }
                    self.bind_const_local(ty, declarators)
                } else {
                    let local = self.bind_local(ty, declarators);
                    if let BoundStmtKind::Local { ty: declared, .. } = &local {
                        self.check_static_local(ty, declared);
                    }
                    local
                }
            }
            StmtKind::If {
                condition,
                then_branch,
                else_branch,
            } => {
                let condition = self.bind_condition(condition);
                let then_branch = Box::new(self.bind_statement(then_branch));
                let else_branch = else_branch
                    .as_ref()
                    .map(|branch| Box::new(self.bind_statement(branch)));
                BoundStmtKind::If {
                    condition,
                    then_branch,
                    else_branch,
                }
            }
            StmtKind::While { condition, body } => self.with_loop_scope(Some(stmt.span), |binder| {
                let condition = binder.bind_loop_condition(condition);
                let body = binder.bind_loop_body(body);
                BoundStmtKind::While { condition, body }
            }),
            StmtKind::YieldReturn(value) => self.bind_yield(Some(value), stmt.span),
            StmtKind::YieldBreak => self.bind_yield(None, stmt.span),
            // `async Task M() => e;` means `{ e; }` (ECMA-334 7th ed 15.6.11, Method body).
            StmtKind::Return(Some(expression)) if self.is_async_task_expression_body(stmt, expression) => {
                return self.bind_statement(&Stmt::new(StmtKind::Expression(expression.clone()), stmt.span));
            }
            StmtKind::Return(value) => {
                let value_syntax = value.as_ref();
                let expected = self.current_return_type();
                let before_value = self.diagnostic_count();
                let value = value.as_ref().map(|expr| {
                    // A void method or delegate forbids the expression itself
                    // (ECMA-334 4th ed 15.9.4, The return statement, and 13.5,
                    // Anonymous method conversions). Keep the operand for the
                    // return check without trying to convert it to void.
                    if expected.as_ref().is_some_and(TypeSymbol::is_void)
                        && crate::bound::anonymous_method(expr).is_some()
                    {
                        return BoundExpr {
                            kind: BoundExprKind::Error,
                            ty: TypeSymbol::Named([Box::from("anonymous method")].into()),
                        };
                    }
                    match expected
                        .as_ref()
                        .and_then(|target| self.bind_target_typed(expr, target))
                    {
                        Some(bound) => bound,
                        None => self.bind_expression(expr),
                    }
                });
                self.check_returned_capture_error(value_syntax, before_value);
                // Check the lifetime of a reference only after its operand binds successfully.
                let valid_value_syntax = value_syntax.filter(|_| !self.errors_since(before_value));
                if self.return_leaves_finally() {
                    self.report(Diagnostic::new(
                        DiagnosticKind::ControlLeavesFinally,
                        stmt.span,
                    ));
                }
                self.with_delegate_conversion_span(stmt.span, value_syntax, |binder| {
                    binder.check_return(value.as_ref(), valid_value_syntax, stmt.span)
                });
                let value = value.map(|v| self.convert_to_return_type(v));
                if let (Some(bound), Some(written)) = (&value, value_syntax) {
                    self.check_stack_escape(bound, written);
                }
                BoundStmtKind::Return(value)
            }
            StmtKind::DoWhile { body, condition } => self.with_loop_scope(Some(stmt.span), |binder| {
                let body = binder.with_do_condition_names(condition, |b| b.bind_loop_body(body));
                let condition = binder.bind_loop_condition(condition);
                BoundStmtKind::DoWhile { body, condition }
            }),
            StmtKind::For {
                initializer,
                condition,
                iterators,
                body,
            } => self.bind_for(stmt.span, initializer.as_ref(), condition.as_ref(), iterators, body),
            StmtKind::ForEachDeconstruction {
                var_span,
                targets,
                targets_span,
                collection,
                body,
            } => self.bind_foreach_deconstruction(*var_span, targets, *targets_span, collection, body, stmt.span),
            StmtKind::ForEach { ty, .. } if matches!(ty.kind, TypeRefKind::ByRef { .. }) => self.bind_reference_foreach(stmt),
            StmtKind::ForEach {
                ty,
                name,
                name_span,
                collection,
                body,
            } => {
                let collection_span = collection.span;
                let collection = self.bind_statement_operand(collection, || DiagnosticKind::ForEachAnonymousMethod);
                let element_type = if self.is_implicitly_typed(ty) {
                    self.gate_feature(Feature::ImplicitlyTypedLocalVariable, ty.span);
                    self.for_each_inferred_element_type(&collection, ty.span)
                } else {
                    let declared = self.resolve_type_ref(ty);
                    if self.language_version() < LanguageVersion::CSharp8 {
                        self.check_static_local(ty, &declared);
                    }
                    declared
                };
                self.gate_async_ref_struct(&element_type, ty.span);
                // ECMA-334 2nd ed 15.8.4 uses System.Array's object-valued enumerator;
                // 4th ed 15.8.4 uses the array's element type. From C# 2 on, this lowering
                // uses indexed loads for single-dimensional arrays. Both editions 15.8.4 require
                // increasing indices, rightmost first, and define the non-array enumerator
                // pattern used by the other path.
                let single_dimension_array =
                    matches!(collection.ty, TypeSymbol::Array { rank: 1, .. })
                        && !self.language_version().array_foreach_uses_object_current();
                let enumerable = if single_dimension_array {
                    None
                } else {
                    self.bind_for_each_enumerable(
                        ty.span,
                        stmt.span,
                        &element_type,
                        name,
                        *name_span,
                        collection.clone(),
                        collection_span,
                        body,
                    )
                };
                if let Some(desugared) = enumerable {
                    desugared
                } else {
                    if !single_dimension_array
                        && !collection.ty.is_error()
                        && !matches!(collection.ty, TypeSymbol::Array { .. })
                    {
                        // From C# 9 an extension method can answer the collection's `GetEnumerator`
                        // (C# 9.0 proposal, Extension GetEnumerator support for foreach loops), and
                        // this build looks for an instance method only: such a loop is refused by
                        // name, or below C# 9 draws the version's own error, as csc reports it.
                        if self.extension_answers(&collection, "GetEnumerator", collection_span) {
                            self.gate_feature(Feature::ExtensionGetEnumerator, collection_span);
                        } else {
                            // The call of an extension method that does not suit fails with its own error as well.
                            self.report_unsuitable_extension(
                                &collection, "GetEnumerator", collection_span, collection_span,
                            );
                            self.report(Diagnostic::new(
                                DiagnosticKind::ForEachNotEnumerable {
                                    ty: format!("{}", collection.ty).into(),
                                },
                                collection_span,
                            ));
                        }
                    }
                    let before_conversion = self.diagnostic_count();
                    let element_conversion = match &collection.ty {
                        TypeSymbol::Array { element, .. }
                            if **element != element_type
                                && !element.is_error()
                                && !element_type.is_error() =>
                        {
                            let current = BoundExpr {
                                kind: BoundExprKind::Temp(0),
                                ty: (**element).clone(),
                            };
                            Some(Box::new(self.foreach_element_value(current, &element_type, stmt.span)))
                        }
                        _ => None,
                    };
                    // At ISO-2 and C# 3 -- ISO-1 reads every array through the enumerator above --
                    // the expansion converts the enumerator's `Current`, an object, to the array's
                    // element type before the iteration variable's, `(V)(T)e.Current` (ECMA-334 4th
                    // ed 15.8.4, The foreach statement), and no conversion takes object to a
                    // pointer type (4th ed 27.2, Pointer types): so over an array of pointers that
                    // conversion is CS0030, once the element converts to the variable. The indexed
                    // reading here never forms `Current`, so the refusal is made here. From C# 4
                    // such a foreach reads each element itself (C# 4.0 spec 18.4.1, Pointer
                    // arrays).
                    if let TypeSymbol::Array { element, .. } = &collection.ty
                        && single_dimension_array
                        && matches!(**element, TypeSymbol::Pointer(_))
                        && !self.language_version().foreach_reads_pointer_array_elements()
                        && !self.diagnostics()[before_conversion..].iter().any(|diagnostic| {
                            diagnostic.severity() == lamella_syntax::diagnostic::Severity::Error
                        })
                    {
                        self.report(Diagnostic::new(
                            DiagnosticKind::CannotCast {
                                from: format!("{}", TypeSymbol::Special(SpecialType::Object)).into(),
                                to: format!("{element}").into(),
                            },
                            stmt.span,
                        ));
                    }
                    self.enter_scope_at(stmt.span);
                    self.check_variable_name_available(name, *name_span);
                    self.declare_iteration_variable(name, element_type.clone());
                    self.enter_loop();
                    let body = Box::new(self.bind_statement(body));
                    self.exit_loop();
                    self.exit_scope();
                    BoundStmtKind::ForEach {
                        name: name.clone(),
                        element_type,
                        collection,
                        element_conversion,
                        body,
                    }
                }
            }
            StmtKind::Break => {
                if !self.in_loop_or_switch() {
                    self.report(Diagnostic::new(DiagnosticKind::NoEnclosingLoop, stmt.span));
                } else if self.jump_leaves_anonymous_method(false) {
                    self.report(Diagnostic::new(DiagnosticKind::ControlLeavesAnonymousMethod, stmt.span));
                } else if self.jump_leaves_finally() {
                    self.report(Diagnostic::new(
                        DiagnosticKind::ControlLeavesFinally,
                        stmt.span,
                    ));
                }
                BoundStmtKind::Break
            }
            StmtKind::Continue => {
                if !self.in_loop() {
                    self.report(Diagnostic::new(DiagnosticKind::NoEnclosingLoop, stmt.span));
                } else if self.jump_leaves_anonymous_method(true) {
                    self.report(Diagnostic::new(DiagnosticKind::ControlLeavesAnonymousMethod, stmt.span));
                } else if self.jump_leaves_finally() {
                    self.report(Diagnostic::new(
                        DiagnosticKind::ControlLeavesFinally,
                        stmt.span,
                    ));
                }
                BoundStmtKind::Continue
            }
            StmtKind::Throw(value) => {
                let bound = value.as_ref().map(|expr| self.bind_thrown_value(expr));
                if value.is_none() && !self.in_catch() {
                    self.report(Diagnostic::new(
                        DiagnosticKind::RethrowOutsideCatch,
                        stmt.span,
                    ));
                }
                if let (Some(operand), Some(expr)) = (&bound, value.as_ref()) {
                    self.check_thrown_operand(operand, expr.span);
                }
                BoundStmtKind::Throw(bound)
            }
            StmtKind::Switch {
                expression,
                sections,
            } if self.untyped_switch_expression(expression).is_none()
                && let Some(patterns) = self.classify_pattern_switch(sections) =>
            {
                self.bind_pattern_switch(stmt.span, PatternSwitchInput::Expression(expression), &patterns)
            }
            StmtKind::Switch {
                expression,
                sections,
            } => {
                let switch_span = expression.span;
                let expression = match self.untyped_switch_expression(expression) {
                    Some(found) => {
                        self.report(Diagnostic::new(
                            DiagnosticKind::SwitchExpressionNotValue { found: found.into() },
                            switch_span,
                        ));
                        crate::bound::error_expr()
                    }
                    None => {
                        let bound = self.bind_expression(expression);
                        self.refuse_method_group_switch(bound, switch_span)
                    }
                };
                let (expression, use_tests) = self.coerce_switch_governing(expression, switch_span);
                let can_govern = self.is_switch_governing_type(&expression.ty);
                // In C# 1 the version error takes precedence. C# 2 and 3 use
                // the original list of governing types, which excludes bool
                // (ECMA-334 2nd ed 15.7.2, The switch statement).
                if matches!(expression.ty, TypeSymbol::Special(SpecialType::Boolean))
                    && !self.language_version().supports(Feature::SwitchOnBool)
                {
                    self.gate_feature(Feature::SwitchOnBool, switch_span);
                } else if !expression.ty.is_error()
                    && !use_tests
                    && !can_govern
                    && (!self.language_version().supports(Feature::PatternCaseLabel)
                        || sections.iter().any(|section| {
                            section.labels.iter().any(|label| matches!(label, SwitchLabel::Case(_)))
                        }))
                {
                    // From C# 7 the expression's own type can govern when no unique
                    // conversion applies (ECMA-334 7th ed 13.8.3, The switch statement).
                    // A switch with only a default label needs no comparison.
                    if self.uses_constant_patterns(&expression.ty) {
                        let input = PatternSwitchInput::Governing(switch_span, expression);
                        return BoundStmt {
                            kind: self.bind_pattern_switch(stmt.span, input, sections),
                            span: stmt.span,
                        };
                    }
                    self.report(Diagnostic::new(
                        DiagnosticKind::SwitchGoverningType,
                        switch_span,
                    ));
                }
                self.enter_scope_at(stmt.span);
                self.declare_switch_local_functions(sections);
                let outer_switch = self.enter_switch(expression.ty.clone(), sections);
                // Keep the whole nullable value so a null input cannot match
                // the underlying type's zero (C# 4.0 spec, 8.7.2, The switch statement).
                let underlying = crate::conversion::nullable_underlying(&expression.ty);
                let subject: Option<Box<str>> =
                    (use_tests || (can_govern && underlying.is_some()))
                        .then(|| format!("<switch>{}", stmt.span.start).into());
                let case_type = match underlying.unwrap_or(&expression.ty) {
                    TypeSymbol::Special(special) => Some(*special),
                    ty => self.integral_constant_type(ty),
                };
                let mut bound_sections = Vec::with_capacity(sections.len());
                let mut invalid_last_labels = BTreeSet::new();
                for (index, section) in sections.iter().enumerate() {
                    let mut labels = Vec::with_capacity(section.labels.len());
                    let mut last_label_is_invalid = false;
                    for label in &section.labels {
                        let bound = self.bind_switch_label(label, &expression.ty);
                        last_label_is_invalid = bound.is_none();
                        let Some((bound, constant)) = bound else {
                            continue;
                        };
                        let duplicate = match &bound {
                            BoundSwitchLabel::Case(value)
                                if !self.label_scopes.declare_switch_target(SwitchTarget::integer(*value, case_type), index) => {
                                Some(format!("case {value}").into())
                            }
                            BoundSwitchLabel::CaseString(text)
                                if !self.label_scopes.declare_switch_target(SwitchTarget::String(text.clone()), index) => {
                                Some(Box::<str>::from("a duplicate string case"))
                            }
                            BoundSwitchLabel::CaseNull
                                if !self.label_scopes.declare_switch_target(SwitchTarget::Null, index) => {
                                Some(Box::<str>::from("case null"))
                            }
                            BoundSwitchLabel::Default
                                if !self.label_scopes.declare_switch_target(SwitchTarget::Default, index) => {
                                Some(Box::<str>::from("default"))
                            }
                            _ => None,
                        };
                        if let Some(text) = duplicate {
                            let span = match label {
                                SwitchLabel::Case(expr) => expr.span,
                                SwitchLabel::Pattern { span, .. } => *span,
                                SwitchLabel::Default => section_anchor(section, switch_span),
                            };
                            self.report(Diagnostic::new(
                                DiagnosticKind::DuplicateCaseLabel { label: text },
                                span,
                            ));
                        }
                        // Keep duplicate detection and jump resolution on the constant
                        // value. Only the run-time comparison needs the stored subject.
                        if let (Some(name), Some(value), SwitchLabel::Case(expr)) = (&subject, constant, label) {
                            let input = BoundExpr {
                                kind: BoundExprKind::Local(name.clone()),
                                ty: expression.ty.clone(),
                            };
                            labels.push(BoundSwitchLabel::Pattern {
                                test: Some(self.switch_case_test(input, value, expr.span)),
                                guard: None,
                                text: switch_label_text(&bound),
                                catch_all: false,
                            });
                        } else {
                            labels.push(bound);
                        }
                    }
                    let statements: Vec<BoundStmt> = section
                        .statements
                        .iter()
                        .map(|statement| self.bind_statement(statement))
                        .collect();
                    if last_label_is_invalid {
                        invalid_last_labels.insert(index);
                    }
                    bound_sections.push(BoundSwitchSection {
                        labels,
                        label_variables: BTreeSet::new(),
                        has_incoming_jump: false,
                        statements,
                    });
                }
                self.finish_switch(
                    outer_switch,
                    sections,
                    &mut bound_sections,
                    switch_span,
                    &invalid_last_labels,
                );
                self.exit_scope();
                BoundStmtKind::Switch {
                    expression,
                    sections: bound_sections,
                    subject,
                }
            }
            StmtKind::Try {
                body,
                catches,
                finally_block,
            } => BoundStmtKind::Try {
                body: {
                    let outer = self.enter_iterator_try(!catches.is_empty());
                    let bound = Box::new(self.bind_statement(body));
                    self.exit_iterator_try(outer);
                    bound
                },
                catches: {
                    if let Some(index) = catches
                        .iter()
                        .position(|catch| catch.exception_type.is_none() && catch.filter.is_none())
                    {
                        for later in &catches[index + 1..] {
                            self.report(Diagnostic::new(
                                DiagnosticKind::CatchAfterGeneralCatch,
                                later.span,
                            ));
                        }
                    }
                    let mut earlier_types = Vec::new();
                    catches.iter().map(|catch| self.bind_catch(catch, &mut earlier_types)).collect()
                },
                finally: finally_block.as_ref().map(|block| {
                    self.enter_finally();
                    let bound = Box::new(self.bind_statement(block));
                    self.exit_finally();
                    bound
                }),
            },
            StmtKind::Lock { expression, body } => self.bind_lock(expression, body),
            StmtKind::Using {
                resource,
                body,
                declaration,
            } => self.bind_using(stmt.span, resource, body, *declaration),
            StmtKind::LocalFunction(function) => self.bind_local_function(function, stmt.span),
            StmtKind::Fixed {
                ty,
                name,
                init,
                body,
            } => self.bind_fixed(stmt.span, ty, name, init, body),
            StmtKind::Checked(inner) => {
                let saved_checked = self.checked_context;
                let saved_unchecked = self.unchecked_context;
                self.checked_context = true;
                self.unchecked_context = false;
                let bound = self.bind_statement(inner);
                self.checked_context = saved_checked;
                self.unchecked_context = saved_unchecked;
                BoundStmtKind::Checked(Box::new(bound))
            }
            StmtKind::Unchecked(inner) => {
                let saved_checked = self.checked_context;
                let saved_unchecked = self.unchecked_context;
                self.checked_context = false;
                self.unchecked_context = true;
                let bound = self.bind_statement(inner);
                self.checked_context = saved_checked;
                self.unchecked_context = saved_unchecked;
                BoundStmtKind::Unchecked(Box::new(bound))
            }
            StmtKind::Labeled { label, statement } => {
                self.record_anonymous_label(label);
                if self.label_scopes.conflicts_with_enclosing_label(label) {
                    self.report(Diagnostic::new(
                        DiagnosticKind::EnclosingLabelConflict { label: label.clone() },
                        stmt.span,
                    ));
                }
                BoundStmtKind::Labeled {
                    label: self.label_scopes.resolve(label),
                    body: Box::new(self.bind_statement(statement)),
                }
            }
            StmtKind::Goto(lamella_syntax::ast::GotoTarget::Label(name)) => {
                let target = self.label_scopes.resolve(name);
                if target.scope.is_none() && !self.label_scopes.conflicts_with_enclosing_label(name) {
                    self.record_unresolved_goto(stmt.span, name.span);
                }
                if target.scope.is_some_and(|scope| scope < self.first_finally_label_scope()) {
                    self.report(goto_leaves_finally(stmt.span));
                }
                BoundStmtKind::Goto(target)
            }
            StmtKind::Goto(
                lamella_syntax::ast::GotoTarget::Case(_) | lamella_syntax::ast::GotoTarget::Default,
            )
                if self.switch_governing_type().is_none() =>
            {
                self.report(Diagnostic::new(DiagnosticKind::GotoCaseOutsideSwitch, stmt.span));
                BoundStmtKind::Error
            }
            StmtKind::Goto(lamella_syntax::ast::GotoTarget::Case(expr)) => {
                let before = self.diagnostic_count();
                let bound = self.bind_expression(expr);
                self.record_case_label_uses(&bound);
                match self.required_constant(expr, &bound) {
                    Some(literal) => {
                        let source = bound.ty.clone();
                        let value = self.convert_goto_case_constant(bound, literal, expr.span, stmt.span);
                        if let Some(value) = value {
                            let target = self.switch_constant_target(&source, value);
                            self.label_scopes.switch_jump(target, stmt.span, self.first_finally_label_scope())
                        } else {
                            BoundStmtKind::Error
                        }
                    }
                    None => {
                        let (kind, span) =
                            if self.is_unresolved_constant_expression(&bound)
                                || self.diagnostics()[before..].iter().any(|diagnostic| {
                                    diagnostic.severity() == lamella_syntax::diagnostic::Severity::Error
                                })
                            {
                                (
                                    DiagnosticKind::UndefinedLabel { label: "case :".into() },
                                    stmt.span,
                                )
                            } else {
                                (DiagnosticKind::ConstantExpected, expr.span)
                            };
                        self.report(Diagnostic::new(kind, span));
                        BoundStmtKind::Error
                    }
                }
            }
            StmtKind::Goto(lamella_syntax::ast::GotoTarget::Default) => {
                self.label_scopes.switch_jump(SwitchTarget::Default, stmt.span, self.first_finally_label_scope())
            }
            StmtKind::Error => BoundStmtKind::Error,
        };
        BoundStmt {
            kind,
            span: stmt.span,
        }
    }

    /// Resolves forward jumps before checking section endpoints. A reachable endpoint is an
    /// error (ECMA-334 2nd ed 15.7.2, The switch statement). During error recovery, flow
    /// analysis continues past a jump whose target could not be found.
    fn finish_switch(
        &mut self,
        outer: Option<TypeSymbol>,
        syntax: &[SwitchSection],
        sections: &mut [BoundSwitchSection],
        switch_span: Span,
        invalid_last_labels: &BTreeSet<usize>,
    ) {
        self.exit_switch(outer, sections);
        for (index, section) in sections.iter().enumerate() {
            if section.statements.is_empty()
                || !crate::flow::switch_section_completes(&section.statements, self.model())
            {
                continue;
            }
            let label = section.labels.last()
                .filter(|_| !invalid_last_labels.contains(&index))
                .map(switch_label_text)
                .unwrap_or_else(|| Box::from("case <invalid>:"));
            let kind = if index + 1 == sections.len() {
                DiagnosticKind::SwitchFallOutFinal { label }
            } else {
                DiagnosticKind::SwitchFallThrough { label }
            };
            self.report(Diagnostic::new(kind, section_anchor(&syntax[index], switch_span)));
        }
    }

    /// Binds a `switch` label: a `case` constant to its value, or `default`.
    /// Duplicate case values are errors (ECMA-334 2nd ed 15.7.2; 4th ed 15.7.2).
    /// For recovery, this binder gives invalid labels no value and excludes them
    /// from duplicate checks.
    fn bind_switch_label(
        &mut self,
        label: &SwitchLabel,
        governing: &TypeSymbol,
    ) -> Option<(BoundSwitchLabel, Option<BoundExpr>)> {
        match label {
            SwitchLabel::Default => Some((BoundSwitchLabel::Default, None)),
            SwitchLabel::Pattern { .. } => None,
            SwitchLabel::Case(expr) if crate::bound::is_default_literal(expr) => {
                self.report(Diagnostic::new(DiagnosticKind::DefaultLiteralPattern, expr.span));
                None
            }
            SwitchLabel::Case(expr) => {
                let before = self.diagnostic_count();
                let bound = self.bind_expression(expr);
                self.record_case_label_uses(&bound);
                let unresolved = self.is_unresolved_constant_expression(&bound);
                if !unresolved || crate::bound::constant_narrowing_target(&bound.ty, governing).is_none() {
                    self.check_assignable(&bound, governing, expr.span);
                }
                if unresolved
                    || self.diagnostics()[before..].iter().any(|diagnostic| {
                        diagnostic.severity() == lamella_syntax::diagnostic::Severity::Error
                    })
                {
                    return None;
                }
                let label = match self.required_constant(expr, &bound) {
                    Some(Literal::String(text)) => Some(BoundSwitchLabel::CaseString(text)),
                    Some(Literal::Null) => Some(BoundSwitchLabel::CaseNull),
                    Some(literal) => match crate::bound::literal_int_value(&literal) {
                        Some(value) => Some(BoundSwitchLabel::Case(value)),
                        None => {
                            self.report_non_constant_case(governing, expr.span);
                            None
                        }
                    },
                    None => {
                        self.report_non_constant_case(governing, expr.span);
                        None
                    }
                }?;
                Some((label, Some(bound)))
            }
        }
    }

    /// Whether `ty` can be PROVEN not to derive from `System.<name>` -- the same conservative walk
    /// [`Self::is_provably_not_exception`] makes, generalized so the attribute rule can reuse it.
    /// A chain that leaves this compilation answers false ("cannot prove"), so an unresolvable
    /// base never manufactures a diagnostic.
    pub(crate) fn is_provably_not_derived_from_system(&self, ty: &TypeSymbol, name: &str) -> bool {
        let Some(info) = self.model().get_by_symbol(ty) else {
            return false;
        };
        if info.kind != crate::symbols::TypeKind::Class {
            return true;
        }
        for link in self.model().base_class_chain(ty) {
            let Some(current) = link.info else {
                return false;
            };
            if &*current.namespace == "System" && &*current.name == name {
                return false;
            }
            if matches!(current.base, None | Some(TypeSymbol::Special(_))) {
                return true;
            }
        }
        false
    }

    /// Checks the type of the thrown value. ECMA-334 2nd ed 15.9.5 and ECMA-334 4th ed
    /// 15.9.5 require an exception type. The fourth edition also permits a type
    /// parameter whose effective base class is an exception type. C# 3.0 spec, 8.9.5
    /// and C# 4.0 spec, 8.9.5 retain that rule.
    ///
    /// ECMA-334 5th ed 13.10.6, ECMA-334 6th ed 12.10.6 and ECMA-334 7th ed 13.10.6
    /// permit an implicit conversion to `System.Exception`. For an invalid operand,
    /// C# 8 and later use the diagnostic for assignment to that type.
    pub(crate) fn check_thrown_operand(&mut self, operand: &BoundExpr, span: Span) {
        let assignment_diagnostic = self.language_version() >= LanguageVersion::CSharp8;
        if let BoundExprKind::TypeReference(ty) = &operand.kind {
            self.report(Diagnostic::new(
                DiagnosticKind::TypeUsedAsValue {
                    type_name: format!("{ty}").into(),
                },
                span,
            ));
            if !assignment_diagnostic {
                self.report(Diagnostic::new(
                    DiagnosticKind::CaughtTypeMustBeException,
                    span,
                ));
            }
            return;
        }
        let exception = TypeSymbol::Named([Box::from("System"), Box::from("Exception")].into());
        let model_has_exception = self.model().get_by_symbol(&exception).is_some();
        if assignment_diagnostic && model_has_exception {
            if matches!(operand.kind, BoundExprKind::MethodGroup { .. }) || !operand.ty.is_error() {
                self.check_assignable(operand, &exception, span);
            }
            return;
        }
        if matches!(operand.kind, BoundExprKind::MethodGroup { .. }) {
            self.report(Diagnostic::new(
                DiagnosticKind::CaughtTypeMustBeException,
                span,
            ));
            return;
        }
        if operand.ty.is_error() {
            return;
        }
        let not_an_exception = if !model_has_exception {
            self.is_provably_not_exception(&operand.ty)
        } else if self.language_version() < LanguageVersion::CSharp5 {
            !self.builtin_implicit_conversion(&operand.ty, &exception)
        } else {
            !self.assignable(operand, &exception)
        };
        if not_an_exception {
            self.report(Diagnostic::new(
                DiagnosticKind::CaughtTypeMustBeException,
                span,
            ));
        }
    }

    /// Whether `ty` can be PROVEN not to derive from `System.Exception`.
    ///
    /// A `catch` clause naming such a TYPE is `CS0155`, and at the rung Lamella compiles so is a
    /// `throw` of such a VALUE -- one code for both, which is why one predicate serves both. This
    /// walk answers for a `throw` only as [`Self::check_thrown_operand`]'s fallback, for a
    /// compilation whose corlib declares no `System.Exception` to test assignability against.
    ///
    /// Conservative in ONE direction. An unresolved type, or a class whose base chain leaves
    /// this compilation, answers false, so an exception type we cannot see is never falsely
    /// flagged; the cost is missing it. A primitive, `string` or `object` is decided outright
    /// -- `object` is `Exception`'s BASE, not its descendant -- and a struct, enum, interface
    /// or delegate cannot derive from a class at all.
    pub(crate) fn is_provably_not_exception(&self, ty: &TypeSymbol) -> bool {
        if let Some(constraints) = self.constraints_of_type_parameter(ty) {
            // The effective base class determines whether a type parameter can name an
            // exception (ECMA-334 4th ed 15.10, The try statement, and 15.9.5, The throw
            // statement). Folding System.Object lets the check work without a class library.
            return constraints.value_type
                || self.is_provably_not_exception(&self.lookup_type_of(ty).fold_builtin());
        }
        match ty {
            TypeSymbol::Error => return false,
            TypeSymbol::Special(SpecialType::Null) => return false,
            TypeSymbol::Special(_) => return true,
            _ => {}
        }
        let Some(info) = self.model().get_by_symbol(ty) else {
            return false;
        };
        if info.kind != crate::symbols::TypeKind::Class {
            return true;
        }
        for link in self.model().base_class_chain(ty) {
            let Some(current) = link.info else {
                return false;
            };
            if &*current.namespace == "System" && &*current.name == "Exception" {
                return false;
            }
            if matches!(current.base, None | Some(TypeSymbol::Special(_))) {
                return true;
            }
        }
        false
    }

    fn bind_catch(&mut self, catch: &CatchClause, earlier_types: &mut Vec<TypeSymbol>) -> BoundCatch {
        let scope_span = catch.span;
        let exception_type = catch
            .exception_type
            .as_ref()
            .map(|ty| self.resolve_type_ref(ty));
        if let (Some(resolved), Some(written)) = (&exception_type, &catch.exception_type) {
            if self.is_provably_not_exception(resolved) {
                self.report(Diagnostic::new(
                    DiagnosticKind::CaughtTypeMustBeException,
                    written.span,
                ));
            } else if !resolved.is_error() {
                // An earlier handler covers its own exception type and every derived type
                // (ECMA-334 2nd ed 15.10, The try statement). A filter can decline an exception,
                // leaving it for a later handler (ECMA-334 6th ed 12.11, The try statement).
                if let Some(earlier) = earlier_types.iter()
                    .find(|earlier| self.builtin_implicit_conversion(resolved, earlier))
                {
                    self.report(Diagnostic::new(
                        DiagnosticKind::ExceptionAlreadyCaught { earlier: earlier.short_name().into() },
                        written.span,
                    ));
                }
                if catch.filter.is_none() {
                    earlier_types.push(resolved.clone());
                }
            }
        }
        self.enter_scope_at(scope_span);
        let handler = self.innermost_scope_id().expect("the catch scope is open");
        if let Some(name) = &catch.name {
            self.check_variable_name_available(name, catch.name_span);
            let ty = exception_type.clone().unwrap_or(TypeSymbol::Error);
            self.declare_local(name, ty);
            // Track the variable across both the filter and the body
            // (ECMA-334 6th ed 12.11, The try statement).
            if self.language_version() >= LanguageVersion::CSharp8 {
                self.catch_uses.insert(handler, (name.clone(), BTreeSet::new()));
            }
        }
        let filter = catch.filter.as_ref().map(|condition| {
            self.enter_catch_filter();
            let bound = self.bind_condition(condition);
            self.exit_catch_filter();
            match &bound.kind {
                BoundExprKind::Literal(Literal::Boolean(true)) => {
                    self.report(Diagnostic::new(
                        DiagnosticKind::ConstantTrueFilter,
                        condition.span,
                    ));
                }
                BoundExprKind::Literal(Literal::Boolean(false)) => {
                    self.report(Diagnostic::new(
                        DiagnosticKind::ConstantFalseFilter,
                        condition.span,
                    ));
                }
                _ => {}
            }
            bound
        });
        self.enter_catch();
        let body = Box::new(self.bind_statement(&catch.body));
        self.exit_catch();
        if let Some((name, uses)) = self.catch_uses.remove(&handler)
            && uses.is_empty()
        {
            self.report(Diagnostic::new(DiagnosticKind::UnusedLocal { name }, catch.name_span));
        }
        self.exit_scope();
        BoundCatch {
            exception_type,
            name: catch.name.clone(),
            filter,
            body,
            span: catch.span,
        }
    }

    /// The iteration variable's value from `current`, the collection's element: the EXPLICIT
    /// conversion from the element's type to the variable's type `element_type` (15.8.4). An
    /// implicit conversion is taken where one exists, so an upcast or a boxing conversion compiles
    /// as it does in an assignment; otherwise the conversion is the cast `(V)current` -- a
    /// user-defined operator, an unboxing, a numeric narrowing or a reference cast that throws
    /// `InvalidCastException` -- and CS0030 when none exists.
    ///
    /// The one rule for both lowerings of `foreach`: an array's element read and an enumerator's
    /// `Current`.
    pub(crate) fn foreach_element_value(
        &mut self,
        current: BoundExpr,
        element_type: &TypeSymbol,
        span: Span,
    ) -> BoundExpr {
        if self.assignable(&current, element_type) {
            return self.apply_conversion(current, element_type, span);
        }
        // Edition 4, 13.2.3 and 13.2.5, allow a type parameter to convert to any interface.
        // Boxing through object preserves value copies and reference identity before the cast.
        if self.is_bare_type_parameter(&current.ty)
            && self
                .model()
                .get_by_symbol(element_type)
                .is_some_and(|info| info.kind == crate::symbols::TypeKind::Interface)
        {
            let boxed = self.convert(current, &TypeSymbol::Special(SpecialType::Object));
            return self.bind_cast(boxed, element_type.clone(), span);
        }
        self.bind_cast(current, element_type.clone(), span)
    }

    /// Evaluate the collection once and loop over its enumerator. Return
    /// `None` if the collection has no GetEnumerator. Report CS0030 on the
    /// whole statement if the element cannot convert to the variable's type.
    /// For arrays, C# 2 first converts Current to the array element type
    /// (ECMA-334 4th ed 15.8.4, The foreach statement).
    fn bind_for_each_enumerable(
        &mut self,
        span: Span,
        statement_span: Span,
        element_type: &TypeSymbol,
        name: &str,
        name_span: Span,
        collection: BoundExpr,
        collection_span: Span,
        body: &Stmt,
    ) -> Option<BoundStmtKind> {
        let array_element = match &collection.ty {
            TypeSymbol::Array { element, .. }
                if !self.language_version().array_foreach_uses_object_current() =>
            {
                Some((**element).clone())
            }
            _ => None,
        };
        let (collection, get_enumerator) = self.foreach_collection(collection, span)?;
        if self.check_unreferenced_enumerator(&collection.ty, &get_enumerator.return_type, collection_span) {
            return None;
        }
        let collection = self.prepare_enumerable(collection, &get_enumerator, collection_span);
        let over_span = crate::bound::span_element_type(&collection.ty).is_some();
        let enumerator_type = get_enumerator.return_type.clone();
        // Lookup includes inherited interface members, including IEnumerator's members on
        // IDictionaryEnumerator. A pattern enumerator need not implement IEnumerator; an
        // incomplete pattern cannot borrow its members without changing the collection too.
        let members =
            self.quietly(|binder| binder.foreach_enumerator_members(&enumerator_type, span));
        let Some((move_next, get_current)) = members else {
            self.report(Diagnostic::new(
                DiagnosticKind::ForEachInvalidEnumerator {
                    enumerator: format!("{enumerator_type}").into(),
                    collection: format!("{}", collection.ty).into(),
                },
                collection_span,
            ));
            // An invalid pattern still binds the body in the iteration variable's loop scope.
            self.enter_scope_at(span);
            self.check_variable_name_available(name, name_span);
            self.declare_iteration_variable(name, element_type.clone());
            self.enter_loop();
            let _ = self.bind_statement(body);
            self.exit_loop();
            self.exit_scope();
            return Some(BoundStmtKind::Block(Vec::new()));
        };

        let enumerator: Box<str> = format!("<enumerator>{}", span.start).into();
        let enumerator_ref = || BoundExpr {
            kind: BoundExprKind::Local(enumerator.clone()),
            ty: enumerator_type.clone(),
        };

        let enumerator_decl = BoundStmt {
            kind: BoundStmtKind::Local {
                ty: enumerator_type.clone(),
                declarators: alloc::vec![BoundDeclarator {
                    name: enumerator.clone(),
                    name_span: span,
                    initializer: Some(self.foreach_call(collection, get_enumerator, statement_span)),
                }],
            },
            span,
        };
        // Edition 4, 15.8.4, assigns (V)(T)e.Current: a rectangular array's T is its element
        // type even though IEnumerator.Current returns object. Edition 2 casts directly to V.
        let condition = self.foreach_call(enumerator_ref(), move_next, statement_span);
        let current = self.foreach_call(enumerator_ref(), get_current, statement_span);
        let element_value = match array_element {
            // No conversion takes `Current`, an object, to a pointer element type (ECMA-334 4th ed
            // 27.2, Pointer types). That refusal is reported once the element converts to the
            // iteration variable: an element that does not is the one CS0030, as over a
            // single-dimensional array of pointers, and as csc reports it.
            Some(array_element) if matches!(array_element, TypeSymbol::Pointer(_)) => {
                let element = self.quietly(|binder| {
                    binder.foreach_element_value(current.clone(), &array_element, statement_span)
                });
                let before_variable = self.diagnostic_count();
                let value = self.foreach_element_value(element, element_type, statement_span);
                if !self.diagnostics()[before_variable..].iter().any(|diagnostic| {
                    diagnostic.severity() == lamella_syntax::diagnostic::Severity::Error
                }) {
                    let _ = self.foreach_element_value(current, &array_element, statement_span);
                }
                value
            }
            Some(array_element) => {
                let current = self.foreach_element_value(current, &array_element, statement_span);
                self.foreach_element_value(current, element_type, statement_span)
            }
            None => self.foreach_element_value(current, element_type, statement_span),
        };

        self.enter_scope_at(statement_span);
        self.check_variable_name_available(name, name_span);
        self.declare_iteration_variable(name, element_type.clone());
        self.remember_iteration_value(name, Some(&enumerator_decl));
        self.enter_loop();
        let bound_body = self.bind_statement(body);
        self.exit_loop();
        self.exit_scope();

        // while (<e>.MoveNext()) { V name = <converted Current>; <body> }
        let element_decl = BoundStmt {
            kind: BoundStmtKind::Local {
                ty: element_type.clone(),
                declarators: alloc::vec![BoundDeclarator {
                    name: name.into(),
                    name_span: name_span,
                    initializer: Some(element_value),
                }],
            },
            span,
        };
        let while_stmt = BoundStmt {
            kind: BoundStmtKind::While {
                condition,
                body: Box::new(BoundStmt {
                    kind: BoundStmtKind::Block(alloc::vec![element_decl, bound_body]),
                    span,
                }),
            },
            span,
        };

        let loop_stmt = match self.dispose_enumerator(enumerator_ref(), over_span, span, statement_span, collection_span) {
            Some(finally) => BoundStmt {
                kind: BoundStmtKind::Try {
                    body: Box::new(while_stmt),
                    catches: Vec::new(),
                    finally: Some(Box::new(finally)),
                },
                span,
            },
            None => while_stmt,
        };
        Some(BoundStmtKind::Block(alloc::vec![enumerator_decl, loop_stmt]))
    }

    /// Build the hidden finally block for a foreach loop. C# 1 tests the
    /// enumerator with `as` (ECMA-334 2nd ed 15.8.4, The foreach statement).
    /// From C# 2 an implicit conversion to IDisposable requires a call on
    /// the enumerator itself, even when a type argument supplies the value
    /// type (ECMA-334 4th ed 15.8.4, The foreach statement).
    fn dispose_enumerator(
        &mut self,
        enumerator: BoundExpr,
        over_span: bool,
        span: Span,
        statement_span: Span,
        collection_span: Span,
    ) -> Option<BoundStmt> {
        if self.type_is_by_ref_like(&enumerator.ty) {
            self.gate_iterator_ref_or_unsafe(statement_span);
            self.gate_async_ref_local(statement_span);
            // The interface test would box a ref struct. C# 8 calls its own Dispose method, on the
            // local that MoveNext uses (C# 8.0 proposal, "pattern-based using" and "using
            // declarations", pattern-based using). One without such a method is not disposed.
            let ty = enumerator.ty.clone();
            let Some(call) = self.bind_dispose_pattern(enumerator) else {
                // A loop over a span reads its elements and needs none of the enumerator's interfaces.
                if !over_span {
                    let keyword = Span::new(statement_span.start, statement_span.start + "foreach".len() as u32);
                    self.gate_ref_struct_interface(&ty, keyword);
                }
                return None;
            };
            self.gate_feature(Feature::PatternBasedDisposal, collection_span);
            return Some(BoundStmt {
                kind: BoundStmtKind::Block(alloc::vec![BoundStmt {
                    kind: BoundStmtKind::Expression(call),
                    span,
                }]),
                span: Span::HIDDEN,
            });
        }
        let idisposable = TypeSymbol::Named([Box::from("System"), Box::from("IDisposable")].into());
        let dispose = self.resolve_instance_method(&idisposable, "Dispose", span)?;
        let version = self.language_version();
        let mut statements = Vec::new();
        let (receiver, guard) = if version >= LanguageVersion::CSharp2
            && self.builtin_implicit_conversion(&enumerator.ty, &idisposable)
        {
            // C# 4 adds a null check unless the enumerator is a non-nullable
            // value type (C# 4.0 spec, 8.8.4, The foreach statement). Test
            // a copy so Dispose still receives the local used by MoveNext.
            let guard = version >= LanguageVersion::CSharp4
                && !self.satisfies_value_type_constraint(&enumerator.ty);
            (enumerator, guard)
        } else {
            // A sealed type cannot acquire the interface at run time. A
            // struct constraint still permits a type that implements it.
            if version >= LanguageVersion::CSharp2
                && !self.is_bare_type_parameter(&enumerator.ty)
                && (self.is_value_type(&enumerator.ty)
                    || self
                        .type_info_of(&enumerator.ty)
                        .is_some_and(|info| info.is_sealed))
            {
                return None;
            }
            let name: Box<str> = format!("<disposable>{}", span.start).into();
            statements.push(BoundStmt {
                kind: BoundStmtKind::Local {
                    ty: idisposable.clone(),
                    declarators: alloc::vec![BoundDeclarator {
                        name: name.clone(),
                        name_span: span,
                        initializer: Some(BoundExpr {
                            kind: BoundExprKind::TypeTest {
                                operation: lamella_syntax::ast::TypeTestOperation::As,
                                operand: Box::new(enumerator),
                                target: idisposable.clone(),
                                declares: None,
                            },
                            ty: idisposable.clone(),
                        }),
                    }],
                },
                span,
            });
            let receiver = BoundExpr {
                kind: BoundExprKind::Local(name),
                ty: idisposable,
            };
            (receiver, true)
        };
        let tested = guard.then(|| receiver.clone());
        let call = BoundStmt {
            kind: BoundStmtKind::Expression(self.foreach_call(receiver, dispose, statement_span)),
            span,
        };
        statements.push(if let Some(tested) = tested {
            BoundStmt {
                kind: BoundStmtKind::If {
                    condition: BoundExpr {
                        kind: BoundExprKind::Binary {
                            operator: lamella_syntax::ast::BinaryOperator::NotEqual,
                            left: Box::new(tested),
                            right: Box::new(BoundExpr {
                                kind: BoundExprKind::Literal(Literal::Null),
                                ty: TypeSymbol::Special(SpecialType::Object),
                            }),
                            checked: false,
                        },
                        ty: TypeSymbol::Special(SpecialType::Boolean),
                    },
                    then_branch: Box::new(call),
                    else_branch: None,
                },
                span,
            }
        } else {
            call
        });
        Some(BoundStmt {
            kind: BoundStmtKind::Block(statements),
            span: Span::HIDDEN,
        })
    }

    /// Desugars `lock (x) body` (15.12) to the monitor pattern: evaluate `x` once into an
    /// `object` temp, `Monitor.Enter` it, then `try { body } finally { Monitor.Exit }`. 1st-ed
    /// CIL puts Enter before the try (the `ref taken` overload is 2.0+); the locking is identical.
    fn bind_lock(&mut self, expression: &Expr, body: &Stmt) -> BoundStmtKind {
        let span = expression.span;
        let object_ty = TypeSymbol::Special(SpecialType::Object);
        let held = self.bind_statement_operand(expression, || {
            DiagnosticKind::LockRequiresReferenceType { ty: "anonymous method".into() }
        });
        if !held.ty.is_error() && self.is_value_type(&held.ty) {
            let ty = format!("{}", held.ty).into();
            self.report(Diagnostic::new(
                DiagnosticKind::LockRequiresReferenceType { ty },
                span,
            ));
        }
        let held = self.convert(held, &object_ty);
        self.enter_lock();
        let bound_body = self.bind_statement(body);
        self.exit_lock();
        lower_monitor(held, bound_body, span)
    }

    /// A resource must convert implicitly to `IDisposable` (ECMA-334 fourth edition 15.13;
    /// seventh edition 13.14). Nullable boxing uses the payload's interfaces (11.3.1).
    /// C# 8 also permits a ref struct with an accessible instance `void Dispose()` pattern, and an
    /// earlier version draws its version error for it.
    /// A missing base or interface prevents a definitive conversion error.
    fn check_disposable(&mut self, ty: &TypeSymbol, span: Span) {
        if ty.is_error() {
            return;
        }
        let disposable =
            TypeSymbol::Named(alloc::vec!["System".into(), "IDisposable".into()].into());
        let resource = crate::conversion::nullable_underlying(ty).unwrap_or(ty);
        if self.type_is_by_ref_like(resource) {
            if self.resolve_dispose_pattern(resource).is_some() {
                self.gate_feature(Feature::PatternBasedDisposal, span);
                return;
            }
            if self.gate_ref_struct_interface(resource, span) {
                return;
            }
        } else if self.satisfies_named_constraint(resource, &disposable) {
            return;
        }
        if !self.has_complete_type_hierarchy(resource) {
            return;
        }
        self.report(Diagnostic::new(
            DiagnosticKind::UsingRequiresDisposable {
                ty: format!("{ty}").into(),
            },
            span,
        ));
    }

    // A closure can observe changes that Dispose makes to a value resource.
    // C# 3 and 4 call Dispose through IDisposable (C# 3.0 spec, 8.13, and
    // C# 4.0 spec, 8.13, The using statement). The conversion boxes a copy
    // (C# 3.0 spec, 6.1.7, and C# 4.0 spec, 6.1.7, Boxing conversions).
    // C# 2 and C# 5 require an unboxed call (ECMA-334 4th ed 15.13 and
    // 5th ed 13.14, The using statement).
    fn using_dispose_receiver(
        &self,
        resource: BoundExpr,
        disposable: &TypeSymbol,
        captured: bool,
    ) -> BoundExpr {
        if captured && matches!(self.language_version(), LanguageVersion::CSharp3 | LanguageVersion::CSharp4) {
            self.convert(resource, disposable)
        } else {
            resource
        }
    }

    /// Saves each resource once and nests `try`/`finally` blocks so disposal runs in reverse
    /// acquisition order. Reference and nullable resources are disposed only when present.
    fn bind_using(
        &mut self,
        span: Span,
        resource: &UsingResource,
        body: &Stmt,
        declaration: bool,
    ) -> BoundStmtKind {
        self.enter_scope_at(span);
        if declaration {
            if let Some(scope) = self.innermost_scope_id() {
                self.merge_scope_into_parent(scope);
            }
        }
        let mut resource_decls: alloc::vec::Vec<BoundStmt> = Vec::new();
        // The body determines which of the declared resources are captured.
        let mut resources: Vec<(Box<str>, TypeSymbol, bool)> = Vec::new();
        match resource {
            UsingResource::Declaration { ty, declarators } => {
                let first = self.bind_local(ty, &declarators[..1]);
                let resource_ty = match &first {
                    BoundStmtKind::Local { ty, .. } => ty.clone(),
                    _ => TypeSymbol::Error,
                };
                // Every declarator shares the type, so admission is checked once.
                if self.is_implicitly_typed(ty) {
                    self.check_static_local(ty, &resource_ty);
                }
                self.check_disposable(&resource_ty, ty.span);
                let mut first = Some(first);
                for declarator in declarators {
                    let one = match first.take() {
                        Some(bound) => bound,
                        None => self.bind_local(ty, core::slice::from_ref(declarator)),
                    };
                    resource_decls.push(BoundStmt {
                        kind: one,
                        span: ty.span,
                    });
                    resources.push((declarator.name.clone(), resource_ty.clone(), false));
                    self.mark_read_only(&declarator.name, "using variable");
                }
            }
            UsingResource::Expression(expression) => {
                let span = expression.span;
                let bound = self.bind_statement_operand(expression, || {
                    DiagnosticKind::UsingRequiresDisposable { ty: "anonymous method".into() }
                });
                self.check_disposable(&bound.ty, span);
                if self.type_is_by_ref_like(&bound.ty) {
                    self.gate_async_ref_local(span);
                }
                let resource_ty = if matches!(bound.ty, TypeSymbol::Special(SpecialType::Null)) {
                    TypeSymbol::Special(SpecialType::Object)
                } else {
                    bound.ty.clone()
                };
                let temp: Box<str> = format!("<using>{}", span.start).into();
                resource_decls.push(BoundStmt {
                    kind: BoundStmtKind::Local {
                        ty: resource_ty.clone(),
                        declarators: alloc::vec![BoundDeclarator {
                            name: temp.clone(),
                            name_span: span,
                            initializer: Some(bound),
                        }],
                    },
                    span,
                });
                resources.push((temp, resource_ty, false));
            }
        }
        if declaration && matches!(body.kind, StmtKind::Block(_)) {
            self.merge_next_scope_into_current();
        }
        let bound_body = self.bind_statement(body);
        if matches!(resource, UsingResource::Declaration { .. }) {
            for (name, _, captured) in &mut resources {
                *captured = self.captured_in_scope(name);
            }
        }
        self.exit_scope();

        let span = body.span;
        let idisposable: TypeSymbol = {
            let parts: alloc::vec::Vec<Box<str>> =
                alloc::vec!["System".into(), "IDisposable".into()];
            TypeSymbol::Named(parts.into_boxed_slice())
        };
        let Some(dispose) = self.resolve_instance_method(&idisposable, "Dispose", span) else {
            resource_decls.push(bound_body);
            return BoundStmtKind::Block(resource_decls);
        };
        let mut per_resource: alloc::vec::Vec<alloc::vec::Vec<BoundStmt>> =
            resources.iter().map(|_| Vec::new()).collect();
        for (index, (name, resource_ty, captured)) in resources.iter().enumerate() {
            let finally_stmts = &mut per_resource[index];
            if crate::conversion::nullable_underlying(resource_ty).is_some() {
                let resource = BoundExpr {
                    kind: BoundExprKind::Local(name.clone()),
                    ty: resource_ty.clone(),
                };
                let has_value = self.resolve_property_getter(resource_ty, "HasValue", span);
                let value = self.nullable_value(resource.clone(), span);
                let (Some(has_value), Some(value)) = (has_value, value) else {
                    self.report(Diagnostic::new(
                        DiagnosticKind::FeatureNotInThisBuild {
                            feature: "nullable resource disposal without the Nullable accessors"
                                .into(),
                            permitted_by: self.language_version(),
                            instead: None,
                        },
                        span,
                    ));
                    continue;
                };
                let call = |receiver: BoundExpr, method: MethodReference| BoundExpr {
                    ty: method.return_type.clone(),
                    kind: BoundExprKind::Call {
                        callee: Box::new(BoundExpr {
                            kind: BoundExprKind::MethodGroup {
                                receiver_is_explicit: false,
                                receiver: Box::new(receiver),
                                name: method.name.clone(),
                            },
                            ty: TypeSymbol::Error,
                        }),
                        arguments: Vec::new(),
                        method: Some(method),
                    },
                };
                // The payload is a copy. Interface dispatch also handles explicit implementations
                // and constrained type parameters without boxing the value.
                finally_stmts.push(BoundStmt {
                    kind: BoundStmtKind::If {
                        condition: call(resource, has_value),
                        then_branch: Box::new(BoundStmt {
                            kind: BoundStmtKind::Expression(call(value, dispose.clone())),
                            span,
                        }),
                        else_branch: None,
                    },
                    span,
                });
                continue;
            }
            // A struct-constrained resource follows the same disposal rule
            // as a concrete value type (ECMA-334 4th ed 15.13, The using statement).
            if self.satisfies_value_type_constraint(resource_ty) {
                // Interface dispatch includes explicit implementations. Ref structs use
                // their pattern member because they cannot be boxed to an interface.
                let resource = BoundExpr {
                    kind: BoundExprKind::Local(name.clone()),
                    ty: resource_ty.clone(),
                };
                let call = if self.type_is_by_ref_like(resource_ty) {
                    self.bind_dispose_pattern(resource)
                } else {
                    let resource = self.using_dispose_receiver(resource, &idisposable, *captured);
                    Some(BoundExpr {
                        kind: BoundExprKind::Call {
                            callee: Box::new(BoundExpr {
                                kind: BoundExprKind::MethodGroup {
                                    receiver_is_explicit: false,
                                    receiver: Box::new(resource),
                                    name: dispose.name.clone(),
                                },
                                ty: TypeSymbol::Error,
                            }),
                            arguments: Vec::new(),
                            method: Some(dispose.clone()),
                        },
                        ty: dispose.return_type.clone(),
                    })
                };
                if let Some(call) = call {
                    finally_stmts.push(BoundStmt {
                        kind: BoundStmtKind::Expression(call),
                        span,
                    });
                }
                continue;
            }
            let disposable: Box<str> = format!("<dispose>{}_{}", span.start, index).into();
            let disposable_ref = || BoundExpr {
                kind: BoundExprKind::Local(disposable.clone()),
                ty: idisposable.clone(),
            };
            finally_stmts.push(BoundStmt {
                kind: BoundStmtKind::Local {
                    ty: idisposable.clone(),
                    declarators: alloc::vec![BoundDeclarator {
                        name: disposable.clone(),
                        name_span: span,
                        initializer: Some(BoundExpr {
                            kind: BoundExprKind::TypeTest {
                                operation: lamella_syntax::ast::TypeTestOperation::As,
                                operand: Box::new(BoundExpr {
                                    kind: BoundExprKind::Local(name.clone()),
                                    ty: resource_ty.clone(),
                                }),
                                target: idisposable.clone(),
                                declares: None,
                            },
                            ty: idisposable.clone(),
                        }),
                    }],
                },
                span,
            });
            finally_stmts.push(BoundStmt {
                kind: BoundStmtKind::If {
                    condition: BoundExpr {
                        kind: BoundExprKind::Binary {
                            operator: lamella_syntax::ast::BinaryOperator::NotEqual,
                            left: Box::new(disposable_ref()),
                            right: Box::new(BoundExpr {
                                kind: BoundExprKind::Literal(Literal::Null),
                                ty: TypeSymbol::Special(SpecialType::Object),
                            }),
                            checked: false,
                        },
                        ty: TypeSymbol::Special(SpecialType::Boolean),
                    },
                    then_branch: Box::new(BoundStmt {
                        kind: BoundStmtKind::Expression(BoundExpr {
                            kind: BoundExprKind::Call {
                                callee: Box::new(BoundExpr {
                                    kind: BoundExprKind::MethodGroup {
                                        receiver_is_explicit: false,
                                        receiver: Box::new(disposable_ref()),
                                        name: dispose.name.clone(),
                                    },
                                    ty: TypeSymbol::Error,
                                }),
                                arguments: Vec::new(),
                                method: Some(dispose.clone()),
                            },
                            ty: dispose.return_type.clone(),
                        }),
                        span,
                    }),
                    else_branch: None,
                },
                span,
            });
        }
        // NESTED, ONE `using` PER RESOURCE, WHICH IS WHAT THE SPEC SAYS.
        // `using (A a = x, B b = y) S` means `using (A a = x) { using (B b = y) S }` (15.13),
        // and the difference only shows when an acquisition THROWS: a flat lowering acquires every
        // resource BEFORE the try, so a second acquisition that throws escapes with the first
        // resource never disposed -- a leak in the one construct people write in order not to
        // leak, and silent, because the exception it throws is the one they expected.
        //
        // Built inside out: the body is wrapped by the last resource's try/finally, that by the
        // one before it, and each declaration sits immediately outside its own guard. Disposal
        // order falls out of the nesting, innermost first.
        let mut inner = bound_body;
        for (decl, finally_stmts) in resource_decls
            .into_iter()
            .zip(per_resource.into_iter())
            .rev()
        {
            let guarded = BoundStmt {
                kind: BoundStmtKind::Try {
                    body: Box::new(inner),
                    catches: Vec::new(),
                    finally: Some(Box::new(BoundStmt {
                        kind: BoundStmtKind::Block(finally_stmts),
                        span: Span::HIDDEN,
                    })),
                },
                span,
            };
            inner = BoundStmt {
                kind: BoundStmtKind::Block(alloc::vec![decl, guarded]),
                span,
            };
        }
        inner.kind
    }

    /// Checks each initializer against the declared pointer type and binds the
    /// local as assigned in the body (ECMA-334 2nd ed 25.6, The fixed statement).
    fn bind_fixed(
        &mut self,
        span: Span,
        ty: &lamella_syntax::ast::TypeRef,
        name: &str,
        init: &Expr,
        body: &Stmt,
    ) -> BoundStmtKind {
        // The fixed statement is admitted only in an unsafe context (ECMA-334 2nd ed 25.6, The
        // fixed statement), reported at its keyword, as its pointer type is at the type.
        self.require_unsafe_context(span);
        let pointer_ty = self.resolve_type_ref(ty);
        let element = match &pointer_ty {
            TypeSymbol::Pointer(inner) => (**inner).clone(),
            _ => TypeSymbol::Error,
        };
        // A leading ampersand in a fixed initializer takes a variable reference
        // (ECMA-334 2nd ed 25.6, The fixed statement).
        let depth = self.open_scope_id_list().len();
        let outer = self.fixed_initializer.replace((init.span, depth));
        let bound_init = match &init.kind {
            ExprKind::AddressOf(variable) => self.bind_address_of(variable, init.span, true),
            _ => self.bind_buffer_initializer(init, &pointer_ty),
        };
        self.fixed_initializer = outer;
        self.check_fixed_address(init, &bound_init);
        let bound_init = self.check_fixed_initializer(init, bound_init, &pointer_ty);
        self.enter_scope_at(span);
        self.declare_fixed_variable(name, pointer_ty);
        let body = Box::new(self.bind_statement(body));
        self.exit_scope();
        BoundStmtKind::Fixed {
            name: name.into(),
            element,
            init: bound_init,
            body,
        }
    }

    /// The scope recorded here tells closure lowering where each new
    /// instance of a variable starts (ECMA-334 7th ed 12.19.6.3,
    /// Instantiation of local variables). Keep the enclosing block open
    /// for declarations that follow the loop.
    fn with_loop_scope<R>(&mut self, span: Option<Span>, bind: impl FnOnce(&mut Self) -> R) -> R {
        let Some(span) = span.filter(|_| self.language_version() >= LanguageVersion::CSharp7) else {
            return bind(self);
        };
        self.enter_scope_at(span);
        let result = bind(self);
        self.exit_scope();
        result
    }

    fn bind_loop_body(&mut self, body: &Stmt) -> Box<BoundStmt> {
        self.enter_loop();
        let body = Box::new(self.bind_statement(body));
        self.exit_loop();
        body
    }

    fn bind_for(
        &mut self,
        span: Span,
        initializer: Option<&ForInitializer>,
        condition: Option<&Expr>,
        iterators: &[Expr],
        body: &Stmt,
    ) -> BoundStmtKind {
        self.enter_scope_at(span);
        let initializer = match initializer {
            None => Vec::new(),
            Some(ForInitializer::Declaration { ty, declarators }) => {
                let kind = self.with_for_declarators(declarators, |binder| {
                    binder.bind_local(ty, declarators)
                });
                if (self.language_version() < LanguageVersion::CSharp8 || self.is_implicitly_typed(ty))
                    && let BoundStmtKind::Local { ty: declared, .. } = &kind
                {
                    self.check_static_local(ty, declared);
                }
                alloc::vec![BoundStmt {
                    kind,
                    span: ty.span,
                }]
            }
            Some(ForInitializer::Expressions(expressions)) => expressions
                .iter()
                .map(|expression| {
                    let kind = self.bind_deconstruction_statement(expression)
                        .unwrap_or_else(|| self.bind_for_expression(expression));
                    BoundStmt {
                        kind,
                        span: expression.span,
                    }
                })
                .collect(),
        };
        // The whole statement identifies the initializer's scope. The
        // header identifies the condition's scope, which also covers the
        // iterators and body. The iterators share a scope of their own.
        let header = condition.map(|_| Span::new(span.start, body.span.start));
        let result = self.with_loop_scope(header, |binder| {
            let condition = condition.map(|expr| binder.bind_loop_condition(expr));
            let first = iterators.first().map(|iterator| iterator.span);
            let iterators = binder.with_loop_scope(first, |binder| {
                iterators.iter().map(|iterator| {
                    let kind = binder.bind_unused_deconstruction(iterator)
                        .unwrap_or_else(|| binder.bind_for_expression(iterator));
                    BoundStmt { kind, span: iterator.span }
                }).collect()
            });
            let body = binder.bind_loop_body(body);
            BoundStmtKind::For { initializer, condition, iterators, body }
        });
        self.exit_scope();
        result
    }

    /// Binds one expression of a `for` statement's initializer or iterators, which must be a statement expression
    /// (ECMA-334 2nd ed 15.8.3, The for statement).
    fn bind_for_expression(&mut self, expression: &Expr) -> BoundStmtKind {
        if let Some(kind) = self.bind_conditional_access_statement(expression) {
            return kind;
        }
        self.bind_statement_expression(expression)
    }

    fn bind_statement_expression(&mut self, expression: &Expr) -> BoundStmtKind {
        let bound = if crate::bound::anonymous_method(expression).is_some() {
            crate::bound::error_expr()
        } else {
            self.bind_expression(expression)
        };
        if !is_statement_expression_as_written(expression, &bound.kind) {
            self.report(Diagnostic::new(DiagnosticKind::IllegalStatementExpression, expression.span));
        }
        BoundStmtKind::Expression(self.statement_expression(bound))
    }

    /// A local declaration cannot name a static class as its type
    /// (ECMA-334 4th ed 17.1.1.3, Static classes). Check the written type
    /// once even when several variables share it.
    pub(crate) fn check_static_local(&mut self, written: &TypeRef, declared: &TypeSymbol) {
        let (written, declared) = match (&written.kind, declared) {
            (TypeRefKind::ByRef { referent, .. }, TypeSymbol::ByRef(ty)) => (&**referent, &**ty),
            _ => (written, declared),
        };
        if self.is_static_class(declared)
            && (self.language_version() >= LanguageVersion::CSharp8 || !self.is_implicitly_typed(written))
        {
            self.report(Diagnostic::new(
                DiagnosticKind::StaticPatternType(self.short_type_display(declared)),
                written.span,
            ));
        }
    }

    fn bind_local(&mut self, ty: &TypeRef, declarators: &[VariableDeclarator]) -> BoundStmtKind {
        self.check_inferred_references(ty, declarators.len());
        let initializers = declarators
            .iter()
            .filter_map(|declarator| declarator.initializer.as_ref());
        self.with_csharp73_stackallocs(initializers, |binder| {
            binder.bind_local_declarators(ty, declarators)
        })
    }

    fn bind_local_declarators(
        &mut self,
        ty: &TypeRef,
        declarators: &[VariableDeclarator],
    ) -> BoundStmtKind {
        if let TypeRefKind::ByRef {
            referent,
            is_readonly,
        } = &ty.kind
        {
            return self.bind_ref_local(referent, *is_readonly, declarators);
        }
        if self.is_implicitly_typed(ty) {
            return self.bind_implicitly_typed_local(ty, declarators);
        }
        let before_type = self.diagnostic_count();
        let declared = self.resolve_type_ref(ty);
        // Rejecting a native name in a span type must not turn its initializer
        // into a pointer. Only a pointer declaration or an inferred local
        // takes that path (ECMA-334 7th ed 23.9, Stack allocation).
        let gated_target = declared.is_error()
            && !matches!(ty.kind, TypeRefKind::Pointer(_))
            && self.native_gate_since(before_type);
        if declared.is_void() {
            self.report(Diagnostic::new(DiagnosticKind::VoidLocal, ty.span));
        }
        if crate::conversion::is_by_ref_like(self.model(), &declared) {
            self.gate_async_ref_local(ty.span);
        }
        let mut bound = Vec::with_capacity(declarators.len());
        for declarator in declarators {
            self.check_local_name_available(declarator);
            // The initializer is in the local's scope. Definite assignment still checks
            // reads, while an assignment in the initializer may write the local itself.
            self.declare_local(&declarator.name, declared.clone());
            let initializer = declarator.initializer.as_ref().map(|expr| {
                if gated_target && matches!(expr.kind, ExprKind::StackAlloc { .. }) {
                    self.exempt_local_from_unused(&declarator.name);
                    return self.bind_stackalloc_to_non_span(expr, &declared);
                }
                let outer = self.set_local_initializer_target(true);
                let target_typed = self.bind_target_typed(expr, &declared);
                self.set_local_initializer_target(outer);
                if let Some(bound) = target_typed {
                    if bound.ty.is_error() || !self.assignable(&bound, &declared) {
                        self.exempt_local_from_unused(&declarator.name);
                    }
                    return bound;
                }
                if matches!(&expr.kind, ExprKind::ArrayInitializer(_)) {
                    let (lengths, elements) = match self.bind_rectangular_array(expr, &declared, &[]) {
                        Some(rectangular) => rectangular,
                        None => (Vec::new(), self.bind_array_initializer(expr, &declared)),
                    };
                    return BoundExpr {
                        kind: BoundExprKind::ArrayCreation { lengths, elements },
                        ty: declared.clone(),
                    };
                }
                if matches!(expr.kind, ExprKind::RefArgument { .. }) {
                    self.report(Diagnostic::new(
                        DiagnosticKind::CannotInitializeByValueWithRef,
                        expr.span,
                    ));
                }
                let value = self.bind_initializer_expression(expr);
                if value.ty.is_error() || !self.assignable(&value, &declared) {
                    self.exempt_local_from_unused(&declarator.name);
                }
                let span = if self.buffer_pointer_source(&value).is_some() {
                    expr.span
                } else {
                    crate::bound::initializer_conversion_span(self, &value.ty, &declared, expr, declarator.span)
                };
                self.check_local_initializer_conversion(&value, &declared, span, expr);
                self.convert(value, &declared)
            });
            self.note_stack_bound_local(&declarator.name, initializer.as_ref());
            bound.push(BoundDeclarator {
                name: declarator.name.clone(),
                name_span: declarator.name_span,
                initializer,
            });
        }
        BoundStmtKind::Local {
            ty: declared,
            declarators: bound,
        }
    }

    /// Binds a BY-REFERENCE local declaration, `ref T r = ref e;` (C# 7.0) and `ref readonly T r`
    /// (C# 7.2).
    ///
    /// **THE LOCAL IS DECLARED IN SCOPE WITH THE REFERENT TYPE AND THE STATEMENT CARRIES THE
    /// BYREF**, and the split is the whole design. A read of `r` yields `int`, so every use site --
    /// arithmetic, a call argument, an assignment, overload resolution -- type-checks with no
    /// knowledge of this feature at all, which is the same arrangement a `ref` PARAMETER has had
    /// since before it existed. The `ByRef` on the bound statement is what the emitter's frame
    /// reads, and it is what makes the local's SIGNATURE `T&` and its reads and writes indirect.
    ///
    /// **EVERY DECLARATOR OF A `ref` DECLARATION IS ITSELF BY REFERENCE**, measured rather than
    /// assumed: `ref int r = ref a[0], s = a[1];` is CS8172 at `s`. The `ref` is not a
    /// per-declarator spelling that the others may decline.
    ///
    /// Three refusals, each measured at 7.0 and each with its own code:
    ///
    /// | shape | code |
    /// |---|---|
    /// | `ref int r;` -- no initializer | `CS8174` |
    /// | `ref int r = a[0];` -- a VALUE initializer | `CS8172` |
    /// | an initializer naming no storage | `CS1510`/`CS0192`/`CS0206`, via `check_ref_operand` |
    fn bind_ref_local(
        &mut self,
        referent: &TypeRef,
        is_readonly: bool,
        declarators: &[VariableDeclarator],
    ) -> BoundStmtKind {
        let implicit = self.is_implicitly_typed(referent);
        if implicit {
            self.gate_feature(Feature::ImplicitlyTypedLocalVariable, referent.span);
        }
        if let Some(first) = declarators.first() {
            self.gate_async_ref_local(first.span);
        }
        let declared = if implicit {
            let saved = self.diagnostic_count();
            let inferred = declarators
                .first()
                .and_then(|declarator| declarator.initializer.as_ref())
                .map(|expr| {
                    let value = self.bind_expression(expr);
                    // Infer the referent's type before adding the local's ByRef.
                    match value.kind {
                        BoundExprKind::Ref { operand, .. } => operand.ty,
                        _ => value.ty,
                    }
                })
                .unwrap_or(TypeSymbol::Error);
            self.truncate_diagnostics(saved);
            inferred
        } else {
            self.resolve_type_ref(referent)
        };
        let mut bound = Vec::with_capacity(declarators.len());
        for declarator in declarators {
            self.gate_iterator_ref_or_unsafe(declarator.name_span);
            self.check_local_name_available(declarator);
            let (initializer, returnable, refused) = match &declarator.initializer {
                Some(expr)
                    if let ExprKind::RefArgument { operand: written, position, .. } = &expr.kind =>
                {
                    let before_operand = self.diagnostic_count();
                    let value = self.bind_expression(expr);
                    let refused = self.errors_since(before_operand);
                    let returnable = match &value.kind {
                        BoundExprKind::Ref { operand, .. } => {
                            let type_mismatch = !refused
                                && !self.check_ref_identity(&operand.ty, &declared, written, *position);
                            !type_mismatch && self.storage_outlives_frame(operand)
                        }
                        _ => false,
                    };
                    (Some(value), returnable, refused)
                }
                Some(expr) => {
                    self.report(Diagnostic::new(
                        DiagnosticKind::CannotInitializeByRefWithValue,
                        expr.span,
                    ));
                    let value = self.bind_expression(expr);
                    (Some(value), false, false)
                }
                None => {
                    self.report(Diagnostic::new(
                        DiagnosticKind::ByRefLocalMustHaveInitializer {
                            name: declarator.name.clone(),
                        },
                        declarator.span,
                    ));
                    (None, false, false)
                }
            };
            self.declare_local(&declarator.name, declared.clone());
            if refused {
                self.declare_refused_ref_local(&declarator.name, is_readonly);
            } else {
                self.declare_ref_local_from_initializer(&declarator.name, returnable, is_readonly, initializer.as_ref());
            }
            bound.push(BoundDeclarator {
                name: declarator.name.clone(),
                name_span: declarator.name_span,
                initializer,
            });
        }
        BoundStmtKind::Local {
            ty: TypeSymbol::ByRef(alloc::boxed::Box::new(declared)),
            declarators: bound,
        }
    }

    /// Checks a local declarator against the names in its enclosing declaration spaces.
    fn check_local_name_available(&mut self, declarator: &VariableDeclarator) {
        self.check_variable_name_available(&declarator.name, declarator.span);
    }

    /// A local with a bare `var` type uses inference only when no type named `var` is in
    /// scope. Ambiguous imports require ordinary type lookup (C# 3.0 spec, 8.5.1, Local
    /// variable declarations).
    ///
    ///
    ///
    /// The resolution is QUIET because this is a question and not the place an absence gets
    /// reported: the `var` that does not resolve is about to become an inferred type, and the one
    /// that does resolve is reported, if at all, by the ordinary path that follows.
    ///
    pub(crate) fn is_implicitly_typed(&mut self, ty: &TypeRef) -> bool {
        if ty.verbatim_name {
            return false;
        }
        let TypeRefKind::Name(parts) = &ty.kind else {
            return false;
        };
        let [only] = &parts[..] else {
            return false;
        };
        if &**only == crate::deconstruct::INFERRED_PATTERN_OUTPUT {
            return true;
        }
        if &**only != "var" {
            return false;
        }
        self.resolve_named_type_quietly(&bind_type(ty), ty.span)
            .is_error()
            && self.ambiguous_import(only).is_none()
    }

    /// The type of an implicitly typed iteration variable -- `foreach (var v in collection)`
    /// (C# 3.0 spec, 8.8.4: *"its type is taken to be the element type of the foreach statement"*).
    ///
    /// **8.8.4's determination, in its order**, and it is the SAME determination
    /// [`Binder::bind_for_each_enumerable`](Self::bind_for_each_enumerable) makes below -- an array
    /// yields its element type, and anything else yields the type of `Current` on whatever
    /// `GetEnumerator` returns. Asking here and binding there must agree, because the desugaring
    /// inserts a cast from `Current` to this type; a disagreement would be a cast that narrows.
    ///
    /// **NOT the C# 4.0 rule.** Later editions add a `dynamic` case to this clause -- if the
    /// collection is `dynamic` the inferred type is `dynamic` rather than `object` -- and rename
    /// the result the *iteration type*. Neither belongs at this rung: `dynamic` does not exist in
    /// C# 3.0, and this feature is C# 3.0's.
    ///
    /// The lookup is QUIET because `bind_for_each_enumerable` performs it again for real a few
    /// lines later. Without that, a collection whose `GetEnumerator` does not resolve would draw
    /// every overload-resolution diagnostic of the attempt twice.
    fn for_each_inferred_element_type(
        &mut self,
        collection: &BoundExpr,
        span: Span,
    ) -> TypeSymbol {
        if let TypeSymbol::Array { element, .. } = &collection.ty {
            return (**element).clone();
        }
        if collection.ty.is_error() {
            return TypeSymbol::Error;
        }
        self.quietly(|binder| {
            let Some((_, get_enumerator)) = binder.foreach_collection(collection.clone(), span)
            else {
                return TypeSymbol::Error;
            };
            let enumerator_type = get_enumerator.return_type;
            if binder.is_bare_type_parameter(&enumerator_type)
                || binder
                    .model()
                    .get_by_symbol(&enumerator_type)
                    .is_some_and(|info| info.kind == crate::symbols::TypeKind::Interface)
            {
                return binder
                    .foreach_enumerator_members(&enumerator_type, span)
                    .map_or(TypeSymbol::Error, |(_, current)| current.return_type);
            }
            binder
                .resolve_property_getter(&enumerator_type, "Current", span)
                .map_or_else(
                    || {
                        TypeSymbol::Special(SpecialType::Object)
                    },
                    |current| current.return_type,
                )
        })
        .foreach_value_type()
    }

    /// Binds an implicitly typed local declaration -- `var x = expr;` (C# 3.0 spec, 8.5.1).
    ///
    /// The local's type is the initializer's, and nothing downstream changes: 8.5.1's *"precisely
    /// equivalent to the following explicitly typed declarations"* is literal, so this produces the
    /// same [`BoundStmtKind::Local`] an explicit type produces and no emitter can tell which
    /// spelling it came from. That is also why the feature needs no emit path of its own.
    ///
    ///
    /// **A SECOND PATH THROUGH A DECISION IS WHERE THE FIRST PATH'S REFUSALS GO MISSING**, so the
    /// explicit path's are enumerated here rather than left to be noticed: the name-availability
    /// check is SHARED ([`Binder::check_local_name_available`](Self::check_local_name_available));
    /// `CS1547` (a `void` local) cannot arise, because `void` is not a type an expression has and
    /// the void initializer is refused as `CS0815` first; and the assignability check and its
    /// conversion are absent because the target type IS the initializer's, which makes the
    /// conversion the identity.
    fn bind_implicitly_typed_local(
        &mut self,
        ty: &TypeRef,
        declarators: &[VariableDeclarator],
    ) -> BoundStmtKind {
        self.gate_feature(Feature::ImplicitlyTypedLocalVariable, ty.span);
        if declarators.len() > 1 {
            self.report(Diagnostic::new(
                DiagnosticKind::ImplicitlyTypedLocalMultipleDeclarators,
                ty.span,
            ));
        }
        let mut declared = TypeSymbol::Error;
        let mut bound = Vec::with_capacity(declarators.len());
        for (index, declarator) in declarators.iter().enumerate() {
            self.check_local_name_available(declarator);
            let initializer = self.bind_inferred_initializer(declarator);
            if index == 0 {
                declared = initializer
                    .as_ref()
                    .map_or(TypeSymbol::Error, |value| value.ty.clone());
                if crate::conversion::is_by_ref_like(self.model(), &declared) {
                    self.gate_async_ref_local(ty.span);
                }
            }
            self.declare_local(&declarator.name, declared.clone());
            self.note_stack_bound_local(&declarator.name, initializer.as_ref());
            self.record_unavailable_tuple_names(&declarator.name, declarator.initializer.as_ref(), initializer.as_ref());
            bound.push(BoundDeclarator {
                name: declarator.name.clone(),
                name_span: declarator.name_span,
                initializer,
            });
        }
        BoundStmtKind::Local {
            ty: declared,
            declarators: bound,
        }
    }

    /// Records the names that the local `name`, declared just before this at C# 7.0, would have for its elements at C# 7.1:
    /// those that the tuple literal `written` would infer, or those of the local that it copies.
    pub(crate) fn record_unavailable_tuple_names(
        &mut self,
        name: &str,
        written: Option<&Expr>,
        value: Option<&BoundExpr>,
    ) {
        let version = self.language_version();
        let mut unavailable =
            written.map(|expr| tuple_literal_unavailable_names(expr, version)).unwrap_or_default();
        if unavailable.is_empty() && let Some(value) = value {
            unavailable = self.unavailable_tuple_names_of(value);
        }
        self.record_local_unavailable_tuple_names(name, unavailable);
    }

    /// Binds the initializer of an implicitly typed local, or reports why its type cannot be
    /// inferred (C# 3.0 spec, 8.5.1).
    ///
    ///
    fn bind_inferred_initializer(&mut self, declarator: &VariableDeclarator) -> Option<BoundExpr> {
        let unusable = || {
            Some(BoundExpr {
                kind: BoundExprKind::Error,
                ty: TypeSymbol::Error,
            })
        };
        let Some(expr) = declarator.initializer.as_ref() else {
            self.report(Diagnostic::new(
                DiagnosticKind::ImplicitlyTypedLocalNotInitialized,
                declarator.span,
            ));
            return None;
        };
        if matches!(&expr.kind, ExprKind::ArrayInitializer(_)) {
            self.report(Diagnostic::new(
                DiagnosticKind::ImplicitlyTypedLocalArrayInitializer,
                declarator.span,
            ));
            return unusable();
        }
        let bad_value = |value: Box<str>| {
            Diagnostic::new(DiagnosticKind::ImplicitlyTypedLocalBadValue { value }, declarator.span)
        };
        if crate::bound::callback_tuple(expr) {
            let value = self.callback_tuple_display(expr);
            self.report(bad_value(value));
            return unusable();
        }
        let value = match self.bind_typed_tuple(expr) {
            Some(Ok(value)) => value,
            Some(Err(tuple)) => {
                self.report(bad_value(tuple));
                return unusable();
            }
            None => self.natural_initializer(&declarator.name, expr),
        };
        if value.ty.is_error() {
            return Some(value);
        }
        let value_name = match &value.ty {
            TypeSymbol::Special(SpecialType::Null) => Some("<null>"),
            ty if ty.is_void() => Some("void"),
            _ => None,
        };
        if let Some(name) = value_name {
            self.report(bad_value(name.into()));
            return unusable();
        }
        Some(value)
    }

    /// A local constant follows the type and initializer rules for constant members
    /// (ECMA-334 2nd ed 15.5.2, 4th ed 15.5.2, C# 3.0 spec, 8.5.2,
    /// C# 4.0 spec, 8.5.2, ECMA-334 5th ed 13.6.3, 6th ed 12.6.3 and 7th ed 13.6.3).
    /// Each valid initializer supplies a value for later reads. The declaration
    /// requires no storage.
    fn bind_const_local(
        &mut self,
        ty: &TypeRef,
        declarators: &[VariableDeclarator],
    ) -> BoundStmtKind {
        let declared = if self.is_implicitly_typed(ty) {
            self.report(Diagnostic::new(
                DiagnosticKind::ImplicitlyTypedLocalConstant,
                ty.span,
            ));
            TypeSymbol::Error
        } else {
            self.resolve_type_ref(ty)
        };
        self.check_static_local(ty, &declared);
        let valid_type = self.check_constant_declaration_type(&declared, ty.span);
        let mut rejected = Vec::new();
        for declarator in declarators {
            self.check_local_name_available(declarator);
            let Some(initializer) = &declarator.initializer else {
                self.report(Diagnostic::new(DiagnosticKind::ConstantExpected, declarator.span));
                self.declare_local(&declarator.name, declared.clone());
                continue;
            };
            let before = self.diagnostics().len();
            let bound = self.bind_constant_initializer(initializer, &declared);
            if matches!(declared, TypeSymbol::Parameter(_)) {
                // Keep reads in the initializer visible to flow analysis.
                rejected.push(BoundStmt {
                    kind: BoundStmtKind::Expression(bound),
                    span: initializer.span,
                });
                self.check_parameter_constant(&declarator.name, &declared, initializer.span);
                self.declare_const_local(&declarator.name, None, declared.clone());
                continue;
            }
            let unresolved = self.is_unresolved_constant_expression(&bound);
            if !unresolved || crate::bound::constant_narrowing_target(&bound.ty, &declared).is_none() {
                let span = crate::bound::initializer_conversion_span(
                    self, &bound.ty, &declared, initializer, declarator.span,
                );
                self.check_assignable(&bound, &declared, span);
            }
            let converted = self.convert(bound, &declared);
            let non_null_reference = self.non_null_reference_constant(&converted, &declared);
            let folded = self
                .required_constant(initializer, &converted)
                .filter(|_| !non_null_reference);
            let failed = !valid_type || self.diagnostics()[before..].iter().any(|diagnostic| {
                diagnostic.severity() == lamella_syntax::diagnostic::Severity::Error
            });
            if folded.is_none() && !unresolved && !failed {
                let kind = if non_null_reference {
                    DiagnosticKind::NonNullReferenceConstant {
                        name: declarator.name.clone(),
                        ty: alloc::format!("{declared}").into(),
                    }
                } else {
                    DiagnosticKind::NonConstantFieldInitializer {
                        field: declarator.name.clone(),
                    }
                };
                self.report(Diagnostic::new(kind, initializer.span));
            }
            let value = if failed || unresolved { None } else { folded };
            self.declare_const_local(&declarator.name, value, declared.clone());
        }
        if rejected.is_empty() {
            BoundStmtKind::Empty
        } else {
            BoundStmtKind::Block(rejected)
        }
    }

    /// CS9135: a `case` label that did not fold to a constant of the governing type. The message
    /// NAMES that type (`A constant value of type 'int' is expected`), which is what separates it
    /// from the bare CS0150 a `goto case` draws.
    fn report_non_constant_case(&mut self, governing: &TypeSymbol, span: Span) {
        self.report(Diagnostic::new(
            DiagnosticKind::ConstantOfTypeExpected {
                ty: alloc::format!("{governing}").into(),
            },
            span,
        ));
    }

    /// A constant true condition provides no exit from a loop (ECMA-334 2nd ed
    /// 14.15, Constant expressions, 15.8.1, The while statement, 15.8.2, The do
    /// statement, and 15.8.3, The for statement). Fold it while the binder has
    /// the type and language version information. The end point checks and
    /// the code generator then see the same literal and omit the same exit.
    fn bind_loop_condition(&mut self, condition: &Expr) -> BoundExpr {
        let mut bound = self.bind_condition(condition);
        if matches!(self.constant_value(&bound), Some(Literal::Boolean(true))) {
            bound.kind = BoundExprKind::Literal(Literal::Boolean(true));
        }
        bound
    }

    /// An anonymous method needs a delegate type from its context
    /// (ECMA-334 4th ed 14.5.15, Anonymous methods). When the statement
    /// supplies none, report its requirement on the whole operand.
    fn bind_statement_operand(
        &mut self,
        expression: &Expr,
        diagnostic: impl FnOnce() -> DiagnosticKind,
    ) -> BoundExpr {
        if crate::bound::anonymous_method(expression).is_some() {
            self.report(Diagnostic::new(diagnostic(), expression.span));
            return crate::bound::error_expr();
        }
        self.bind_expression(expression)
    }

    /// An ordinary condition can use operator true when no implicit conversion
    /// to bool exists (ECMA-334 2nd ed 14.16, Boolean expressions).
    pub(crate) fn bind_condition(&mut self, condition: &Expr) -> BoundExpr {
        if crate::bound::anonymous_method(condition).is_some() {
            self.report(Diagnostic::new(
                DiagnosticKind::AnonymousMethodRangeOperand("bool".into()),
                condition.span,
            ));
            return crate::bound::error_expr();
        }
        self.bind_boolean_condition(condition, false)
    }

    pub(crate) fn bind_boolean_condition(&mut self, condition: &Expr, is_guard: bool) -> BoundExpr {
        let boolean = TypeSymbol::Special(SpecialType::Boolean);
        // The guard supplies bool as the target of default (ECMA-334 7th ed
        // 10.2.16, Default literal conversions). Give flow analysis the
        // resulting constant so it can recognize an unreachable section.
        if is_guard && crate::bound::is_default_literal(condition) {
            return BoundExpr {
                kind: BoundExprKind::Literal(Literal::Boolean(false)),
                ty: boolean,
            };
        }
        let bound = self.bind_expression(condition);
        // A method group does not convert to `bool`: CS0428, at the method's name, where csc reports it.
        if matches!(bound.kind, BoundExprKind::MethodGroup { .. }) {
            let name = match &crate::bound::without_parentheses(condition).kind {
                ExprKind::MemberAccess { name, .. } => name.span,
                _ => condition.span,
            };
            self.check_assignable(&bound, &boolean, name);
            return crate::bound::error_expr();
        }
        if let Some(value @ Literal::Boolean(_)) = self.parameter_default_constant(&bound) {
            return BoundExpr { ty: boolean, kind: BoundExprKind::Literal(value) };
        }
        if bound.ty.is_error() || crate::conversion::converts(self.model(), &bound.ty, &boolean) {
            return bound;
        }
        // A boolean condition applies its implicit conversion to bool before considering
        // operator true (ECMA-334 2nd ed 14.16, 4th ed 14.17, C# 3.0 spec, 7.19,
        // C# 4.0 spec, 7.20, ECMA-334 5th ed 12.21, 6th ed 11.21, and 7th ed 12.24).
        match self.user_conversion_result(&bound.ty, &boolean, "op_Implicit") {
            Ok(Some(_)) => return self.apply_conversion(bound, &boolean, condition.span),
            Ok(None) => {}
            Err(kind) => {
                self.report(Diagnostic::new(kind, condition.span));
                return bound;
            }
        }
        // A case guard requires an implicit conversion to bool in C# 7 through
        // 7.3 (ECMA-334 7th ed 13.8.3, The switch statement).
        let needs_conversion = is_guard
            && (LanguageVersion::CSharp7..=LanguageVersion::CSharp7_3)
                .contains(&self.language_version());
        if !needs_conversion && let Some(call) = self.bind_operator_true(&bound) {
            return call;
        }
        if is_guard && matches!(bound.kind, BoundExprKind::Literal(Literal::Null)) {
            self.check_assignable(&bound, &boolean, condition.span);
        } else if is_guard && self.user_conversion(&bound.ty, &boolean, "op_Explicit").is_some() {
            self.report(Diagnostic::new(
                DiagnosticKind::ExplicitConversionExists {
                    from: format!("{}", bound.ty).into(),
                    to: "bool".into(),
                },
                condition.span,
            ));
        } else {
            self.report_no_implicit_conversion(&bound.ty, &boolean, condition.span);
        }
        bound
    }

    /// How csc names a switch expression that has no type by its spelling, for CS8119, or `None`:
    /// the null literal, a lambda expression or an anonymous method, written in parentheses or not.
    /// A method group, the fourth, is known only once bound ([`Self::refuse_method_group_switch`]).
    fn untyped_switch_expression(&self, expression: &Expr) -> Option<&'static str> {
        match &expression.kind {
            ExprKind::Literal(Literal::Null) => Some("<null>"),
            ExprKind::Parenthesized(inner) => self.untyped_switch_expression(inner),
            ExprKind::Lambda { .. } => Some("lambda expression"),
            ExprKind::AnonymousMethod { .. } => Some("anonymous method"),
            _ => None,
        }
    }

    /// A bound switch expression that is a method group has no type: csc's CS8119 at the
    /// expression, and the switch goes on with an error in its place, so its labels draw nothing.
    fn refuse_method_group_switch(&mut self, bound: BoundExpr, span: Span) -> BoundExpr {
        if !matches!(bound.kind, BoundExprKind::MethodGroup { .. }) {
            return bound;
        }
        self.report(Diagnostic::new(
            DiagnosticKind::SwitchExpressionNotValue { found: "method group".into() },
            span,
        ));
        crate::bound::error_expr()
    }

    /// A switch whose labels include a PATTERN (C# 7.0) -- `case Bme280 _:`, `case int n when n >
    /// 0:`, `case 1 when ready:`. Every label is a TEST of the governing value, tried in source
    /// order, with `default` taken only when none matches, wherever it is written. The governing
    /// value may have any type, which is the point of the form: it is spilled into an unspeakable
    /// local that each label's test reads, as a switch expression's is, and each section is its
    /// own scope, where its labels' pattern variables live.
    ///
    fn bind_pattern_switch(
        &mut self,
        span: Span,
        input: PatternSwitchInput<'_>,
        sections: &[SwitchSection],
    ) -> BoundStmtKind {
        let (switch_span, mut governing, needs_conversion) = match input {
            PatternSwitchInput::Expression(expr) => {
                let bound = self.bind_expression(expr);
                (expr.span, self.refuse_method_group_switch(bound, expr.span), true)
            }
            PatternSwitchInput::Governing(span, value) => (span, value, false),
        };
        let mut retained_input = None;
        if needs_conversion && self.language_version().supports(Feature::PatternCaseLabel) {
            // Convert once before storing the subject for all the labels. An
            // operator returning a nullable integral type also counts when
            // deciding whether the conversion is unique
            // (ECMA-334 7th ed 13.8.3, The switch statement).
            let input = governing.ty.clone();
            let (value, use_tests) = self.coerce_switch_governing(governing, switch_span);
            if use_tests && value.ty == input {
                retained_input = Some(input);
            }
            governing = value;
        } else if needs_conversion && !governing.ty.is_error() && !self.is_switch_governing_type(&governing.ty) {
            self.report(Diagnostic::new(DiagnosticKind::SwitchGoverningType, switch_span));
        }
        let subject: Box<str> = format!("<switch>{}", span.start).into();
        self.enter_scope_at(span);
        self.declare_local(&subject, governing.ty.clone());
        self.declare_switch_local_functions(sections);
        let subject_expr = Expr::new(
            ExprKind::Name {
                name: subject.clone(),
                verbatim: false,
            },
            switch_span,
        );
        let outer_switch = self.enter_switch(governing.ty.clone(), sections);
        let mut covered = PatternCoverage::default();
        let mut bound_sections = Vec::with_capacity(sections.len());
        for (index, section) in sections.iter().enumerate() {
            self.enter_scope();
            let mut declared = Vec::new();
            let mut label_variables = BTreeSet::new();
            let mut labels = Vec::with_capacity(section.labels.len());
            for label in &section.labels {
                let bound = match label {
                    SwitchLabel::Default => {
                        if !self.label_scopes.declare_switch_target(SwitchTarget::Default, index) {
                            self.report(Diagnostic::new(
                                DiagnosticKind::DuplicateCaseLabel {
                                    label: Box::from("default"),
                                },
                                section_anchor(section, switch_span),
                            ));
                        }
                        BoundSwitchLabel::Default
                    }
                    SwitchLabel::Case(value) if crate::bound::is_default_literal(value) => {
                        self.report(Diagnostic::new(DiagnosticKind::DefaultLiteralPattern, value.span));
                        BoundSwitchLabel::Pattern {
                            test: None,
                            guard: None,
                            text: Box::from("case default:"),
                            catch_all: false,
                        }
                    }
                    SwitchLabel::Case(value) => {
                        let pattern = Pattern::Constant(Box::new(value.clone()));
                        self.bind_pattern_label(
                            &subject_expr, &governing.ty, retained_input.as_ref(), &pattern, None,
                            value.span, value.span, index, &mut covered, &mut declared,
                        )
                    }
                    SwitchLabel::Pattern {
                        pattern,
                        pattern_span,
                        guard,
                        span,
                    } => {
                        if let Some(guard) = guard {
                            crate::top_level::expression_variables(guard, &mut label_variables);
                        }
                        self.bind_pattern_label(
                            &subject_expr,
                            &governing.ty,
                            retained_input.as_ref(),
                            pattern,
                            guard.as_ref(),
                            *span,
                            *pattern_span,
                            index,
                            &mut covered,
                            &mut declared,
                        )
                    }
                };
                labels.push(bound);
            }
            label_variables.retain(|name| self.local_in_current_scope(name));
            label_variables.extend(declared.into_iter().map(|(name, _)| name));
            let statements = self.bind_pattern_section(&section.statements, &mut label_variables);
            bound_sections.push(BoundSwitchSection {
                labels,
                label_variables,
                has_incoming_jump: false,
                statements,
            });
        }
        covered.finish_pattern_coverage(&mut bound_sections);
        governing = self.positional_switch_statement(governing, &subject, &mut bound_sections, switch_span);
        self.finish_switch(outer_switch, sections, &mut bound_sections, switch_span, &BTreeSet::new());
        self.exit_scope();
        BoundStmtKind::Switch {
            expression: governing,
            sections: bound_sections,
            subject: Some(subject),
        }
    }

    /// One label of a pattern switch: its test of the subject, bound as `subject is pattern` so it
    /// is the `is` operator's own test, and its guard in the scope the test declared into.
    #[allow(clippy::too_many_arguments)]
    fn bind_pattern_label(
        &mut self,
        subject: &Expr,
        governing: &TypeSymbol,
        retained_input: Option<&TypeSymbol>,
        pattern: &Pattern,
        guard: Option<&Expr>,
        span: Span,
        pattern_span: Span,
        section_index: usize,
        covered: &mut PatternCoverage,
        declared: &mut Vec<(Box<str>, TypeSymbol)>,
    ) -> BoundSwitchLabel {
        let (test, text, coverage) = match pattern {
            Pattern::Composite(pattern) => self.bind_recursive_label(subject, governing, pattern, covered, declared),
            Pattern::Discard(_) => (None, Box::from("case var _:"), Coverage::Everything),
            _ => {
                let test = if let Pattern::Constant(value) = pattern {
                    let input = self.bind_expression(subject);
                    let test_span = Span::new(subject.span.start, value.span.end);
                    let (test, target) = self.bind_constant_pattern_with_target(
                        input, value, test_span, guard.is_none(), retained_input,
                    );
                    if let Some(target) = target {
                        self.label_scopes.declare_switch_target(target, section_index);
                    }
                    test
                } else {
                    self.bind_switch_type_test(subject, governing, pattern, span)
                };
                let coverage = Coverage::from_test(self, governing, pattern, &test);
                let text: Box<str> = match (pattern, &coverage) {
                    (Pattern::Type(_), Coverage::Type(ty)) => format!("case {ty} _:").into(),
                    (Pattern::Declaration { name, span: at, .. }, Coverage::Type(ty)) => {
                        let ty = ty.clone();
                        self.check_pattern_variable(name, &ty, *at, declared);
                        format!("case {ty} {name}:").into()
                    }
                    (_, Coverage::Constant(_, Literal::Integer { value, .. })) => {
                        format!("case {value}:").into()
                    }
                    (_, Coverage::Constant(_, Literal::String(units))) => {
                        format!("case \"{}\":", String::from_utf16_lossy(units)).into()
                    }
                    _ => Box::from("case:"),
                };
                (Some(test), text, coverage)
            }
        };
        // A declaration pattern never covers null (ECMA-334 7th ed 11.2.2,
        // Declaration pattern), even when it matches every present value.
        let coverage = match coverage {
            Coverage::Type(tested)
                if self.is_value_type(governing)
                    && crate::conversion::nullable_underlying(governing).is_none()
                    && self.pattern_type_covers(&tested, governing) =>
            {
                Coverage::Everything
            }
            other => other,
        };
        if covered.covers(self, governing, &coverage) {
            self.report(Diagnostic::new(DiagnosticKind::SwitchCaseSubsumed, pattern_span));
        }
        let (guard, always_enabled) = match guard {
            None => (None, true),
            Some(syntax) => {
                let bound = self.bind_boolean_condition(syntax, true);
                let version = self.language_version();
                let always_true = version.supports(Feature::PatternCaseLabel)
                    && matches!(self.constant_value(&bound), Some(Literal::Boolean(true)))
                    && guard_has_constant_form(syntax, version);
                (Some(bound), always_true)
            }
        };
        let catch_all = always_enabled && matches!(coverage, Coverage::Everything);
        if always_enabled {
            covered.add(self, governing, coverage);
        }
        BoundSwitchLabel::Pattern {
            test,
            guard,
            text,
            catch_all,
        }
    }

    fn bind_recursive_label(
        &mut self,
        subject: &Expr,
        governing: &TypeSymbol,
        pattern: &lamella_syntax::ast::CompositePattern,
        covered: &mut PatternCoverage,
        declared: &mut Vec<(Box<str>, TypeSymbol)>,
    ) -> (Option<BoundExpr>, Box<str>, Coverage) {
        use lamella_syntax::ast::{PatternDesignation, PatternForm};

        let (test, facts) = self.bind_pattern_tree(subject, pattern, false);
        if matches!(pattern.form, PatternForm::TypedDiscard(_))
            && let BoundExprKind::TypeTest { target, .. } = &test.kind
        {
            let text = format!("case {target} _:").into();
            let coverage = Coverage::Type(target.clone());
            return (Some(test), text, coverage);
        }
        if let PatternForm::Var(_, designation) = &pattern.form {
            match designation {
                PatternDesignation::Name(id) => {
                    self.check_pattern_variable(&id.text, governing, id.span, declared);
                    return (Some(test), format!("case var {}:", id.text).into(), Coverage::Everything);
                }
                PatternDesignation::Discard(_) => {
                    return (None, Box::from("case var _:"), Coverage::Everything);
                }
                PatternDesignation::Tuple(_) => {}
            }
        }
        let coverage = match facts {
            Some(Coverage::Relation(range)) if covered.completes_range(self, governing, &range) => {
                Coverage::Everything
            }
            Some(range @ Coverage::Relation(_)) => range,
            _ if test.known_pattern_result() == Some(true) => Coverage::Everything,
            _ if test.known_pattern_result() == Some(false) => {
                if !covered.everything {
                    self.report(Diagnostic::new(DiagnosticKind::SwitchCaseSubsumed, pattern.span));
                }
                Coverage::Nothing
            }
            Some(facts) => facts,
            None => Coverage::Nothing,
        };
        (Some(test), Box::from("case:"), coverage)
    }

    /// Records the variable bound by this label. The ordinary local declaration check has
    /// already diagnosed any duplicate in the section (ECMA-334 7th ed 7.3, Declarations).
    fn check_pattern_variable(
        &self,
        name: &str,
        ty: &TypeSymbol,
        _span: Span,
        declared: &mut Vec<(Box<str>, TypeSymbol)>,
    ) {
        if self.local_in_current_scope(name) {
            declared.push((name.into(), ty.clone()));
        }
    }

    /// Check whether every non-null value of `tested` matches `covering`.
    /// Only identity, implicit reference and boxing conversions count
    /// (ECMA-334 7th ed 11.4, Pattern exhaustiveness). For a type parameter,
    /// these include conversions to its effective base class and interfaces
    /// (ECMA-334 7th ed 10.2.12, Implicit conversions involving type parameters).
    pub(crate) fn pattern_type_covers(&self, covering: &TypeSymbol, tested: &TypeSymbol) -> bool {
        if covering == tested {
            return true;
        }
        if self.is_value_type(covering) {
            return false;
        }
        self.builtin_implicit_conversion(tested, covering)
    }
}

/// Earlier labels contribute their patterns when the guard is absent or constant true
/// (ECMA-334 7th ed 13.8.3, The switch statement).
#[derive(Default)]
pub(crate) struct PatternCoverage {
    everything: bool,
    products: ProductCoverage,
    types: Vec<TypeSymbol>,
    null: bool,
    strings: BTreeSet<Box<[u16]>>,
    relations: crate::bound::pattern_space::RelationCoverage,
}

/// Binding can fold an expression even when its source form is not permitted in a constant
/// expression (ECMA-334 7th ed 12.23, Constant expressions).
fn guard_has_constant_form(expr: &Expr, version: LanguageVersion) -> bool {
    let permitted = |operand: &Expr| guard_has_constant_form(operand, version);
    match &expr.kind {
        ExprKind::Parenthesized(operand) | ExprKind::Checked(operand) | ExprKind::Unchecked(operand)
        | ExprKind::Cast { operand, .. } | ExprKind::Unary { operand, .. } => permitted(operand),
        ExprKind::Binary { left, right, .. } => permitted(left) && permitted(right),
        ExprKind::Conditional { condition, when_true, when_false } => {
            permitted(condition) && permitted(when_true) && permitted(when_false)
        }
        ExprKind::Literal(_) | ExprKind::Name { .. } | ExprKind::MemberAccess { .. }
        | ExprKind::DefaultValue(_) | ExprKind::SizeOf(_) => true,
        ExprKind::Invocation { receiver, .. } => receiver.contextual_keyword() == Some("nameof"),
        ExprKind::InterpolatedString(_) | ExprKind::ObjectCreation { .. } => {
            version >= LanguageVersion::CSharp8
        }
        _ => false,
    }
}

impl Coverage {
    fn from_test(binder: &Binder, input: &TypeSymbol, pattern: &Pattern, test: &BoundExpr) -> Self {
        if let BoundExprKind::TypeTest { target, .. } = &test.kind
            && !target.is_error()
        {
            return Self::Type(target.clone());
        }
        if matches!(pattern, Pattern::Constant(_))
            && let Some((ty, value)) = binder.switch_pattern_constant(input, test)
        {
            return Self::Constant(ty, value);
        }
        Self::Nothing
    }
}

impl PatternCoverage {
    pub(crate) fn gap_warning(
        &mut self,
        binder: &Binder,
        input: &TypeSymbol,
        arms: &[lamella_syntax::ast::SwitchArm],
        position: u32,
    ) -> Option<DiagnosticKind> {
        self.products.gap_warning(binder, input, arms, position)
    }

    pub(crate) fn is_exhaustive(&self) -> bool {
        self.everything
    }

    /// The last case carries the result for the whole switch. Keep its
    /// test and guard intact because they may also assign variables.
    fn finish_pattern_coverage(&self, sections: &mut [BoundSwitchSection]) {
        if self.everything
            && let Some(BoundSwitchLabel::Pattern { catch_all, .. }) = sections
                .iter_mut()
                .flat_map(|section| &mut section.labels)
                .rfind(|label| matches!(label, BoundSwitchLabel::Pattern { .. }))
        {
            *catch_all = true;
        }
    }

    /// Use the same converted values and type tests for labels and arms.
    /// A guard on the current arm cannot undo an earlier match (C# 8.0
    /// proposal, Recursive Pattern Matching, Switch Expression).
    pub(crate) fn record_arm(
        &mut self,
        binder: &mut Binder,
        input: &TypeSymbol,
        pattern: &Pattern,
        test: Option<&BoundExpr>,
        facts: Option<Coverage>,
        guard: Option<(&Expr, &BoundExpr)>,
    ) -> bool {
        let at = match pattern {
            Pattern::Discard(span) => *span,
            Pattern::Type(ty) | Pattern::Declaration { ty, .. } => ty.span,
            Pattern::Constant(value) => value.span,
            Pattern::Composite(p) => p.span,
        };
        let coverage = match (test, facts) {
            (_, Some(range @ Coverage::Relation(_))) => range,
            (None, _) => Coverage::Everything,
            (Some(test), _) if test.known_pattern_result() == Some(true) => Coverage::Everything,
            (_, Some(facts)) => facts,
            (Some(test), _) => Coverage::from_test(binder, input, pattern, test),
        };
        if self.covers(binder, input, &coverage)
            || test.is_some_and(|test| test.known_pattern_result() == Some(false))
        {
            binder.report(Diagnostic::new(DiagnosticKind::SwitchArmSubsumed, at));
            return false;
        }
        if let Some((syntax, guard)) = guard
            && (binder.constant_value(guard) != Some(Literal::Boolean(true))
                || !guard_has_constant_form(syntax, binder.language_version()))
        {
            self.products.guard(binder, input, &coverage);
            return false;
        }
        let complete = matches!(&coverage, Coverage::Relation(range)
            if self.completes_range(binder, input, range));
        self.add(binder, input, coverage);
        complete
    }

    fn completes_range(&mut self, binder: &Binder, input: &TypeSymbol, range: &Relation) -> bool {
        range.target == *input && !self.everything && if binder.language_version() >= LanguageVersion::CSharp8 {
            self.products.complete(binder, input, range)
        } else {
            self.relations.is_full(range)
        }
    }

    /// The integral and enum rule covers the entire underlying domain,
    /// including values without an enum member (ECMA-334 7th ed 11.4,
    /// Pattern exhaustiveness). Boolean values have a separate domain
    /// (ECMA-334 7th ed 8.3.6, Integral types).
    fn covers_non_null(&self, binder: &Binder, ty: &TypeSymbol) -> bool {
        self.types.iter().any(|t| binder.pattern_type_covers(t, ty))
            || (binder.language_version() >= LanguageVersion::CSharp8
                || binder.integral_constant_type(ty).is_some())
                && self.relations.covers_type(ty)
    }

    fn covers(&mut self, binder: &Binder, input: &TypeSymbol, coverage: &Coverage) -> bool {
        if self.everything {
            return true;
        }
        if binder.language_version() >= LanguageVersion::CSharp8 {
            return self.products.covers(binder, input, coverage);
        }
        let matches_type = |ty| self.types.iter().any(|t| binder.pattern_type_covers(t, ty));
        match coverage {
            Coverage::Everything | Coverage::Nothing | Coverage::Present | Coverage::Read(_)
            | Coverage::And(_) | Coverage::Or(_) | Coverage::Not(_) => false,
            Coverage::Relation(range) => matches_type(&range.target) || self.relations.covers(range),
            Coverage::Type(tested) => self.covers_non_null(binder, tested),
            Coverage::Constant(_, Literal::Null) => self.null,
            Coverage::Constant(ty, value) => {
                matches_type(ty) || match value {
                    Literal::String(s) => self.strings.contains(s),
                    _ => crate::bound::pattern_space::Relation::point(binder, ty, value)
                        .is_some_and(|point| self.relations.covers(&point)),
                }
            }
        }
    }

    fn add(&mut self, binder: &Binder, input: &TypeSymbol, coverage: Coverage) {
        if binder.language_version() >= LanguageVersion::CSharp8 {
            self.everything = self.products.add(binder, input, &coverage);
            return;
        }
        match coverage {
            Coverage::Everything => self.everything = true,
            Coverage::Type(ty) => self.types.push(ty),
            Coverage::Relation(range) => {
                self.relations.insert(&range);
            }
            Coverage::Constant(_, Literal::Null) => self.null = true,
            Coverage::Constant(_, Literal::String(s)) => {
                self.strings.insert(s);
            }
            Coverage::Constant(ty, value) => {
                if let Some(point) = crate::bound::pattern_space::Relation::point(binder, &ty, &value) {
                    self.relations.insert(&point);
                }
            }
            Coverage::Nothing | Coverage::Present | Coverage::Read(_)
            | Coverage::And(_) | Coverage::Or(_) | Coverage::Not(_) => {}
        }
        // A later var pattern still matches null when the earlier
        // labels cover only present values (ECMA-334 7th ed 11.3,
        // Pattern subsumption).
        if !self.everything && (self.null || binder.satisfies_value_type_constraint(input)) {
            let present = crate::conversion::nullable_underlying(input).unwrap_or(input);
            self.everything = self.covers_non_null(binder, present);
        }
    }
}

/// A span to anchor a section-level diagnostic on: its first `case` constant, else
/// its first statement, else the switch's governing expression.
fn section_anchor(section: &SwitchSection, fallback: Span) -> Span {
    section
        .labels
        .iter()
        .find_map(|label| match label {
            SwitchLabel::Case(expr) => Some(expr.span),
            SwitchLabel::Pattern { span, .. } => Some(*span),
            SwitchLabel::Default => None,
        })
        .or_else(|| section.statements.first().map(|statement| statement.span))
        .unwrap_or(fallback)
}

/// Whether an expression written as a statement expression bound to one. An invocation may bind to no call at all:
/// `nameof(x)` is a constant, so it is refused. A binding error is admitted, because it has its own diagnostic.
///
/// **A `Sequence` IS A WRAPPER AND NOT A FORM OF ITS OWN, so the question passes through it to the
/// value.** It appears wherever a lowering had to name an operand more than once, and the source
/// never writes one: a named call that reordered its arguments, a lifted operator, a `?.` chain.
/// Answering `false` for it refused `c[b: 1, a: 43] = 0;` -- an assignment the source wrote
/// correctly -- with a message about what may stand as a statement.
fn binds_to_a_statement_expression(kind: &BoundExprKind) -> bool {
    if let BoundExprKind::Sequence { value, .. } = kind {
        return binds_to_a_statement_expression(&value.kind);
    }
    matches!(
        kind,
        BoundExprKind::Assignment { .. }
            | BoundExprKind::Call { .. }
            | BoundExprKind::ObjectCreation { .. }
            | BoundExprKind::Postfix { .. }
            | BoundExprKind::Unary {
                operator: UnaryOperator::PreIncrement | UnaryOperator::PreDecrement,
                ..
            }
            | BoundExprKind::Await { .. }
            | BoundExprKind::Error
    )
}

/// Whether `syntax`, bound as `bound`, may stand where only a statement expression may: as an expression statement, in
/// a `for` statement's lists, or as the body of a lambda converted to a delegate that returns nothing.
///
/// The written form decides: an invocation, an object creation, an assignment, and an increment or decrement (ECMA-334
/// 2nd ed 15.6, Expression statements), and from C# 5 an `await` (5th ed 13.7, Expression statements). So `a + b` is
/// not a statement when it calls a user-defined operator, and neither is a call in parentheses or in `checked`.
pub(crate) fn is_statement_expression_as_written(syntax: &Expr, bound: &BoundExprKind) -> bool {
    match &syntax.kind {
        ExprKind::ObjectCreation { initializer: Some(_), .. }
            if matches!(bound, BoundExprKind::Sequence { .. }) => true,
        ExprKind::Assignment { .. }
        | ExprKind::PostfixUnary { .. }
        | ExprKind::Deconstruction { .. }
        | ExprKind::Error => true,
        ExprKind::Invocation { .. } if crate::bound::reference_results::reference_invocation(bound) => true,
        ExprKind::Invocation { .. }
        | ExprKind::ObjectCreation { .. }
        | ExprKind::Unary { operator: UnaryOperator::PreIncrement | UnaryOperator::PreDecrement, .. }
        | ExprKind::Await(_) => binds_to_a_statement_expression(bound),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::resolve::TypeTable;
    use lamella_syntax::parser::parse_statement;

    #[test]
    fn scoped_labels_in_sibling_blocks_and_switches_have_distinct_targets() {
        let source = "{ { goto done; done: ; } { goto done; done: ; }
            switch (1) { case 1: goto done; done: break; }
            switch (2) { case 2: goto done; done: break; } }";
        let parsed = parse_statement(source);
        assert!(parsed.diagnostics.is_empty(), "{:?}", parsed.diagnostics);
        let mut binder = Binder::new();
        let body = binder.bind_statement(&parsed.statement);
        assert!(binder.into_diagnostics().is_empty());
        let diagnostics = crate::flow::check_labels(&body);
        assert!(diagnostics.is_empty(), "{diagnostics:?}");
        let mut pending = alloc::vec![&body];
        let mut declarations = alloc::collections::BTreeSet::new();
        let mut targets = alloc::collections::BTreeSet::new();
        while let Some(statement) = pending.pop() {
            match &statement.kind {
                BoundStmtKind::Labeled { label, .. } => { declarations.insert(label.clone()); }
                BoundStmtKind::Goto(label) => { targets.insert(label.clone()); }
                _ => {}
            }
            pending.extend(statement.children());
        }
        assert_eq!(declarations.len(), 4);
        assert_eq!(declarations, targets);
    }

    #[test]
    fn scoped_labels_do_not_make_a_sibling_label_reachable_or_referenced() {
        let source = "{ { goto same; same: ; } { return; same: ; } }";
        let mut binder = Binder::new();
        let body = binder.bind_statement(&parse_statement(source).statement);
        let diagnostics = crate::flow::check_labels(&body);
        assert_eq!(diagnostics.iter().map(Diagnostic::code).collect::<Vec<_>>(), [164]);
        let unreachable = crate::flow::check_unreachable(&body);
        assert_eq!(unreachable.len(), 1, "{unreachable:?}");
        assert_eq!(unreachable[0].span.start as usize, source.rfind("same:").unwrap());
    }

    #[test]
    fn scoped_labels_reject_jumps_into_blocks_and_overlapping_declarations() {
        for source in [
            "{ goto missing; { missing: ; } }",
            "{ { goto missing; } { missing: ; } }",
            "{ switch (1) { case 1: missing: break; } goto missing; }",
        ] {
            let body = Binder::new().bind_statement(&parse_statement(source).statement);
            let diagnostics = crate::flow::check_labels(&body);
            assert!(diagnostics.iter().any(|item| matches!(
                &item.kind, DiagnosticKind::UndefinedLabel { label } if &**label == "missing"
            )), "{source}: {diagnostics:?}");
        }
        for source in [
            "{ same: ; { same: ; } }",
            "{ { same: ; } same: ; }",
            "{ same: same: ; }",
            "{ switch (1) { case 1: same: break; case 2: same: break; } }",
        ] {
            let body = Binder::new().bind_statement(&parse_statement(source).statement);
            let diagnostics = crate::flow::check_labels(&body);
            assert!(diagnostics.iter().any(|item| matches!(
                &item.kind, DiagnosticKind::DuplicateLabel { label } if &**label == "same"
            )), "{source}: {diagnostics:?}");
        }
    }

    #[test]
    fn scoped_labels_keep_ancestor_chains_and_switch_sections_visible_in_every_dialect() {
        for version in LanguageVersion::ALL_SELECTABLE {
            let source = "{ { { goto leave; } leave: ; } { { goto leave; } leave: ; }
                switch (1) { case 1: goto shared; case 2: shared: break; }
                { goto first; first: second: goto second; } }";
            let parsed = parse_statement(source);
            assert!(parsed.diagnostics.is_empty(), "{:?}", parsed.diagnostics);
            let mut binder = Binder::new();
            binder.set_language_version(version);
            for _ in 0..2 {
                binder.bind_method(None, "M", TypeSymbol::Special(SpecialType::Void),
                    &[], &[], true, false, &parsed.statement);
            }
            let diagnostics = binder.into_diagnostics();
            assert!(diagnostics.is_empty(), "{version:?}: {diagnostics:?}");
        }
    }

    #[test]
    fn scoped_labels_keep_nested_function_flow_separate() {
        let source = "delegate int F(); class C {
            static int M() { goto outer; outer: ;
                int Local() { goto done; done: return 1; }
                F f = () => { goto done; done: return 2; };
                return Local() + f(); }
        }";
        let parsed = lamella_syntax::parser::parse_compilation_unit(source);
        assert!(parsed.diagnostics.is_empty(), "{:?}", parsed.diagnostics);
        let diagnostics = crate::bind_compilation_unit_with_dialect(
            &parsed.unit, &[], false, LanguageVersion::CSharp7_3);
        assert!(diagnostics.is_empty(), "{diagnostics:?}");
    }

    #[test]
    fn scoped_labels_cannot_be_targeted_from_a_nested_function() {
        for declaration in [
            "int Local() { goto outside; } return Local();",
            "F f = () => { goto outside; }; return f();",
        ] {
            let source = format!("delegate int F(); class C {{ static int M() {{
                goto outside; outside: ; {declaration} }} }}");
            let parsed = lamella_syntax::parser::parse_compilation_unit(&source);
            assert!(parsed.diagnostics.is_empty(), "{:?}", parsed.diagnostics);
            let diagnostics = crate::bind_compilation_unit_with_dialect(
                &parsed.unit, &[], false, LanguageVersion::CSharp7_3);
            assert!(diagnostics.iter().any(|item| matches!(
                &item.kind, DiagnosticKind::UndefinedLabel { label } if &**label == "outside"
            )), "{source}: {diagnostics:?}");
        }
    }

    #[test]
    fn scoped_labels_in_a_submission_see_only_their_own_or_ancestor_blocks() {
        let parsed = parse_statement("{ goto outer; outer: ;
            { goto same; same: goto outer; } { goto same; same: ; } }");
        let StmtKind::Block(statements) = parsed.statement.kind else { panic!("block") };
        let mut binder = Binder::new();
        let submission = binder.bind_submission(TypeSymbol::Named(["Session".into()].into()),
            "receiver", &statements, None, BTreeMap::new(), BTreeMap::new());
        let diagnostics = crate::flow::check_labels(&submission.body);
        assert!(diagnostics.is_empty(), "{diagnostics:?}");
    }

    #[test]
    fn using_an_incomplete_reference_hierarchy_does_not_claim_a_conversion_error() {
        use crate::symbols::{Model, TypeInfo, TypeKind};

        for version in [
            LanguageVersion::CSharp2,
            LanguageVersion::CSharp7_3,
            LanguageVersion::DEFAULT,
        ] {
            for resource in ["using (value) {}", "using (Resource held = value) {}"] {
                let mut model = Model::new();
                let mut info = TypeInfo::new("", "Resource", TypeKind::Class);
                info.is_external = true;
                info.base = Some(TypeSymbol::Named(["UnavailableBase".into()].into()));
                model.insert(info);
                let mut binder = Binder::with_model(model);
                binder.set_language_version(version);
                binder.enter_scope();
                binder.declare_local("value", TypeSymbol::Named(["Resource".into()].into()));
                binder.bind_statement(&parse_statement(resource).statement);
                let diagnostics = binder.into_diagnostics();
                assert!(
                    !diagnostics
                        .iter()
                        .any(|diagnostic| diagnostic.code() == 1674),
                    "{version:?} {resource}: {diagnostics:?}"
                );
            }
        }
    }

    fn codes(source: &str) -> Vec<u16> {
        codes_at(source, lamella_syntax::version::LanguageVersion::DEFAULT)
    }

    /// [`codes`] with the rung NAMED, for the rows whose subject is a particular dialect.
    ///
    fn codes_at(source: &str, version: lamella_syntax::version::LanguageVersion) -> Vec<u16> {
        let mut binder = Binder::new();
        binder.set_language_version(version);
        binder.enter_scope();
        binder.bind_statement(&parse_statement(source).statement);
        binder
            .into_diagnostics()
            .iter()
            .map(Diagnostic::code)
            .collect()
    }

    #[test]
    fn a_switch_section_whose_endpoint_is_reachable_falls_through() {

        assert_eq!(codes("{ int n = 1; switch (n) { case 0: if (n > 0) break; } }"), [8070]);
        assert_eq!(codes("switch (1) { case 0: if (1 > 0) break; }"), []);
        assert_eq!(codes("switch (1) { case 0: break; }"), []);
        assert_eq!(codes("switch (1) { case 0: { break; } }"), []);
        assert_eq!(codes("switch (1) { case 0: if (1 > 0) break; else break; }"), []);
        assert_eq!(codes("switch (1) { case 0: case 1: break; }"), []);
        assert_eq!(codes("switch (1) { case 0: while (true) { } }"), []);
        assert_eq!(codes("switch (1) { case 0: while (true) { break; } }"), [8070]);
        assert_eq!(codes("switch (1) { case 0: goto case 1; case 1: break; }"), []);
    }

    /// A `try` transfers out of its section when its body and every handler do (8.10). A predicate
    /// with no arm for it reports CS8070 on every shape below, all of which csc compiles.
    ///
    /// **THE `lock` AND `using` ROWS ARE THE POINT, NOT AN EXTRA.** The arm list already NAMED
    /// both constructs, so a reader had every reason to believe they were covered; binding
    /// desugars each of them into a block ending in a `try`, so the node that arrives is a `Try`
    /// and the arm bearing their names is reached by nothing. Naming a construct is not covering
    /// it, and only a row can tell the two apart.
    #[test]
    fn a_try_transfers_out_of_its_section_when_its_body_does() {
        assert_eq!(codes("switch (1) { case 0: try { break; } finally { } }"), []);
        assert_eq!(
            codes("switch (1) { case 0: try { break; } catch { break; } }"),
            []
        );
        assert_eq!(codes("switch (1) { case 0: lock (this) { break; } }"), []);
        assert_eq!(
            codes("switch (1) { case 0: try { break; } catch { } }"),
            [8070]
        );
        assert_eq!(codes("switch (1) { case 0: try { } finally { } }"), [8070]);
        assert_eq!(
            codes("switch (1) { case 0: try { } finally { while (true) { break; } } }"),
            [8070]
        );
    }

    /// `@var` is the identifier `var` (9.4.2), so it is an ordinary type name in every position --
    /// including the one where the keyword would otherwise take over. With no type of that name
    /// declared it is CS0246, csc's answer, and NOT the CS0825 the resolver reserves for the
    /// contextual keyword: that message is a claim about a keyword this spelling deliberately is
    /// not. Until the parser recorded the prefix, the same source INFERRED a type and compiled.
    #[test]
    fn a_verbatim_var_is_an_ordinary_type_name() {
        let iso1 = lamella_syntax::version::LanguageVersion::CSharp1;
        assert_eq!(codes_at("@var v = 42;", iso1), [246]);
        assert_eq!(codes_at("var v = 42;", iso1), [8022]);
    }

    #[test]
    fn well_typed_locals_and_conditions_are_clean() {
        assert_eq!(codes("int x = 1;"), []);
        assert_eq!(codes("long n = 1;"), []);
        assert_eq!(codes("while (true) ;"), []);
        assert_eq!(codes("{ int x = 1; int y = x + 2; }"), []);
    }

    #[test]
    fn switch_on_bool_is_gated_as_a_post_1_0_feature() {
        let iso1 = lamella_syntax::version::LanguageVersion::CSharp1;
        assert_eq!(
            codes_at("{ bool b = true; switch (b) { case true: break; } }", iso1),
            [8022]
        );
        assert_eq!(codes_at("{ int n = 1; switch (n) { case 1: break; } }", iso1), []);
    }

    #[test]
    fn a_widening_initializer_gets_a_conversion_node() {
        use crate::bound::{BoundExprKind, ConversionKind};

        let mut binder = Binder::new();
        binder.enter_scope();
        let stmt = binder.bind_statement(&parse_statement("long x = 1;").statement);
        let BoundStmtKind::Local { declarators, .. } = &stmt.kind else {
            panic!("expected a local declaration");
        };
        let init = declarators[0].initializer.as_ref().expect("initializer");
        assert_eq!(init.ty, TypeSymbol::Special(SpecialType::Int64));
        assert!(matches!(
            init.kind,
            BoundExprKind::Conversion {
                conversion: ConversionKind::ImplicitNumeric,
                ..
            }
        ));

        let mut binder = Binder::new();
        binder.enter_scope();
        let stmt = binder.bind_statement(&parse_statement("int y = 1;").statement);
        let BoundStmtKind::Local { declarators, .. } = &stmt.kind else {
            panic!("expected a local declaration");
        };
        let init = declarators[0].initializer.as_ref().expect("initializer");
        assert!(matches!(init.kind, BoundExprKind::Literal(_)));
    }

    #[test]
    fn bad_initializer_conversion_is_cs0029() {
        assert_eq!(codes("int x = true;"), [29]);
        assert_eq!(codes("bool b = 1;"), [29]);
    }

    #[test]
    fn a_non_bool_condition_is_cs0029() {
        assert_eq!(codes("if (1) ;"), [29]);
        assert_eq!(codes("while (\"x\") ;"), [29]);
    }

    #[test]
    fn a_local_goes_out_of_scope_after_its_block() {
        assert_eq!(codes("{ { int x = 1; } int y = x + 0; }"), [103]);
    }

    #[test]
    fn switch_try_using_lock_bind_their_parts() {
        assert_eq!(
            codes("switch (1) { case 1: int a = 2; break; default: break; }"),
            []
        );
        assert_eq!(codes("try { } catch { }"), []);
        assert_eq!(codes("{ int x = true; }"), [29]);
        assert_eq!(codes("{ int n = 1; lock (n) { int m = n; } }"), [185]);
        assert_eq!(codes("using (int r = 5) { int s = r; }"), [1674]);
        assert_eq!(codes("checked { int v = 1; }"), []);
        assert_eq!(codes("done: ;"), []);
    }

    #[test]
    fn bound_statements_retain_their_source_span() {
        let parsed = parse_statement("int x = 1;");
        let mut binder = Binder::new();
        binder.enter_scope();
        let bound = binder.bind_statement(&parsed.statement);
        assert_eq!(bound.span, parsed.statement.span);
    }

    #[test]
    fn loops_and_jumps_check_conditions_and_scope() {
        assert_eq!(codes("for (int i = 0; i < 10; i = i + 1) ;"), []);
        assert_eq!(codes("for (int i = 0; i; i = i + 1) ;"), [29]);
        assert_eq!(codes("do ; while (1);"), [29]);
        assert_eq!(codes("while (true) break;"), []);
        assert_eq!(codes("throw;"), [156]);
        assert_eq!(
            codes("for (int i = 0; i < 3; i = i + 1) { int j = i; }"),
            []
        );
    }

    #[test]
    fn local_declaration_types_resolve_against_the_world() {
        let mut world = TypeTable::new();
        world.insert("", "Widget");
        let mut binder = Binder::with_world(world);
        binder.enter_scope();
        binder.bind_statement(&parse_statement("Widget w;").statement);
        assert!(binder.diagnostics().is_empty());
        binder.bind_statement(&parse_statement("Gadget g;").statement);
        assert_eq!(
            binder
                .diagnostics()
                .iter()
                .map(Diagnostic::code)
                .collect::<Vec<_>>(),
            [246]
        );
    }

    #[test]
    fn own_initializer_assignments_bind_the_declared_local() {
        for version in [LanguageVersion::CSharp1, LanguageVersion::DEFAULT] {
            for source in [
                "{ int value = (value = 17); value = value + 1; }",
                "{ int first = (first = 3), second = (second = first + 4); first = second; }",
                "{ int value = (value = 3) + value; value = value + 1; }",
                "for (int value = (value = 2); value < 4; value++) { }",
            ] {
                let mut binder = Binder::new();
                binder.set_language_version(version);
                binder.enter_scope();
                let bound = binder.bind_statement(&parse_statement(source).statement);
                assert!(binder.diagnostics().is_empty(), "{source}: {:?}", binder.diagnostics());
                let flow = crate::flow::check_definite_assignment(&bound, &[], &[], binder.model(), &[]);
                assert!(flow.is_empty(), "{source}: {flow:?}");
            }
        }
    }

    #[test]
    fn own_initializer_reads_require_definite_assignment() {
        for version in [LanguageVersion::CSharp1, LanguageVersion::DEFAULT] {
            for source in ["{ int value = value; }", "{ int value = (value = value + 1); }"] {
                let mut binder = Binder::new();
                binder.set_language_version(version);
                binder.enter_scope();
                let bound = binder.bind_statement(&parse_statement(source).statement);
                assert!(binder.diagnostics().is_empty(), "{source}: {:?}", binder.diagnostics());
                let flow = crate::flow::check_definite_assignment(&bound, &[], &[], binder.model(), &[]);
                assert_eq!(flow.iter().map(Diagnostic::code).collect::<Vec<_>>(), [165], "{source}");
            }
        }
    }
}
