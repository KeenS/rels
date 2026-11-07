//! Public-API behavior past the suppliers pin: algebra, writers, parameters, and the CLI.

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicU64, Ordering};

use rels::ast::{Program, Statement};
use rels::{
    ConstraintKind, Database, ErrorKind, LimitKind, OpenOptions, Outcome, RelationValue, Value,
};

static TEMP_SEQ: AtomicU64 = AtomicU64::new(0);

struct Temp(PathBuf);

impl Temp {
    fn new() -> Self {
        let n = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!("rels-behavior-{}-{n}", std::process::id()));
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
    db.execute_script(src)
        .expect_err(&format!("{src} should fail"))
}

const ALGEBRA: &str = r#"
RELATION R { a Int, b Int } { KEY { a, b } };
RELATION S { a Int, c Int } { KEY { a, c } };
RELATION T { b Int, d Int } { KEY { b } };
RELATION E { a Int, b Int } { KEY { a, b } };
INSERT R RELATION {
  TUPLE { a 1, b 10 },
  TUPLE { a 2, b 10 },
  TUPLE { a 2, b 20 }
};
INSERT S RELATION {
  TUPLE { a 2, c 7 },
  TUPLE { a 4, c 8 }
};
INSERT T RELATION { TUPLE { b 10, d 1 } };
INDEX r_b ON R { b };
"#;

#[test]
fn algebra_identities_hold_for_a_stored_fixture() {
    let tmp = Temp::new();
    let mut db = created(&tmp.path("a.rels"));
    script(&mut db, ALGEBRA);
    let r = rel(&mut db, "R;");

    assert_eq!(rel(&mut db, "R UNION R;"), r);
    assert_eq!(rel(&mut db, "R INTERSECT R;"), r);
    let cleared = rel(&mut db, "R MINUS R;");
    assert!(cleared.is_empty());
    assert_eq!(cleared.heading(), r.heading());
    assert_eq!(rel(&mut db, "R JOIN TABLE_DEE;"), r);
    let dummed = rel(&mut db, "R JOIN TABLE_DUM;");
    assert!(dummed.is_empty());
    assert_eq!(dummed.heading(), r.heading());
    assert_eq!(rel(&mut db, "R JOIN S;"), rel(&mut db, "S JOIN R;"));
    assert_eq!(
        rel(&mut db, "(R JOIN S) JOIN T;"),
        rel(&mut db, "R JOIN (S JOIN T);")
    );
    assert_eq!(rel(&mut db, "R { a } { a };"), rel(&mut db, "R { a };"));
    assert_eq!(rel(&mut db, "R { ALL BUT b };"), rel(&mut db, "R { a };"));
    assert_eq!(rel(&mut db, "(R MATCHING S) UNION (R NOT MATCHING S);"), r);
    assert!(rel(&mut db, "(R MATCHING S) INTERSECT (R NOT MATCHING S);").is_empty());
    assert_eq!(
        rel(&mut db, "R WHERE a >= 1 AND a <= 2;"),
        rel(&mut db, "R WHERE a >= 1 WHERE a <= 2;")
    );
    assert_eq!(rel(&mut db, "R WHERE b = 20;").len(), 1);
    assert_eq!(
        rel(&mut db, "R WHERE a = 1 OR b = 20;"),
        rel(&mut db, "(R WHERE a = 1) UNION (R WHERE b = 20);")
    );
    assert_eq!(
        rel(&mut db, "R WHERE NOT (a = 2);"),
        rel(&mut db, "R MINUS (R WHERE a = 2);")
    );
    assert_eq!(
        rel(&mut db, "R EXTEND { n := a } EXTEND { m := n };"),
        rel(&mut db, "R EXTEND { n := a, m := a };")
    );
    assert_eq!(
        fail(&mut db, "R EXTEND { n := a, m := n };").kind,
        ErrorKind::Type
    );
    assert_eq!(
        rel(&mut db, "SUMMARIZE R BY { a } : { n := COUNT() };"),
        rel(
            &mut db,
            "RELATION { a Int, n Int } { TUPLE { a 1, n 1 }, TUPLE { a 2, n 2 } };"
        )
    );
    assert_eq!(
        rel(&mut db, "SUMMARIZE R : { n := COUNT() };"),
        rel(&mut db, "RELATION { n Int } { TUPLE { n 3 } };")
    );
    assert_eq!(
        rel(&mut db, "SUMMARIZE E : { n := COUNT() };"),
        rel(&mut db, "RELATION { n Int } { TUPLE { n 0 } };")
    );
    assert_eq!(rel(&mut db, "R GROUP { b } AS g UNGROUP g;"), r);
    assert_eq!(rel(&mut db, "R WRAP { b } AS t UNWRAP t;"), r);
    assert_eq!(
        rel(&mut db, "WITH w := R : w { a };"),
        rel(&mut db, "R { a };")
    );
    assert!(rel(&mut db, "E EXTEND { x := 1 / 0 };").is_empty());
    assert_eq!(
        fail(&mut db, "(R EXTEND { x := 1 / 0 }) JOIN TABLE_DUM;").kind,
        ErrorKind::Arithmetic
    );
    assert!(rel(&mut db, "R WHERE FALSE AND 1 / 0 = 1;").is_empty());
    assert_eq!(rel(&mut db, "R WHERE TRUE OR 1 / 0 = 1;"), r);
    assert_eq!(rel(&mut db, "R WHERE a = 1 AND b = 10;").len(), 1);
    assert_eq!(rel(&mut db, "R WHERE a >= 2 AND a < 3;").len(), 2);
    assert_eq!(rel(&mut db, "R WHERE b = 10;").len(), 2);
    let plan = rel(&mut db, "EXPLAIN R WHERE a = 1 AND b = 10;");
    assert!(
        plan.iter().any(|tuple| {
            matches!(tuple.values().get(2), Some(Value::Text(op)) if op == "IndexLookup")
        }),
        "{plan:?}"
    );
    assert_eq!(
        fail(&mut db, "EXPLAIN CHECK DATABASE;").kind,
        ErrorKind::Unsupported("explain")
    );
    drop(db);
}

