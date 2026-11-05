//! `TUPLE` in relation position: the image of the current tuple.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use rels::{Database, ErrorKind, LimitKind, OpenOptions, Outcome, RelationValue, Value};

static TEMP_SEQ: AtomicU64 = AtomicU64::new(0);

struct Temp(PathBuf);

impl Temp {
    fn new() -> Self {
        let n = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!("rels-image-{}-{n}", std::process::id()));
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

fn fail(db: &mut Database, src: &str) -> rels::Error {
    db.execute_script(src).expect_err(src)
}

fn operators(db: &mut Database, src: &str) -> Vec<String> {
    rel(db, &format!("EXPLAIN {src}"))
        .iter()
        .filter_map(|tuple| match tuple.values().get(2) {
            Some(Value::Text(op)) => Some(op.clone()),
            _ => None,
        })
        .collect()
}

fn load(path: &Path, src: &str) {
    let mut db = created(path);
    script(&mut db, src);
    db.close().expect("close");
}

fn reopen(path: &Path, fuel: u64, hash_memory: Option<usize>) -> Database {
    let mut opts = OpenOptions::default();
    opts.fuel = fuel;
    if let Some(hash_memory) = hash_memory {
        opts.hash_memory = hash_memory;
    }
    Database::open(path, opts).expect("reopen")
}

const SUPPLIERS: &str = r#"
RELATION S { sno Text, sname Text, status Int, city Text } { KEY { sno } };
RELATION SP { sno Text, pno Text, qty Int } { KEY { sno, pno } };
RELATION P { pno Text, pname Text } { KEY { pno } };
INSERT S RELATION {
  TUPLE { sno "S1", sname "Smith", status 20, city "London" },
  TUPLE { sno "S2", sname "Jones", status 10, city "Paris" },
  TUPLE { sno "S3", sname "Blake", status 30, city "Paris" }
};
INSERT P RELATION {
  TUPLE { pno "P1", pname "Nut" },
  TUPLE { pno "P2", pname "Bolt" }
};
INSERT SP RELATION {
  TUPLE { sno "S1", pno "P1", qty 300 },
  TUPLE { sno "S1", pno "P2", qty 200 },
  TUPLE { sno "S2", pno "P1", qty 100 }
};
"#;

const SHIPMENTS: &str = r#"
RELATION {
  sno Text, sname Text, status Int, city Text,
  shipments RELATION { pno Text, qty Int }
} {
  TUPLE {
    sno "S1", sname "Smith", status 20, city "London",
    shipments RELATION { pno Text, qty Int } {
      TUPLE { pno "P1", qty 300 },
      TUPLE { pno "P2", qty 200 }
    }
  },
  TUPLE {
    sno "S2", sname "Jones", status 10, city "Paris",
    shipments RELATION { pno Text, qty Int } {
      TUPLE { pno "P1", qty 100 }
    }
  },
  TUPLE {
    sno "S3", sname "Blake", status 30, city "Paris",
    shipments RELATION { pno Text, qty Int } { }
  }
};
"#;

fn suppliers() -> (Temp, Database) {
    let tmp = Temp::new();
    let mut db = created(&tmp.path("s.rels"));
    script(&mut db, SUPPLIERS);
    (tmp, db)
}

#[test]
fn extend_image_keeps_the_supplier_when_the_image_is_empty() {
    let (_tmp, mut db) = suppliers();
    assert_eq!(
        rel(
            &mut db,
            "S EXTEND { shipments := (SP MATCHING TUPLE) { pno, qty } };"
        ),
        rel(&mut db, SHIPMENTS)
    );
}

#[test]
fn where_exists_and_image_equality() {
    let (_tmp, mut db) = suppliers();
    assert_eq!(
        rel(&mut db, "S WHERE EXISTS (SP MATCHING TUPLE);"),
        rel(&mut db, "S WHERE sno = \"S1\" OR sno = \"S2\";")
    );
    assert_eq!(
        rel(
            &mut db,
            "S WHERE ((SP MATCHING TUPLE) { pno }) EQ (P { pno });"
        ),
        rel(&mut db, "S WHERE sno = \"S1\";")
    );
}

#[test]
fn ungroup_of_an_image_is_the_join() {
    let (_tmp, mut db) = suppliers();
    let image = "(S EXTEND { shipments := (SP MATCHING TUPLE) { pno, qty } }) UNGROUP shipments";
    assert_eq!(
        rel(&mut db, &format!("{image};")),
        rel(
            &mut db,
            "(S JOIN SP) { sno, sname, status, city, pno, qty };"
        )
    );
    let ops = operators(&mut db, &format!("{image};"));
    let joins = ["IndexNestedLoop", "MergeJoin", "HashJoin", "NestedLoop"];
    assert!(ops.iter().any(|op| joins.contains(&op.as_str())), "{ops:?}");
    assert!(!ops.iter().any(|op| op == "Ungroup"), "{ops:?}");
}

#[test]
fn group_ungroup_stays_ungroup() {
    let (_tmp, mut db) = suppliers();
    let ops = operators(
        &mut db,
        "(SP GROUP { pno, qty } AS shipments) UNGROUP shipments;",
    );
    assert!(ops.iter().any(|op| op == "Ungroup"), "{ops:?}");
}

#[test]
fn no_shared_name_is_the_whole_operand_and_not_matching_is_empty() {
    let (_tmp, mut db) = suppliers();
    script(
        &mut db,
        r#"RELATION Q { q Text } { KEY { q } };
           INSERT Q RELATION { TUPLE { q "a" }, TUPLE { q "b" } };"#,
    );
    assert_eq!(
        rel(&mut db, "S EXTEND { allq := (Q MATCHING TUPLE) };"),
        rel(&mut db, "S EXTEND { allq := Q { q } };")
    );
    assert_eq!(
        rel(&mut db, "S EXTEND { rest := (Q NOT MATCHING TUPLE) };"),
        rel(&mut db, "S EXTEND { rest := Q WHERE FALSE };")
    );
}

#[test]
fn rename_and_project_keep_image_values() {
    let (_tmp, mut db) = suppliers();
    let outside =
        "S EXTEND { shipments := ((SP MATCHING TUPLE) RENAME { pno AS part }) { part, qty } };";
    let inside =
        "S EXTEND { shipments := (SP RENAME { pno AS part } MATCHING TUPLE) { part, qty } };";
    assert_eq!(rel(&mut db, outside), rel(&mut db, inside));
    assert_eq!(
        rel(
            &mut db,
            "S EXTEND { shipments := ((SP MATCHING TUPLE) RENAME { sno AS supplier }) { supplier, pno } } { sno, shipments };"
        ),
        rel(
            &mut db,
            r#"RELATION {
              sno Text,
              shipments RELATION { supplier Text, pno Text }
            } {
              TUPLE {
                sno "S1",
                shipments RELATION { supplier Text, pno Text } {
                  TUPLE { supplier "S1", pno "P1" },
                  TUPLE { supplier "S1", pno "P2" }
                }
              },
              TUPLE {
                sno "S2",
                shipments RELATION { supplier Text, pno Text } {
                  TUPLE { supplier "S2", pno "P1" }
                }
              },
              TUPLE {
                sno "S3",
                shipments RELATION { supplier Text, pno Text } { }
              }
            };"#
        )
    );
}

