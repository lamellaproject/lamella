//! Read record headers and build the members selected by the binder.

pub(super) mod equality;
mod headers;
mod modifiers;
pub(super) mod printing;
pub(super) mod state;
pub mod derived;

use super::{
    AttributeSection, BTreeSet, Box, DiagnosticKind, Feature, InitializerRefs, Keyword, Member, Modifier,
    NamespaceDecl, NamespaceMember, OverloadableOperator, Parameter, ParameterModifier, Parser, Punctuator,
    QualifiedName, Span, TokenKind, TypeDecl, TypeKind, TypeParameter, TypeRef, TypeRefKind,
    VariableDeclarator, Vec, token_spelling,
};

/// A record member keeps its role whether the compiler supplies it or
/// the source declares a matching signature.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum RecordRole {
    /// A property for one position in the header.
    Position,
    /// The constructor declared by a parameter list.
    Primary,
    /// The constructor used by the clone.
    Copy,
    /// The implicit parameterless constructor.
    DefaultConstructor,
    /// The property that identifies the record type for equality.
    EqualityContract,
    /// The overload of Equals with the record as its parameter.
    TypedEquals,
    /// The parameterless hash method.
    Hash,
    /// The parameterless string conversion.
    ToString,
    /// The printing method that takes a string builder.
    PrintMembers,
    /// The method that returns the positional values through output parameters.
    Deconstruct,
    /// The override of Equals that takes an object.
    ObjectEquals,
    /// This method copies the receiver (C# 9 proposal, Records, `with` expression).
    Clone,
    /// The equality operator on two records of this type.
    Equality,
    /// The inequality operator on two records of this type.
    Inequality,
    /// The sealed override of Equals that takes the immediate base record.
    BaseEquals,
}

/// Keep the token locations needed when the binder checks a record header.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RecordParameterSpans {
    /// Each invalid modifier gets a diagnostic on its own token.
    pub invalid_modifiers: Vec<Span>,
    /// Each section span maps to its target token and whether it starts with @.
    pub targets: alloc::collections::BTreeMap<Span, (Span, bool)>,
}

/// An attribute section with no destination after the binder selects the positional members.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IgnoredRecordTarget {
    /// The target word as it appears in the diagnostic.
    pub name: Box<str>,
    /// The token following the opening bracket.
    pub span: Span,
    /// Whether the target names a known attribute location.
    pub recognized: bool,
    /// Whether this parameter supplies a generated property and backing field.
    pub generated: bool,
}

/// The written members stay in their original part and precede its generated members.
/// The binder and emitter share this description of the resulting declaration.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RecordLayout {
    /// Number of members in the source before expansion.
    pub written: usize,
    /// One entry for each member. An unrelated overload has no role.
    pub roles: Vec<Option<RecordRole>>,
    /// Whether any part has a primary constructor.
    pub has_primary: bool,
    /// Whether another part already supplied the parameter list.
    pub duplicate_list: bool,
    /// Whether any part declares the parameterless hash method.
    pub written_hash: bool,
    /// Names that conflict with a positional property. Each span belongs to this part.
    pub position_conflicts: Vec<(Box<str>, Span)>,
    /// The last source file whose initializers can read the primary parameters.
    pub last_part_unit: usize,
    /// The source file that owns the spans of this part.
    pub unit: usize,
    /// The binder reports one warning for each section it leaves out.
    pub ignored_targets: Vec<IgnoredRecordTarget>,
    /// Whether an earlier declaration supplies the name for errors on the whole record.
    pub secondary_part: bool,
    /// The generated clone has its own signature and explicitly overrides the base clone.
    pub covariant_clone: bool,
    /// Report a conflict between the primary and copy constructors on this part's name.
    pub primary_copy_conflict: bool,
}

