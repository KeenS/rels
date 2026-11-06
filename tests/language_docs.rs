//! The tutorial, the reference, and `examples/todo.md` run against an empty database.
//!
//! A `shell` fence is one interactive session: `rels> ` starts a statement,
//! `...> ` continues it, and the following lines are what the shell prints.
//! A line `rels: ...` has to be the error the engine returns. A lone `…` means
//! a relation whose text is not compared. Each statement runs on its own, as
//! the shell does.
//! `rel`, `rel-fail`, `rel-query`, and `rel-value` stay for the reference.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use rels::{Database, OpenOptions, Outcome, RelationValue};

static TEMP_SEQ: AtomicU64 = AtomicU64::new(0);

struct Temp(PathBuf);

impl Temp {
    fn new() -> Self {
        let n = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!("rels-docs-{}-{n}", std::process::id()));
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

fn blocks(markdown: &str) -> Vec<(&str, &str)> {
    let mut out = Vec::new();
    let mut rest = markdown;
    while let Some(start) = rest.find("```") {
        rest = &rest[start + 3..];
        let Some(nl) = rest.find('\n') else {
            break;
        };
        let tag = rest[..nl].trim();
        rest = &rest[nl + 1..];
        let Some(end) = rest.find("```") else {
            break;
        };
        let body = &rest[..end];
        rest = &rest[end + 3..];
        if matches!(
            tag,
            "rel" | "rel-fail" | "rel-query" | "rel-value" | "shell"
        ) {
            out.push((tag, body));
        }
    }
    out
}

fn one_relation(db: &mut Database, src: &str) -> RelationValue {
    let outcomes = db
        .execute_script(src)
        .unwrap_or_else(|err| panic!("{src}\n{err}"));
    match outcomes.as_slice() {
        [Outcome::Relation(relation)] => relation.clone(),
        other => panic!("{src}\nexpected one relation, got {other:?}"),
    }
}

fn play(markdown: &str) {
    let tmp = Temp::new();
    let mut db = created(&tmp.path("docs.rels"));
    let mut pending: Option<&str> = None;
    for (index, (tag, body)) in blocks(markdown).into_iter().enumerate() {
        if tag != "rel-value"
            && let Some(query) = pending.take()
        {
            let _ = one_relation(&mut db, query);
        }
        match tag {
            "rel" => {
                db.execute_script(body)
                    .unwrap_or_else(|err| panic!("block {index}: {body}\n{err}"));
            }
            "rel-fail" => {
                if db.execute_script(body).is_ok() {
                    panic!("block {index} succeeded:\n{body}");
                }
            }
            "rel-query" => pending = Some(body),
            "rel-value" => {
                let Some(query) = pending.take() else {
                    panic!("block {index} is a value with no query");
                };
                let got = one_relation(&mut db, query);
                let expected = one_relation(&mut db, body);
                assert_eq!(got, expected, "block {index}:\n{query}");
            }
            "shell" => play_shell(&mut db, body, index),
            _ => unreachable!(),
        }
    }
    if let Some(query) = pending {
        let _ = one_relation(&mut db, query);
    }
}

fn play_shell(db: &mut Database, body: &str, index: usize) {
    let mut current: Option<String> = None;
    let mut output = Vec::new();
    for line in body.lines() {
        if let Some(rest) = line.strip_prefix("rels> ") {
            if let Some(src) = current.take() {
                check_shell(db, &src, &output, index);
                output.clear();
            }
            current = Some(rest.to_owned());
        } else if let Some(rest) = line.strip_prefix("...> ") {
            let Some(src) = current.as_mut() else {
                panic!("block {index}: continuation with no statement");
            };
            src.push('\n');
            src.push_str(rest);
        } else if line.trim().is_empty() {
            continue;
        } else if current.is_none() {
            panic!("block {index}: output before a statement: {line}");
        } else {
            output.push(line.to_owned());
        }
    }
    if let Some(src) = current {
        check_shell(db, &src, &output, index);
    }
}

fn check_shell(db: &mut Database, src: &str, output: &[String], index: usize) {
    let (done, fragment) = split_count(src);
    assert!(
        done == 1 && !fragment,
        "block {index}: expected one finished statement, got {done} (fragment {fragment}):\n{src}"
    );
    if output.len() == 1 && output[0].starts_with("rels:") {
        match db.execute_script(src) {
            Err(err) => {
                assert_eq!(output[0], format!("rels: {err}"), "block {index}:\n{src}");
            }
            Ok(outcomes) => panic!("block {index} succeeded:\n{src}\n{outcomes:?}"),
        }
        return;
    }
    let outcomes = db
        .execute_script(src)
        .unwrap_or_else(|err| panic!("block {index}: {src}\n{err}"));
    if output.len() == 1 && output[0] == "…" {
        let relations = outcomes
            .iter()
            .filter(|outcome| matches!(outcome, Outcome::Relation(_)))
            .count();
        assert_eq!(relations, 1, "block {index}: {src}");
        return;
    }
    let mut printed = Vec::new();
    for outcome in outcomes {
        if let Outcome::Relation(relation) = outcome {
            printed.push(
                db.format_relation(&relation)
                    .unwrap_or_else(|err| panic!("block {index}: {src}\n{err}")),
            );
        }
    }
    assert_eq!(printed, output, "block {index}:\n{src}");
}

/// Finished statements, and whether a fragment remains. Semicolons inside
/// strings, byte quotes, and comments do not count, matching the shell.
fn split_count(src: &str) -> (usize, bool) {
    let mut buf = String::new();
    let mut state = Scan::Normal;
    let mut done = 0usize;
    let mut chars = src.chars().peekable();
    while let Some(ch) = chars.next() {
        match state {
            Scan::Normal => match ch {
                ';' => {
                    if !buf.trim().is_empty() {
                        done += 1;
                    }
                    buf.clear();
                }
                '-' if chars.peek() == Some(&'-') => {
                    chars.next();
                    state = Scan::Line;
                }
                '/' if chars.peek() == Some(&'*') => {
                    chars.next();
                    state = Scan::Block;
                }
                '"' => {
                    buf.push(ch);
                    state = Scan::String;
                }
                '\'' => {
                    buf.push(ch);
                    state = Scan::Quote;
                }
                _ => buf.push(ch),
            },
            Scan::Line => {
                if ch == '\n' {
                    buf.push('\n');
                    state = Scan::Normal;
                }
            }
            Scan::Block => {
                if ch == '*' && chars.peek() == Some(&'/') {
                    chars.next();
                    state = Scan::Normal;
                }
            }
            Scan::String => {
                buf.push(ch);
                if ch == '\\' {
                    if let Some(next) = chars.next() {
                        buf.push(next);
                    }
                } else if ch == '"' {
                    state = Scan::Normal;
                }
            }
            Scan::Quote => {
                buf.push(ch);
                if ch == '\'' {
                    state = Scan::Normal;
                }
            }
        }
    }
    let fragment = state != Scan::Normal || !buf.trim().is_empty();
    (done, fragment)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Scan {
    Normal,
    Line,
    Block,
    String,
    Quote,
}

#[test]
fn tutorial_examples_match_the_engine() {
    let src = include_str!("../docs/tutorial.md");
    play(src);
}

#[test]
fn reference_examples_match_the_engine() {
    let src = include_str!("../docs/reference.md");
    play(src);
}

#[test]
fn todo_example_matches_the_engine() {
    let src = include_str!("../examples/todo.md");
    play(src);
}
