//! Keep unavailable projections on the nested tuple that supplies them.

use super::*;

/// A name kept for CS8306 must survive a read of an enclosing tuple's
/// field. Ordinary name lookup and metadata see only available names.
#[derive(Debug, Clone)]
pub(super) enum Names {
    Available(Box<TupleElementNames>),
    Unavailable(Box<TupleElementNames>),
}

impl Names {
    pub(super) fn available(names: Vec<Option<Box<str>>>) -> Option<Box<Self>> {
        names.iter().any(Option::is_some).then(|| Box::new(Self::Available(names.into())))
    }

    pub(super) fn visible(&self) -> Option<&TupleElementNames> {
        match self {
            Self::Available(names) => Some(names),
            Self::Unavailable(_) => None,
        }
    }
}

impl TypeSymbol {
    pub(crate) fn with_unavailable_projections(mut self, names: Vec<Option<Box<str>>>) -> Self {
        if let Self::Instantiation { arguments, .. } = &mut self && !names.is_empty() {
            arguments.names = Some(Box::new(Names::Unavailable(names.into())));
        }
        self
    }

    pub(crate) fn unavailable_projections(&self) -> Option<&TupleElementNames> {
        let Self::Instantiation { arguments, .. } = self else { return None };
        match arguments.names.as_deref()? {
            Names::Unavailable(names) => Some(names),
            Names::Available(_) => None,
        }
    }
}
