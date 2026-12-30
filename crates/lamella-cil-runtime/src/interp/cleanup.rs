//! Unwind from the innermost protected region outwards without allocating
//! a list of handlers on the throwing thread (ECMA-335 I.12.4.2.5).

use super::{EhClause, EhKind, Handlers, InstructionRange, covers};
use core::cmp::Reverse;

enum Destination {
    Leave(usize),
    Catch(InstructionRange),
    Unwind,
}

pub(super) struct Cleanups {
    from: usize,
    to: Destination,
    next: Option<usize>,
}

// A later start or an earlier end is further inside. Break ties by
// clause position, as when popping a stably sorted list of handlers.
fn order(clause: &EhClause, index: usize) -> (u32, Reverse<u32>, usize) {
    (clause.try_range.start, Reverse(clause.try_range.end), index)
}

impl Cleanups {
    fn new(handlers: Handlers<'_>, from: usize, to: Destination) -> Self {
        let mut chain = Self {
            from,
            to,
            next: None,
        };
        chain.next = chain.find(handlers, None);
        chain
    }

    fn find(
        &self,
        handlers: Handlers<'_>,
        before: Option<(u32, Reverse<u32>, usize)>,
    ) -> Option<usize> {
        handlers
            .iter()
            .enumerate()
            .filter_map(|(index, clause)| {
                let runs = match clause.kind {
                    EhKind::Finally => true,
                    EhKind::Fault => !matches!(self.to, Destination::Leave(_)),
                    _ => false,
                };
                let region = clause.try_range;
                if !runs || !covers(region, self.from) {
                    return None;
                }
                let leaves = match self.to {
                    Destination::Leave(target) => !covers(region, target),
                    Destination::Catch(outer) => {
                        region.start >= outer.start && region.end <= outer.end
                    }
                    Destination::Unwind => true,
                };
                let key = order(&clause, index);
                (leaves && before.is_none_or(|limit| key < limit)).then_some(key)
            })
            .max()
            .map(|key| key.2)
    }

    pub(super) fn is_empty(&self) -> bool {
        self.next.is_none()
    }

    pub(super) fn pop(&mut self, handlers: Handlers<'_>) -> Option<InstructionRange> {
        let index = self.next?;
        let clause = handlers.module.method_eh_clause(handlers.method, index)?;
        self.next = self.find(handlers, Some(order(&clause, index)));
        Some(clause.handler_range)
    }
}

pub(super) fn finallys_exited(handlers: Handlers<'_>, from: usize, target: usize) -> Cleanups {
    Cleanups::new(handlers, from, Destination::Leave(target))
}

pub(super) fn finallys_covering(handlers: Handlers<'_>, from: usize) -> Cleanups {
    Cleanups::new(handlers, from, Destination::Unwind)
}

pub(super) fn finallys_inside(
    handlers: Handlers<'_>,
    from: usize,
    outer: InstructionRange,
) -> Cleanups {
    Cleanups::new(handlers, from, Destination::Catch(outer))
}
