//! Public ACID contract.
//!
//! A statement restores itself on failure. A transaction commits only after
//! `commit` or `Ok` from `transaction`. Drop, `rollback`, `Err`, and a panic
//! restore the last commit. A second open is busy while this one holds the file.

use std::panic::AssertUnwindSafe;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use rels::ast::Program;
use rels::{
    ConstraintKind, Database, Error, ErrorKind, OpenOptions, Outcome, RelationValue, SyncMode,
    Value,
};

static TEMP_SEQ: AtomicU64 = AtomicU64::new(0);

struct Temp(PathBuf);

impl Temp {
    fn new() -> Self {
        let n = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!("rels-acid-{}-{n}", std::process::id()));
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

const SEED: &str = r#"
RELATION S { id Int, city Text } { KEY { id } };
INDEX s_city ON S { city };
INSERT S RELATION {
  TUPLE { id 1, city "a" },
  TUPLE { id 2, city "b" }
};
"#;

fn created(path: &Path) -> Database {
    Database::open(
        path,
        OpenOptions {
            create: true,
            sync: SyncMode::Full,
            ..OpenOptions::default()
        },
    )
    .expect("create")
}

fn reopen(path: &Path) -> Database {
    Database::open(path, OpenOptions::default()).expect("reopen")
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
    db.execute_script(src)
        .expect_err(&format!("{src} should fail"))
}

fn pairs(relation: &RelationValue) -> Vec<(i64, String)> {
    let mut rows = Vec::new();
    for tuple in relation.iter() {
        let values = tuple.values();
        let Value::Int(id) = values[0] else {
            panic!("id, got {values:?}");
        };
        let Value::Text(city) = &values[1] else {
            panic!("city, got {values:?}");
        };
        rows.push((id, city.clone()));
    }
    rows.sort();
    rows
}

fn seed_rows() -> Vec<(i64, String)> {
    vec![(1, "a".to_owned()), (2, "b".to_owned())]
}

fn stored(db: &mut Database) -> Vec<(i64, String)> {
    pairs(&rel(db, "S;"))
}

fn city_ids(db: &mut Database, city: &str) -> Vec<i64> {
    pairs(&rel(db, &format!("S WHERE city = \"{city}\";")))
        .into_iter()
        .map(|(id, _)| id)
        .collect()
}

fn txn_stored(txn: &mut rels::Txn<'_>) -> Vec<(i64, String)> {
    pairs(&txn.query("S").expect("S").collect().expect("rows"))
}

fn txn_city(txn: &mut rels::Txn<'_>, city: &str) -> Vec<i64> {
    pairs(
        &txn.query(&format!("S WHERE city = \"{city}\""))
            .expect("city")
            .collect()
            .expect("rows"),
    )
    .into_iter()
    .map(|(id, _)| id)
    .collect()
}

fn catalog_len(db: &mut Database, src: &str) -> usize {
    rel(db, src).len()
}

fn is_key(err: &Error) -> bool {
    matches!(
        err.kind,
        ErrorKind::Constraint {
            kind: ConstraintKind::Key,
            ..
        }
    )
}

fn is_inclusion(err: &Error) -> bool {
    matches!(
        err.kind,
        ErrorKind::Constraint {
            kind: ConstraintKind::Inclusion,
            ..
        }
    )
}

fn assert_seed(db: &mut Database) {
    assert_eq!(stored(db), seed_rows());
    assert_eq!(city_ids(db, "a"), vec![1]);
    assert_eq!(city_ids(db, "b"), vec![2]);
    assert!(city_ids(db, "moved").is_empty());
    assert!(city_ids(db, "n").is_empty());
    assert_eq!(rel(db, "CHECK DATABASE;").len(), 0);
}

#[test]
fn a_statement_rolls_back_its_own_tuples_and_index_entries() {
    let tmp = Temp::new();
    let mut db = created(&tmp.path("s.rels"));
    script(&mut db, SEED);

    let err = fail(
        &mut db,
        "INSERT S RELATION { TUPLE { id 3, city \"c\" }, TUPLE { id 1, city \"z\" } };",
    );
    assert!(is_key(&err), "{err}");
    assert_seed(&mut db);

    let err = fail(&mut db, "UPDATE S ( id := 1 );");
    assert!(is_key(&err), "{err}");
    assert_seed(&mut db);

    let err = fail(&mut db, "UPDATE S ( id := id / (id - 1) );");
    assert_eq!(err.kind, ErrorKind::Arithmetic);
    assert_seed(&mut db);

    let mut txn = db.begin().expect("begin");
    txn.execute_script("INSERT S RELATION { TUPLE { id 4, city \"d\" } };")
        .expect("keep");
    let err = txn
        .execute_script(
            "INSERT S RELATION { TUPLE { id 5, city \"e\" }, TUPLE { id 4, city \"no\" } };",
        )
        .expect_err("key");
    assert!(is_key(&err), "{err}");
    assert_eq!(
        txn_stored(&mut txn),
        vec![
            (1, "a".to_owned()),
            (2, "b".to_owned()),
            (4, "d".to_owned())
        ]
    );
    assert_eq!(txn_city(&mut txn, "e"), Vec::<i64>::new());
    assert_eq!(txn_city(&mut txn, "d"), vec![4]);
    let err = txn
        .execute_script("UPDATE S ( id := 1 );")
        .expect_err("update");
    assert!(is_key(&err), "{err}");
    assert_eq!(txn_city(&mut txn, "d"), vec![4]);
    txn.rollback().expect("rollback");
    assert_seed(&mut db);
}

#[test]
fn a_prepared_write_has_the_same_statement_boundary() {
    let tmp = Temp::new();
    let path = tmp.path("p.rels");
    let mut db = created(&path);
    script(&mut db, SEED);

    let mut txn = db.begin().expect("begin");
    let both = Program::parse(
        "INSERT S RELATION { id Int, city Text } {
            TUPLE { id $1, city \"n\" },
            TUPLE { id 1, city \"z\" }
        };",
    )
    .expect("parse");
    let both = txn.prepare(&both.statements[0]).expect("prepare");
    let err = txn.execute(&both, &[Value::Int(8)]).expect_err("partial");
    assert!(is_key(&err), "{err}");
    assert_eq!(txn_stored(&mut txn), seed_rows());
    assert_eq!(txn_city(&mut txn, "n"), Vec::<i64>::new());

    let one =
        Program::parse("INSERT S RELATION { id Int, city Text } { TUPLE { id $1, city \"n\" } };")
            .expect("parse");
    let one = txn.prepare(&one.statements[0]).expect("prepare");
    assert_eq!(
        txn.execute(&one, &[Value::Int(8)]).expect("insert"),
        Outcome::Ack { rows_written: 1 }
    );
    let collide = Program::parse("UPDATE S WHERE id = $1 ( id := 1 );").expect("parse");
    let collide = txn.prepare(&collide.statements[0]).expect("prepare");
    let err = txn
        .execute(&collide, &[Value::Int(2)])
        .expect_err("collide");
    assert!(is_key(&err), "{err}");
    assert_eq!(txn_city(&mut txn, "b"), vec![2]);
    assert_eq!(txn_city(&mut txn, "n"), vec![8]);

    txn.execute_script("UPDATE S ( id := 1 );")
        .expect_err("script");
    assert_eq!(
        txn_stored(&mut txn),
        vec![
            (1, "a".to_owned()),
            (2, "b".to_owned()),
            (8, "n".to_owned())
        ]
    );
    txn.commit().expect("commit");
    drop(db);

    let mut db = reopen(&path);
    assert_eq!(
        stored(&mut db),
        vec![
            (1, "a".to_owned()),
            (2, "b".to_owned()),
            (8, "n".to_owned())
        ]
    );
    assert_eq!(city_ids(&mut db, "n"), vec![8]);
    assert_eq!(rel(&mut db, "CHECK DATABASE;").len(), 0);
}

#[test]
fn a_failed_assignment_restores_both_sides_of_the_constraint() {
    let tmp = Temp::new();
    let mut db = created(&tmp.path("c.rels"));
    script(
        &mut db,
        "RELATION P { pid Int } { KEY { pid } };
         RELATION C { id Int, pid Int } { KEY { id } };
         CONSTRAINT fk (C { pid }) SUBSET_OF (P { pid });
         INSERT P RELATION { TUPLE { pid 1 } };
         INSERT C RELATION { TUPLE { id 1, pid 1 } };",
    );
    let parents = rel(&mut db, "P;");
    let children = rel(&mut db, "C;");

    let err = fail(
        &mut db,
        "C := RELATION { id Int, pid Int } { TUPLE { id 7, pid 9 } };",
    );
    assert!(is_inclusion(&err), "{err}");
    assert_eq!(rel(&mut db, "P;"), parents);
    assert_eq!(rel(&mut db, "C;"), children);

    let err = fail(
        &mut db,
        "DELETE P WHERE pid = 1, INSERT C RELATION { TUPLE { id 2, pid 2 } };",
    );
    assert!(is_inclusion(&err), "{err}");
    assert_eq!(rel(&mut db, "P;"), parents);
    assert_eq!(rel(&mut db, "C;"), children);
    assert_eq!(rel(&mut db, "CHECK DATABASE;").len(), 0);

    let err = fail(
        &mut db,
        "RELATION Q { pid Int } { KEY { pid } };
         CONSTRAINT broken (C { pid }) SUBSET_OF (Q { pid });",
    );
    assert!(is_inclusion(&err), "{err}");
    assert_eq!(
        catalog_len(&mut db, "sys.Constraints WHERE name = \"broken\";"),
        0
    );
    assert_eq!(catalog_len(&mut db, "sys.Relations WHERE name = \"Q\";"), 0);
    assert_eq!(
        catalog_len(&mut db, "sys.Constraints WHERE name = \"fk\";"),
        1
    );
    assert_eq!(rel(&mut db, "P;"), parents);
    assert_eq!(rel(&mut db, "C;"), children);
}

#[test]
fn rollback_drop_and_err_undo_ddl_dml_and_index_maintenance() {
    let tmp = Temp::new();
    let mut db = created(&tmp.path("r.rels"));
    script(&mut db, SEED);

    let mut txn = db.begin().expect("begin");
    txn.execute_script(
        "TYPE Qty POSSREP { INT };
         RELATION Extra { id Int } { KEY { id } };
         INDEX s_extra ON S { id, city };
         VIEW one AS S WHERE id = 1;
         CONSTRAINT mirror (S { id }) SUBSET_OF (S { id });
         INSERT Extra RELATION { TUPLE { id 1 } };
         INSERT S RELATION { TUPLE { id 3, city \"c\" } };
         UPDATE S WHERE id = 1 ( city := \"moved\" );
         DELETE S WHERE id = 2;",
    )
    .expect("dirty");
    assert_eq!(
        txn.query("Extra")
            .expect("extra")
            .collect()
            .expect("row")
            .len(),
        1
    );
    assert_eq!(
        txn.query("one")
            .expect("view")
            .collect()
            .expect("one")
            .len(),
        1
    );
    assert_eq!(txn_city(&mut txn, "moved"), vec![1]);
    assert_eq!(txn_city(&mut txn, "a"), Vec::<i64>::new());
    assert_eq!(txn_city(&mut txn, "b"), Vec::<i64>::new());
    assert_eq!(
        txn.query("sys.Indexes WHERE name = \"s_extra\"")
            .expect("index")
            .collect()
            .expect("index")
            .len(),
        1
    );
    txn.rollback().expect("rollback");
    assert_seed(&mut db);
    assert_eq!(
        catalog_len(&mut db, "sys.Relations WHERE name = \"Extra\";"),
        0
    );
    assert_eq!(
        catalog_len(&mut db, "sys.Indexes WHERE name = \"s_extra\";"),
        0
    );
    assert_eq!(catalog_len(&mut db, "sys.Views WHERE name = \"one\";"), 0);
    assert_eq!(
        catalog_len(&mut db, "sys.Constraints WHERE name = \"mirror\";"),
        0
    );
    assert_eq!(
        fail(&mut db, "TABLE_DEE EXTEND { q := Qty(1) };").kind,
        ErrorKind::Type
    );

    {
        let mut txn = db.begin().expect("begin");
        txn.execute_script("INSERT S RELATION { TUPLE { id 9, city \"z\" } }; UPDATE S WHERE id = 1 ( city := \"moved\" );")
            .expect("dirty");
        assert_eq!(txn_city(&mut txn, "moved"), vec![1]);
    }
    assert_seed(&mut db);

    let err = db
        .transaction(|txn| {
            txn.execute_script("INSERT S RELATION { TUPLE { id 9, city \"z\" } };")?;
            txn.execute_script("UPDATE S WHERE id = 2 ( city := \"moved\" );")?;
            Err::<(), Error>(Error::new(ErrorKind::Type, "stop"))
        })
        .expect_err("err");
    assert_eq!(err.kind, ErrorKind::Type);
    assert_seed(&mut db);

    script(&mut db, "INSERT S RELATION { TUPLE { id 4, city \"d\" } };");
    assert_eq!(city_ids(&mut db, "d"), vec![4]);
}

#[test]
fn a_panic_rolls_back_and_the_database_stays_usable() {
    let tmp = Temp::new();
    let mut db = created(&tmp.path("panic.rels"));
    script(&mut db, SEED);
    let caught = std::panic::catch_unwind(AssertUnwindSafe(|| {
        let _: Result<(), Error> = db.transaction(|txn| {
            txn.execute_script(
                "INSERT S RELATION { TUPLE { id 9, city \"z\" } };
                 UPDATE S WHERE id = 1 ( city := \"moved\" );",
            )?;
            panic!("unwind the transaction");
        });
    }));
    assert!(caught.is_err());
    assert_seed(&mut db);
    script(&mut db, "INSERT S RELATION { TUPLE { id 4, city \"d\" } };");
    assert_eq!(city_ids(&mut db, "d"), vec![4]);
    assert_eq!(rel(&mut db, "CHECK DATABASE;").len(), 0);
}

#[test]
fn autocommit_drops_ddl_when_a_later_statement_fails() {
    let tmp = Temp::new();
    let mut db = created(&tmp.path("auto.rels"));
    script(&mut db, SEED);
    let err = fail(
        &mut db,
        "RELATION Extra { id Int } { KEY { id } };
         INDEX extra_id ON Extra { id };
         VIEW extra_v AS Extra;
         INSERT Extra RELATION { TUPLE { id 1 } };
         INSERT S RELATION { TUPLE { id 1, city \"z\" } };",
    );
    assert!(is_key(&err), "{err}");
    assert_seed(&mut db);
    assert_eq!(
        catalog_len(&mut db, "sys.Relations WHERE name = \"Extra\";"),
        0
    );
    assert_eq!(
        catalog_len(&mut db, "sys.Indexes WHERE name = \"extra_id\";"),
        0
    );
    assert_eq!(
        catalog_len(&mut db, "sys.Views WHERE name = \"extra_v\";"),
        0
    );
}

#[test]
fn a_commit_survives_reopen_and_an_open_transaction_does_not() {
    let tmp = Temp::new();
    let path = tmp.path("d.rels");
    let mut db = created(&path);
    script(&mut db, SEED);
    db.checkpoint().expect("checkpoint");
    match Database::open(&path, OpenOptions::default()) {
        Err(err) => assert_eq!(err.kind, ErrorKind::Busy),
        Ok(_) => panic!("second open acquired the lock"),
    }
    drop(db);

    let mut db = reopen(&path);
    assert_seed(&mut db);
    {
        let mut txn = db.begin().expect("begin");
        txn.execute_script(
            "INSERT S RELATION { TUPLE { id 9, city \"z\" } };
             UPDATE S WHERE id = 1 ( city := \"moved\" );",
        )
        .expect("uncommitted");
        assert_eq!(txn_city(&mut txn, "moved"), vec![1]);
        assert_eq!(txn_stored(&mut txn).len(), 3);
    }
    drop(db);

    let mut db = reopen(&path);
    assert_seed(&mut db);
    script(
        &mut db,
        "UPDATE S WHERE id = 1 ( city := \"kept\" );
         INSERT S RELATION { TUPLE { id 3, city \"c\" } };",
    );
    drop(db);

    let mut db = reopen(&path);
    assert_eq!(
        stored(&mut db),
        vec![
            (1, "kept".to_owned()),
            (2, "b".to_owned()),
            (3, "c".to_owned())
        ]
    );
    assert_eq!(city_ids(&mut db, "kept"), vec![1]);
    assert_eq!(city_ids(&mut db, "a"), Vec::<i64>::new());
    assert_eq!(rel(&mut db, "CHECK DATABASE;").len(), 0);
    db.close().expect("close");

    let mut reader = Database::open(
        &path,
        OpenOptions {
            read_only: true,
            ..OpenOptions::default()
        },
    )
    .expect("read");
    assert_eq!(city_ids(&mut reader, "kept"), vec![1]);
    assert_eq!(
        fail(
            &mut reader,
            "INSERT S RELATION { TUPLE { id 4, city \"d\" } };"
        )
        .kind,
        ErrorKind::Unsupported("read-only")
    );
    match Database::open(&path, OpenOptions::default()) {
        Err(err) => assert_eq!(err.kind, ErrorKind::Busy),
        Ok(_) => panic!("second open acquired the lock"),
    }
}
