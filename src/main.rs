//! Command-line client. `shell` reads stdin until a semicolon and is not a product surface.

use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use rels::{Database, Error, ErrorKind, OpenOptions, Outcome, RelationValue};

const USAGE: &str = "\
usage: rels exec --db PATH SCRIPT
       rels check --db PATH
       rels checkpoint --db PATH
       rels dump --db PATH
       rels shell --db PATH";

fn main() -> ExitCode {
    match real_main() {
        Ok(code) => code,
        Err(CliError::Usage) => {
            eprintln!("{USAGE}");
            ExitCode::from(2)
        }
        Err(CliError::Db(err)) => {
            eprintln!("rels: {err}");
            ExitCode::from(1)
        }
        Err(CliError::Io(err)) => {
            eprintln!("rels: {err}");
            ExitCode::from(1)
        }
    }
}

enum CliError {
    Usage,
    Db(Error),
    Io(io::Error),
}

fn real_main() -> Result<ExitCode, CliError> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let Some(command) = args.first() else {
        return Err(CliError::Usage);
    };
    match command.as_str() {
        "exec" => exec(&args[1..]),
        "check" => check(&args[1..]),
        "checkpoint" => checkpoint(&args[1..]),
        "dump" => dump(&args[1..]),
        "shell" => shell(&args[1..]),
        _ => Err(CliError::Usage),
    }
}

fn exec(args: &[String]) -> Result<ExitCode, CliError> {
    let (path, script) = db_and_script(args)?;
    let mut db = open(&path)?;
    for outcome in db.execute_script(&script).map_err(CliError::Db)? {
        if let Outcome::Relation(relation) = outcome {
            println!("{}", print_relation(&mut db, &relation)?);
        }
    }
    Ok(ExitCode::SUCCESS)
}

fn check(args: &[String]) -> Result<ExitCode, CliError> {
    let path = db_path(args)?;
    let mut db = open(&path)?;
    let outcomes = db.execute_script("CHECK DATABASE;").map_err(CliError::Db)?;
    let relation = match outcomes.as_slice() {
        [Outcome::Relation(relation)] => relation.clone(),
        _ => {
            return Err(CliError::Db(Error::new(
                ErrorKind::Internal("check"),
                "check did not return a relation",
            )));
        }
    };
    println!("{}", print_relation(&mut db, &relation)?);
    if relation.is_empty() {
        Ok(ExitCode::SUCCESS)
    } else {
        Ok(ExitCode::from(1))
    }
}

fn checkpoint(args: &[String]) -> Result<ExitCode, CliError> {
    let path = db_path(args)?;
    let mut db = open(&path)?;
    db.checkpoint().map_err(CliError::Db)?;
    Ok(ExitCode::SUCCESS)
}

fn dump(args: &[String]) -> Result<ExitCode, CliError> {
    let path = db_path(args)?;
    let mut db = open(&path)?;
    let script = db.dump().map_err(CliError::Db)?;
    print!("{script}");
    Ok(ExitCode::SUCCESS)
}

fn shell(args: &[String]) -> Result<ExitCode, CliError> {
    let path = db_path(args)?;
    let mut db = open(&path)?;
    let mut src = String::new();
    io::stdin().read_to_string(&mut src).map_err(CliError::Io)?;
    for statement in statements(&src) {
        for outcome in db.execute_script(&statement).map_err(CliError::Db)? {
            if let Outcome::Relation(relation) = outcome {
                println!("{}", print_relation(&mut db, &relation)?);
            }
        }
    }
    Ok(ExitCode::SUCCESS)
}

fn print_relation(db: &mut Database, relation: &RelationValue) -> Result<String, CliError> {
    db.format_relation(relation).map_err(CliError::Db)
}

fn open(path: &Path) -> Result<Database, CliError> {
    Database::open(path, OpenOptions::default()).map_err(CliError::Db)
}

fn db_path(args: &[String]) -> Result<PathBuf, CliError> {
    match args {
        [flag, path] if flag == "--db" => Ok(PathBuf::from(path)),
        _ => Err(CliError::Usage),
    }
}

fn db_and_script(args: &[String]) -> Result<(PathBuf, String), CliError> {
    match args {
        [flag, path, script] if flag == "--db" => Ok((PathBuf::from(path), script.clone())),
        _ => Err(CliError::Usage),
    }
}

/// Split on semicolons that are outside strings and comments. A split piece
/// gets its semicolon back. A trailing piece with no semicolon is left as written.
fn statements(src: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut buf = String::new();
    let mut chars = src.chars().peekable();
    let mut state = Scan::Normal;
    while let Some(ch) = chars.next() {
        match state {
            Scan::Normal => match ch {
                ';' => {
                    push_statement(&mut out, &buf, true);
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
    push_statement(&mut out, &buf, false);
    out
}

fn push_statement(out: &mut Vec<String>, buf: &str, terminated: bool) {
    let text = buf.trim();
    if text.is_empty() {
        return;
    }
    if terminated {
        out.push(format!("{text};"));
    } else {
        out.push(text.to_owned());
    }
}

enum Scan {
    Normal,
    Line,
    Block,
    String,
    Quote,
}
