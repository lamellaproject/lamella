//! Resolve the task constructor and completion methods after generic
//! substitution, using the declared result (runtime async draft I.8.4.5).

use super::body::{Boundary, surround};
use crate::monomorphize::{DefinitionSource, Lowering};
use crate::{LoadError, METHOD_DEF, generic_definition_rows};
use alloc::{format, string::String, vec::Vec};
use lamella_cil_runtime::{MethodId, Module, exception_tag};
use lamella_generics::{Program, TypeArg};
use lamella_metadata::{
    Assembly, SigType,
    runtime_async::{ASYNC, decode},
};
use lamella_token::Token;

const TASKS: &str = "System.Threading.Tasks";

// The declaring method and the arguments of this copy. Type tokens in
// the arguments belong to the source at `world` (ECMA-335 II.23.2.15).
pub(crate) struct CopyOfBody {
    pub id: MethodId,
    pub asm: u8,
    pub token: Token,
    pub world: usize,
    pub types: Vec<SigType>,
    pub methods: Vec<SigType>,
}

fn marked(a: &Assembly<'_>) -> bool {
    (1..=a.tables().row_count(METHOD_DEF))
        .filter_map(|i| a.tables().row(METHOD_DEF, i))
        .any(|row| row.raw(1) & ASYNC != 0)
}

// The original IL does not name these members. Seed the lazy loader
// before it closes the set of reachable class library bodies.
pub(crate) fn required_rows(
    core: &Assembly<'_>,
    libraries: &[Assembly<'_>],
    program: &Assembly<'_>,
) -> Option<Vec<u32>> {
    if !marked(program) && !libraries.iter().any(marked) {
        return None;
    }
    let task = core.find_type(TASKS, "Task")?;
    Some(
        task.methods()
            .filter(|m| matches!(m.name(), Some(".ctor" | "SetResult" | "SetAsyncException")))
            .map(|m| m.rid())
            .collect(),
    )
}

pub(crate) fn install(
    module: &mut Module,
    sources: &[DefinitionSource<'_>],
    lower: &Lowering,
) -> Result<(), LoadError> {
    if !sources
        .iter()
        .enumerate()
        .any(|(i, s)| i != 1 && marked(&s.assembly))
    {
        return Ok(());
    }
    let assemblies: Vec<_> = sources.iter().map(|s| s.assembly.clone()).collect();
    let names = Program::new(&assemblies).naming_each_assembly();
    let all: Vec<_> = assemblies.iter().collect();
    let core = &sources[1];
    for (index, source) in sources.iter().enumerate() {
        if index == 1 || !marked(&source.assembly) {
            continue;
        }
        let assembly = &source.assembly;
        let generic = generic_definition_rows(assembly);
        let definitions =
            decode(assembly, Some(&core.assembly), &all).map_err(LoadError::InvalidAsync)?;
        for def in &definitions {
            let Some(method) = assembly.method(def.method.row()) else {
                continue;
            };
            let fail = |why: &str| {
                LoadError::InvalidAsync(format!("{}: {why}", method.name().unwrap_or("?")))
            };
            let asm = source.asm;
            let definition_id = module.resolve(asm, def.method);
            let mut bind = |id, types: &[TypeArg], methods: &[TypeArg]| -> Result<(), String> {
                let result = def
                    .result
                    .as_ref()
                    .map(|ty| {
                        names
                            .type_named(index, ty)
                            .and_then(|arg| arg.substitute(types, methods))
                            .ok_or("cannot name the task result")
                    })
                    .transpose()?;
                let boundary = boundary(module, asm, core, &names, lower, result)?;
                surround(
                    module,
                    id,
                    def,
                    method.body().ok_or("missing marked body")?,
                    boundary,
                )
            };
            if method
                .signature()
                .is_some_and(|s| s.generic_param_count == 0)
                && !assembly
                    .method_def_owner(def.method)
                    .is_some_and(|ty| generic.contains(&ty.token().row()))
            {
                let id = definition_id.ok_or_else(|| fail("missing marked definition"))?;
                bind(id, &[], &[]).map_err(|why| fail(&why))?;
            }
            for copy in lower
                .marked
                .iter()
                .filter(|b| b.asm == asm && b.token == def.method)
            {
                let arguments = |args: &[SigType]| {
                    args.iter()
                        .map(|ty| names.type_named(copy.world, ty))
                        .collect::<Option<Vec<_>>>()
                        .ok_or_else(|| fail("unresolved type argument"))
                };
                bind(
                    copy.id,
                    &arguments(&copy.types)?,
                    &arguments(&copy.methods)?,
                )
                .map_err(|why| fail(&why))?;
            }
        }
    }
    Ok(())
}

fn boundary(
    module: &mut Module,
    asm: u8,
    core: &DefinitionSource<'_>,
    names: &Program<'_>,
    lower: &Lowering,
    result: Option<TypeArg>,
) -> Result<Boundary, String> {
    let task = core
        .assembly
        .find_type(TASKS, "Task")
        .ok_or("no Task in the class library")?;
    let member = |name: &str| {
        let method = task.methods().find(|m| {
            m.name() == Some(name)
                && m.signature()
                    .is_some_and(|s| s.parameters.len() == usize::from(name == "SetAsyncException"))
        })?;
        module.resolve(core.asm, method.token())
    };
    let failure = member("SetAsyncException").ok_or("no Task.SetAsyncException")?;
    let (new_task, success) = if let Some(result) = result {
        let definition = core
            .assembly
            .find_type(TASKS, "Task`1")
            .ok_or("no generic task")?;
        let typed = lower
            .constructed
            .iter()
            .find(|item| {
                item.definition == (1, definition.token().row())
                    && item
                        .arguments
                        .named(names)
                        .is_some_and(|args| args.as_slice() == core::slice::from_ref(&result))
            })
            .ok_or_else(|| format!("missing Task for {result:?}"))?;
        let method = |name: &str, count| {
            let pos = definition.methods().position(|m| {
                m.name() == Some(name) && m.signature().is_some_and(|s| s.parameters.len() == count)
            })?;
            *typed.methods.get(pos)?
        };
        (
            method(".ctor", 0).ok_or("no generic task constructor")?,
            method("SetResult", 1).ok_or("no generic task completion")?,
        )
    } else {
        (
            member(".ctor").ok_or("no task constructor")?,
            member("SetResult").ok_or("no task completion")?,
        )
    };
    // Table 0x7c is outside ECMA-335 II.22. Each private token resolves
    // through the normal method map, including in a saved program.
    let exception = Token::new(0x7c, 0);
    module.bind_catch_type_tag(asm, exception, exception_tag("System.Exception"));
    let mut token = |method: MethodId| {
        let t = Token::new(0x7c, method + 1);
        module.bind_token(asm, t, method);
        t
    };
    Ok(Boundary {
        new_task: token(new_task),
        success: token(success),
        failure: token(failure),
        exception,
    })
}
