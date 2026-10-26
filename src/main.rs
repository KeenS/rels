//! Command-line client. `shell` is a prompt when stdin is a terminal.

use std::io::{self, BufRead, IsTerminal, Write};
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

#[derive(Debug)]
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
    let interactive = io::stdin().is_terminal();
    run_shell(
        &mut db,
        io::stdin().lock(),
        io::stdout().lock(),
        io::stderr().lock(),
        interactive,
    )
}

const HELP: &str = "\
Enter Rel statements. End each one with a semicolon.
rels> starts a statement. ...> continues it.
A semicolon inside a string or a comment does not end the statement.
Each statement is its own transaction.
.help  show this message
.quit  leave the shell
.exit  leave the shell";

fn run_shell<R, W, E>(
    db: &mut Database,
    mut input: R,
    mut out: W,
    mut err: E,
    interactive: bool,
) -> Result<ExitCode, CliError>
where
    R: BufRead,
    W: Write,
    E: Write,
{
    let mut splitter = Splitter::new();
    let mut failed = false;
    let mut line = String::new();
    loop {
        prompt(&mut err, interactive, splitter.at_prompt())?;
        line.clear();
        let n = input.read_line(&mut line).map_err(CliError::Io)?;
        if n == 0 {
            if let Some(statement) = splitter.finish() {
                failed |= execute_statement(db, &statement, &mut out, &mut err)?;
                if failed && !interactive {
                    return Ok(ExitCode::from(1));
                }
            }
            break;
        }
        if splitter.at_prompt()
            && let Some(command) = meta_command(&line)
        {
            match command {
                Meta::Help => {
                    writeln!(err, "{HELP}").map_err(CliError::Io)?;
                    err.flush().map_err(CliError::Io)?;
                }
                Meta::Quit => {
                    return Ok(exit_code(failed));
                }
            }
            continue;
        }
        for statement in splitter.push(&line) {
            failed |= execute_statement(db, &statement, &mut out, &mut err)?;
            if failed && !interactive {
                return Ok(ExitCode::from(1));
            }
        }
    }
    Ok(exit_code(failed))
}

fn exit_code(failed: bool) -> ExitCode {
    if failed {
        ExitCode::from(1)
    } else {
        ExitCode::SUCCESS
    }
}

fn prompt<E: Write>(err: &mut E, interactive: bool, fresh: bool) -> Result<(), CliError> {
    if !interactive {
        return Ok(());
    }
    let text = if fresh { "rels> " } else { "...> " };
    write!(err, "{text}").map_err(CliError::Io)?;
    err.flush().map_err(CliError::Io)?;
    Ok(())
}

fn execute_statement<W, E>(
    db: &mut Database,
    statement: &str,
    out: &mut W,
    err: &mut E,
) -> Result<bool, CliError>
where
    W: Write,
    E: Write,
{
    match db.execute_script(statement) {
        Ok(outcomes) => {
            for outcome in outcomes {
                if let Outcome::Relation(relation) = outcome {
                    let text = print_relation(db, &relation)?;
                    writeln!(out, "{text}").map_err(CliError::Io)?;
                    out.flush().map_err(CliError::Io)?;
                }
            }
            Ok(false)
        }
        Err(error) => {
            writeln!(err, "rels: {error}").map_err(CliError::Io)?;
            err.flush().map_err(CliError::Io)?;
            Ok(true)
        }
    }
}

enum Meta {
    Help,
    Quit,
}

