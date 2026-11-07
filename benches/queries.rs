//! Access-path and expression timings.
//!
//! `cargo bench --bench queries`
//!
//! `RELS_BENCH_ROWS` defaults to 20000 and must be a multiple of 10, at least 2000.
//! `RELS_BENCH_SAMPLES` defaults to 5. The database is temporary. Sync is off.
//! A `COUNT()` case checks the aggregate. Any other case checks the result size.

use std::env;
use std::io::{self, Write};
use std::path::PathBuf;
use std::time::Instant;

use rels::ast::Program;
use rels::{Database, OpenOptions, Outcome, SyncMode, Value};

const BATCH: i64 = 2_000;

struct Scale {
    rows: i64,
    /// Middle `a`. Each `a` has ten `b` values.
    mid: i64,
    /// First `a` of the tail slice. The slice is 100 keys.
    tail: i64,
    /// One past the last `a`.
    end: i64,
}

struct Case {
    name: &'static str,
    sql: String,
    expect: i64,
}

fn main() {
    let rows = env_i64("RELS_BENCH_ROWS", 20_000);
    let samples = env_usize("RELS_BENCH_SAMPLES", 5);
    assert!(
        rows >= 2_000 && rows % 10 == 0,
        "RELS_BENCH_ROWS must be a multiple of 10 and at least 2000"
    );
    assert!(samples >= 1, "RELS_BENCH_SAMPLES must be at least 1");
    let scale = Scale {
        rows,
        mid: rows / 20,
        end: rows / 10,
        tail: rows / 10 - 100,
    };
    let expect = expect(&scale);

    let dir = env::temp_dir().join(format!("rels-bench-{}", std::process::id()));
    let _cleanup = Cleanup(dir.clone());
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("temp dir");
    let path = dir.join("bench.rels");

    let started = Instant::now();
    let mut db = Database::open(
        &path,
        OpenOptions {
            create: true,
            sync: SyncMode::Off,
            ..OpenOptions::default()
        },
    )
    .expect("open");
    load(&mut db, scale.rows);
    println!(
        "rows={} setup_ms={} samples={} sync=off",
        scale.rows,
        started.elapsed().as_millis(),
        samples
    );
    let _ = io::stdout().flush();

    for case in cases(&scale, &expect) {
        let plan = physical_plan(&mut db, case.name, &case.sql);
        let (median, min, got) = time(&mut db, case.name, &case.sql, samples);
        assert_eq!(got, case.expect, "{}", case.name);
        println!(
            "{name} rows={got} median_us={median} min_us={min} plan={plan}",
            name = case.name
        );
        let _ = io::stdout().flush();
    }
}

struct Cleanup(PathBuf);

