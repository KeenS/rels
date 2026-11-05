//! Distinct indexes: `DISTINCT BY "HASH"` counts groups and serves projections.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use rels::ast::Program;
use rels::ast::print::to_script;
use rels::{Database, ErrorKind, LimitKind, OpenOptions, Outcome, RelationValue, Value};

static TEMP_SEQ: AtomicU64 = AtomicU64::new(0);

struct Temp(PathBuf);

impl Temp {
    fn new() -> Self {
        let n = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!("rels-distinct-{}-{n}", std::process::id()));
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

fn assert_plan(db: &mut Database, src: &str, present: &[&str], absent: &[&str]) {
    let ops = operators(db, src);
    for name in present {
        assert!(ops.iter().any(|op| op == name), "{src}\n{ops:?}");
    }
    for name in absent {
        assert!(!ops.iter().any(|op| op == name), "{src}\n{ops:?}");
    }
}

fn absent(db: &mut Database, name: &str) {
    let src = format!("sys.Indexes WHERE name = \"{name}\";");
    assert_eq!(rel(db, &src).len(), 0, "{name}");
}

const PLACES: &str = r#"
RELATION Place { name Text, country Text } { KEY { name } };
RELATION Mirror { name Text, country Text } { KEY { name } };
INSERT Place RELATION {
  TUPLE { name "London", country "UK" },
  TUPLE { name "Paris", country "France" },
  TUPLE { name "Lyon", country "France" }
};
INSERT Mirror RELATION {
  TUPLE { name "London", country "UK" },
  TUPLE { name "Paris", country "France" },
  TUPLE { name "Lyon", country "France" }
};
INDEX place_country_tree ON Place { country };
INDEX place_country ON Place { country } DISTINCT BY "HASH";
"#;

fn countries(db: &mut Database) -> RelationValue {
    rel(
        db,
        r#"RELATION { country Text, n Int } {
            TUPLE { country "France", n 2 },
            TUPLE { country "UK", n 1 }
        };"#,
    )
}

