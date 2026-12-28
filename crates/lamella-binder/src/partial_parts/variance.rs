//! Each part of an interface must give each parameter the same variance
//! (ECMA-334 5th ed 18.2.3.1, General).

use super::{DiagnosticKind, FirstPart, StatedPart};
use alloc::vec::Vec;

impl FirstPart {
    // The first differing parameter determines the diagnostic. Leave a
    // difference in the name alone for the ordinary name check.
    pub(super) fn check_partial_variance(
        &mut self,
        next: &StatedPart,
        errors: &mut Vec<DiagnosticKind>,
    ) {
        if self.names || self.part.variance == next.variance {
            return;
        }
        for (index, (a, b)) in self.part.variance.iter().zip(&next.variance).enumerate() {
            if a != b {
                self.names = true;
                errors.push(DiagnosticKind::PartialVarianceMismatch(
                    self.part.quoted.clone(),
                ));
                break;
            }
            if self.part.type_parameters[index] != next.type_parameters[index] {
                break;
            }
        }
    }
}