/// Collect the signatures that replace generated declarations across all
/// parts of a record (C# 9 proposal, Records, Members of a record type).
#[derive(Default)]
pub struct RecordMemberChoices<'a> {
    /// The source declarations in compilation order.
    pub parts: Vec<&'a TypeDecl>,
    /// Positions where a declaration already occupies the name.
    pub written_positions: BTreeSet<Box<str>>,
    /// Roles already filled by written members.
    pub written: BTreeSet<RecordRole>,
    /// An instance constructor that prevents an implicit parameterless one.
    pub constructor: bool,
    /// A generated position can hide a finalizer in the reference assembly.
    pub hides_finalizer: bool,
    /// Avoid generating methods that would repeat a reported name conflict.
    pub conflicting_methods: BTreeSet<Box<str>>,
    /// Instance fields from the written parts, with their resolved comparer types.
    pub fields: Vec<(Box<str>, TypeRef)>,
    /// Whether the target supplies the stack check used by the printer.
    pub has_stack_guard: bool,
    /// The record type with arguments for every generic type that encloses it and for the record itself.
    pub self_type: Option<TypeRef>,
    /// Whether a base in any part resolves to a class other than object.
    pub has_class_base: bool,
    /// Whether a part of the record lists the exact equality interface for this type.
    pub written_equatable: bool,
    /// Positions that override abstract properties, with the parameter names' locations.
    pub position_overrides: alloc::collections::BTreeMap<Box<str>, Span>,
    /// The inherited signatures of a record with a resolved record base.
    pub derived: Option<derived::DerivedRecord>,
    /// Mutable fields whose ToString override can update the stored value.
    pub mutable_print_fields: BTreeSet<Box<str>>,
    /// Number of instance fields declared in parts before the primary parameter list.
    pub fields_before_positions: usize,
    /// A type named System can change the meaning of generic library signatures during emission.
    pub system_type_collision: bool,
}

impl RecordMemberChoices<'_> {
    // Start the comparer and stack check at global::System so a property
    // named System cannot capture either lookup (C# 9 proposal, Records,
    // Equality members and Printing members). Keep ordinary lookup when
    // it can diagnose a type collision that would corrupt IEquatable<R>.
    pub(super) fn system_namespace(&self, span: Span) -> super::Expr {
        if self.system_type_collision {
            return super::Expr::name(Box::from("System"), span);
        }
        let global = super::Expr::name(crate::ast::alias_qualifier_part("global"), span);
        super::synth_member(global, "System", span)
    }

    pub(super) fn default_comparer(&self, ty: TypeRef, span: Span) -> super::Expr {
        let comparer = super::synth_comparer(self.system_namespace(span), ty, span);
        super::synth_member(comparer, "Default", span)
    }

    pub(super) fn add_equatable(&self, declaration: &mut TypeDecl, interface: TypeRef) {
        if !self.written_equatable {
            declaration.bases.push(interface);
        }
    }

    pub(super) fn record_type_syntax(&self, declaration: &TypeDecl, span: Span) -> TypeRef {
        self.self_type.clone().unwrap_or_else(|| TypeRef {
            kind: TypeRefKind::Name(alloc::vec![declaration.name.clone()]),
            span,
            verbatim_name: false,
        })
    }

    pub(super) fn generate(&self, role: RecordRole) -> bool {
        !self.written.contains(&role)
    }

    pub(super) fn position_modifiers(&self, name: &str) -> Vec<Modifier> {
        if self.position_overrides.contains_key(name) {
            alloc::vec![Modifier::Public, Modifier::Override]
        } else if self.hides_finalizer && name == "Finalize" {
            alloc::vec![Modifier::Public, Modifier::New]
        } else {
            alloc::vec![Modifier::Public]
        }
    }

    // Only a generated property needs a store from the primary parameter.
    // A written member supplies its own storage and initializer (C# 9
    // proposal, Records, Members of a record type and Properties).
    pub(super) fn generated_positions<'a>(
        &'a self,
        parameters: &'a [Parameter],
    ) -> impl Iterator<Item = &'a Parameter> {
        parameters.iter().filter(|p| !self.written_positions.contains(&p.name))
    }
}

/// The binder uses the same parameter syntax to resolve the primary signature
/// and to bind its body after it knows which properties to generate.
#[must_use]
pub fn primary_constructor(
    declaration: &TypeDecl,
    parameters: Vec<Parameter>,
    span: Span,
    body: Option<super::Stmt>,
) -> Member {
    Member::Constructor {
        modifiers: alloc::vec![Modifier::Public],
        name: declaration.name.clone(),
        name_span: span,
        parameters,
        is_vararg: false,
        initializer: record_base_call(declaration),
        body,
        header_span: span,
        attributes: Vec::new(),
        span,
    }
}

// A written argument list uses the same overload and evaluation rules as a
// base initializer (C# 9 proposal, Records, Primary Constructor).
fn record_base_call(declaration: &TypeDecl) -> Option<super::ConstructorInitializer> {
    let record = declaration.record.as_ref()?;
    let span = record.base_argument_span?;
    Some(super::ConstructorInitializer {
        kind: super::ConstructorInitializerKind::Base,
        arguments: record.base_arguments.clone()?,
        span,
        call_span: span,
    })
}

