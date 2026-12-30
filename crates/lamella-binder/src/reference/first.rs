//! The references that several compilations begin with, read once for all of them.

use super::{load_assembly, load_references, settle_references};
use crate::symbols::Model;
use alloc::boxed::Box;
use alloc::vec::Vec;
use lamella_metadata::Assembly;

/// The types of the references that several compilations begin with. [`FirstReferences::load`] answers
/// what [`load_references`] does, and reads only the references that come behind these.
///
/// A compilation gets a copy of the types and changes its own, so any number of them can go on from one
/// value, at the same time too.
#[derive(Debug, Clone)]
pub struct FirstReferences<'a> {
    /// The files of the references that were read, in their order.
    files: Vec<&'a [u8]>,
    /// The name of the program that they were read for. An assembly can give a program of one name the use of
    /// its internal types and members.
    program: Box<str>,
    model: Model,
}

impl<'a> FirstReferences<'a> {
    /// Reads `references` for a program that is compiled as the assembly `program`. A reference that was not read
    /// from a file ends the list.
    #[must_use]
    pub fn read(references: &[Assembly<'a>], program: &str) -> Self {
        let files: Vec<&'a [u8]> = references.iter().map_while(Assembly::file).collect();
        let mut model = Model::new();
        for reference in &references[..files.len()] {
            load_assembly(&mut model, reference, program);
        }
        Self { files, program: program.into(), model }
    }

    /// What [`load_references`] answers for `references` and a program that is compiled as the assembly
    /// `program`. Where they do not begin with the references read here, or where one of these gives this
    /// program other rights than the one they were read for, all of them are read.
    #[must_use]
    pub fn load(&self, references: &[Assembly], program: &str) -> Model {
        if !self.serve(references, program) {
            return load_references(references, program);
        }
        let mut model = self.model.clone();
        for reference in &references[self.files.len()..] {
            load_assembly(&mut model, reference, program);
        }
        settle_references(&mut model, references);
        model
    }

    /// Whether the types read here are the ones that [`load_references`] begins with.
    fn serve(&self, references: &[Assembly], program: &str) -> bool {
        let begins = references.len() >= self.files.len()
            && self.files.iter().zip(references).all(|(&read, reference)| {
                reference.file().is_some_and(|file| core::ptr::eq(read, file) || read == file)
            });
        let is_friend = |friends: &[Box<str>], name: &str| {
            !name.is_empty() && friends.iter().any(|friend| friend.eq_ignore_ascii_case(name))
        };
        begins && self.model.friends.values().all(|friends| is_friend(friends, program) == is_friend(friends, &self.program))
    }
}