#[test]
fn the_projection_reads_groups_and_writes_keep_the_counts() {
    let tmp = Temp::new();
    let mut db = created(&tmp.path("p.rels"));
    script(&mut db, PLACES);
    assert_eq!(rel(&mut db, "sys.Indexes;").heading().len(), 7);

    let projected = rel(&mut db, "Place { country };");
    assert_eq!(projected, rel(&mut db, "Mirror { country };"));
    assert_eq!(
        projected,
        rel(
            &mut db,
            r#"RELATION { country Text } {
                TUPLE { country "France" },
                TUPLE { country "UK" }
            };"#
        )
    );
    assert_plan(
        &mut db,
        "Place { country };",
        &["DistinctScan"],
        &["HashDistinct"],
    );
    assert_plan(
        &mut db,
        "Mirror { country };",
        &[],
        &["DistinctScan", "HashDistinct"],
    );

    assert_eq!(
        rel(
            &mut db,
            "SUMMARIZE Place BY { country } : { n := COUNT() };"
        ),
        countries(&mut db)
    );
    assert_plan(
        &mut db,
        "SUMMARIZE Place BY { country } : { n := COUNT() };",
        &["DistinctCount"],
        &["HashAggregate", "StreamAggregate", "HashDistinct"],
    );
    assert_eq!(
        rel(
            &mut db,
            "SUMMARIZE Place BY { country } : { n := COUNT(), s := SUM(1) };"
        ),
        rel(
            &mut db,
            r#"RELATION { country Text, n Int, s Int } {
                TUPLE { country "France", n 2, s 2 },
                TUPLE { country "UK", n 1, s 1 }
            };"#
        )
    );
    assert_plan(
        &mut db,
        "SUMMARIZE Place BY { country } : { n := COUNT(), s := SUM(1) };",
        &["HashAggregate"],
        &["DistinctCount"],
    );
    assert_eq!(
        rel(&mut db, "SUMMARIZE Place : { n := COUNT() };"),
        rel(&mut db, "RELATION { n Int } { TUPLE { n 3 } };")
    );
    assert_plan(
        &mut db,
        "SUMMARIZE Place : { n := COUNT() };",
        &[],
        &["DistinctCount"],
    );

    assert_eq!(
        rel(&mut db, "Place WHERE country = \"France\";"),
        rel(
            &mut db,
            r#"RELATION { name Text, country Text } {
                TUPLE { name "Lyon", country "France" },
                TUPLE { name "Paris", country "France" }
            };"#
        )
    );
    assert_plan(
        &mut db,
        "Place WHERE country = \"France\";",
        &["IndexScan"],
        &["DistinctScan"],
    );

    script(&mut db, "Place := Place UNION Place;");
    assert_eq!(
        rel(
            &mut db,
            "SUMMARIZE Place BY { country } : { n := COUNT() };"
        ),
        countries(&mut db)
    );

    script(
        &mut db,
        r#"INSERT Place RELATION { TUPLE { name "Nice", country "France" } };"#,
    );
    assert_eq!(
        rel(
            &mut db,
            "SUMMARIZE Place BY { country } : { n := COUNT() };"
        ),
        rel(
            &mut db,
            r#"RELATION { country Text, n Int } {
                TUPLE { country "France", n 3 },
                TUPLE { country "UK", n 1 }
            };"#
        )
    );
    let err = fail(
        &mut db,
        r#"INSERT Place RELATION { TUPLE { name "London", country "France" } };"#,
    );
    assert_eq!(
        err.kind,
        ErrorKind::Constraint {
            name: "key_0".to_owned(),
            kind: rels::ConstraintKind::Key,
        }
    );
    assert_eq!(err.message, "duplicate key key_0");
    assert_eq!(
        rel(
            &mut db,
            "SUMMARIZE Place BY { country } : { n := COUNT() };"
        ),
        rel(
            &mut db,
            r#"RELATION { country Text, n Int } {
                TUPLE { country "France", n 3 },
                TUPLE { country "UK", n 1 }
            };"#
        )
    );

    script(&mut db, "DELETE Place WHERE country = \"France\";");
    assert_eq!(
        rel(&mut db, "Place { country };"),
        rel(
            &mut db,
            r#"RELATION { country Text } { TUPLE { country "UK" } };"#
        )
    );
    assert_eq!(
        rel(
            &mut db,
            "SUMMARIZE Place BY { country } : { n := COUNT() };"
        ),
        rel(
            &mut db,
            r#"RELATION { country Text, n Int } { TUPLE { country "UK", n 1 } };"#
        )
    );

    script(
        &mut db,
        r#"Place := RELATION { name Text, country Text } {
            TUPLE { name "London", country "UK" },
            TUPLE { name "Paris", country "France" },
            TUPLE { name "Lyon", country "France" }
        };"#,
    );
    assert_eq!(
        rel(
            &mut db,
            "SUMMARIZE Place BY { country } : { n := COUNT() };"
        ),
        countries(&mut db)
    );

    script(&mut db, "DROP INDEX place_country;");
    assert_eq!(projected, rel(&mut db, "Place { country };"));
    assert_plan(&mut db, "Place { country };", &[], &["DistinctScan"]);
}

#[test]
fn an_empty_relation_keeps_the_ordinary_aggregate_plans() {
    let tmp = Temp::new();
    let mut db = created(&tmp.path("e.rels"));
    script(
        &mut db,
        r#"RELATION Bare { name Text, country Text } { KEY { name } };
           INDEX bare_country ON Bare { country } distinct by "hash";"#,
    );
    assert!(rel(&mut db, "SUMMARIZE Bare BY { country } : { n := COUNT() };").is_empty());
    assert_plan(
        &mut db,
        "SUMMARIZE Bare BY { country } : { n := COUNT() };",
        &[],
        &["DistinctCount"],
    );
    assert_eq!(
        rel(&mut db, "SUMMARIZE Bare : { n := COUNT() };"),
        rel(&mut db, "RELATION { n Int } { TUPLE { n 0 } };")
    );
    assert_plan(
        &mut db,
        "SUMMARIZE Bare : { n := COUNT() };",
        &[],
        &["DistinctCount"],
    );
}