/// Append the selected declarations to the part that owns the generated bodies.
pub fn expand_record(declaration: &mut TypeDecl, choices: &RecordMemberChoices<'_>) {
    let start = declaration.members.len();
    let written_bases = declaration.bases.len();
    super::synthesize_record_members(declaration, choices);
    if let Some(derived) = &choices.derived
        && choices.generate(RecordRole::BaseEquals)
    {
        declaration.members.push(derived.base_equals());
    }
    if !choices.conflicting_methods.is_empty() {
        // If the conflict prevents generation of Equals, adding IEquatable
        // would report a missing implementation for the same error.
        if choices.conflicting_methods.contains("Equals") && choices.generate(RecordRole::TypedEquals) {
            declaration.bases.truncate(written_bases);
        }
        let mut generated = declaration.members.split_off(start);
        generated.retain(|member| {
            !matches!(member, Member::Method { name, .. } if choices.conflicting_methods.contains(name))
        });
        declaration.members.append(&mut generated);
    }
    let Some(record) = &mut declaration.record else {
        return;
    };
    let layout = record.layout.get_or_insert_with(|| {
        Box::new(RecordLayout {
            written: start,
            has_primary: record.parameters.is_some(),
            roles: alloc::vec![None; start],
            ..RecordLayout::default()
        })
    });
    layout.covariant_clone = choices.derived.as_ref().is_some_and(|d| d.inherited_clone_result.is_none());
    let mut primary = record.parameters.is_some() && choices.generate(RecordRole::Primary);
    let sealed = choices.parts.iter().any(|part| part.modifiers.contains(&Modifier::Sealed));
    let abstract_record = choices.parts.iter().any(|part| part.modifiers.contains(&Modifier::Abstract));
    for member in &mut declaration.members[start..] {
        let role = match member {
            Member::Property { name, setter: None, .. } if name.as_ref() == "EqualityContract" => {
                RecordRole::EqualityContract
            }
            Member::Property { name, getter, setter, span, .. } => {
                // Override errors belong to the parameter that supplies the property.
                if let Some(location) = choices.position_overrides.get(name) {
                    *span = *location;
                    for accessor in getter.iter_mut().chain(setter.iter_mut()) {
                        accessor.keyword_span = *location;
                        accessor.span = *location;
                    }
                }
                RecordRole::Position
            }
            Member::Constructor { .. } if primary => {
                primary = false;
                RecordRole::Primary
            }
            Member::Constructor { parameters, .. } if parameters.is_empty() => RecordRole::DefaultConstructor,
            Member::Constructor { .. } => RecordRole::Copy,
            Member::Method { name, parameters, modifiers, .. } => match name.as_ref() {
                "Equals" if modifiers.contains(&Modifier::Sealed) => RecordRole::BaseEquals,
                "Equals" => match parameters[0].ty.kind {
                    TypeRefKind::Predefined(super::PredefinedType::Object) => RecordRole::ObjectEquals,
                    _ => RecordRole::TypedEquals,
                },
                "<Clone>$" => RecordRole::Clone,
                "GetHashCode" => RecordRole::Hash,
                "ToString" => RecordRole::ToString,
                "PrintMembers" => RecordRole::PrintMembers,
                "Deconstruct" => RecordRole::Deconstruct,
                _ => unreachable!("unexpected generated method"),
            },
            Member::Operator { operator: OverloadableOperator::Equality, .. } => RecordRole::Equality,
            Member::Operator { operator: OverloadableOperator::Inequality, .. } => RecordRole::Inequality,
            _ => unreachable!("unexpected generated record member"),
        };
        if abstract_record {
            modifiers::abstract_member(&mut declaration.modifiers, member, role);
        }
        if sealed {
            modifiers::sealed_member(member, role);
        }
        if let Some(derived) = &choices.derived {
            derived.override_member(member, role);
        }
        layout.roles.push(Some(role));
    }
}

// An escape, a verbatim prefix or a formatting character makes the spelling
// longer even if the lexer returns the same identifier.
fn is_record_word(name: &str, span: Span) -> bool {
    name == "record" && span.len() == 6
}

