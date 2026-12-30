//! Select a task-returning Main only after checking every source file for a synchronous
//! entry point (ECMA-334 7th ed 7.1, Application startup).

use super::{
    CompilationUnit, Diagnostic, DiagnosticKind, Feature, Member, Model, Modifier, NamespaceMember,
    OutputKind, Span, TypeDecl, TypeSymbol, declared_full_name, declared_type_name, entry_point_task,
    join_namespace, qualified_type_name, quoted_type_name, selected_entry_reports,
};
use crate::symbols::{MethodSymbol, ParameterMode, entry_point_parameters, entry_point_signature};
use alloc::boxed::Box;
use alloc::string::String;
use alloc::vec::Vec;
use lamella_syntax::ast::TypeRefKind;
use lamella_syntax::version::FeatureGate;

// Most programs have only a synchronous Main or no Main at all. An alias
// can stand for either task type, so leave all named types for the model.
fn may_need_selection(units: &[CompilationUnit]) -> bool {
    fn visit(member: &NamespaceMember) -> bool {
        match member {
            NamespaceMember::Namespace(ns) => ns.members.iter().any(visit),
            NamespaceMember::Type(ty) => ty.members.iter().any(|member| match member {
                Member::NestedType(nested) => visit(nested),
                Member::Method { name, modifiers, return_type, body, .. } => {
                    &**name == "Main" && modifiers.contains(&Modifier::Static)
                        && (body.is_some() || modifiers.contains(&Modifier::Extern))
                        && (modifiers.contains(&Modifier::Async)
                            || !matches!(return_type.kind, TypeRefKind::Predefined(_)))
                }
                _ => false,
            }),
            NamespaceMember::Enum(_) | NamespaceMember::Delegate(_) => false,
        }
    }
    units.iter().any(|unit| unit.members.iter().any(visit))
}

struct Main {
    unit: usize,
    name: Span,
    result: Span,
    returns_int: bool,
    signature: Box<str>,
}

impl Main {
    fn report(&self, kind: DiagnosticKind) -> (usize, Diagnostic) {
        (self.unit, Diagnostic::new(kind, self.name))
    }
}

#[derive(Default)]
struct Candidates {
    synchronous: Vec<Main>,
    tasks: Vec<Main>,
    async_void: Vec<Main>,
    invalid_tasks: Vec<(Main, DiagnosticKind)>,
    invalid: Vec<(Main, DiagnosticKind)>,
}

fn candidates(model: &Model, units: &[CompilationUnit]) -> Candidates {
    let mut found = Candidates::default();
    for (unit, source) in units.iter().enumerate() {
        for member in &source.members {
            found.visit(model, unit, member, "", "", false);
        }
    }
    found
}

impl Candidates {
    // The model keys include generic arity. Diagnostics use the source names of
    // enclosing types, including their type parameters.
    fn visit(
        &mut self, model: &Model, unit: usize, member: &NamespaceMember,
        scope: &str, outer: &str, generic_parent: bool,
    ) {
        match member {
            NamespaceMember::Namespace(ns) => {
                let inner = join_namespace(scope, &ns.name);
                for member in &ns.members {
                    self.visit(model, unit, member, &inner, "", false);
                }
            }
            NamespaceMember::Type(ty) => {
                let full = declared_full_name(scope, ty);
                let generic = generic_parent || !ty.type_parameters.is_empty();
                let names: Vec<_> = ty.type_parameters.iter().map(|p| p.name.clone()).collect();
                let owner = qualified_type_name(outer, &quoted_type_name(&ty.name, &names));
                if model.entry_request().is_none_or(|name| name == full) {
                    self.collect_part(model, unit, scope, ty, &owner, generic);
                }
                for member in &ty.members {
                    if let Member::NestedType(nested) = member {
                        self.visit(model, unit, nested, &full, &owner, generic);
                    }
                }
            }
            NamespaceMember::Enum(_) | NamespaceMember::Delegate(_) => {}
        }
    }

    fn collect_part(
        &mut self, model: &Model, unit: usize, scope: &str, ty: &TypeDecl,
        owner: &str, generic_owner: bool,
    ) {
        let name = declared_type_name(ty);
        let mut methods = model.entry_point_candidates(scope, &name, unit, ty.span.start);
        for member in &ty.members {
            let Member::Method {
                name, name_span, return_type, modifiers, body, explicit_interface: None, ..
            } = member else { continue };
            if &**name != "Main" || super::partial_methods::is_implementation(member) {
                continue;
            }
            // Each declaration consumes its own signature, even if the method
            // is ineligible. A later overload must keep its own resolved types.
            let Some((method, partial)) = methods.next() else { continue };
            let has_body = partial.map_or(body.is_some() || modifiers.contains(&Modifier::Extern), |body| body.present);
            let is_async = partial.map_or_else(|| modifiers.contains(&Modifier::Async), |body| body.asynchronous);
            if !method.is_static || !has_body {
                continue;
            }
            let main = Main {
                unit,
                name: *name_span,
                result: return_type.span,
                returns_int: crate::bound::is_system_task_of_t(&method.return_type),
                signature: signature(owner, method),
            };
            let generic = generic_owner || !method.type_parameters.is_empty();
            let task = entry_point_task(&method.return_type);
            let synchronous = entry_point_signature(&method.return_type, &method.parameters);
            let matches = !method.is_vararg
                && (synchronous || (task && entry_point_parameters(&method.parameters)))
                && method.signature_parameter_modes().all(|mode| mode == ParameterMode::Value);
            if !matches || generic {
                let warning = if matches {
                    DiagnosticKind::GenericMain(main.signature.clone())
                } else {
                    DiagnosticKind::WrongMainSignature(main.signature.clone())
                };
                let invalid = if task { &mut self.invalid_tasks } else { &mut self.invalid };
                invalid.push((main, warning));
            } else if synchronous {
                if !is_async {
                    self.synchronous.push(main);
                } else if method.return_type.is_void() {
                    self.async_void.push(main);
                }
            } else {
                self.tasks.push(main);
            }
        }
    }
}

