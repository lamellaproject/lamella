//! Check the original definitions before the loader specializes generic
//! methods. An instantiation cannot legalize a mark (runtime async draft I.8.4.5).

use super::LoadError;
#[cfg(feature = "runtime-async")]
mod body;
#[cfg(feature = "runtime-async")]
mod execute;
use alloc::{format, string::String};
#[cfg(feature = "runtime-async")]
pub(super) use execute::{CopyOfBody, install, required_rows};
use lamella_metadata::{
    Assembly,
    runtime_async::{Helper, decode},
};

pub(super) fn check(
    assembly: &Assembly<'_>,
    core: Option<&Assembly<'_>>,
    all: &[&Assembly<'_>],
) -> Result<(), String> {
    let Some(name) = validate(assembly, core, all)? else {
        return Ok(());
    };
    let Some(core) = core else {
        return Err(format!(
            "{name}: a marked program needs a task class library"
        ));
    };
    if !cfg!(feature = "runtime-async") {
        return Err(format!(
            "{name}: enable the interpreter's runtime-async feature"
        ));
    }
    let namespace = "System.Runtime.CompilerServices";
    if core.find_type(namespace, "AsyncHelpers").is_none()
        || core.find_type(namespace, "AsyncWait").is_none()
    {
        return Err(format!(
            "{name}: build the class library with LAMELLA_SURFACE_RUNTIME_ASYNC"
        ));
    }
    Ok(())
}

// A library can be inspected without linking a task implementation.
// Check the mark and the original IL even in that case.
pub(super) fn check_library(assembly: &Assembly<'_>) -> Result<(), LoadError> {
    validate(assembly, None, &[assembly])
        .map(|_| ())
        .map_err(LoadError::InvalidAsync)
}

fn validate<'p>(
    assembly: &Assembly<'p>,
    core: Option<&Assembly<'_>>,
    all: &[&Assembly<'_>],
) -> Result<Option<&'p str>, String> {
    let methods = decode(assembly, core, all)?;
    for method in &methods {
        let unsupported = method.sites.iter().find(|site| {
            !matches!(
                site.helper,
                Helper::Task | Helper::TaskOfT | Helper::AwaitAwaiter | Helper::UnsafeAwaitAwaiter
            )
        });
        if let Some(site) = unsupported {
            let name = assembly
                .method(method.method.row())
                .and_then(|m| m.name())
                .unwrap_or("?");
            return Err(format!(
                "{name} at IL_{:04x}: {} is unavailable in the class library",
                site.offset,
                site.helper.signature()
            ));
        }
        if method.value_task {
            let name = assembly
                .method(method.method.row())
                .and_then(|m| m.name())
                .unwrap_or("?");
            return Err(format!(
                "{name}: the class library has no ValueTask return type"
            ));
        }
    }
    Ok(methods.first().map(|first| {
        assembly
            .method(first.method.row())
            .and_then(|m| m.name())
            .unwrap_or("?")
    }))
}

pub(super) fn check_all(
    core: Option<&Assembly<'_>>,
    all: &[&Assembly<'_>],
) -> Result<(), LoadError> {
    for assembly in all {
        // The class library declares the helpers. Its build tests check
        // that it has no marked methods or calls to them, so loading a
        // program need not decode every library method again.
        if core.is_some_and(|core| core::ptr::eq(core, *assembly)) {
            continue;
        }
        check(assembly, core, all).map_err(LoadError::InvalidAsync)?;
    }
    Ok(())
}