#[cfg(test)]
pub(super) fn expanded_sample(source: &str) -> super::CompilationUnit {
    let parsed = super::parse_compilation_unit_with(
        source,
        super::LexOptions {
            version: super::LanguageVersion::CSharp11,
            ..super::LexOptions::default()
        },
    );
    assert!(parsed.diagnostics.is_empty(), "{:?}", parsed.diagnostics);
    let mut unit = parsed.unit;
    let NamespaceMember::Type(declaration) = &mut unit.members[0] else {
        panic!("expected a record");
    };
    let written = declaration.clone();
    let choices = RecordMemberChoices {
        parts: alloc::vec![&written],
        fields: written.members.iter().filter_map(|member| match member {
            Member::Field { ty, declarators, .. } => Some(declarators.iter().map(|d| (d.name.clone(), ty.clone()))),
            _ => None,
        }).flatten().collect(),
        ..RecordMemberChoices::default()
    };
    expand_record(declaration, &choices);
    unit
}

impl Parser {
    fn record_word_at(&self, position: usize) -> bool {
        self.tokens.get(position).is_some_and(|token| {
            !token.verbatim
                && matches!(&token.kind, TokenKind::Identifier(name) if is_record_word(name, token.span))
        })
    }

    /// Look ahead from the candidate keyword, including when a modifier
    /// precedes it (C# 9 proposal, Records, and C# 10 proposal, Record structs).
    pub(super) fn record_header_at(&self, position: usize) -> bool {
        self.record_word_at(position)
            && matches!(
                self.tokens.get(position + 1).map(|next| &next.kind),
                Some(TokenKind::Identifier(_) | TokenKind::Keyword(Keyword::Class | Keyword::Struct))
            )
    }

    /// In earlier versions, keep a possible field, method or property of
    /// type `record`. Send an unambiguous nested declaration to the version
    /// check (C# 9 proposal, Records, and C# 10 proposal, Record structs).
    fn earlier_record_header(&self, modifiers: &[Modifier]) -> bool {
        if !self.record_declaration_here() {
            return false;
        }
        if matches!(self.tokens[self.position + 1].kind, TokenKind::Keyword(_)) {
            return true;
        }
        let next = self.position + 2;
        match self.tokens.get(next).map(|token| &token.kind) {
            Some(TokenKind::Punctuator(Punctuator::LessThan)) => self.earlier_generic_record(next, modifiers),
            Some(TokenKind::Punctuator(Punctuator::Colon)) => true,
            Some(TokenKind::Punctuator(Punctuator::OpenParen)) => match self.token_after_brackets(next) {
                Some(TokenKind::Punctuator(Punctuator::Colon)) => true,
                Some(TokenKind::Punctuator(Punctuator::Semicolon)) => {
                    modifiers.contains(&Modifier::Sealed) && !modifiers.contains(&Modifier::Override)
                }
                _ => false,
            },
            Some(TokenKind::Punctuator(Punctuator::OpenBrace)) => {
                for token in &self.tokens[next + 1..] {
                    match &token.kind {
                        TokenKind::Punctuator(Punctuator::OpenBracket) => return false,
                        TokenKind::Keyword(
                            Keyword::Public | Keyword::Private | Keyword::Protected
                            | Keyword::Internal | Keyword::Readonly,
                        ) => continue,
                        TokenKind::Identifier(name) => return !matches!(&**name, "get" | "set" | "init"),
                        _ => return true,
                    }
                }
                false
            }
            _ => false,
        }
    }

    pub(super) fn nested_record_here(&mut self, modifiers: &[Modifier]) -> bool {
        if modifiers.contains(&Modifier::Const) {
            return false;
        }
        if !self.version.supports(Feature::Records) {
            return self.earlier_record_header(modifiers);
        }
        if self.record_declaration_here() {
            return true;
        }
        // A constructor can be named `record`. Otherwise an unescaped
        // keyword here needs a declaration name. Keep the member parser
        // at the type so it can recover the rest of a malformed header.
        if self.record_word_at(self.position) && !self.next_is(Punctuator::OpenParen) {
            let at = self.tokens[self.position + 1].span.start;
            self.report(DiagnosticKind::IdentifierExpected, Span::empty_at(at));
        }
        false
    }