impl Drop for Cleanup {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

struct Expect {
    arith: i64,
    deep: i64,
    or_span: i64,
    residual: i64,
    extend: i64,
    marked: i64,
    dec: i64,
    bands: i64,
    priced: i64,
}

fn expect(scale: &Scale) -> Expect {
    let mut expect = Expect {
        arith: 0,
        deep: 0,
        or_span: 0,
        residual: 0,
        extend: 0,
        marked: 0,
        dec: 0,
        bands: (scale.end - 1) / 50 + 1,
        priced: 0,
    };
    for i in 0..scale.rows {
        let a = i / 10;
        let b = i % 10;
        let gross = a * 10 + b;
        let folded = a * 3 + b;
        if folded - folded / 17 * 17 == 4 && a > b * 100 {
            expect.arith += 1;
        }
        let span = a - b + 1;
        let deep = a * span + b * span + a / (b + 1) * 3 - a * b / 2;
        if deep > a * 10 {
            expect.deep += 1;
        }
        if a == scale.mid || (b == 3 && a > 100) {
            expect.or_span += 1;
        }
        if a == scale.mid {
            let quot = b == 0 || a / (b + 1) > 10;
            let upper = !(b > 7 && (a - b) < 0);
            if quot && upper {
                expect.residual += 1;
            }
        }
        if b != 0 && gross / b > a {
            expect.extend += 1;
        }
        if b != 0 && gross > 100 {
            expect.marked += 1;
        }
        if gross > 4_000 {
            expect.dec += 1;
        }
        let rate = b + 1;
        if a * rate + b > 5_000 && rate > 1 {
            expect.priced += 1;
        }
    }
    expect
}

fn cases(scale: &Scale, expect: &Expect) -> Vec<Case> {
    let Scale { mid, tail, end, .. } = *scale;
    vec![
        Case {
            name: "prefix_eq",
            sql: format!("Item WHERE a = {mid};"),
            expect: 10,
        },
        Case {
            name: "point_lookup",
            sql: format!("Item WHERE a = {mid} AND b = 3;"),
            expect: 1,
        },
        Case {
            name: "tail_range",
            sql: format!("Item WHERE a >= {tail} AND a < {end};"),
            expect: 1_000,
        },
        Case {
            name: "secondary_eq",
            sql: "Item WHERE b = 3;".to_owned(),
            expect: scale.rows / 10,
        },
        Case {
            name: "index_join",
            sql: "Probe JOIN Item;".to_owned(),
            expect: 200,
        },
        Case {
            name: "full_scan",
            sql: "Item;".to_owned(),
            expect: scale.rows,
        },
        // A predicate cannot open on a parenthesized sum that continues after the
        // parenthesis. That parenthesis is the whole boolean atom.
        counted(
            "arith_filter",
            &format!("Item WHERE a * 3 + b - (a * 3 + b) / 17 * 17 = 4 AND a > b * 100"),
            expect.arith,
        ),
        counted(
            "deep_arith",
            "Item WHERE a * (a - b + 1) + b * (a - b + 1) + a / (b + 1) * 3 - a * b / 2 > a * 10",
            expect.deep,
        ),
        counted(
            "or_span",
            &format!("Item WHERE a = {mid} OR (b = 3 AND a > 100)"),
            expect.or_span,
        ),
        Case {
            name: "residual",
            sql: format!(
                "Item WHERE a = {mid} AND (b = 0 OR a / (b + 1) > 10) AND NOT (b > 7 AND (a - b) < 0);"
            ),
            expect: expect.residual,
        },
        counted(
            "extend_chain",
            "((Item EXTEND { gross := a * 10 + b }) EXTEND {
                band := IF gross > 1000 THEN gross / 100 ELSE gross END,
                keep := IF b = 0 THEN FALSE
                    ELSE IF gross / b > a THEN TRUE ELSE FALSE END
                END
            }) WHERE keep = TRUE",
            expect.extend,
        ),
        counted(
            "option_case",
            "(Item EXTEND {
                mark := IF b = 0 THEN Option<Int>::None
                    ELSE Option<Int>::Some { value a * 10 + b } END
            }) WHERE CASE mark
                WHEN Option::Some { value v } IF v > 100 THEN TRUE
                WHEN _ THEN FALSE
            END",
            expect.marked,
        ),
        counted(
            "dec_div",
            "(Item EXTEND {
                money := CAST(a * 10 + b AS DEC(12, 2)) / CAST(4 AS DEC(12, 2))
            }) WHERE money > CAST(1000 AS DEC(12, 2))",
            expect.dec,
        ),
        Case {
            name: "summarize_bands",
            sql: "SUMMARIZE (Item EXTEND {
                band := a / 50,
                low := IF b < 5 THEN TRUE ELSE FALSE END
            }) BY { band } : {
                n := COUNT(),
                total := SUM(a * 10 + b),
                hi := MAX(a),
                low_b := AND(low)
            };"
            .to_owned(),
            expect: expect.bands,
        },
        Case {
            name: "with_fill",
            sql: "WITH open := SUMMARIZE (Item WHERE b < 5) BY { a } : { n := COUNT() } :
                (Probe JOIN open)
                UNION
                ((Probe NOT MATCHING open) EXTEND { n := 0 });"
                .to_owned(),
            expect: 20,
        },
        Case {
            name: "image_guard",
            sql: "Probe WHERE EXISTS (
                (Item MATCHING TUPLE) WHERE b > 3 AND a * (b + 1) + b * (b + 1) > b
            );"
            .to_owned(),
            expect: 20,
        },
        counted(
            "price_join",
            "(Item JOIN Price) EXTEND { cost := a * rate + b } WHERE cost > 5000 AND rate > 1",
            expect.priced,
        ),
        Case {
            name: "group_roundtrip",
            sql: "((Item WHERE a >= 100 AND a < 130) GROUP { b } AS bs) UNGROUP bs;".to_owned(),
            expect: 300,
        },
    ]
}

/// One grand `COUNT()` so the timer follows the expression, not a large result set.
fn counted(name: &'static str, input: &str, expect: i64) -> Case {
    Case {
        name,
        sql: format!("SUMMARIZE ({input}) : {{ n := COUNT() }};"),
        expect,
    }
}

