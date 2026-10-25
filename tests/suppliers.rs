//! Suppliers and parts, through the public API and the `rels` binary.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicU64, Ordering};

use rels::{ConstraintKind, Database, ErrorKind, OpenOptions, Outcome, RelationValue, Value};

const SETUP: &str = r#"
TYPE Sno POSSREP { TEXT } CONSTRAINT value <> "";
TYPE Pno POSSREP { TEXT } CONSTRAINT value <> "";
TYPE Qty POSSREP { INT } CONSTRAINT value > 0;
RELATION S { sno Sno, sname Text, status Int, city Text } { KEY { sno } };
RELATION SP { sno Sno, pno Pno, qty Qty } { KEY { sno, pno } };
CONSTRAINT fk_sp_s (SP { sno }) SUBSET_OF (S { sno });
INDEX sp_pno ON SP { pno };
INSERT S RELATION {
  TUPLE { sno Sno("S1"), sname "Smith", status 20, city "London" },
  TUPLE { sno Sno("S2"), sname "Jones", status 10, city "Paris" }
};
INSERT SP RELATION {
  TUPLE { sno Sno("S1"), pno Pno("P1"), qty Qty(300) },
  TUPLE { sno Sno("S2"), pno Pno("P1"), qty Qty(100) }
};
"#;

static TEMP_SEQ: AtomicU64 = AtomicU64::new(0);

struct Temp(PathBuf);

impl Temp {
    fn new() -> Self {
        let n = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!("rels-suppliers-{}-{n}", std::process::id()));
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

fn create() -> OpenOptions {
    OpenOptions {
        create: true,
        ..OpenOptions::default()
    }
}

fn created(path: &Path) -> Database {
    Database::open(path, create()).expect("create")
}

fn setup(db: &mut Database) {
    db.execute_script(SETUP).expect("setup");
}

fn query(db: &mut Database, src: &str) -> RelationValue {
    let outcomes = db
        .execute_script(src)
        .unwrap_or_else(|err| panic!("{src}: {err}"));
    match outcomes.as_slice() {
        [Outcome::Relation(relation)] => relation.clone(),
        other => panic!("{src}: {other:?}"),
    }
}

fn kind_rows(relation: &RelationValue) -> Vec<(String, String)> {
    relation
        .iter()
        .map(|tuple| {
            let values = tuple.values();
            let kind = match values.first() {
                Some(Value::Text(text)) => text.clone(),
                other => panic!("kind, got {other:?}"),
            };
            let detail = match values.get(1) {
                Some(Value::Text(text)) => text.clone(),
                other => panic!("detail, got {other:?}"),
            };
            (kind, detail)
        })
        .collect()
}

fn has_operator(relation: &RelationValue, name: &str) -> bool {
    relation
        .iter()
        .any(|tuple| matches!(tuple.values().get(2), Some(Value::Text(op)) if op == name))
}

#[test]
fn the_join_is_one_tuple_and_explain_uses_the_key() {
    let tmp = Temp::new();
    let mut db = created(&tmp.path("s.rels"));
    setup(&mut db);
    let got = query(
        &mut db,
        "((S WHERE status >= 20) JOIN SP) { sno, city, qty };",
    );
    let expected = query(
        &mut db,
        r#"RELATION { sno Sno, city Text, qty Qty } {
             TUPLE { sno Sno("S1"), city "London", qty Qty(300) }
           };"#,
    );
    assert_eq!(got, expected);