#[test]
fn with_names_the_operand_and_a_nested_with_loads_it() {
    let (_tmp, mut db) = suppliers();
    let direct = rel(
        &mut db,
        "S EXTEND { shipments := (SP MATCHING TUPLE) { pno, qty } };",
    );
    assert_eq!(
        rel(
            &mut db,
            "WITH u := SP: S EXTEND { shipments := (u MATCHING TUPLE) { pno, qty } };"
        ),
        direct
    );
    assert_eq!(
        rel(
            &mut db,
            "S EXTEND { shipments := (WITH u := SP: (u MATCHING TUPLE) { pno, qty }) };"
        ),
        direct
    );
}

#[test]
fn aggregate_counts_suppliers_that_have_an_image() {
    let (_tmp, mut db) = suppliers();
    assert_eq!(
        rel(
            &mut db,
            "SUMMARIZE S : { n := SUM(IF EXISTS (SP MATCHING TUPLE) THEN 1 ELSE 0 END) };"
        ),
        rel(&mut db, "RELATION { n Int } { TUPLE { n 2 } };")
    );
    assert_eq!(
        rel(
            &mut db,
            "SUMMARIZE S BY { city } : { n := SUM(IF EXISTS (SP MATCHING TUPLE) THEN 1 ELSE 0 END) };"
        ),
        rel(
            &mut db,
            r#"RELATION { city Text, n Int } {
                 TUPLE { city "London", n 1 },
                 TUPLE { city "Paris", n 1 }
               };"#
        )
    );
}

