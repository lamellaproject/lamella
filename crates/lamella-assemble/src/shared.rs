//! Compiling many programs against the same references, which are read once.
//!
//! [`compile_source_with`] and [`compile_sources_with`] read every reference for each program. Where the references
//! are a large class library and the program is small, that is most of what the compile takes. A caller that compiles
//! many programs reads what their references begin with as [`FirstReferences`] and gives them to the functions of
//! this module, which answer the same.

use crate::{Compilation, MultiCompilation, compile_source_with, compile_sources_with};
use core::cell::RefCell;
use lamella_binder::Model;
use lamella_metadata::Assembly;
use lamella_syntax::lexer::LexOptions;

pub use lamella_binder::reference::FirstReferences;

std::thread_local! {
    /// The types of the references for the compile that this thread is about to start, or, on the thread that a
    /// compile runs on, for that one.
    static GIVEN: RefCell<Option<Model>> = const { RefCell::new(None) };
}

/// What [`compile_source_with`] answers, without reading again the references that `first` has read.
#[must_use]
#[allow(clippy::too_many_arguments)]
pub fn compile_source_after(
    first: &FirstReferences,
    source: &str,
    source_path: &str,
    module_name: &str,
    assembly_name: &str,
    references: &[Assembly],
    emit_debug: bool,
    options: LexOptions,
) -> Compilation {
    with_types(first.load(references, assembly_name), || {
        compile_source_with(source, source_path, module_name, assembly_name, references, emit_debug, options)
    })
}

/// What [`compile_sources_with`] answers, without reading again the references that `first` has read.
#[must_use]
pub fn compile_sources_after(
    first: &FirstReferences,
    sources: &[(&str, &str)],
    module_name: &str,
    assembly_name: &str,
    references: &[Assembly],
    emit_debug: bool,
    options: LexOptions,
) -> MultiCompilation {
    with_types(first.load(references, assembly_name), || {
        compile_sources_with(sources, module_name, assembly_name, references, emit_debug, options)
    })
}

/// Runs `compile` with `types` as what its references say.
fn with_types<T>(types: Model, compile: impl FnOnce() -> T) -> T {
    /// A compile that ended before it took the types leaves none to the next one on this thread.
    struct Clear;
    impl Drop for Clear {
        fn drop(&mut self) {
            give(None);
        }
    }
    let _clear = Clear;
    give(Some(types));
    compile()
}

/// Takes the types that this thread has for the compile that it starts, for the thread that the compile runs on.
pub(crate) fn take() -> Option<Model> {
    GIVEN.take()
}

/// Leaves `types` to the compile that runs on this thread, or that it starts.
pub(crate) fn give(types: Option<Model>) {
    GIVEN.set(types);
}

/// The types that the compile on this thread was given. It can ask more than once, and each answer is a copy.
pub(crate) fn given() -> Option<Model> {
    GIVEN.with_borrow(Clone::clone)
}