    let plan = query(&mut db, r#"EXPLAIN S WHERE sno = Sno("S1");"#);
    assert!(has_operator(&plan, "IndexLookup"), "{plan:?}");
    assert_eq!(
        query(&mut db, r#"S WHERE sno = Sno("S1") { sname };"#),
        query(
            &mut db,
            r#"RELATION { sname Text } { TUPLE { sname "Smith" } };"#
        )
    );

    let err = db
        .execute_script(r#"DELETE S WHERE sno = Sno("S2");"#)
        .expect_err("parent alone");
    assert!(matches!(
        err.kind,
        ErrorKind::Constraint {
            kind: ConstraintKind::Inclusion,
            ..
        }
    ));
    assert_eq!(query(&mut db, "S;").len(), 2);

    db.execute_script(r#"DELETE SP WHERE sno = Sno("S2"), DELETE S WHERE sno = Sno("S2");"#)
        .expect("delete together");
    assert_eq!(
        query(&mut db, "S { sno };"),
        query(
            &mut db,
            r#"RELATION { sno Sno } { TUPLE { sno Sno("S1") } };"#
        )
    );
    assert_eq!(
        query(&mut db, "SP { sno, pno, qty };"),
        query(
            &mut db,
            r#"RELATION { sno Sno, pno Pno, qty Qty } {
                 TUPLE { sno Sno("S1"), pno Pno("P1"), qty Qty(300) }
               };"#
        )
    );
    drop(db);
}

#[test]
fn dump_reloads_the_inclusion_constraint_and_a_view() {
    let tmp = Temp::new();
    let mut db = created(&tmp.path("s.rels"));
    setup(&mut db);
    db.execute_script(r#"VIEW london AS S WHERE city = "London";"#)
        .expect("view");
    let suppliers = query(&mut db, "S;");
    let shipments = query(&mut db, "SP;");
    let script = db.dump().expect("dump");
    assert!(script.contains("TYPE Sno"));
    assert!(script.contains("INDEX sp_pno"));
    assert!(script.contains("CONSTRAINT fk_sp_s"));
    assert!(script.contains("VIEW london"));
    assert!(script.contains("S :="));
    drop(db);

    let mut loaded = created(&tmp.path("copy.rels"));
    loaded.execute_script(&script).expect("load");
    assert_eq!(query(&mut loaded, "S;"), suppliers);
    assert_eq!(query(&mut loaded, "SP;"), shipments);
    assert_eq!(
        query(&mut loaded, "london { sno };"),
        query(
            &mut loaded,
            r#"RELATION { sno Sno } { TUPLE { sno Sno("S1") } };"#
        )
    );
    let err = loaded
        .execute_script(
            r#"INSERT SP RELATION { TUPLE { sno Sno("S9"), pno Pno("P9"), qty Qty(1) } };"#,
        )
        .expect_err("orphan");
    assert!(matches!(
        err.kind,
        ErrorKind::Constraint {
            kind: ConstraintKind::Inclusion,
            ..
        }
    ));
    drop(loaded);
}

#[test]
fn check_reports_a_non_key_inclusion_and_not_the_foreign_key() {
    let tmp = Temp::new();
    let mut db = created(&tmp.path("s.rels"));
    setup(&mut db);
    db.execute_script("CONSTRAINT cities (S { city }) SUBSET_OF (S { city });")
        .expect("cities");
    let rows = kind_rows(&query(&mut db, "CHECK DATABASE;"));
    assert!(
        rows.iter()
            .any(|(kind, detail)| kind == "sequential inclusion" && detail == "cities"),
        "{rows:?}"
    );
    assert!(
        rows.iter().all(|(kind, detail)| {
            !(kind == "sequential inclusion" && detail == "fk_sp_s") && kind != "low fanout"
        }),
        "{rows:?}"
    );
    drop(db);
}

#[test]
fn check_reports_low_fanout_after_an_uneven_split() {
    let tmp = Temp::new();
    let mut db = created(&tmp.path("wide.rels"));
    db.execute_script(
        "RELATION Small { id Int } { KEY { id } }; INSERT Small RELATION { TUPLE { id 1 } };",
    )
    .expect("small");
    assert!(
        kind_rows(&query(&mut db, "CHECK DATABASE;")).is_empty(),
        "a root leaf is not low fanout"
    );
    // Cells are 1238 and 238 bytes. Four fit in a 4 KiB leaf. The fifth splits
    // 2+3, and the two-cell side is under 40%. Equal cells stay above that line.
    let wide = "a".repeat(1200);
    let narrow = "a".repeat(200);
    let lengths = [1200, 200, 1200, 200, 1200];
    let mut tuples = String::new();
    for (index, len) in lengths.iter().enumerate() {
        if index > 0 {
            tuples.push_str(", ");
        }
        let text = if *len == 1200 { &wide } else { &narrow };
        tuples.push_str(&format!("TUPLE {{ id {}, body \"{text}\" }}", index + 1));
    }
    db.execute_script(&format!(
        "RELATION W {{ id Int, body Text }} {{ KEY {{ id }} }};
         INSERT W RELATION {{ {tuples} }};"
    ))
    .expect("wide");
    let rows = kind_rows(&query(&mut db, "CHECK DATABASE;"));
    assert!(
        rows.iter().any(|(kind, _)| kind == "low fanout"),
        "{rows:?}"
    );
    let path = tmp.path("wide.rels");
    db.close().expect("close");
    let output = run(&["check", "--db", path.to_str().expect("utf8")]);
    assert_eq!(output.status.code(), Some(1), "{}", stderr(&output));
    assert!(
        stdout(&output).contains("low fanout"),
        "{}",
        stdout(&output)
    );
}

#[test]
fn the_cli_executes_checks_checkpoints_dumps_and_shells() {
    let tmp = Temp::new();
    let path = tmp.path("s.rels");
    {
        let mut db = created(&path);
        setup(&mut db);
        db.close().expect("close");
    }
    let path = path.to_str().expect("utf8");
    let usage = run(&["nope"]);
    assert_eq!(usage.status.code(), Some(2));
    assert!(stderr(&usage).contains("usage"));

    let dumped = run(&["dump", "--db", path]);
    assert_eq!(dumped.status.code(), Some(0), "{}", stderr(&dumped));
    let script = stdout(&dumped);
    assert!(script.contains("CONSTRAINT fk_sp_s"), "{script}");
    assert!(script.contains("Sno(\"S1\")"), "{script}");

    let checked = run(&["check", "--db", path]);
    assert_eq!(checked.status.code(), Some(0), "{}", stderr(&checked));
    assert!(stdout(&checked).contains("RELATION"));
    assert!(!stdout(&checked).contains("low fanout"));

    let marked = run(&["checkpoint", "--db", path]);
    assert_eq!(marked.status.code(), Some(0), "{}", stderr(&marked));
    assert!(stdout(&marked).is_empty());

    let executed = run(&[
        "exec",
        "--db",
        path,
        r#"((S WHERE status >= 20) JOIN SP) { sno, city, qty };"#,
    ]);
    assert_eq!(executed.status.code(), Some(0), "{}", stderr(&executed));
    assert!(
        stdout(&executed).contains("London"),
        "{}",
        stdout(&executed)
    );
    assert!(stdout(&executed).contains("300"), "{}", stdout(&executed));

    let mut shelled = Command::new(env!("CARGO_BIN_EXE_rels"))
        .args(["shell", "--db", path])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .expect("spawn");
    {
        use std::io::Write;
        shelled
            .stdin
            .take()
            .expect("stdin")
            .write_all(b"-- names\nS { sname };\n/* qty */ SP { qty };")
            .expect("write");
    }
    let shelled = shelled.wait_with_output().expect("wait");
    assert_eq!(shelled.status.code(), Some(0), "{}", stderr(&shelled));
    let text = stdout(&shelled);
    assert!(text.contains("Smith"), "{text}");
    assert!(text.contains("Jones"), "{text}");
    assert!(text.contains("300"), "{text}");

    let missing = run(&["exec", "--db", "/no/such/rels", "S;"]);
    assert_eq!(missing.status.code(), Some(1));
    assert!(
        stderr(&missing).starts_with("rels:"),
        "{}",
        stderr(&missing)
    );
}

fn run(args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_rels"))
        .args(args)
        .output()
        .expect("run")
}

fn stdout(output: &Output) -> String {
    String::from_utf8(output.stdout.clone()).expect("utf8")
}

fn stderr(output: &Output) -> String {
    String::from_utf8(output.stderr.clone()).expect("utf8")
}