/// Several methods qualify: the report stands at the name of the one that the sources declare first.
fn ambiguous(methods: &[Main]) -> Option<(usize, Diagnostic)> {
    let first = methods.iter().min_by_key(|main| (main.unit, main.name.start))?;
    Some(first.report(DiagnosticKind::MultipleEntryPoints))
}

fn signature(owner: &str, method: &MethodSymbol) -> Box<str> {
    let names: Vec<_> = method.type_parameters.iter().map(|p| p.name.clone()).collect();
    let mut text = String::from(owner);
    text.push('.');
    text.push_str(&quoted_type_name("Main", &names));
    text.push('(');
    for (i, (ty, mode)) in method.parameters.iter().zip(method.signature_parameter_modes()).enumerate() {
        if i > 0 {
            text.push_str(", ");
        }
        text.push_str(match mode {
            ParameterMode::Ref => "ref ",
            ParameterMode::In => "in ",
            ParameterMode::Out => "out ",
            ParameterMode::Value => "",
        });
        let ty = if let TypeSymbol::ByRef(element) = ty { element } else { ty };
        text.push_str(&ty.short_name());
    }
    text.push(')');
    text.into()
}

/// The source declaration whose task result the synchronous entry point consumes.
pub struct TaskEntry {
    /// Index of the source file that contains Main.
    pub unit: usize,
    /// The identifier of the chosen overload within that file.
    pub name: Span,
    /// Whether the wrapper returns an exit code.
    pub returns_int: bool,
}

fn implicit_entry(model: &Model, units: &[CompilationUnit]) -> bool {
    model.entry_request().is_none()
        && units.iter().any(|unit| crate::top_level::top_level_part(unit).is_some())
}

/// Choose a method for the assembler to wrap. Qualifying the signatures
/// requires a copy of the imported model, so defer it until the source
/// contains a possible task entry point.
pub fn task_entry(
    units: &[CompilationUnit],
    target: OutputKind,
    qualify: impl FnOnce() -> Model,
) -> Option<TaskEntry> {
    if target == OutputKind::Library || !may_need_selection(units) {
        return None;
    }
    let model = qualify();
    if implicit_entry(&model, units) {
        return None;
    }
    let found = candidates(&model, units);
    let [main] = found.tasks.as_slice() else { return None };
    if !found.synchronous.is_empty() || !found.async_void.is_empty() {
        return None;
    }
    Some(TaskEntry { unit: main.unit, name: main.name, returns_int: main.returns_int })
}

/// What is wrong with the methods that could start the program, each report with the index of its source file. `None`
/// for a library, which has no entry point, and where top-level statements are the entry point.
///
/// Two methods that qualify are ambiguous wherever an executable is made. A missing one is an error where the target
/// asks for an executable. Where it is inferred, a program without an entry point is a library.
pub(super) fn entry_reports(
    model: &Model,
    units: &[CompilationUnit],
    target: OutputKind,
) -> Option<Vec<(usize, Diagnostic)>> {
    let selected = model.entry_request();
    if target == OutputKind::Library || implicit_entry(model, units) {
        return None;
    }
    let found = candidates(model, units);
    let mut reports = selected.map(|name| selected_entry_reports(model, units, name)).unwrap_or_default();
    for main in &found.async_void {
        reports.push(main.report(DiagnosticKind::AsyncVoidEntryPoint));
    }
    let version = model.language_version;
    if let Some(first) = found.synchronous.first() {
        if selected.is_none() && found.synchronous.len() > 1 {
            reports.extend(ambiguous(&found.synchronous));
        }
        if version.supports(Feature::AsyncMain) {
            for main in found.tasks.iter().chain(found.invalid_tasks.iter().map(|(main, _)| main)) {
                reports.push(main.report(DiagnosticKind::IgnoredTaskMain {
                    ignored: main.signature.clone(),
                    selected: first.signature.clone(),
                }));
            }
        }
        if selected.is_none() {
            reports.extend(found.invalid.into_iter().map(|(main, kind)| main.report(kind)));
        }
        return Some(reports);
    }
    let eligible = version.supports(Feature::AsyncMain) && !found.tasks.is_empty();
    if eligible && found.tasks.len() > 1 {
        reports.extend(ambiguous(&found.tasks));
    } else if let Some(gate) = Feature::AsyncMain.gate_against(version) {
        for main in &found.tasks {
            let kind = match gate {
                FeatureGate::RequiresLaterVersion { feature, required } => {
                    DiagnosticKind::FeatureRequiresLaterVersion {
                        feature: feature.into(), required: required.into(), current: version,
                    }
                }
                FeatureGate::NotInThisBuild { feature, instead } => DiagnosticKind::FeatureNotInThisBuild {
                    feature: feature.into(), permitted_by: version, instead,
                },
            };
            reports.push((main.unit, Diagnostic::new(kind, main.result)));
        }
    }
    if selected.is_none() {
        if target == OutputKind::Executable || !found.tasks.is_empty() {
            reports.extend(found.invalid.into_iter().chain(found.invalid_tasks)
                .map(|(main, kind)| main.report(kind)));
        }
        if !eligible && target == OutputKind::Executable {
            reports.push((0, Diagnostic::new(DiagnosticKind::NoEntryPoint, Span::new(0, 0))));
        }
    }
    Some(reports)
}
