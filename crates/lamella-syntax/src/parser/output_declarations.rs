use super::{Feature, Parser};

impl Parser {
    /// The argument parser consumes `out` just before it tries the type
    /// (ECMA-334 7th ed 12.6.2.1, General, and 12.17, Declaration expressions).
    /// Use that token for the version error. The type has its own position
    /// for a declaration in a member initializer.
    pub(super) fn gate_output(&mut self, type_position: usize) {
        self.gate_feature(Feature::OutVariableDeclaration, self.tokens[type_position - 1].span);
    }
}