#[test]
fn update_can_read_the_image() {
    let (_tmp, mut db) = suppliers();
    script(
        &mut db,
        "UPDATE S ( status := IF EXISTS (SP MATCHING TUPLE) THEN 1 ELSE 0 END );",
    );
    assert_eq!(
        rel(&mut db, "S;"),
        rel(
            &mut db,
            r#"RELATION { sno Text, sname Text, status Int, city Text } {
                 TUPLE { sno "S1", sname "Smith", status 1, city "London" },
                 TUPLE { sno "S2", sname "Jones", status 1, city "Paris" },
                 TUPLE { sno "S3", sname "Blake", status 0, city "Paris" }
               };"#
        )
    );
}

#[test]
fn bare_tuple_needs_a_current_tuple_and_the_literal_stays() {
    let (_tmp, mut db) = suppliers();
    let err = fail(&mut db, "TUPLE;");
    assert_eq!(err.kind, ErrorKind::Type);
    assert!(
        err.message.contains("TUPLE needs a current tuple"),
        "{}",
        err.message
    );
    let got = rel(&mut db, "TABLE_DEE EXTEND { t := TUPLE { } };");
    assert_eq!(got.len(), 1);
    match got.iter().next().unwrap().values().first() {
        Some(Value::Tuple(tuple)) => assert!(tuple.values().is_empty()),
        other => panic!("{other:?}"),
    }
}

#[test]
fn image_fuel_counts_returned_tuples_and_one_exists_hit() {
    let tmp = Temp::new();
    let path = tmp.path("fuel.rels");
    load(
        &path,
        r#"
        RELATION S { sno Text } { KEY { sno } };
        RELATION SP { sno Text, pno Text } { KEY { sno, pno } };
        INSERT S RELATION { TUPLE { sno "S1" }, TUPLE { sno "S2" } };
        INSERT SP RELATION {
          TUPLE { sno "S1", pno "P1" },
          TUPLE { sno "S1", pno "P2" },
          TUPLE { sno "S1", pno "P3" },
          TUPLE { sno "S1", pno "P4" },
          TUPLE { sno "S1", pno "P5" }
        };
        "#,
    );
    let extend = "S EXTEND { shipments := (SP MATCHING TUPLE) { pno } };";
    {
        let mut db = reopen(&path, 7, None);
        let got = rel(&mut db, extend);
        assert_eq!(got.len(), 2);
        let lens = nested_lens(&got, 1);
        assert!(lens.contains(&5) && lens.contains(&0), "{lens:?}");
    }
    {
        let mut db = reopen(&path, 6, None);
        let err = fail(&mut db, extend);
        assert_eq!(err.kind, ErrorKind::Limits(LimitKind::Fuel));
        assert_eq!(err.message, "fuel is exhausted");
    }
    let exists = "S WHERE EXISTS (SP MATCHING TUPLE);";
    {
        let mut db = reopen(&path, 3, None);
        assert_eq!(rel(&mut db, exists).len(), 1);
    }
    {
        let mut db = reopen(&path, 2, None);
        let err = fail(&mut db, exists);
        assert_eq!(err.kind, ErrorKind::Limits(LimitKind::Fuel));
    }
}

