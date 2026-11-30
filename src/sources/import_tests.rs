//! The importer's unit rule against the cases `tools/test_prepare.py` runs through
//! `prepare_review.units`, so the two rules cannot drift apart.
use super::{RawNode, collect_units};
use std::collections::{BTreeMap, BTreeSet};

#[derive(serde::Deserialize)]
struct Case {
    name: String,
    node: RawNode,
    units: Option<Vec<String>>,
}

#[derive(serde::Deserialize)]
struct Fixture {
    cases: Vec<Case>,
}

#[test]
fn list_groups_give_the_units_prepare_review_gives() {
    let fixture: Fixture =
        serde_json::from_str(include_str!("../../tools/fixtures/list-group-units.json")).unwrap();
    assert!(!fixture.cases.is_empty());
    for case in fixture.cases {
        let mut units = BTreeMap::new();
        let result = collect_units(&case.node, 1, &mut BTreeSet::new(), &mut units, 0);
        match case.units {
            None => assert!(result.is_err(), "{}: accepted", case.name),
            Some(expected) => {
                result.unwrap_or_else(|error| panic!("{}: {error:?}", case.name));
                let kinds: Vec<_> = units.into_values().map(|unit| unit.kind).collect();
                assert_eq!(kinds, expected, "{}", case.name);
            }
        }
    }
}