fn meta_command(line: &str) -> Option<Meta> {
    let mut text = line.trim();
    if let Some(stripped) = text.strip_suffix(';') {
        text = stripped.trim();
    }
    match text {
        ".help" => Some(Meta::Help),
        ".quit" | ".exit" => Some(Meta::Quit),
        _ => None,
    }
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

/// Semicolons outside strings and comments end a statement. A finished
/// statement gets its semicolon back. A trailing fragment does not.
struct Splitter {
    buf: String,
    state: Scan,
}

impl Splitter {
    fn new() -> Self {
        Self {
            buf: String::new(),
            state: Scan::Normal,
        }
    }

    /// True when the next line starts a statement, so a dot command is recognized.
    fn at_prompt(&self) -> bool {
        self.state == Scan::Normal && self.buf.trim().is_empty()
    }

    fn push(&mut self, chunk: &str) -> Vec<String> {
        let mut out = Vec::new();
        let mut chars = chunk.chars().peekable();
        while let Some(ch) = chars.next() {
            match self.state {
                Scan::Normal => match ch {
                    ';' => {
                        if let Some(statement) = take_statement(&mut self.buf, true) {
                            out.push(statement);
                        }
                    }
                    '-' if chars.peek() == Some(&'-') => {
                        chars.next();
                        self.state = Scan::Line;
                    }
                    '/' if chars.peek() == Some(&'*') => {
                        chars.next();
                        self.state = Scan::Block;
                    }
                    '"' => {
                        self.buf.push(ch);
                        self.state = Scan::String;
                    }
                    '\'' => {
                        self.buf.push(ch);
                        self.state = Scan::Quote;
                    }
                    _ => self.buf.push(ch),
                },
                Scan::Line => {
                    if ch == '\n' {
                        self.buf.push('\n');
                        self.state = Scan::Normal;
                    }
                }
                Scan::Block => {
                    if ch == '*' && chars.peek() == Some(&'/') {
                        chars.next();
                        self.state = Scan::Normal;
                    }
                }
                Scan::String => {
                    self.buf.push(ch);
                    if ch == '\\' {
                        if let Some(next) = chars.next() {
                            self.buf.push(next);
                        }
                    } else if ch == '"' {
                        self.state = Scan::Normal;
                    }
                }
                Scan::Quote => {
                    self.buf.push(ch);
                    if ch == '\'' {
                        self.state = Scan::Normal;
                    }
                }
            }
        }
        out
    }

    fn finish(&mut self) -> Option<String> {
        take_statement(&mut self.buf, false)
    }
}

fn take_statement(buf: &mut String, terminated: bool) -> Option<String> {
    let text = buf.trim();
    if text.is_empty() {
        buf.clear();
        return None;
    }
    let statement = if terminated {
        format!("{text};")
    } else {
        text.to_owned()
    };
    buf.clear();
    Some(statement)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Scan {
    Normal,
    Line,
    Block,
    String,
    Quote,
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;
    use std::sync::atomic::{AtomicU64, Ordering};

    use rels::OpenOptions;

    static TEMP_SEQ: AtomicU64 = AtomicU64::new(0);

    struct Temp(std::path::PathBuf);

    impl Temp {
        fn new() -> Self {
            let n = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!("rels-shell-{}-{n}", std::process::id()));
            std::fs::create_dir_all(&path).expect("temp dir");
            Self(path)
        }
    }

    impl Drop for Temp {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn split_all(src: &str) -> Vec<String> {
        let mut splitter = Splitter::new();
        let mut out = splitter.push(src);
        if let Some(last) = splitter.finish() {
            out.push(last);
        }
        out
    }

    fn session(src: &str, interactive: bool) -> (ExitCode, String, String) {
        let tmp = Temp::new();
        let mut db = Database::open(
            tmp.0.join("s.rels"),
            OpenOptions {
                create: true,
                ..OpenOptions::default()
            },
        )
        .expect("create");
        db.execute_script(
            "RELATION R { id INT } { KEY { id } }; INSERT R RELATION { TUPLE { id 1 } };",
        )
        .expect("setup");
        let mut out = Vec::new();
        let mut err = Vec::new();
        let code =
            run_shell(&mut db, Cursor::new(src), &mut out, &mut err, interactive).expect("shell");
        drop(db);
        (
            code,
            String::from_utf8(out).expect("utf8"),
            String::from_utf8(err).expect("utf8"),
        )
    }

    #[test]
    fn statements_keep_semicolons_inside_strings_and_comments() {
        assert_eq!(
            split_all("-- names\nS { sname };\n/* qty */ SP { qty };"),
            vec!["S { sname };".to_owned(), "SP { qty };".to_owned()]
        );
        assert_eq!(
            split_all("Q WHERE note = \"a;b\";\n"),
            vec!["Q WHERE note = \"a;b\";".to_owned()]
        );
        assert_eq!(split_all("Q"), vec!["Q".to_owned()]);
        assert!(split_all("-- only a comment\n").is_empty());
    }

    #[test]
    fn a_terminal_continues_after_an_error_and_a_pipe_stops() {
        let (code, out, err) = session("NOPE;\nR;\n", false);
        assert_eq!(code, ExitCode::from(1));
        assert!(!out.contains("TUPLE"), "{out}");
        assert!(err.starts_with("rels:"), "{err}");
        assert!(!err.contains("rels>"), "{err}");

        let (code, out, err) = session("NOPE;\nR;\n", true);
        assert_eq!(code, ExitCode::from(1));
        assert!(out.contains("TUPLE"), "{out}");
        assert!(err.contains("rels:"), "{err}");
        assert!(err.contains("rels>"), "{err}");
    }

    #[test]
    fn the_prompt_changes_while_a_statement_is_open() {
        let (code, out, err) = session("R\n;\n", true);
        assert_eq!(code, ExitCode::SUCCESS);
        assert!(out.contains("TUPLE"), "{out}");
        assert!(err.contains("rels>"), "{err}");
        assert!(err.contains("...>"), "{err}");
    }

    #[test]
    fn dot_commands_help_and_quit() {
        let (code, out, err) = session(".help\n.quit\nR;\n", false);
        assert_eq!(code, ExitCode::SUCCESS);
        assert!(err.contains(".quit"), "{err}");
        assert!(!out.contains("TUPLE"), "{out}");
    }
}