#[test]
fn set_ops_and_matching_probe_a_distinct_projection() {
    let tmp = Temp::new();
    let mut db = created(&tmp.path("s.rels"));
    script(
        &mut db,
        r#"
        RELATION Place { name Text, country Text } { KEY { name } };
        INSERT Place RELATION {
          TUPLE { name "London", country "UK" },
          TUPLE { name "Paris", country "France" },
          TUPLE { name "Lyon", country "France" }
        };
        INDEX place_country ON Place { country } DISTINCT BY "HASH";
        RELATION Stay { name Text, country Text } { KEY { name } };
        INSERT Stay RELATION {
          TUPLE { name "London", country "UK" },
          TUPLE { name "Anne", country "France" },
          TUPLE { name "Bo", country "Spain" }
        };
        RELATION Who { who Text, country Text } { KEY { who } };
        INSERT Who RELATION {
          TUPLE { who "Ann", country "France" },
          TUPLE { who "Bo", country "Spain" },
          TUPLE { who "Cy", country "UK" }
        };
        RELATION Crowd { id Text, city Text } { KEY { id } };
        INSERT Crowd RELATION {
          TUPLE { id "a", city "A" },
          TUPLE { id "b", city "B" },
          TUPLE { id "c", city "C" },
          TUPLE { id "d", city "D" }
        };
        RELATION Tiny { id Text, city Text } { KEY { id } };
        INSERT Tiny RELATION { TUPLE { id "z", city "Z" } };
        INDEX tiny_city ON Tiny { city } DISTINCT BY "HASH";
        "#,
    );

    let france_uk_spain = rel(
        &mut db,
        r#"RELATION { country Text } {
            TUPLE { country "France" },
            TUPLE { country "Spain" },
            TUPLE { country "UK" }
        };"#,
    );
    assert_eq!(
        rel(&mut db, "Place { country } UNION Stay { country };"),
        france_uk_spain
    );
    assert_plan(
        &mut db,
        "Place { country } UNION Stay { country };",
        &["DistinctUnion"],
        &["HashUnion"],
    );
    assert_eq!(
        rel(&mut db, "Stay { country } UNION Place { country };"),
        france_uk_spain
    );
    assert_plan(
        &mut db,
        "Stay { country } UNION Place { country };",
        &["DistinctUnion"],
        &["HashUnion"],
    );

    let france_uk = rel(
        &mut db,
        r#"RELATION { country Text } {
            TUPLE { country "France" },
            TUPLE { country "UK" }
        };"#,
    );
    assert_eq!(
        rel(&mut db, "Place { country } INTERSECT Stay { country };"),
        france_uk
    );
    assert_plan(
        &mut db,
        "Place { country } INTERSECT Stay { country };",
        &["DistinctProbe"],
        &["HashIntersect"],
    );
    assert_eq!(
        rel(&mut db, "Stay { country } INTERSECT Place { country };"),
        france_uk
    );
    assert_plan(
        &mut db,
        "Stay { country } INTERSECT Place { country };",
        &["DistinctProbe"],
        &["HashIntersect"],
    );

    assert_eq!(
        rel(&mut db, "Place { country } MINUS Stay { country };"),
        rel(&mut db, "RELATION { country Text } { };")
    );
    assert_plan(
        &mut db,
        "Place { country } MINUS Stay { country };",
        &["HashMinus"],
        &["DistinctProbe"],
    );
    assert_eq!(
        rel(&mut db, "Stay { country } MINUS Place { country };"),
        rel(
            &mut db,
            r#"RELATION { country Text } { TUPLE { country "Spain" } };"#
        )
    );
    assert_plan(
        &mut db,
        "Stay { country } MINUS Place { country };",
        &["DistinctProbe"],
        &["HashMinus"],
    );

    assert_eq!(
        rel(&mut db, "Place INTERSECT Stay;"),
        rel(
            &mut db,
            r#"RELATION { name Text, country Text } {
                TUPLE { name "London", country "UK" }
            };"#
        )
    );
    assert_plan(
        &mut db,
        "Place INTERSECT Stay;",
        &["HashIntersect"],
        &["DistinctProbe", "DistinctScan"],
    );
    assert_plan(
        &mut db,
        "Place UNION Stay;",
        &["HashUnion"],
        &["DistinctUnion", "DistinctScan"],
    );

    let present = rel(
        &mut db,
        r#"RELATION { who Text, country Text } {
            TUPLE { who "Ann", country "France" },
            TUPLE { who "Cy", country "UK" }
        };"#,
    );
    assert_eq!(rel(&mut db, "Who MATCHING Place;"), present);
    assert_plan(
        &mut db,
        "Who MATCHING Place;",
        &["DistinctProbe"],
        &["HashSemi", "IndexSemi"],
    );
    assert_eq!(rel(&mut db, "Who MATCHING Place { country };"), present);
    assert_plan(
        &mut db,
        "Who MATCHING Place { country };",
        &["DistinctProbe"],
        &["HashSemi"],
    );
    assert_eq!(
        rel(&mut db, "Who NOT MATCHING Place { country };"),
        rel(
            &mut db,
            r#"RELATION { who Text, country Text } {
                TUPLE { who "Bo", country "Spain" }
            };"#
        )
    );
    assert_plan(
        &mut db,
        "Who NOT MATCHING Place { country };",
        &["DistinctProbe"],
        &["HashAnti"],
    );
    assert_eq!(
        rel(
            &mut db,
            "Who MATCHING (Place WHERE name = \"Paris\" { country });"
        ),
        rel(
            &mut db,
            r#"RELATION { who Text, country Text } {
                TUPLE { who "Ann", country "France" }
            };"#
        )
    );
    assert_plan(
        &mut db,
        "Who MATCHING (Place WHERE name = \"Paris\" { country });",
        &[],
        &["DistinctProbe"],
    );

    let cities = rel(
        &mut db,
        r#"RELATION { city Text } {
            TUPLE { city "A" },
            TUPLE { city "B" },
            TUPLE { city "C" },
            TUPLE { city "D" },
            TUPLE { city "Z" }
        };"#,
    );
    assert_eq!(rel(&mut db, "Tiny { city } UNION Crowd { city };"), cities);
    assert_plan(
        &mut db,
        "Tiny { city } UNION Crowd { city };",
        &["HashUnion"],
        &["DistinctUnion"],
    );
    assert_eq!(rel(&mut db, "Crowd { city } UNION Tiny { city };"), cities);
    assert_plan(
        &mut db,
        "Crowd { city } UNION Tiny { city };",
        &["HashUnion"],
        &["DistinctUnion"],
    );
}