#[test]
fn writers_count_rows_and_a_fault_keeps_the_old_tuples() {
    let tmp = Temp::new();
    let mut db = created(&tmp.path("w.rels"));
    script(
        &mut db,
        "RELATION S { id Int, city Text } { KEY { id } };
         INSERT S RELATION { TUPLE { id 1, city \"a\" }, TUPLE { id 2, city \"b\" } };",
    );
    assert_eq!(
        db.execute_script("DELETE S WHERE id = 1;").expect("delete"),
        vec![Outcome::Ack { rows_written: 1 }]
    );
    assert_eq!(rel(&mut db, "S { id };").len(), 1);
    assert_eq!(
        db.execute_script("UPDATE S WHERE id = 2 ( city := \"z\" );")
            .expect("update"),
        vec![Outcome::Ack { rows_written: 1 }]
    );
    assert_eq!(
        rel(&mut db, "S;"),
        rel(
            &mut db,
            "RELATION { id Int, city Text } { TUPLE { id 2, city \"z\" } };"
        )
    );
    assert_eq!(
        db.execute_script("UPDATE S ( id := 3 - id, city := city );")
            .expect("swap"),
        vec![Outcome::Ack { rows_written: 2 }]
    );
    assert_eq!(
        rel(&mut db, "S { id };"),
        rel(&mut db, "RELATION { id Int } { TUPLE { id 1 } };")
    );
    let before = rel(&mut db, "S;");
    assert!(matches!(
        fail(
            &mut db,
            "INSERT S RELATION { TUPLE { id 1, city \"no\" } };"
        )
        .kind,
        ErrorKind::Constraint {
            kind: ConstraintKind::Key,
            ..
        }
    ));
    assert_eq!(
        fail(&mut db, "UPDATE S ( id := 1 / 0 );").kind,
        ErrorKind::Arithmetic
    );
    assert_eq!(rel(&mut db, "S;"), before);
    assert_eq!(
        db.execute_script("S := S UNION S;").expect("union"),
        vec![Outcome::Ack { rows_written: 0 }]
    );
    assert_eq!(
        db.execute_script("S := S MINUS S;").expect("clear"),
        vec![Outcome::Ack { rows_written: 1 }]
    );
    assert!(rel(&mut db, "S;").is_empty());
    drop(db);
}

#[test]
fn a_failed_script_rolls_back_and_an_open_transaction_keeps_the_first_statement() {
    let tmp = Temp::new();
    let path = tmp.path("k.rels");
    let mut db = created(&path);
    script(
        &mut db,
        "RELATION S { id Int } { KEY { id } };
         INSERT S RELATION { TUPLE { id 1 } };",
    );
    let src = "INSERT S RELATION { TUPLE { id 2 } };
               INSERT S RELATION { TUPLE { id 1 } };";
    assert!(matches!(
        fail(&mut db, src).kind,
        ErrorKind::Constraint {
            kind: ConstraintKind::Key,
            ..
        }
    ));
    assert_eq!(rel(&mut db, "S;").len(), 1);

    let mut txn = db.begin().expect("begin");
    txn.execute_script(src).expect_err("key");
    assert_eq!(
        txn.query("S")
            .expect("query")
            .collect()
            .expect("rows")
            .len(),
        2
    );
    txn.rollback().expect("rollback");
    assert_eq!(rel(&mut db, "S;").len(), 1);

    db.transaction(|txn| {
        let err = txn.execute_script(src).expect_err("key");
        assert!(matches!(
            err.kind,
            ErrorKind::Constraint {
                kind: ConstraintKind::Key,
                ..
            }
        ));
        Ok(())
    })
    .expect("commit the first insert");
    assert_eq!(rel(&mut db, "S;").len(), 2);
    drop(db);
}

#[test]
fn scalars_sums_and_options_roundtrip_and_skip_the_unselected_arm() {
    let tmp = Temp::new();
    let mut db = created(&tmp.path("v.rels"));
    script(
        &mut db,
        r#"
        TYPE Qty POSSREP { INT } CONSTRAINT value > 0;
        TYPE Shape UNION { Circle { radius Int }, Point };
        RELATION Q { q Qty } { KEY { q } };
        RELATION G { id Int, shape Shape } { KEY { id } };
        RELATION O { id Int, v Option<Int> } { KEY { id } };
        RELATION B { id Int, blob Bytes, ok Bool, note Text } { KEY { id } };
        RELATION M { id Int } { KEY { id } };
        RELATION D { id Int, amount DEC(10,2) } { KEY { id } };
        INSERT Q RELATION { TUPLE { q Qty(3) } };
        INSERT G RELATION {
          TUPLE { id 1, shape Shape::Circle { radius 3 } },
          TUPLE { id 2, shape Shape::Point }
        };
        INSERT O RELATION {
          TUPLE { id 1, v Option<Int>::None },
          TUPLE { id 2, v Option<Int>::Some { value 4 } }
        };
        INSERT B RELATION { TUPLE { id 1, blob X'DEAD', ok TRUE, note "a;b\"c" } };
        INSERT M RELATION { TUPLE { id -9223372036854775807 - 1 } };
        INSERT D RELATION {
          TUPLE { id 1, amount CAST(12345 AS DEC(10,2)) / CAST(100 AS DEC(10,2)) }
        };
        "#,
    );
    assert!(matches!(
        fail(&mut db, "INSERT Q RELATION { TUPLE { q Qty(0) } };").kind,
        ErrorKind::Constraint {
            kind: ConstraintKind::Type,
            ..
        }
    ));
    assert_eq!(rel(&mut db, "Q;").len(), 1);
    assert_eq!(
        rel(
            &mut db,
            "(G WHERE id = 1) WHERE CASE shape WHEN Shape::Circle { radius } THEN radius = 3 WHEN Shape::Point THEN 1 / 0 = 1 END;"
        )
        .len(),
        1
    );
    assert_eq!(
        rel(
            &mut db,
            "(G WHERE id = 2) WHERE CASE shape WHEN Shape::Point THEN TRUE WHEN Shape::Circle { radius } THEN 1 / 0 = 1 END;"
        )
        .len(),
        1
    );
    assert_eq!(rel(&mut db, "O WHERE v IS Option<Int>::Some;").len(), 1);
    assert_eq!(rel(&mut db, "O WHERE v IS Option<Int>::None;").len(), 1);
    let stored = rel(&mut db, "B;");
    let tuple = stored.iter().next().expect("row");
    assert_eq!(
        tuple.values(),
        &[
            Value::Int(1),
            Value::Bytes(vec![0xDE, 0xAD]),
            Value::Bool(true),
            Value::Text("a;b\"c".into()),
        ]
    );
    let min = rel(&mut db, "M;").iter().next().expect("min").values()[0].clone();
    assert_eq!(min, Value::Int(i64::MIN));
    assert_eq!(
        rel(&mut db, "M WHERE id = -9223372036854775807 - 1;").len(),
        1
    );
    assert_eq!(
        rel(
            &mut db,
            "D WHERE amount = CAST(12345 AS DEC(10,2)) / CAST(100 AS DEC(10,2));"
        )
        .len(),
        1
    );
    drop(db);
}

#[test]
fn parameters_fuel_cancel_and_read_only_follow_the_public_contract() {
    let tmp = Temp::new();
    let path = tmp.path("p.rels");
    let mut db = created(&path);
    script(
        &mut db,
        "RELATION S { id Int, city Text } { KEY { id } };
         INSERT S RELATION { TUPLE { id 1, city \"a\" }, TUPLE { id 2, city \"b\" } };",
    );
    let program = Program::parse("S WHERE id = $1;").expect("parse");
    let Statement::Expr(expr) = &program.statements[0] else {
        panic!("query");
    };
    let mut txn = db.begin().expect("begin");
    let prepared = txn.prepare_query(expr).expect("prepare");
    match txn.execute(&prepared, &[Value::Int(2)]).expect("run") {
        Outcome::Relation(relation) => assert_eq!(relation.len(), 1),
        other => panic!("{other:?}"),
    }
    let wrong = txn
        .execute(&prepared, &[Value::Text("a".into())])
        .expect_err("type");
    assert_eq!(wrong.kind, ErrorKind::Type);
    assert!(wrong.message.contains("wrong type"), "{}", wrong.message);
    let count = txn.execute(&prepared, &[]).expect_err("count");
    assert!(
        count.message.contains("parameter count"),
        "{}",
        count.message
    );
    let ambiguous = Program::parse("S WHERE id = $1 + 1;").expect("parse");
    let err = match txn.prepare(&ambiguous.statements[0]) {
        Ok(_) => panic!("ambiguous parameter was prepared"),
        Err(err) => err,
    };
    assert!(err.message.contains("ambiguous"), "{}", err.message);
    let conflict = Program::parse("S WHERE id = $1 AND city = $1;").expect("parse");
    let err = match txn.prepare(&conflict.statements[0]) {
        Ok(_) => panic!("conflicting parameter was prepared"),
        Err(err) => err,
    };
    assert!(err.message.contains("conflicting"), "{}", err.message);
    txn.rollback().expect("end");

    let token = db.cancel_handle();
    let mut txn = db.begin().expect("begin");
    let mut cursor = txn.query("S").expect("query");
    assert!(cursor.next().expect("row").is_some());
    token.cancel();
    assert_eq!(cursor.next().expect_err("aborted").kind, ErrorKind::Aborted);
    drop(cursor);
    txn.rollback().expect("end");
    db.close().expect("close");

    let fuel_path = tmp.path("fuel.rels");
    {
        let mut seeded = created(&fuel_path);
        script(
            &mut seeded,
            "RELATION S { id Int } { KEY { id } };
             INSERT S RELATION { TUPLE { id 1 }, TUPLE { id 2 }, TUPLE { id 3 } };",
        );
        seeded.close().expect("close");
    }
    let mut limited = Database::open(
        &fuel_path,
        OpenOptions {
            fuel: 2,
            ..OpenOptions::default()
        },
    )
    .expect("fuel");
    assert_eq!(
        fail(&mut limited, "S;").kind,
        ErrorKind::Limits(LimitKind::Fuel)
    );
    limited.close().expect("close");

    let mut db = Database::open(
        &path,
        OpenOptions {
            read_only: true,
            ..OpenOptions::default()
        },
    )
    .expect("read");
    assert_eq!(rel(&mut db, "S;").len(), 2);
    assert_eq!(rel(&mut db, "CHECK DATABASE;").len(), 0);
    assert_eq!(
        fail(&mut db, "INSERT S RELATION { TUPLE { id 3, city \"c\" } };").kind,
        ErrorKind::Unsupported("read-only")
    );
    assert_eq!(
        db.checkpoint().expect_err("checkpoint").kind,
        ErrorKind::Unsupported("read-only")
    );
    drop(db);
}

#[test]
fn dump_skips_user_version_and_format_relation_roundtrips_a_flat_result() {
    let tmp = Temp::new();
    let mut db = created(&tmp.path("d.rels"));
    script(
        &mut db,
        "SET USER_VERSION 4;
         RELATION E { id Int } { KEY { id } };
         RELATION R { id Int, city Text } { KEY { id } };
         INSERT R RELATION { TUPLE { id 1, city \"London\" } };",
    );
    let dumped = db.dump().expect("dump");
    assert!(dumped.contains("RELATION E"), "{dumped}");
    assert!(dumped.contains("E :="), "{dumped}");
    assert!(!dumped.contains("USER_VERSION"), "{dumped}");
    let flat = rel(&mut db, "R { city };");
    let literal = db.format_relation(&flat).expect("format");
    assert_eq!(rel(&mut db, &format!("{literal};")), flat);
    let dee = rel(&mut db, "TABLE_DEE;");
    assert_eq!(db.format_relation(&dee).expect("dee"), "TABLE_DEE");
    let grouped = rel(&mut db, "R GROUP { city } AS g;");
    let literal = db.format_relation(&grouped).expect("nested");
    assert_eq!(rel(&mut db, &format!("{literal};")), grouped);
    drop(db);

    let mut empty = created(&tmp.path("empty.rels"));
    assert_eq!(empty.dump().expect("empty"), "");
    empty.close().expect("close");
}

#[test]
fn the_cli_splits_strings_stops_on_the_first_error_and_rejects_a_bad_invocation() {
    let tmp = Temp::new();
    let path = tmp.path("c.rels");
    {
        let mut db = created(&path);
        script(
            &mut db,
            r#"RELATION Q { note Text } { KEY { note } };
               INSERT Q RELATION { TUPLE { note "a;b" } };"#,
        );
        db.close().expect("close");
    }
    let path = path.to_str().expect("utf8");

    let usage = run(&["exec"]);
    assert_eq!(usage.status.code(), Some(2));
    assert!(stderr(&usage).contains("usage"));
    let bare = run(&["dump"]);
    assert_eq!(bare.status.code(), Some(2));

    let empty_db = tmp.path("empty.rels");
    {
        let db = created(&empty_db);
        db.close().expect("close");
    }
    let dumped = run(&["dump", "--db", empty_db.to_str().expect("utf8")]);
    assert_eq!(dumped.status.code(), Some(0), "{}", stderr(&dumped));
    assert!(stdout(&dumped).is_empty(), "{}", stdout(&dumped));

    let inserted = run(&[
        "exec",
        "--db",
        path,
        r#"INSERT Q RELATION { TUPLE { note "c" } };"#,
    ]);
    assert_eq!(inserted.status.code(), Some(0), "{}", stderr(&inserted));
    assert!(stdout(&inserted).is_empty(), "{}", stdout(&inserted));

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
            .write_all(b"Q WHERE note = \"a;b\";\n")
            .expect("write");
    }
    let shelled = shelled.wait_with_output().expect("wait");
    assert_eq!(shelled.status.code(), Some(0), "{}", stderr(&shelled));
    assert!(stdout(&shelled).contains("a;b"), "{}", stdout(&shelled));

    let mut stopped = Command::new(env!("CARGO_BIN_EXE_rels"))
        .args(["shell", "--db", path])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .expect("spawn");
    {
        use std::io::Write;
        stopped
            .stdin
            .take()
            .expect("stdin")
            .write_all(b"NOPE;\nQ;\n")
            .expect("write");
    }
    let stopped = stopped.wait_with_output().expect("wait");
    assert_eq!(stopped.status.code(), Some(1), "{}", stderr(&stopped));
    assert!(
        stderr(&stopped).starts_with("rels:"),
        "{}",
        stderr(&stopped)
    );
    assert!(!stdout(&stopped).contains("a;b"), "{}", stdout(&stopped));

    let mut bare = Command::new(env!("CARGO_BIN_EXE_rels"))
        .args(["shell", "--db", path])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .expect("spawn");
    {
        use std::io::Write;
        bare.stdin
            .take()
            .expect("stdin")
            .write_all(b"Q")
            .expect("write");
    }
    let bare = bare.wait_with_output().expect("wait");
    assert_eq!(bare.status.code(), Some(1), "{}", stderr(&bare));
    assert!(!stdout(&bare).contains("a;b"), "{}", stdout(&bare));
}

#[test]
fn the_shell_continues_a_statement_and_quits_on_a_dot_command() {
    let tmp = Temp::new();
    let path = tmp.path("shell.rels");
    {
        let db = created(&path);
        db.close().expect("close");
    }
    let path = path.to_str().expect("utf8");

    let mut started = Command::new(env!("CARGO_BIN_EXE_rels"))
        .args(["shell", "--db", path])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .expect("spawn");
    {
        use std::io::Write;
        started
            .stdin
            .take()
            .expect("stdin")
            .write_all(
                b"RELATION T {\n  id INT\n} { KEY { id } };\n\
                  INSERT T RELATION {\n  TUPLE { id 7 }\n};\n\
                  .quit\n\
                  T;\n",
            )
            .expect("write");
    }
    let started = started.wait_with_output().expect("wait");
    assert_eq!(started.status.code(), Some(0), "{}", stderr(&started));
    assert!(!stdout(&started).contains("TUPLE"), "{}", stdout(&started));
    assert!(!stderr(&started).contains("rels>"), "{}", stderr(&started));

    let mut queried = Command::new(env!("CARGO_BIN_EXE_rels"))
        .args(["shell", "--db", path])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .expect("spawn");
    {
        use std::io::Write;
        queried
            .stdin
            .take()
            .expect("stdin")
            .write_all(b".help\nT;\n")
            .expect("write");
    }
    let queried = queried.wait_with_output().expect("wait");
    assert_eq!(queried.status.code(), Some(0), "{}", stderr(&queried));
    assert!(stdout(&queried).contains('7'), "{}", stdout(&queried));
    assert!(stderr(&queried).contains(".quit"), "{}", stderr(&queried));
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

fn wal(path: &Path) -> PathBuf {
    let mut name = path.file_name().expect("name").to_os_string();
    name.push("-wal");
    path.with_file_name(name)
}

#[test]
fn a_literal_prefix_is_a_bounded_scan() {
    let tmp = Temp::new();
    let mut db = created(&tmp.path("prefix.rels"));
    script(
        &mut db,
        r#"RELATION Word { word TEXT } { KEY { word } };
           INSERT Word RELATION {
             TUPLE { word "a" },
             TUPLE { word "ab" },
             TUPLE { word "abc" },
             TUPLE { word "ac" },
             TUPLE { word "b" },
             TUPLE { word "a\u{0}b" },
             TUPLE { word "a\u{FF}" },
             TUPLE { word "a\u{FF}b" },
             TUPLE { word "\u{FF}" },
             TUPLE { word "\u{FF}b" }
           };
           RELATION Raw { b BYTES } { KEY { b } };
           INSERT Raw RELATION {
             TUPLE { b X'61' },
             TUPLE { b X'6100' },
             TUPLE { b X'6162' },
             TUPLE { b X'61FF' },
             TUPLE { b X'62' },
             TUPLE { b X'FF' }
           };
           RELATION Tag { id INT, name TEXT } { KEY { id } };
           INDEX tag_name ON Tag { name };
           INSERT Tag RELATION {
             TUPLE { id 1, name "London" },
             TUPLE { id 2, name "Lyon" },
             TUPLE { id 3, name "Paris" }
           };"#,
    );
    let mut words = |src: &str| rel(&mut db, src);
    assert_eq!(
        words(r#"Word WHERE word STARTS_WITH "a" { word };"#),
        words(
            r#"RELATION { word Text } {
                 TUPLE { word "a" }, TUPLE { word "a\u{0}b" }, TUPLE { word "a\u{FF}" },
                 TUPLE { word "a\u{FF}b" }, TUPLE { word "ab" }, TUPLE { word "abc" },
                 TUPLE { word "ac" }
               };"#
        )
    );
    assert_eq!(
        words(r#"Word WHERE word STARTS_WITH "ab" { word };"#),
        words(r#"RELATION { word Text } { TUPLE { word "ab" }, TUPLE { word "abc" } };"#)
    );
    assert_eq!(
        words(r#"Word WHERE word STARTS_WITH "a\u{FF}" { word };"#),
        words(r#"RELATION { word Text } { TUPLE { word "a\u{FF}" }, TUPLE { word "a\u{FF}b" } };"#)
    );
    assert_eq!(
        words(r#"Word WHERE word STARTS_WITH "\u{FF}" { word };"#),
        words(r#"RELATION { word Text } { TUPLE { word "\u{FF}" }, TUPLE { word "\u{FF}b" } };"#)
    );
    assert_eq!(words(r#"Word WHERE word STARTS_WITH "";"#), words("Word;"));
    assert!(words(r#"Word WHERE word STARTS_WITH "z";"#).is_empty());
    assert_eq!(
        words(r#"Raw WHERE b STARTS_WITH X'61';"#),
        words(
            r#"RELATION { b Bytes } { TUPLE { b X'61' }, TUPLE { b X'6100' }, TUPLE { b X'6162' }, TUPLE { b X'61FF' } };"#
        )
    );
    assert_eq!(
        words(r#"Raw WHERE b STARTS_WITH X'FF';"#),
        words(r#"RELATION { b Bytes } { TUPLE { b X'FF' } };"#)
    );
    assert_eq!(
        words(r#"Tag WHERE name STARTS_WITH "L" { name };"#),
        words(r#"RELATION { name Text } { TUPLE { name "London" }, TUPLE { name "Lyon" } };"#)
    );

    let closed = explain_detail(&mut db, r#"Word WHERE word STARTS_WITH "ab";"#);
    assert!(
        closed
            .iter()
            .any(|detail| detail.contains("start 1 incl true end 1 incl false")),
        "{closed:?}"
    );
    assert!(
        closed.iter().all(|detail| !detail.starts_with("pred ")),
        "{closed:?}"
    );

    let open = explain_detail(&mut db, r#"Raw WHERE b STARTS_WITH X'FF';"#);
    assert!(
        open.iter()
            .any(|detail| detail.contains("start 1 incl true end 0")),
        "{open:?}"
    );
    assert!(
        open.iter().any(|detail| detail == "pred prefix"),
        "{open:?}"
    );

    let indexed = explain_detail(&mut db, r#"Tag WHERE name STARTS_WITH "L";"#);
    let index_id = int_cell(&rel(&mut db, r#"sys.Indexes WHERE name = "tag_name";"#), 1);
    let rel_id = int_cell(&rel(&mut db, r#"sys.Relations WHERE name = "Tag";"#), 1);
    let needle = format!("rel {rel_id} index {index_id} start 1 incl true end 1 incl false");
    assert!(
        indexed.iter().any(|detail| detail == &needle),
        "{indexed:?}"
    );
    drop(db);
}

fn explain_detail(db: &mut Database, src: &str) -> Vec<String> {
    rel(db, &format!("EXPLAIN {src}"))
        .iter()
        .filter_map(|tuple| match tuple.values().get(3) {
            Some(Value::Text(detail)) => Some(detail.clone()),
            _ => None,
        })
        .collect()
}

fn int_cell(relation: &RelationValue, ordinal: usize) -> i64 {
    let tuple = relation.iter().next().expect("row");
    match tuple.values().get(ordinal) {
        Some(Value::Int(value)) => *value,
        other => panic!("int cell, got {other:?}"),
    }
}

#[test]
fn the_cli_creates_a_database_and_runs_the_file_operations() {
    let tmp = Temp::new();
    let path = tmp.path("new.rels");
    let path_s = path.to_str().expect("utf8");
    let created = run(&["create", "--db", path_s, "--page-size", "8192"]);
    assert_eq!(created.status.code(), Some(0), "{}", stderr(&created));
    assert!(path.is_file());
    assert!(!wal(&path).exists(), "wal left behind");
    let mode = std::fs::metadata(&path).expect("meta").permissions().mode() & 0o777;
    assert_eq!(mode, 0o600);

    let again = run(&["create", "--db", path_s, "--page-size", "8192"]);
    assert_eq!(again.status.code(), Some(1), "{}", stderr(&again));
    assert!(stderr(&again).starts_with("rels:"), "{}", stderr(&again));

    let wrong_page = run(&["dump", "--db", path_s, "--page-size", "4096"]);
    assert_eq!(wrong_page.status.code(), Some(1), "{}", stderr(&wrong_page));
    assert!(
        stderr(&wrong_page).starts_with("rels:"),
        "{}",
        stderr(&wrong_page)
    );
    let dumped = run(&["dump", "--db", path_s, "--page-size", "8192"]);
    assert_eq!(dumped.status.code(), Some(0), "{}", stderr(&dumped));
    assert!(stdout(&dumped).is_empty(), "{}", stdout(&dumped));

    let wrote = run(&[
        "exec",
        "--db",
        path_s,
        "--page-size",
        "8192",
        "--sync",
        "off",
        "RELATION R { id INT } { KEY { id } }; INSERT R RELATION { TUPLE { id 1 } };",
    ]);
    assert_eq!(wrote.status.code(), Some(0), "{}", stderr(&wrote));
    assert!(stdout(&wrote).is_empty(), "{}", stdout(&wrote));
    assert!(!wal(&path).exists(), "wal left behind");

    let read = run(&[
        "exec",
        "--db",
        path_s,
        "--page-size",
        "8192",
        "--read-only",
        "R;",
    ]);
    assert_eq!(read.status.code(), Some(0), "{}", stderr(&read));
    assert!(stdout(&read).contains("id 1"), "{}", stdout(&read));

    let denied = run(&[
        "exec",
        "--db",
        path_s,
        "--page-size",
        "8192",
        "--read-only",
        "INSERT R RELATION { TUPLE { id 2 } };",
    ]);
    assert_eq!(denied.status.code(), Some(1), "{}", stderr(&denied));
    assert!(stderr(&denied).contains("read-only"), "{}", stderr(&denied));

    let synced = run(&["sync", "--db", path_s, "--page-size", "8192"]);
    assert_eq!(synced.status.code(), Some(0), "{}", stderr(&synced));
    let sync_ro = run(&["sync", "--db", path_s, "--page-size", "8192", "--read-only"]);
    assert_eq!(sync_ro.status.code(), Some(1), "{}", stderr(&sync_ro));
    assert!(
        stderr(&sync_ro).contains("read-only"),
        "{}",
        stderr(&sync_ro)
    );

    let dest = tmp.path("copy.rels");
    let copied = run(&[
        "backup",
        "--db",
        path_s,
        dest.to_str().expect("utf8"),
        "--page-size",
        "8192",
    ]);
    assert_eq!(copied.status.code(), Some(0), "{}", stderr(&copied));
    let copy_mode = std::fs::metadata(&dest).expect("meta").permissions().mode() & 0o777;
    assert_eq!(copy_mode, 0o600);
    assert!(!wal(&dest).exists());
    let restored = run(&[
        "exec",
        "--db",
        dest.to_str().expect("utf8"),
        "--page-size",
        "8192",
        "R;",
    ]);
    assert_eq!(restored.status.code(), Some(0), "{}", stderr(&restored));
    assert!(stdout(&restored).contains("id 1"), "{}", stdout(&restored));

    let closed = run(&["close", "--db", path_s, "--page-size", "8192"]);
    assert_eq!(closed.status.code(), Some(0), "{}", stderr(&closed));
    assert!(!wal(&path).exists());
    let still = run(&["exec", "--db", path_s, "--page-size", "8192", "R;"]);
    assert!(stdout(&still).contains("id 1"), "{}", stdout(&still));
}

#[test]
fn the_cli_rejects_bad_open_flags_and_applies_a_fuel_budget() {
    let tmp = Temp::new();
    let path = tmp.path("opts.rels");
    let path_s = path.to_str().expect("utf8");
    let rejects: &[(&[&str], &str)] = &[
        (
            &["create", "--db", path_s, "--fuel", "0"],
            "fuel is outside",
        ),
        (
            &["create", "--db", path_s, "--page-size", "1024"],
            "page size must be",
        ),
        (
            &["create", "--db", path_s, "--sort-memory", "0"],
            "sort memory cap is out of range",
        ),
        (
            &["create", "--db", path_s, "--hash-memory", "0"],
            "hash memory cap is out of range",
        ),
        (
            &["create", "--db", path_s, "--overlay-spill", "0"],
            "overlay spill cap is out of range",
        ),
        (
            &["create", "--db", path_s, "--checkpoint-frames", "0"],
            "checkpoint frame cap is out of range",
        ),
        (
            &["create", "--db", path_s, "--buffer-pages", "0"],
            "buffer pool is smaller than a page",
        ),
    ];
    for (args, needle) in rejects {
        let output = run(args);
        assert_eq!(
            output.status.code(),
            Some(1),
            "{needle} {}",
            stderr(&output)
        );
        assert!(stderr(&output).contains(needle), "{}", stderr(&output));
        assert!(!path.exists(), "{needle}");
    }

    let usage = run(&["create", "--db", path_s, "--sync", "sometimes"]);
    assert_eq!(usage.status.code(), Some(2), "{}", stderr(&usage));
    assert!(stderr(&usage).contains("usage"));
    assert!(!path.exists());
    let missing = run(&["create", "--db", path_s, "--fuel"]);
    assert_eq!(missing.status.code(), Some(2));

    let made = run(&[
        "create",
        "--db",
        path_s,
        "--sync",
        "normal",
        "--busy-timeout",
        "5",
        "--buffer-pages",
        "8",
        "--fuel",
        "3",
        "--sort-memory",
        "4096",
        "--hash-memory",
        "4096",
        "--overlay-spill",
        "4096",
        "--checkpoint-frames",
        "4",
    ]);
    assert_eq!(made.status.code(), Some(0), "{}", stderr(&made));
    let limited = run(&[
        "exec",
        "--db",
        path_s,
        "--fuel",
        "1",
        "RELATION { TUPLE { a 1 }, TUPLE { a 2 } };",
    ]);
    assert_eq!(limited.status.code(), Some(1), "{}", stderr(&limited));
    assert!(
        stderr(&limited).contains("fuel is exhausted"),
        "{}",
        stderr(&limited)
    );
}

#[test]
fn the_cli_passes_parameters_without_pasting_them_into_the_script() {
    let tmp = Temp::new();
    let path = tmp.path("params.rels");
    let path_s = path.to_str().expect("utf8");
    let script = r#"
        RELATION R { id INT, city TEXT } { KEY { id } };
        INSERT R RELATION { id INT, city TEXT } { TUPLE { id $1, city $2 } };
        R WHERE id = $1 AND city = :city;
        TABLE_DEE;
    "#;
    let ran = run(&[
        "exec",
        "--db",
        path_s,
        "--create",
        "--param",
        "4",
        "--param",
        r#""London""#,
        script,
    ]);
    assert_eq!(ran.status.code(), Some(0), "{}", stderr(&ran));
    let text = stdout(&ran);
    assert!(text.contains("London"), "{text}");
    assert!(text.contains("TABLE_DEE"), "{text}");

    let sneaky = run(&[
        "exec",
        "--db",
        path_s,
        "--param",
        "1 }; INSERT R RELATION { TUPLE { id 99, city \"no\" } }; --",
        "R;",
    ]);
    assert_eq!(sneaky.status.code(), Some(1), "{}", stderr(&sneaky));
    let after = run(&["exec", "--db", path_s, "R;"]);
    assert_eq!(after.status.code(), Some(0), "{}", stderr(&after));
    assert!(!stdout(&after).contains("99"), "{}", stdout(&after));
    assert!(stdout(&after).contains("London"), "{}", stdout(&after));

    let unused = run(&["check", "--db", path_s, "--param", "1"]);
    assert_eq!(unused.status.code(), Some(2), "{}", stderr(&unused));
}

#[test]
fn the_cli_shell_rolls_back_an_open_transaction_and_honors_open_flags() {
    let tmp = Temp::new();
    let path = tmp.path("real.rels");
    let path_s = path.to_str().expect("utf8");
    let made = run(&[
        "exec",
        "--db",
        path_s,
        "--create",
        "RELATION R { id INT } { KEY { id } }; INSERT R RELATION { TUPLE { id 1 } };",
    ]);
    assert_eq!(made.status.code(), Some(0), "{}", stderr(&made));

    let mut child = Command::new(env!("CARGO_BIN_EXE_rels"))
        .args(["shell", "--db", path_s])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .expect("spawn");
    {
        use std::io::Write;
        child
            .stdin
            .take()
            .expect("stdin")
            .write_all(b".begin\nINSERT R RELATION { TUPLE { id 8 } };\n")
            .expect("write");
    }
    let child = child.wait_with_output().expect("wait");
    assert_eq!(child.status.code(), Some(0), "{}", stderr(&child));
    assert!(
        stderr(&child).contains("rolled back the open transaction"),
        "{}",
        stderr(&child)
    );
    let left = run(&["exec", "--db", path_s, "R;"]);
    assert!(stdout(&left).contains("id 1"), "{}", stdout(&left));
    assert!(!stdout(&left).contains("id 8"), "{}", stdout(&left));

    let link = tmp.path("link.rels");
    std::os::unix::fs::symlink("real.rels", &link).expect("symlink");
    let link_s = link.to_str().expect("utf8");
    let blocked = run(&["exec", "--db", link_s, "TABLE_DEE;"]);
    assert_eq!(blocked.status.code(), Some(1), "{}", stderr(&blocked));
    let followed = run(&["exec", "--db", link_s, "--allow-symlink", "TABLE_DEE;"]);
    assert_eq!(followed.status.code(), Some(0), "{}", stderr(&followed));
    assert!(
        stdout(&followed).contains("TABLE_DEE"),
        "{}",
        stdout(&followed)
    );

    let mut perms = std::fs::metadata(&path).expect("meta").permissions();
    perms.set_mode(0o666);
    std::fs::set_permissions(&path, perms).expect("chmod");
    let insecure = run(&["exec", "--db", path_s, "TABLE_DEE;"]);
    assert_eq!(insecure.status.code(), Some(1), "{}", stderr(&insecure));
    assert!(
        stderr(&insecure).contains("group or world writable"),
        "{}",
        stderr(&insecure)
    );
    let allowed = run(&[
        "exec",
        "--db",
        path_s,
        "--allow-insecure-permissions",
        "TABLE_DEE;",
    ]);
    assert_eq!(allowed.status.code(), Some(0), "{}", stderr(&allowed));
    assert!(
        stdout(&allowed).contains("TABLE_DEE"),
        "{}",
        stdout(&allowed)
    );
}

#[test]
fn the_cli_imports_csv_and_prints_it_back() {
    let tmp = Temp::new();
    let path = tmp.path("rows.rels");
    let path_s = path.to_str().expect("utf8");
    let made = run(&[
        "exec",
        "--db",
        path_s,
        "--create",
        "RELATION R { id INT, city TEXT } { KEY { id } }; \
         INSERT R RELATION { TUPLE { id 1, city \"London\" } };",
    ]);
    assert_eq!(made.status.code(), Some(0), "{}", stderr(&made));

    let literal = run(&["exec", "--db", path_s, "--format", "rel", "R;"]);
    assert_eq!(literal.status.code(), Some(0), "{}", stderr(&literal));
    assert!(stdout(&literal).contains("TUPLE"), "{}", stdout(&literal));

    let file = tmp.path("more.csv");
    std::fs::write(&file, "city,id\n\"York, ME\",2\n").expect("csv");
    let loaded = run(&["import", "--db", path_s, "R", file.to_str().expect("utf8")]);
    assert_eq!(loaded.status.code(), Some(0), "{}", stderr(&loaded));
    assert!(stdout(&loaded).is_empty(), "{}", stdout(&loaded));

    let exported = run(&["exec", "--db", path_s, "--format", "csv", "R;"]);
    assert_eq!(exported.status.code(), Some(0), "{}", stderr(&exported));
    assert_eq!(stdout(&exported), "id,city\n1,London\n2,\"York, ME\"\n");

    let round = tmp.path("round.csv");
    std::fs::write(&round, stdout(&exported)).expect("round");
    let cleared = run(&["exec", "--db", path_s, "DELETE R;"]);
    assert_eq!(cleared.status.code(), Some(0), "{}", stderr(&cleared));
    let restored = run(&["import", "--db", path_s, "R", round.to_str().expect("utf8")]);
    assert_eq!(restored.status.code(), Some(0), "{}", stderr(&restored));
    let again = run(&["exec", "--db", path_s, "--format", "csv", "R;"]);
    assert_eq!(stdout(&again), stdout(&exported));

    let clash = tmp.path("clash.csv");
    std::fs::write(&clash, "id,city\n1,again\n3,Paris\n").expect("clash");
    let rejected = run(&["import", "--db", path_s, "R", clash.to_str().expect("utf8")]);
    assert_eq!(rejected.status.code(), Some(1), "{}", stderr(&rejected));
    assert_eq!(
        stdout(&run(&["exec", "--db", path_s, "--format", "csv", "R;"])),
        stdout(&exported)
    );

    let mut piped = Command::new(env!("CARGO_BIN_EXE_rels"))
        .args(["import", "--db", path_s, "R", "-"])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .expect("spawn");
    {
        use std::io::Write;
        piped
            .stdin
            .take()
            .expect("stdin")
            .write_all(b"id,city\n3,Paris\n")
            .expect("write");
    }
    let piped = piped.wait_with_output().expect("wait");
    assert_eq!(piped.status.code(), Some(0), "{}", stderr(&piped));

    let readonly = run(&[
        "import",
        "--db",
        path_s,
        "--read-only",
        "R",
        file.to_str().expect("utf8"),
    ]);
    assert_eq!(readonly.status.code(), Some(1), "{}", stderr(&readonly));
    assert!(
        stderr(&readonly).contains("read-only"),
        "{}",
        stderr(&readonly)
    );

    let usage = run(&["create", "--db", path_s, "--format", "csv"]);
    assert_eq!(usage.status.code(), Some(2), "{}", stderr(&usage));
    let bad = run(&["exec", "--db", path_s, "--format", "json", "R;"]);
    assert_eq!(bad.status.code(), Some(2), "{}", stderr(&bad));
    let dee = run(&["exec", "--db", path_s, "--format", "csv", "TABLE_DEE;"]);
    assert_eq!(dee.status.code(), Some(1), "{}", stderr(&dee));
    assert!(
        stderr(&dee).contains("needs an attribute"),
        "{}",
        stderr(&dee)
    );

    let checked = run(&["check", "--db", path_s, "--format", "csv"]);
    assert_eq!(checked.status.code(), Some(0), "{}", stderr(&checked));
    assert_eq!(stdout(&checked), "kind,detail\n");

    let hold = tmp.path("hold.csv");
    std::fs::write(&hold, "city,id\nKept,8\n").expect("hold");
    let mut shell = Command::new(env!("CARGO_BIN_EXE_rels"))
        .args(["shell", "--db", path_s, "--format", "csv"])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .expect("spawn");
    {
        use std::io::Write;
        let mut stdin = shell.stdin.take().expect("stdin");
        writeln!(
            stdin,
            "R WHERE id = 1;\n.format rel\nR WHERE id = 1;\n.begin\n.import R {}",
            hold.to_str().expect("utf8")
        )
        .expect("write");
    }
    let shell = shell.wait_with_output().expect("wait");
    assert_eq!(shell.status.code(), Some(0), "{}", stderr(&shell));
    let text = stdout(&shell);
    assert!(text.starts_with("id,city\n1,London\n"), "{text}");
    assert!(text.contains("TUPLE"), "{text}");
    assert!(
        stderr(&shell).contains("rolled back the open transaction"),
        "{}",
        stderr(&shell)
    );
    let left = stdout(&run(&["exec", "--db", path_s, "--format", "csv", "R;"]));
    assert!(left.contains("3,Paris"), "{left}");
    assert!(left.contains("\"York, ME\""), "{left}");
    assert!(!left.contains("8,Kept"), "{left}");
}