fn load(db: &mut Database, rows: i64) {
    let mut txn = db.begin().expect("begin");
    txn.execute_script(
        "RELATION Item { a INT, b INT } { KEY { a, b } };
         INDEX item_b ON Item { b };
         RELATION Probe { a INT } { KEY { a } };
         RELATION Price { b INT, rate INT } { KEY { b } };",
    )
    .expect("ddl");
    let mut start = 0;
    while start < rows {
        let end = (start + BATCH).min(rows);
        let mut sql = String::from("INSERT Item RELATION { ");
        for i in start..end {
            if i != start {
                sql.push_str(", ");
            }
            let a = i / 10;
            let b = i % 10;
            sql.push_str(&format!("TUPLE {{ a {a}, b {b} }}"));
        }
        sql.push_str(" };");
        txn.execute_script(&sql).expect("insert");
        start = end;
    }
    let mut probe = String::from("INSERT Probe RELATION { ");
    for a in 0..20 {
        if a != 0 {
            probe.push_str(", ");
        }
        probe.push_str(&format!("TUPLE {{ a {a} }}"));
    }
    probe.push_str(" };");
    txn.execute_script(&probe).expect("probe");
    let mut price = String::from("INSERT Price RELATION { ");
    for b in 0..10 {
        if b != 0 {
            price.push_str(", ");
        }
        let rate = b + 1;
        price.push_str(&format!("TUPLE {{ b {b}, rate {rate} }}"));
    }
    price.push_str(" };");
    txn.execute_script(&price).expect("price");
    txn.commit().expect("commit");
}

fn physical_plan(db: &mut Database, name: &str, query: &str) -> String {
    let sql = query.strip_suffix(';').unwrap_or(query);
    let outcomes = db
        .execute_script(&format!("EXPLAIN {sql};"))
        .unwrap_or_else(|err| panic!("{name}: explain: {err}"));
    let mut steps = Vec::new();
    for outcome in outcomes {
        let Outcome::Relation(relation) = outcome else {
            continue;
        };
        for tuple in relation.iter() {
            let values = tuple.values();
            let Value::Int(step) = values[0] else {
                continue;
            };
            let Value::Text(kind) = &values[1] else {
                continue;
            };
            if kind != "physical" {
                continue;
            }
            let Value::Text(operator) = &values[2] else {
                continue;
            };
            steps.push((step, operator.clone()));
        }
    }
    steps.sort_by_key(|(step, _)| *step);
    steps
        .into_iter()
        .map(|(_, operator)| operator)
        .collect::<Vec<_>>()
        .join("+")
}

fn time(db: &mut Database, name: &str, sql: &str, samples: usize) -> (u128, u128, i64) {
    let mut txn = db
        .begin()
        .unwrap_or_else(|err| panic!("{name}: begin: {err}"));
    let program = Program::parse(sql).unwrap_or_else(|err| panic!("{name}: parse: {err}"));
    let prepared = txn
        .prepare(&program.statements[0])
        .unwrap_or_else(|err| panic!("{name}: prepare: {err}"));
    let warm = measure(
        name,
        &txn.execute(&prepared, &[])
            .unwrap_or_else(|err| panic!("{name}: warm: {err}")),
    );
    let mut samples_us = Vec::with_capacity(samples);
    for index in 0..samples {
        let started = Instant::now();
        let got = measure(
            name,
            &txn.execute(&prepared, &[])
                .unwrap_or_else(|err| panic!("{name}: sample {index}: {err}")),
        );
        samples_us.push(started.elapsed().as_micros());
        assert_eq!(got, warm, "{name}");
    }
    txn.rollback()
        .unwrap_or_else(|err| panic!("{name}: rollback: {err}"));
    samples_us.sort_unstable();
    (samples_us[samples / 2], samples_us[0], warm)
}

/// `n` from a one-tuple `COUNT()` result, otherwise the relation size.
fn measure(name: &str, outcome: &Outcome) -> i64 {
    let Outcome::Relation(relation) = outcome else {
        panic!("{name}: expected a relation, got {outcome:?}");
    };
    if relation.heading().attrs().len() == 1 && relation.len() == 1 {
        if let Some(Value::Int(n)) = relation
            .iter()
            .next()
            .and_then(|tuple| tuple.values().first())
        {
            if relation.heading().attrs()[0].name.as_str() == "n" {
                return *n;
            }
        }
    }
    i64::try_from(relation.len()).unwrap_or_else(|_| panic!("{name}: len"))
}

fn env_i64(name: &str, default: i64) -> i64 {
    env::var(name)
        .ok()
        .map(|text| text.parse().expect(name))
        .unwrap_or(default)
}

fn env_usize(name: &str, default: usize) -> usize {
    env::var(name)
        .ok()
        .map(|text| text.parse().expect(name))
        .unwrap_or(default)
}
