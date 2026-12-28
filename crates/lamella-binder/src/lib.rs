#![cfg_attr(not(test), no_std)]
#![forbid(unsafe_code)]

//! Semantic analysis for C# 1.0 and 1.2 (ECMA-334 2nd edition, ISO/IEC 23270:2003).

extern crate alloc;

mod accessibility;
pub mod bind;
pub mod bound;
pub mod complete;
pub mod conversion;
pub mod declaration;
mod decimal_constant;
pub mod deconstruct;
pub mod diagnostic;
pub mod flow;
mod infer;
mod integral_constant;
pub mod local_function;
mod native_integer;
mod partial_parts;
pub mod program;
pub mod records;
pub mod reference;
pub mod resolve;
pub mod special;
pub mod statement;
mod struct_layout;
pub mod symbols;
mod task_types;
pub mod top_level;
pub mod types;

pub use bind::{bind_type, parameter_symbol};
pub use complete::{
    Completion, CompletionKind, Hover, SignatureHelp, complete, hover, signature_help,
};
pub use bound::{
    AttributeClass, AttributeValue, Binder, BoundAttribute, BoundExpr, BoundExprKind,
    BoundInitializer, BoundInitializerTarget, NamedAttributeValue,
    BoundSwitchArm,
    BoundMemberInitializer, BoundMemberInitializerValue, Capture, ConversionKind, DeclaredField,
    FieldInstantiation, FieldReference, ConvertingStep, MethodInstantiation, MethodReference,
    ScopeId, SubmissionBinding, TypeInstantiation, bind_expression, constant_literal_value, constant_value,
    literal_int_value, task_result_type,
};
pub use conversion::{has_implicit_conversion, nullable_underlying};
pub use declaration::{
    collect_into, collect_model, collect_types, constraints_by_parameter, declared_full_name,
    declared_indexer_accessor_name, declared_member_name, fold_parameter_default, resolve_constants,
    single_constant,
};
pub use diagnostic::{CodeNamespace, Diagnostic, DiagnosticKind};
pub use flow::{always_exits, check_definite_assignment, is_const_true, switch_section_reachability};
pub use native_integer::{NativeConversion, NativeConversionStep, native_conversion};
pub use program::{
    BindOptions, bind_compilation_unit, bind_compilation_unit_with_model, bind_compilation_unit_with_references, bind_compilation_unit_with_dialect, bind_compilation_unit_with_options, bind_compilation_unit_with_reference_model, bind_compilation_unit_with_references_and_options,
    bind_compilation_units_with_options, bind_compilation_units_with_reference_model, bind_compilation_units_with_references, bind_compilation_units_with_references_and_options,
};
pub use reference::{load_assembly, load_references};
pub use resolve::{TypeTable, resolve_type};
pub use special::SpecialType;
pub use statement::{
    BoundCatch, BoundDeclarator, BoundLabel, BoundStmt, BoundStmtKind, BoundSwitchLabel, BoundSwitchSection,
};
pub use symbols::{
    Accessibility, EventSymbol, FieldSymbol, MethodSymbol, Model, PropertySymbol, SignatureCanon,
    TypeInfo, TypeKind, definition_metadata_name, definition_symbol, mangled_arity,
    metadata_type_name, unmangled_type_name,
};
pub use types::{TypeParameterOwner, TypeParameterSymbol, TypeSymbol};
