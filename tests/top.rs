//! Positional `TOP n [TO m] BY { attrs } [AS ord]`.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use rels::ast::Program;
use rels::ast::print::to_script;
use rels::{
    Database, Error, ErrorKind, Event, LimitKind, Observer, OpenOptions, Outcome, RelationValue,
    Value,
};

static TEMP_SEQ: AtomicU64 = AtomicU64::new(0);

struct Temp(PathBuf);

impl Temp {
    fn new() -> Self {
        let n = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!("rels-top-{}-{n}", std::process::id()));
        std::fs::create_dir_all(&path).expect("temp dir");
        Self(path)
    }

    fn path(&self, name: &str) -> PathBuf {
        self.0.join(name)
    }
}

impl Drop for Temp {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn created(path: &Path) -> Database {
    Database::open(
        path,
        OpenOptions {
            create: true,
            ..OpenOptions::default()
        },
    )
    .expect("create")
}

fn script(db: &mut Database, src: &str) {
    db.execute_script(src)
        .unwrap_or_else(|err| panic!("{src}: {err}"));
}

fn rel(db: &mut Database, src: &str) -> RelationValue {
    let outcomes = db
        .execute_script(src)
        .unwrap_or_else(|err| panic!("{src}: {err}"));
    match outcomes.as_slice() {
        [Outcome::Relation(relation)] => relation.clone(),
        other => panic!("{src}: {other:?}"),
    }
}

fn fail(db: &mut Database, src: &str) -> Error {
    db.execute_script(src).expect_err(src)
}

fn error_of<T>(result: rels::Result<T>) -> Error {
    match result {
        Ok(_) => panic!("expected an error"),
        Err(err) => err,
    }
}

fn literal(db: &mut Database, src: &str) -> RelationValue {
    rel(db, &format!("{src};"))
}

struct FuelTape(Arc<Mutex<Vec<u64>>>);

impl Observer for FuelTape {
    fn on_event(&mut self, event: &Event) {
        if let Event::Statement { fuel, .. } = event {
            self.0.lock().expect("tape").push(*fuel);
        }
    }
}

fn open_with(path: &Path, fuel: u64, tape: Option<Arc<Mutex<Vec<u64>>>>) -> Database {
    Database::open(
        path,
        OpenOptions {
            fuel,
            observer: tape.map(|tape| Box::new(FuelTape(tape)) as Box<dyn Observer + Send>),
            ..OpenOptions::default()
        },
    )
    .expect("open")
}

const PLACES: &str = r#"
RELATION Place { name Text, country Text } { KEY { name } };
INSERT Place RELATION {
  TUPLE { name "London", country "UK" },
  TUPLE { name "Paris", country "France" },
  TUPLE { name "Lyon", country "France" }
};
"#;

const RANK: &str = r#"
RELATION Rank { n Int } { KEY { n } };
INSERT Rank RELATION {
  TUPLE { n 1 }, TUPLE { n 2 }, TUPLE { n 3 }, TUPLE { n 4 }, TUPLE { n 5 }
};
RELATION Pair { n Int, m Int } { KEY { n } };
INSERT Pair RELATION {
  TUPLE { n 1, m 50 },
  TUPLE { n 2, m 40 },
  TUPLE { n 3, m 30 },
  TUPLE { n 4, m 20 },
  TUPLE { n 5, m 10 }
};
"#;

fn ints(db: &mut Database, values: &[(i64, i64)]) -> RelationValue {
    let tuples = values
        .iter()
        .map(|(n, ord)| format!("TUPLE {{ n {n}, ord {ord} }}"))
        .collect::<Vec<_>>()
        .join(", ");
    let body = if tuples.is_empty() {
        String::new()
    } else {
        format!(" {tuples} ")
    };
    literal(db, &format!("RELATION {{ n Int, ord Int }} {{{body}}}"))
}

fn names_of(db: &mut Database, names: &[&str]) -> RelationValue {
    let tuples = names
        .iter()
        .map(|name| format!(r#"TUPLE {{ name "{name}" }}"#))
        .collect::<Vec<_>>()
        .join(", ");
    let body = if tuples.is_empty() {
        String::new()
    } else {
        format!(" {tuples} ")
    };
    literal(db, &format!("RELATION {{ name Text }} {{{body}}}"))
}

fn physical(db: &mut Database, src: &str) -> Vec<(String, String, i64)> {
    rel(db, &format!("EXPLAIN {src}"))
        .iter()
        .filter_map(|tuple| match tuple.values() {
            [
                _,
                Value::Text(kind),
                Value::Text(op),
                Value::Text(detail),
                Value::Int(est),
            ] if kind == "physical" => Some((op.clone(), detail.clone(), *est)),
            _ => None,
        })
        .collect()
}

fn index_id(db: &mut Database, name: &str) -> i64 {
    let found = rel(db, &format!(r#"sys.Indexes WHERE name = "{name}";"#));
    assert_eq!(found.len(), 1, "{name}");
    match found.iter().next().expect("row").values().get(1) {
        Some(Value::Int(id)) => *id,
        other => panic!("{name}: {other:?}"),
    }
}

#[test]
fn the_slice_parses_and_prints() {
    let program = Program::parse("Place TOP 10 BY { name };").expect("parse");
    assert_eq!(to_script(&program), "Place TOP 10 BY { name };\n");
    let program = Program::parse("Place top 10 to 20 by { name } as ord;").expect("parse");
    assert_eq!(
        to_script(&program),
        "Place TOP 10 TO 20 BY { name } AS ord;\n"
    );
    let program = Program::parse("Place TOP 0 TO 10 BY { name };").expect("parse");
    assert_eq!(to_script(&program), "Place TOP 10 BY { name };\n");

    let program = Program::parse("RELATION `top` { n Int } { KEY { n } };").expect("parse");
    assert_eq!(
        to_script(&program),
        "RELATION `top` { n Int } { KEY { n } };\n"
    );
    let err = Program::parse("RELATION top { n Int } { KEY { n } };").expect_err("keyword");
    assert!(matches!(err.kind, ErrorKind::Parse { .. }));
    assert_eq!(err.message, "expected an identifier, found keyword TOP");

    let err = Program::parse("Place TOP 1 BY { };").expect_err("empty");
    assert!(matches!(err.kind, ErrorKind::Parse { .. }));
    assert_eq!(err.message, "expected an identifier");
}

#[test]
fn positions_follow_the_bounds_and_ord_is_global() {
    let tmp = Temp::new();
    let mut db = created(&tmp.path("p.rels"));
    script(&mut db, PLACES);
    script(&mut db, RANK);
    let tuples = (1..=12)
        .map(|n| format!("TUPLE {{ n {n} }}"))
        .collect::<Vec<_>>()
        .join(", ");
    script(
        &mut db,
        &format!(
            "RELATION Wide {{ n Int }} {{ KEY {{ n }} }}; INSERT Wide RELATION {{ {tuples} }};"
        ),
    );

    assert_eq!(
        rel(&mut db, "Rank TOP 0 TO 4 BY { n };"),
        rel(&mut db, "Rank TOP 4 BY { n };")
    );
    assert_eq!(
        rel(&mut db, "Rank TOP 2 TO 4 BY { n } AS ord;"),
        ints(&mut db, &[(3, 3), (4, 4)])
    );
    assert_eq!(rel(&mut db, "Rank TOP 4 TO 4 BY { n };").len(), 0);
    assert_eq!(
        rel(&mut db, "Rank TOP 2 TO 100 BY { n };"),
        rel(
            &mut db,
            "RELATION { n Int } { TUPLE { n 3 }, TUPLE { n 4 }, TUPLE { n 5 } };"
        )
    );
    assert_eq!(rel(&mut db, "Rank WHERE n > 100 TOP 1 BY { n };").len(), 0);
    assert_eq!(
        rel(&mut db, "Wide TOP 10 TO 20 BY { n } AS ord;"),
        ints(&mut db, &[(11, 11), (12, 12)])
    );
    assert_eq!(
        rel(&mut db, "Rank TOP 2 + 2 BY { n };"),
        rel(&mut db, "Rank TOP 4 BY { n };")
    );
    assert_eq!(
        rel(&mut db, "Rank TOP 1 TO 3 BY { n } AS ord;"),
        rel(
            &mut db,
            r#"RELATION { n Int } {
                TUPLE { n 1 }, TUPLE { n 2 }, TUPLE { n 3 }, TUPLE { n 4 }, TUPLE { n 5 }
            } TOP 1 TO 3 BY { n } AS ord;"#
        )
    );

    assert_eq!(
        rel(&mut db, "Place TOP 2 BY { name };"),
        rel(
            &mut db,
            r#"RELATION { name Text, country Text } {
                TUPLE { name "London", country "UK" },
                TUPLE { name "Lyon", country "France" }
            };"#
        )
    );
    assert_eq!(
        rel(&mut db, r#"RELATION { name Text } { } TOP 1 BY { name };"#),
        names_of(&mut db, &[])
    );
    assert_eq!(
        rel(
            &mut db,
            r#"RELATION { name Text } { TUPLE { name "b" }, TUPLE { name "a" } } TOP 1 BY { name };"#
        ),
        names_of(&mut db, &["a"])
    );

    script(
        &mut db,
        "RELATION R { x Int } { KEY { x } };
         INSERT R RELATION { TUPLE { x 1 }, TUPLE { x 2 } };",
    );
    assert_eq!(
        rel(
            &mut db,
            "SUMMARIZE R : { n := COUNT(), m := COUNT() } TOP 1 BY { n };"
        ),
        literal(&mut db, "RELATION { n Int, m Int } { TUPLE { n 2, m 2 } }",)
    );

    script(
        &mut db,
        r#"RELATION Stay { who Text } { KEY { who } };
           INSERT Stay RELATION {
             TUPLE { who "Anne" }, TUPLE { who "Bo" }, TUPLE { who "Cy" }
           };"#,
    );
    let joined = rel(&mut db, "Place JOIN Stay TOP 1 BY { who };");
    assert_eq!(joined.len(), 3);
    assert!(joined.iter().all(|tuple| {
        tuple
            .values()
            .iter()
            .any(|value| value == &Value::Text("Anne".to_owned()))
    }));
}

#[test]
fn the_by_list_has_to_order_the_relation() {
    let tmp = Temp::new();
    let mut db = created(&tmp.path("k.rels"));
    script(&mut db, PLACES);
    let before = rel(&mut db, "Place;");

    let err = fail(&mut db, "Place := Place TOP 1 BY { country };");
    assert_eq!(err.kind, ErrorKind::Type);
    assert_eq!(
        err.message,
        "TOP BY { country } does not order the relation"
    );
    assert_eq!(rel(&mut db, "Place;"), before);
    let err = fail(&mut db, "Place TOP 0 BY { country };");
    assert_eq!(
        err.message,
        "TOP BY { country } does not order the relation"
    );
    let err = fail(&mut db, "Place TOP 1 TO 1 BY { country };");
    assert_eq!(
        err.message,
        "TOP BY { country } does not order the relation"
    );

    let err = fail(&mut db, "Place TOP 1 BY { name, name };");
    assert_eq!(err.message, "duplicate attribute `name`");
    let err = fail(&mut db, "Place TOP 1 BY { city };");
    assert_eq!(err.message, "unknown attribute `city`");
    let err = fail(&mut db, "Place TOP 1 BY { name } AS name;");
    assert_eq!(err.message, "attribute `name` already exists");
    let err = fail(&mut db, "Place TOP name BY { name };");
    assert_eq!(err.message, "unknown attribute `name`");
    let err = fail(&mut db, "Place TOP -1 BY { name };");
    assert_eq!(err.message, "TOP bounds must satisfy 0 <= n <= m");
    let err = fail(&mut db, "Place TOP 3 TO 1 BY { name };");
    assert_eq!(err.message, "TOP bounds must satisfy 0 <= n <= m");
    let err = fail(&mut db, "Place TOP CAST(1 AS DEC(1,0)) BY { name };");
    assert_eq!(err.message, "TOP bound must be an integer");
    assert_eq!(rel(&mut db, "Place;"), before);

    script(
        &mut db,
        "RELATION Copy { name Text, country Text } { KEY { name } };
         Copy := Place;
         Copy := Copy TOP 10 BY { name };",
    );
    assert_eq!(rel(&mut db, "Copy;"), before);
    let err = fail(&mut db, "Copy := Copy TOP 1 BY { name } AS ord;");
    assert_eq!(err.kind, ErrorKind::Type);
    assert_eq!(err.message, "assignment heading does not match `Copy`");
    assert_eq!(rel(&mut db, "Copy;"), before);
}

#[test]
fn a_parameter_learns_int_and_a_text_value_is_rejected() {
    let tmp = Temp::new();
    let mut db = created(&tmp.path("a.rels"));
    script(&mut db, RANK);
    let mut txn = db.begin().expect("begin");
    let program = Program::parse("Rank TOP $1 TO $2 BY { n };").expect("parse");
    let prepared = txn.prepare(&program.statements[0]).expect("prepare");
    match txn
        .execute(&prepared, &[Value::Int(2), Value::Int(4)])
        .expect("run")
    {
        Outcome::Relation(relation) => {
            assert_eq!(relation.len(), 2);
        }
        other => panic!("{other:?}"),
    }
    let err = error_of(txn.execute(&prepared, &[Value::Text("a".to_owned()), Value::Int(4)]));
    assert_eq!(err.kind, ErrorKind::Type);
    assert_eq!(err.message, "parameter $1 has the wrong type");
    txn.rollback().expect("end");
}

#[test]
fn an_ordered_index_stops_and_a_hash_index_is_not_used() {
    let tmp = Temp::new();
    let mut db = created(&tmp.path("e.rels"));
    script(&mut db, PLACES);
    script(
        &mut db,
        r#"INDEX place_country_tree ON Place { country };
           INDEX place_name ON Place { name };
           INDEX place_hash ON Place { country } DISTINCT BY "HASH";"#,
    );
    let clustered = index_id(&mut db, "Place_key_0");
    let by_country = index_id(&mut db, "place_country_tree");
    let by_name = index_id(&mut db, "place_name");
    assert_ne!(clustered, by_country);

    let rows = physical(&mut db, "Place TOP 2 BY { name };");
    let scan = rows
        .iter()
        .find(|(op, _, _)| op == "IndexScan")
        .unwrap_or_else(|| panic!("{rows:?}"));
    assert!(
        scan.1.contains(&format!("index {clustered} ")),
        "{}",
        scan.1
    );
    assert!(scan.1.contains(" stop"), "{}", scan.1);
    assert!(!scan.1.contains(&format!("index {by_name} ")), "{}", scan.1);
    let top = rows
        .iter()
        .find(|(op, _, _)| op == "Top")
        .unwrap_or_else(|| panic!("{rows:?}"));
    assert!(top.1.contains("by name"), "{}", top.1);
    assert!(top.1.contains("ord -"), "{}", top.1);
    assert!(top.1.contains("ordered true"), "{}", top.1);
    assert_eq!(top.2, 2);
    assert!(rows.iter().all(|(op, _, _)| op != "DistinctScan"));

    let rows = physical(&mut db, "Place TOP 2 BY { country, name } AS ord;");
    let scan = rows
        .iter()
        .find(|(op, _, _)| op == "IndexScan")
        .unwrap_or_else(|| panic!("{rows:?}"));
    assert!(
        scan.1.contains(&format!("index {by_country} ")),
        "{}",
        scan.1
    );
    assert!(scan.1.contains(" stop"), "{}", scan.1);
    let top = rows
        .iter()
        .find(|(op, _, _)| op == "Top")
        .unwrap_or_else(|| panic!("{rows:?}"));
    assert!(top.1.contains("by country,name"), "{}", top.1);
    assert!(top.1.contains("ord 2"), "{}", top.1);
    assert!(top.1.contains("ordered true"), "{}", top.1);
    assert!(rows.iter().all(|(op, _, _)| op != "DistinctScan"));
    assert_eq!(
        rel(&mut db, "Place TOP 2 BY { country, name };"),
        rel(
            &mut db,
            r#"RELATION { name Text, country Text } {
                TUPLE { name "Lyon", country "France" },
                TUPLE { name "Paris", country "France" }
            };"#
        )
    );

    let rows = physical(&mut db, r#"Place WHERE name >= "Ly" TOP 2 BY { name };"#);
    let scan = rows
        .iter()
        .find(|(op, _, _)| op == "IndexScan")
        .unwrap_or_else(|| panic!("{rows:?}"));
    assert!(scan.1.contains("start 1"), "{}", scan.1);
    assert!(scan.1.contains(" stop"), "{}", scan.1);
    assert!(
        rows.iter()
            .any(|(op, detail, _)| op == "Top" && detail.contains("ordered true"))
    );
    assert_eq!(
        rel(&mut db, r#"Place WHERE name >= "Ly" TOP 2 BY { name };"#),
        rel(
            &mut db,
            r#"RELATION { name Text, country Text } {
                TUPLE { name "Lyon", country "France" },
                TUPLE { name "Paris", country "France" }
            };"#
        )
    );

    let rows = physical(
        &mut db,
        r#"Place WHERE name >= "Ly" TOP 2 TO 3 BY { country, name };"#,
    );
    let scan = rows
        .iter()
        .find(|(op, _, _)| op == "IndexScan")
        .unwrap_or_else(|| panic!("{rows:?}"));
    assert!(scan.1.contains("start 1"), "{}", scan.1);
    assert!(!scan.1.contains(" stop"), "{}", scan.1);
    assert!(
        rows.iter()
            .any(|(op, detail, _)| op == "Top" && detail.contains("ordered false"))
    );
    assert_eq!(
        rel(
            &mut db,
            r#"Place WHERE name >= "Ly" TOP 2 TO 3 BY { country, name };"#
        )
        .len(),
        0
    );
}

#[test]
fn fuel_counts_ranked_tuples_and_not_the_tail() {
    let tmp = Temp::new();
    let path = tmp.path("f.rels");
    let mut db = created(&path);
    script(&mut db, RANK);
    db.close().expect("close");

    let tape = Arc::new(Mutex::new(Vec::new()));
    let mut db = open_with(&path, 10_000_000, Some(Arc::clone(&tape)));
    script(&mut db, "Rank TOP 2 BY { n };");
    script(&mut db, "Rank TOP 2 TO 4 BY { n };");
    script(&mut db, "Rank TOP 0 BY { n };");
    script(&mut db, "Pair TOP 1 BY { m, n };");
    assert_eq!(
        tape.lock().expect("tape").as_slice(),
        &[2, 4, 0, 5],
        "ordered stop, offset stop, empty slice, heap"
    );
    assert_eq!(
        rel(&mut db, "Pair TOP 1 BY { m, n };"),
        literal(&mut db, "RELATION { n Int, m Int } { TUPLE { n 5, m 10 } }")
    );
    drop(db);

    let mut tight = open_with(&path, 1, None);
    assert_eq!(
        fail(&mut tight, "Rank TOP 2 BY { n };").kind,
        ErrorKind::Limits(LimitKind::Fuel)
    );
    assert_eq!(rel(&mut tight, "Rank TOP 0 BY { n };").len(), 0);
    drop(tight);

    let mut enough = open_with(&path, 2, None);
    assert_eq!(rel(&mut enough, "Rank TOP 2 BY { n };").len(), 2);
    drop(enough);

    let mut short = open_with(&path, 3, None);
    assert_eq!(
        fail(&mut short, "Rank TOP 2 TO 4 BY { n };").kind,
        ErrorKind::Limits(LimitKind::Fuel)
    );
    drop(short);

    let mut wide = open_with(&path, 4, None);
    assert_eq!(rel(&mut wide, "Rank TOP 2 TO 4 BY { n };").len(), 2);
    drop(wide);

    let mut heap_short = open_with(&path, 4, None);
    assert_eq!(
        fail(&mut heap_short, "Pair TOP 1 BY { m, n };").kind,
        ErrorKind::Limits(LimitKind::Fuel)
    );
    drop(heap_short);

    let mut heap_ok = open_with(&path, 5, None);
    assert_eq!(rel(&mut heap_ok, "Pair TOP 1 BY { m, n };").len(), 1);
}

#[test]
fn the_heap_stops_at_sort_memory() {
    let tmp = Temp::new();
    let mut db = Database::open(
        tmp.path("m.rels"),
        OpenOptions {
            create: true,
            sort_memory: 1,
            ..OpenOptions::default()
        },
    )
    .expect("create");
    script(
        &mut db,
        "RELATION Rank { n Int } { KEY { n } };
         INSERT Rank RELATION { TUPLE { n 1 }, TUPLE { n 2 } };",
    );
    assert_eq!(rel(&mut db, "Rank TOP 1 BY { n };").len(), 1);
    let err = fail(
        &mut db,
        r#"RELATION { name Text } { TUPLE { name "abc" } } TOP 1 BY { name };"#,
    );
    assert_eq!(err.kind, ErrorKind::Limits(LimitKind::Memory));
    assert_eq!(err.message, "sort memory is exhausted");
}

#[test]
fn a_view_round_trips_through_the_codec_and_the_dump() {
    let tmp = Temp::new();
    let mut db = created(&tmp.path("v.rels"));
    script(&mut db, PLACES);
    script(&mut db, "VIEW first AS Place TOP 1 BY { name };");
    let dumped = db.dump().expect("dump");
    assert!(dumped.contains("TOP 1 BY { name }"), "{dumped}");
    let err = fail(&mut db, "DROP RELATION Place;");
    assert_eq!(err.kind, ErrorKind::Type);
    assert_eq!(err.message, "relation `Place` is still used");
    assert_eq!(
        rel(&mut db, "first;"),
        rel(
            &mut db,
            r#"RELATION { name Text, country Text } { TUPLE { name "London", country "UK" } };"#
        )
    );
}
