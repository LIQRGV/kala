//! Shared write inputs so CLI and Bolt exercise the same handle rule: a
//! handle may not have the form of an ID. `(language, handle, statement)`.
pub const WRITES: &[(&str, &str, &str)] = &[
    (
        "datalog",
        "CHARACTER#99",
        "[:create :CHARACTER \"CHARACTER#99\"]",
    ),
    ("datalog", "edge#3", "[:create :CHARACTER \"edge#3\"]"),
    (
        "datalog",
        "ROOM#7",
        "[:create :CHARACTER \"ROOM#7\" :if-missing]",
    ),
    (
        "cypher",
        "CHARACTER#99",
        "CREATE (:CHARACTER {kala_handle:'CHARACTER#99'})",
    ),
    (
        "cypher",
        "edge#3",
        "MERGE (n:CHARACTER {kala_handle:'edge#3'})",
    ),
];

/// The same with the handle supplied: `(language, statement)`; the
/// parameter is `h`, or `rows` (one map with the key `h`) when the
/// statement names `$rows`.
pub const PARAMETERIZED: &[(&str, &str)] = &[
    ("datalog", "[:create :CHARACTER ?h]"),
    ("cypher", "CREATE (:CHARACTER {kala_handle: $h})"),
    ("cypher", "MERGE (n:CHARACTER {kala_handle: $h})"),
    (
        "cypher",
        "UNWIND $rows AS row CREATE (:CHARACTER {kala_handle: row.h})",
    ),
    (
        "cypher",
        "UNWIND $rows AS row MERGE (n:CHARACTER {kala_handle: row.h})",
    ),
];