    /// A submission can begin with an ordinary local declaration. Keep that
    /// reading of `record x;` in earlier versions, but let a modified type
    /// declaration reach its version check.
    pub(super) fn record_after_modifiers(&mut self, start: usize) -> bool {
        if !self.record_declaration_here()
            || matches!(self.tokens[start].kind, TokenKind::Keyword(Keyword::Const))
        {
            return false;
        }
        self.version.supports(Feature::Records)
            || (self.position != start
                && !(matches!(
                    self.tokens[start].kind,
                    TokenKind::Keyword(Keyword::Static | Keyword::Unsafe | Keyword::Extern)
                ) && self.local_function_here()))
    }

    pub(super) fn warn_record_name(&mut self, name: &str, span: Span) {
        if self.version.supports(Feature::Records) && is_record_word(name, span) {
            self.report(DiagnosticKind::RecordAsTypeName, span);
        }
    }

    pub(super) fn warn_record_type_parameters(&mut self, parameters: &[TypeParameter]) {
        for parameter in parameters {
            self.warn_record_name(&parameter.name, parameter.span);
        }
    }

    pub(super) fn check_record_names_and_modifiers(&mut self, declaration: &NamespaceMember) {
        match declaration {
            NamespaceMember::Type(ty) => {
                self.warn_record_name(&ty.name, ty.name_span);
                self.warn_record_type_parameters(&ty.type_parameters);
                for member in &ty.members {
                    if let Member::Method { type_parameters, .. } = member {
                        self.warn_record_type_parameters(type_parameters);
                    }
                    if let Member::Field {
                        const_span: Some(_),
                        ty,
                        declarators,
                        ..
                    } = member
                    {
                        self.check_record_constants(true, ty, declarators);
                    }
                }
                if ty.record.is_some() && self.version.supports(Feature::Records) {
                    self.check_record_modifiers(ty);
                }
            }
            NamespaceMember::Enum(ty) => self.warn_record_name(&ty.name, ty.name_span),
            NamespaceMember::Delegate(ty) => {
                self.warn_record_name(&ty.name, ty.name_span);
                self.warn_record_type_parameters(&ty.type_parameters);
            }
            NamespaceMember::Namespace(_) => {}
        }
    }

    /// After 'const', 'record' names the type of each constant in the list
    /// (ECMA-334 2nd ed 15.5.2, Local constant declarations, and 17.3, Constants).
    /// A missing value is a syntax error even when the type cannot be resolved.
    pub(super) fn check_record_constants(
        &mut self,
        is_const: bool,
        ty: &TypeRef,
        declarators: &[VariableDeclarator],
    ) {
        if is_const
            && let TypeRefKind::Name(parts) = &ty.kind
            && let [name] = &parts[..]
            && is_record_word(name, ty.span)
        {
            for variable in declarators {
                if variable.initializer.is_none() {
                    self.report(DiagnosticKind::ConstFieldRequiresValue, variable.name_span);
                }
            }
        }
    }

    /// A namespace can contain only namespaces and types (ECMA-334 2nd ed
    /// 16.4, Namespace members). Consume the entire constant declaration.
    /// An empty namespace contributes no names to the recovery tree.
    fn recover_namespace_constant(&mut self, start: u32) -> NamespaceMember {
        let ty = self.parse_type();
        let variables = self.parse_variable_declarators(InitializerRefs::Forbidden);
        let end = self.expect(Punctuator::Semicolon, DiagnosticKind::SemicolonExpected);
        if variables.iter().any(|v| v.initializer.is_none()) {
            self.check_record_constants(true, &ty, &variables);
        } else {
            for variable in variables {
                self.report(DiagnosticKind::InvalidNamespaceMember, variable.name_span);
            }
        }
        NamespaceMember::Namespace(NamespaceDecl {
            name: QualifiedName {
                parts: Vec::new(),
                last_verbatim: false,
                span: Span::empty_at(start),
                part_spans: Vec::new(),
            },
            usings: Vec::new(),
            members: Vec::new(),
            file_scoped: false,
            span: Span::new(start, end),
        })
    }

    /// Only the namespace parser knows that no type encloses this declaration.
    /// The stack of enclosing names also holds the parts of a dotted namespace.
    pub(super) fn parse_namespace_type(
        &mut self,
        attributes: Vec<AttributeSection>,
        modifiers: Vec<Modifier>,
        start: u32,
    ) -> NamespaceMember {
        if modifiers.contains(&Modifier::Const)
            && self.record_word_at(self.position)
            && matches!(self.tokens[self.position + 1].kind, TokenKind::Identifier(_))
        {
            return self.recover_namespace_constant(start);
        }
        let declaration = self.parse_type_kind_declaration(attributes, modifiers, start);
        if let NamespaceMember::Type(ty) = &declaration
            && ty.record.is_some()
            && self.version.supports(Feature::Records)
            && ty.modifiers.contains(&Modifier::New)
        {
            self.report(
                DiagnosticKind::InvalidRecordModifier { modifier: "new" },
                ty.name_span,
            );
        }
        declaration
    }