#[test]
fn exists_stops_at_the_first_indexed_tuple() {
    let tmp = Temp::new();
    let path = tmp.path("probe.rels");
    let mut rows = Vec::new();
    for n in 1..=50 {
        rows.push(format!("TUPLE {{ sno \"S1\", pno \"P{n}\" }}"));
    }
    load(
        &path,
        &format!(
            r#"RELATION S {{ sno Text }} {{ KEY {{ sno }} }};
               RELATION SP {{ sno Text, pno Text }} {{ KEY {{ sno, pno }} }};
               INSERT S RELATION {{ TUPLE {{ sno "S1" }} }};
               INSERT SP RELATION {{ {} }};"#,
            rows.join(", ")
        ),
    );
    let mut db = reopen(&path, 2, Some(1));
    assert_eq!(rel(&mut db, "S WHERE EXISTS (SP MATCHING TUPLE);").len(), 1);
}

#[test]
fn hash_image_uses_memory_when_the_key_is_not_a_prefix() {
    let tmp = Temp::new();
    let path = tmp.path("hash.rels");
    load(
        &path,
        r#"
        RELATION S { sno Text } { KEY { sno } };
        RELATION SP { pno Text, sno Text } { KEY { pno } };
        INSERT S RELATION { TUPLE { sno "S1" } };
        INSERT SP RELATION { TUPLE { pno "P1", sno "S1" } };
        "#,
    );
    let mut db = reopen(&path, 10_000, Some(1));
    let err = fail(
        &mut db,
        "S EXTEND { shipments := (SP MATCHING TUPLE) { pno } };",
    );
    assert_eq!(err.kind, ErrorKind::Limits(LimitKind::Memory));
    assert_eq!(err.message, "hash memory is exhausted");
}

#[test]
fn indexed_image_does_not_hash() {
    let tmp = Temp::new();
    let path = tmp.path("index.rels");
    load(
        &path,
        r#"
        RELATION S { sno Text } { KEY { sno } };
        RELATION SP { sno Text, pno Text } { KEY { sno, pno } };
        INSERT S RELATION { TUPLE { sno "S1" } };
        INSERT SP RELATION { TUPLE { sno "S1", pno "P1" } };
        "#,
    );
    let mut db = reopen(&path, 10_000, Some(1));
    assert_eq!(
        rel(
            &mut db,
            "S EXTEND { shipments := (SP MATCHING TUPLE) { pno } };"
        )
        .len(),
        1
    );
}

#[test]
fn constant_relation_is_loaded_once() {
    let tmp = Temp::new();
    let path = tmp.path("once.rels");
    load(&path, SUPPLIERS);
    let query = "S EXTEND { x := SP { sno, pno, qty } };";
    {
        let mut db = reopen(&path, 6, None);
        assert_eq!(rel(&mut db, query).len(), 3);
    }
    {
        let mut db = reopen(&path, 5, None);
        let err = fail(&mut db, query);
        assert_eq!(err.kind, ErrorKind::Limits(LimitKind::Fuel));
    }
}

#[test]
fn false_and_true_or_do_not_probe_the_image() {
    let tmp = Temp::new();
    let path = tmp.path("short.rels");
    load(&path, SUPPLIERS);
    {
        let mut db = reopen(&path, 3, None);
        assert!(rel(&mut db, "S WHERE FALSE AND EXISTS (SP MATCHING TUPLE);").is_empty());
        assert_eq!(
            rel(&mut db, "S WHERE TRUE OR EXISTS (SP MATCHING TUPLE);").len(),
            3
        );
    }
    {
        let mut db = reopen(&path, 4, None);
        assert_eq!(
            rel(
                &mut db,
                "SUMMARIZE S : { n := SUM(IF FALSE AND EXISTS (SP MATCHING TUPLE) THEN 1 ELSE 0 END) };"
            ),
            rel(&mut db, "RELATION { n Int } { TUPLE { n 0 } };")
        );
        assert_eq!(
            rel(
                &mut db,
                "SUMMARIZE S : { n := SUM(IF TRUE OR EXISTS (SP MATCHING TUPLE) THEN 1 ELSE 0 END) };"
            ),
            rel(&mut db, "RELATION { n Int } { TUPLE { n 3 } };")
        );
    }
}

fn nested_lens(relation: &RelationValue, ord: usize) -> Vec<usize> {
    relation
        .iter()
        .map(|tuple| match tuple.values().get(ord) {
            Some(Value::Relation(inner)) => inner.len(),
            other => panic!("{other:?}"),
        })
        .collect()
}