#[test]
fn rejected_clauses_parse_or_fail_before_a_catalog_row() {
    let tmp = Temp::new();
    let mut db = created(&tmp.path("r.rels"));
    script(
        &mut db,
        r#"RELATION Place { name Text, country Text } { KEY { name } };"#,
    );

    let err = fail(
        &mut db,
        r#"INDEX on_key ON Place { name } DISTINCT BY "HASH";"#,
    );
    assert_eq!(err.kind, ErrorKind::Type);
    assert_eq!(err.message, "distinct index contains key `key_0`");
    absent(&mut db, "on_key");
    let err = fail(
        &mut db,
        r#"INDEX on_key ON Place { name, country } DISTINCT BY "HASH";"#,
    );
    assert_eq!(err.message, "distinct index contains key `key_0`");
    absent(&mut db, "on_key");

    let err = fail(
        &mut db,
        r#"INDEX on_key ON Place { name } DISTINCT BY "BTREE";"#,
    );
    assert_eq!(err.kind, ErrorKind::Type);
    assert_eq!(
        err.message,
        "representation \"BTREE\" does not provide DISTINCT"
    );
    absent(&mut db, "on_key");
    let err = fail(&mut db, r#"INDEX on_key ON Place { name } BY "HASH";"#);
    assert_eq!(err.kind, ErrorKind::Unsupported("index representation"));
    assert_eq!(
        err.message,
        "index representation \"HASH\" is not implemented"
    );
    absent(&mut db, "on_key");

    let err = fail(&mut db, r#"INDEX soon ON Missing { a } SORT BY "BTREE";"#);
    assert_eq!(err.kind, ErrorKind::Type);
    assert_eq!(err.message, "unknown relation `Missing`");
    absent(&mut db, "soon");

    let err = fail(&mut db, r#"INDEX nope ON Place { country } BY "HASH";"#);
    assert_eq!(err.kind, ErrorKind::Unsupported("index representation"));
    assert_eq!(
        err.message,
        "index representation \"HASH\" is not implemented"
    );
    let err = fail(&mut db, r#"INDEX nope ON Place { country } BY "hash";"#);
    assert_eq!(
        err.message,
        "index representation \"HASH\" is not implemented"
    );
    let err = fail(&mut db, r#"INDEX nope ON Place { country } BY "BTREE";"#);
    assert_eq!(
        err.message,
        "index representation \"BTREE\" is not implemented"
    );
    let err = fail(&mut db, r#"INDEX nope ON Place { country } BY "B+TREE";"#);
    assert_eq!(
        err.message,
        "index representation \"B+TREE\" is not implemented"
    );
    let err = fail(
        &mut db,
        r#"INDEX nope ON Place { country } DISTINCT BY "FOO";"#,
    );
    assert_eq!(err.kind, ErrorKind::Unsupported("index representation"));
    assert_eq!(
        err.message,
        "index representation \"FOO\" is not implemented"
    );
    let err = fail(
        &mut db,
        r#"INDEX nope ON Place { country } SORT BY "HASH";"#,
    );
    assert_eq!(err.kind, ErrorKind::Type);
    assert_eq!(err.message, "representation \"HASH\" does not provide SORT");
    absent(&mut db, "nope");

    let err = fail(
        &mut db,
        r#"INDEX nope ON Place { city } DISTINCT BY "HASH";"#,
    );
    assert_eq!(err.kind, ErrorKind::Type);
    assert_eq!(err.message, "unknown attribute `city`");
    let err = fail(
        &mut db,
        r#"INDEX nope ON Place { country, country } DISTINCT BY "HASH";"#,
    );
    assert_eq!(err.message, "duplicate attribute `country`");
    absent(&mut db, "nope");

    let err = fail(&mut db, r#"INDEX nope ON Place { } DISTINCT BY "HASH";"#);
    assert!(matches!(err.kind, ErrorKind::Parse { .. }));
    assert_eq!(err.message, "expected an identifier");
    absent(&mut db, "nope");
}

#[test]
fn the_clause_parses_and_prints_uppercase_text() {
    let program = Program::parse("INDEX place_country ON Place { country } DISTINCT BY \"hash\";")
        .expect("parse");
    assert_eq!(
        to_script(&program),
        "INDEX place_country ON Place { country } DISTINCT BY \"HASH\";\n"
    );
    let program =
        Program::parse("INDEX `distinct` ON Place { country } SORT BY \"btree\";").expect("parse");
    assert_eq!(
        to_script(&program),
        "INDEX `distinct` ON Place { country } SORT BY \"BTREE\";\n"
    );
    let program = Program::parse("INDEX `sort` ON Place { country };").expect("parse");
    assert_eq!(to_script(&program), "INDEX `sort` ON Place { country };\n");

    let cases = [
        (
            "INDEX n ON Place { country } DISTINCT;",
            "expected BY, found `;`",
        ),
        (
            "INDEX n ON Place { country } DISTINCT SORT BY \"HASH\";",
            "expected BY, found keyword SORT",
        ),
        (
            "INDEX n ON Place { country } BY;",
            "expected text, found `;`",
        ),
        (
            "INDEX n ON Place { country } BY HASH;",
            "expected text, found identifier `HASH`",
        ),
        (
            "INDEX distinct ON Place { country };",
            "expected an identifier, found keyword DISTINCT",
        ),
        (
            "INDEX sort ON Place { country };",
            "expected an identifier, found keyword SORT",
        ),
    ];
    for (src, message) in cases {
        let err = Program::parse(src).expect_err(src);
        assert!(matches!(err.kind, ErrorKind::Parse { .. }), "{src}: {err}");
        assert_eq!(err.message, message, "{src}");
    }
}

#[test]
fn the_file_stays_version_1_and_a_dump_restores_the_counts() {
    let tmp = Temp::new();
    let path = tmp.path("d.rels");
    let mut db = created(&path);
    script(
        &mut db,
        r#"
        RELATION Place { name Text, country Text } { KEY { name } };
        INSERT Place RELATION {
          TUPLE { name "London", country "UK" },
          TUPLE { name "Paris", country "France" },
          TUPLE { name "Lyon", country "France" }
        };
        INDEX place_name ON Place { name };
        "#,
    );
    db.close().expect("close");
    let mut db = Database::open(&path, OpenOptions::default()).expect("reopen btree");
    assert_eq!(rel(&mut db, "Place;").len(), 3);
    script(
        &mut db,
        r#"INDEX place_country ON Place { country } DISTINCT BY "HASH";"#,
    );
    let expected = rel(
        &mut db,
        "SUMMARIZE Place BY { country } : { n := COUNT() };",
    );
    let dumped = db.dump().expect("dump");
    assert!(dumped.contains("DISTINCT BY \"HASH\""), "{dumped}");
    db.close().expect("close");

    let bytes = std::fs::read(&path).expect("image");
    assert_eq!(&bytes[..8], b"RELS\0DB\x01");
    let version = u32::from_le_bytes(bytes[8..12].try_into().expect("version bytes"));
    assert_eq!(version, 1);
    let mut db = Database::open(&path, OpenOptions::default()).expect("reopen hash");
    assert_eq!(
        rel(
            &mut db,
            "SUMMARIZE Place BY { country } : { n := COUNT() };"
        ),
        expected
    );
    drop(db);

    let mut loaded = created(&tmp.path("load.rels"));
    script(&mut loaded, &dumped);
    assert_eq!(
        rel(
            &mut loaded,
            "SUMMARIZE Place BY { country } : { n := COUNT() };"
        ),
        rel(
            &mut loaded,
            r#"RELATION { country Text, n Int } {
                TUPLE { country "France", n 2 },
                TUPLE { country "UK", n 1 }
            };"#
        )
    );
}

#[test]
fn two_groups_spend_one_fuel_each() {
    let tmp = Temp::new();
    let path = tmp.path("f.rels");
    let mut db = created(&path);
    script(
        &mut db,
        r#"
        RELATION Place { name Text, country Text } { KEY { name } };
        INSERT Place RELATION {
          TUPLE { name "London", country "UK" },
          TUPLE { name "Paris", country "France" },
          TUPLE { name "Lyon", country "France" }
        };
        INDEX place_country ON Place { country } DISTINCT BY "HASH";
        "#,
    );
    db.close().expect("close");

    let mut tight = Database::open(
        &path,
        OpenOptions {
            fuel: 1,
            ..OpenOptions::default()
        },
    )
    .expect("fuel 1");
    assert_eq!(
        fail(&mut tight, "Place { country };").kind,
        ErrorKind::Limits(LimitKind::Fuel)
    );
    drop(tight);

    let mut enough = Database::open(
        &path,
        OpenOptions {
            fuel: 2,
            ..OpenOptions::default()
        },
    )
    .expect("fuel 2");
    assert_eq!(rel(&mut enough, "Place { country };").len(), 2);
}

#[test]
fn sort_btree_orders_scans_and_survives_dump() {
    let tmp = Temp::new();
    let mut db = created(&tmp.path("s.rels"));
    script(
        &mut db,
        r#"
        RELATION A { k TEXT, v INT } { KEY { v } };
        RELATION B { k TEXT, n INT } { KEY { n } };
        INDEX a_k ON A { k } SORT BY "BTREE";
        INDEX b_k ON B { k } SORT BY "BTREE";
        INDEX a_plain ON A { k };
        INSERT A RELATION {
          TUPLE { k "b", v 1 },
          TUPLE { k "a", v 2 },
          TUPLE { k "a", v 3 }
        };
        INSERT B RELATION {
          TUPLE { k "a", n 9 },
          TUPLE { k "c", n 8 }
        };
        "#,
    );
    assert_eq!(
        rel(&mut db, r#"(sys.Indexes WHERE name = "a_k") { `sort` };"#),
        rel(
            &mut db,
            "RELATION { `sort` Bool } { TUPLE { `sort` TRUE } };"
        )
    );
    assert_eq!(
        rel(
            &mut db,
            r#"(sys.Indexes WHERE name = "a_plain") { `sort` };"#
        ),
        rel(
            &mut db,
            "RELATION { `sort` Bool } { TUPLE { `sort` FALSE } };"
        )
    );
    assert_eq!(
        rel(&mut db, "SUMMARIZE A BY { k } : { n := COUNT() };"),
        rel(
            &mut db,
            r#"RELATION { k Text, n Int } {
                TUPLE { k "a", n 2 },
                TUPLE { k "b", n 1 }
            };"#
        )
    );
    assert_plan(
        &mut db,
        "SUMMARIZE A BY { k } : { n := COUNT() };",
        &["StreamAggregate"],
        &["HashAggregate"],
    );
    assert_plan(
        &mut db,
        "SUMMARIZE B BY { k } : { n := COUNT() };",
        &["StreamAggregate"],
        &["HashAggregate"],
    );
    let joined = rel(&mut db, "(A JOIN B) { k, v, n };");
    assert_eq!(
        joined,
        rel(
            &mut db,
            r#"RELATION { k Text, v Int, n Int } {
                TUPLE { k "a", v 2, n 9 },
                TUPLE { k "a", v 3, n 9 }
            };"#
        )
    );
    let joined_ops = operators(&mut db, "A JOIN B;");
    assert!(
        joined_ops
            .iter()
            .any(|op| op == "MergeJoin" || op == "IndexNestedLoop"),
        "{joined_ops:?}"
    );
    assert!(
        !joined_ops.iter().any(|op| op == "HashJoin"),
        "{joined_ops:?}"
    );
    assert_eq!(
        rel(&mut db, "A TOP 1 BY { k, v } { k, v };"),
        rel(
            &mut db,
            r#"RELATION { k Text, v Int } { TUPLE { k "a", v 2 } };"#
        )
    );
    let sort_id = index_cell(&mut db, "a_k");
    let top = operators(&mut db, "A TOP 1 BY { k, v };");
    assert!(top.iter().any(|op| op == "IndexScan"), "{top:?}");
    let detail = rel(&mut db, "EXPLAIN A TOP 1 BY { k, v };");
    assert!(
        detail.iter().any(|tuple| {
            matches!(tuple.values().get(3), Some(Value::Text(text)) if text.contains(&format!("index {sort_id} ")))
        }),
        "{detail:?}"
    );

    let dumped = db.dump().expect("dump");
    assert!(dumped.contains("SORT BY \"BTREE\""), "{dumped}");
    assert_eq!(dumped.matches("SORT BY \"BTREE\"").count(), 2, "{dumped}");
    let mut loaded = created(&tmp.path("load.rels"));
    script(&mut loaded, &dumped);
    assert_plan(
        &mut loaded,
        "SUMMARIZE A BY { k } : { n := COUNT() };",
        &["StreamAggregate"],
        &["HashAggregate"],
    );
    assert_eq!(rel(&mut loaded, "(A JOIN B) { k, v, n };"), joined);
    drop(loaded);
    drop(db);
}

fn index_cell(db: &mut Database, name: &str) -> i64 {
    let found = rel(db, &format!(r#"sys.Indexes WHERE name = "{name}";"#));
    match found.iter().next().expect(name).values().get(1) {
        Some(Value::Int(id)) => *id,
        other => panic!("{name}: {other:?}"),
    }
}