    fn check_record_modifiers(&mut self, ty: &TypeDecl) {
        if self
            .diagnostics
            .iter()
            .rev()
            .take_while(|d| d.span.start >= ty.span.start)
            .any(|d| matches!(d.kind, DiagnosticKind::InvalidTokenInMemberDeclaration { .. }))
        {
            return;
        }
        for modifier in &ty.modifiers {
            let modifier = match modifier {
                Modifier::Static => "static",
                Modifier::Readonly if ty.kind == TypeKind::Class => "readonly",
                Modifier::Virtual => "virtual",
                Modifier::Override => "override",
                Modifier::Volatile => "volatile",
                Modifier::Extern => "extern",
                _ => continue,
            };
            self.report(DiagnosticKind::InvalidRecordModifier { modifier }, ty.name_span);
        }
    }

    pub(super) fn parse_record_base_arguments(&mut self) -> (Option<Vec<super::Argument>>, Option<Span>) {
        let start = self.current().span.start;
        self.bump();
        let (arguments, end) = self.with_member_initializer(true, |parser| {
            parser.parse_arguments(Punctuator::CloseParen, DiagnosticKind::CloseParenExpected)
        });
        (Some(arguments), Some(Span::new(start, end)))
    }

    /// Keep the ordinary parameter syntax, including attributes and defaults.
    /// The record list excludes `ref`, `out` and `this` (C# 9 proposal, Records).
    pub(super) fn parse_record_parameters(
        &mut self,
        record: bool,
    ) -> (Option<Vec<Parameter>>, RecordParameterSpans) {
        let mut spans = RecordParameterSpans::default();
        if !record || self.current_punctuator() != Some(Punctuator::OpenParen) {
            return (None, spans);
        }
        let (parameters, _) = self.parse_parameter_list();
        if self.version.supports(Feature::Records) {
            for parameter in &parameters {
                for section in &parameter.attributes {
                    if !matches!(section.target.as_deref(), None | Some("param")) {
                        let index = self.tokens[..self.position]
                            .partition_point(|token| token.span.start <= section.span.start);
                        if let Some(target) = self.tokens.get(index) {
                            spans.targets.insert(section.span, (target.span, target.verbatim));
                        }
                    }
                }
                if matches!(
                    parameter.modifier,
                    Some(ParameterModifier::Ref | ParameterModifier::Out)
                ) {
                    // The modifier immediately precedes the type unless the
                    // parameter also has a receiver. Attributes precede both.
                    let span = parameter
                        .receiver
                        .and_then(|r| r.modifier_span)
                        .unwrap_or_else(|| {
                            let index = self.tokens[..self.position]
                                .partition_point(|token| token.span.start < parameter.ty.span.start);
                            self.tokens[index.saturating_sub(1)].span
                        });
                    self.report(DiagnosticKind::InvalidIndexerParameterModifier, span);
                    // Like an attribute error, CS0631 belongs with the binder's
                    // declaration errors. Keep it here if syntax prevents binding.
                    self.attribute_gates.insert((span.start, 631));
                    spans.invalid_modifiers.push(span);
                }
            }
        }
        self.check_receiver_positions(&parameters, super::ParameterOwner::Other(".ctor", None));
        (Some(parameters), spans)
    }

    /// A method whose return type looks like the record keyword can leave
    /// a return statement in a type body. A following identifier can
    /// start a member. Otherwise consume the entire return statement
    /// so a name inside its expression does not start a new declaration.
    pub(super) fn recover_record_statement(&mut self, keyword: Option<Span>) -> bool {
        if keyword.is_none()
            || !self.version.supports(Feature::Records)
            || self.current_keyword() != Some(Keyword::Return)
        {
            return false;
        }
        let token = token_spelling(&self.current().kind);
        self.report(
            DiagnosticKind::InvalidTokenInMemberDeclaration { token },
            self.current().span,
        );
        if matches!(
            self.tokens.get(self.position + 1).map(|t| &t.kind),
            Some(TokenKind::Identifier(_))
        ) {
            self.bump();
        } else {
            self.parse_statement();
        }
        true
    }
}
