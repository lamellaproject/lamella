//! Connect indexer attributes to their accessors through the Association
//! column (ECMA-335 1st ed II.21.26, MethodSemantics : 0x18).

use super::*;
use crate::symbols::ObsoleteSite;

pub(super) fn associate(
    assembly: &Assembly,
    mut uses: BTreeMap<Token, ObsoleteUse>,
) -> BTreeMap<Token, ObsoleteUse> {
    if !uses.keys().any(|token| token.table() == table::PROPERTY) {
        return uses;
    }
    let tables = assembly.tables();
    for row in 1..=tables.row_count(table::METHOD_SEMANTICS) {
        let Some(row) = tables.row(table::METHOD_SEMANTICS, row) else {
            continue;
        };
        let parent = row.token(2);
        if parent.table() != table::PROPERTY || row.raw(0) & 3 == 0 {
            continue;
        }
        let Some(property) = uses.get(&parent) else {
            continue;
        };
        let Some(method) = assembly.method(row.raw(1)) else {
            continue;
        };
        let Some(signature) = method.signature() else {
            continue;
        };
        let setter = row.raw(0) & 1 != 0;
        if signature.parameters.len() > usize::from(setter) {
            let mut indexer = property.clone();
            let accessor = uses.remove(&method.token()).map(Box::new);
            indexer.site = ObsoleteSite::Indexer { accessor };
            uses.insert(method.token(), indexer);
        }
    }
    uses
}
