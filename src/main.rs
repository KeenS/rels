//! Command-line client. `shell` is a prompt when stdin is a terminal.
//! A finished command calls [`Database::close`].

use std::io::{self, BufRead, IsTerminal, Read, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::Duration;

use rels::ast::{
    BoolExpr, CaseArm, CaseBody, Program, RelExpr, ScalarExpr, Statement, Write as AstWrite,
};
use rels::{Database, Error, ErrorKind, OpenOptions, Outcome, RelationValue, SyncMode, Txn, Value};

const USAGE: &str = "\
usage: rels create --db PATH [open]
       rels exec --db PATH [open] [--param SCALAR]... [--format rel|csv] SCRIPT
       rels check --db PATH [open] [--format rel|csv]
       rels checkpoint --db PATH [open]
       rels dump --db PATH [open]
       rels backup --db PATH DEST [open]
       rels sync --db PATH [open]
       rels close --db PATH [open]
       rels import --db PATH RELATION FILE [open]
       rels shell --db PATH [open] [--param SCALAR]... [--format rel|csv]

open:  --create --read-only --page-size N --sync full|normal|off
       --busy-timeout MS --buffer-pages N --fuel N
       --sort-memory BYTES --hash-memory BYTES --overlay-spill BYTES
       --checkpoint-frames N --allow-symlink --allow-insecure-permissions
FILE of - reads stdin. The default format is rel.";

const SEEN_PAGE: u16 = 1 << 0;
const SEEN_SYNC: u16 = 1 << 1;
const SEEN_BUSY: u16 = 1 << 2;
const SEEN_BUFFER: u16 = 1 << 3;
const SEEN_FUEL: u16 = 1 << 4;
const SEEN_SORT: u16 = 1 << 5;
const SEEN_HASH: u16 = 1 << 6;
const SEEN_OVERLAY: u16 = 1 << 7;
const SEEN_FRAMES: u16 = 1 << 8;
const SEEN_FORMAT: u16 = 1 << 9;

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
        "create" => create(&args[1..]),
        "exec" => exec(&args[1..]),
        "check" => check(&args[1..]),
        "checkpoint" => checkpoint(&args[1..]),
        "dump" => dump(&args[1..]),
        "backup" => backup(&args[1..]),
        "sync" => sync(&args[1..]),
        "close" => close(&args[1..]),
        "import" => import(&args[1..]),
        "shell" => shell(&args[1..]),
        _ => Err(CliError::Usage),
    }
}

fn create(args: &[String]) -> Result<ExitCode, CliError> {
    let invocation = parse_args(args, Expect::Db)?;
    let mut options = invocation.options;
    options.create = true;
    let db = open(&invocation.path, options)?;
    finish(db, Ok(ExitCode::SUCCESS))
}

fn exec(args: &[String]) -> Result<ExitCode, CliError> {
    let invocation = parse_args(args, Expect::Script)?;
    let Some(script) = invocation.positional else {
        return Err(CliError::Usage);
    };
    with_db(&invocation.path, invocation.options, |db| {
        let outcomes = if invocation.params.is_empty() {
            db.execute_script(&script).map_err(CliError::Db)?
        } else {
            let params = invocation.params.clone();
            db.transaction(|txn| {
                let values = bind_params(txn, &params)?;
                execute_with(txn, &script, &values)
            })
            .map_err(CliError::Db)?
        };
        print_outcomes(db, &outcomes, invocation.format)?;
        Ok(ExitCode::SUCCESS)
    })
}

fn check(args: &[String]) -> Result<ExitCode, CliError> {
    let invocation = parse_args(args, Expect::Check)?;
    with_db(&invocation.path, invocation.options, |db| {
        let outcomes = db.execute_script("CHECK DATABASE;").map_err(CliError::Db)?;
        let relation = match outcomes.as_slice() {
            [Outcome::Relation(relation)] => relation,
            _ => {
                return Err(CliError::Db(Error::new(
                    ErrorKind::Internal("check"),
                    "check did not return a relation",
                )));
            }
        };
        let text = render_db(db, relation, invocation.format)?;
        let empty = relation.is_empty();
        println!("{text}");
        if empty {
            Ok(ExitCode::SUCCESS)
        } else {
            Ok(ExitCode::from(1))
        }
    })
}

fn checkpoint(args: &[String]) -> Result<ExitCode, CliError> {
    let invocation = parse_args(args, Expect::Db)?;
    with_db(&invocation.path, invocation.options, |db| {
        db.checkpoint().map_err(CliError::Db)?;
        Ok(ExitCode::SUCCESS)
    })
}

fn dump(args: &[String]) -> Result<ExitCode, CliError> {
    let invocation = parse_args(args, Expect::Db)?;
    with_db(&invocation.path, invocation.options, |db| {
        let script = db.dump().map_err(CliError::Db)?;
        print!("{script}");
        Ok(ExitCode::SUCCESS)
    })
}

fn backup(args: &[String]) -> Result<ExitCode, CliError> {
    let invocation = parse_args(args, Expect::Dest)?;
    let Some(dest) = invocation.positional else {
        return Err(CliError::Usage);
    };
    with_db(&invocation.path, invocation.options, |db| {
        db.backup(Path::new(&dest)).map_err(CliError::Db)?;
        Ok(ExitCode::SUCCESS)
    })
}

fn sync(args: &[String]) -> Result<ExitCode, CliError> {
    let invocation = parse_args(args, Expect::Db)?;
    with_db(&invocation.path, invocation.options, |db| {
        db.sync().map_err(CliError::Db)?;
        Ok(ExitCode::SUCCESS)
    })
}

fn close(args: &[String]) -> Result<ExitCode, CliError> {
    let invocation = parse_args(args, Expect::Db)?;
    with_db(&invocation.path, invocation.options, |_db| {
        Ok(ExitCode::SUCCESS)
    })
}

fn import(args: &[String]) -> Result<ExitCode, CliError> {
    let invocation = parse_args(args, Expect::Import)?;
    let (Some(relation), Some(file)) = (invocation.positional, invocation.file) else {
        return Err(CliError::Usage);
    };
    let csv = read_csv(&file)?;
    with_db(&invocation.path, invocation.options, |db| {
        db.import_csv(&relation, &csv).map_err(CliError::Db)?;
        Ok(ExitCode::SUCCESS)
    })
}

fn read_csv(file: &str) -> Result<String, CliError> {
    if file == "-" {
        let mut text = String::new();
        io::stdin()
            .read_to_string(&mut text)
            .map_err(CliError::Io)?;
        return Ok(text);
    }
    std::fs::read_to_string(file).map_err(CliError::Io)
}

fn shell(args: &[String]) -> Result<ExitCode, CliError> {
    let invocation = parse_args(args, Expect::Shell)?;
    let interactive = io::stdin().is_terminal();
    with_db(&invocation.path, invocation.options, |db| {
        run_shell(
            db,
            io::stdin().lock(),
            io::stdout().lock(),
            io::stderr().lock(),
            interactive,
            &invocation.params,
            invocation.format,
        )
    })
}

fn with_db(
    path: &Path,
    options: OpenOptions,
    body: impl FnOnce(&mut Database) -> Result<ExitCode, CliError>,
) -> Result<ExitCode, CliError> {
    let mut db = open(path, options)?;
    let result = body(&mut db);
    finish(db, result)
}

fn finish(db: Database, result: Result<ExitCode, CliError>) -> Result<ExitCode, CliError> {
    match result {
        Ok(code) => {
            db.close().map_err(CliError::Db)?;
            Ok(code)
        }
        Err(error) => {
            let _ = db.close();
            Err(error)
        }
    }
}

fn open(path: &Path, options: OpenOptions) -> Result<Database, CliError> {
    Database::open(path, options).map_err(CliError::Db)
}

fn print_outcomes(
    db: &mut Database,
    outcomes: &[Outcome],
    format: OutputFormat,
) -> Result<(), CliError> {
    for outcome in outcomes {
        if let Outcome::Relation(relation) = outcome {
            println!("{}", render_db(db, relation, format)?);
        }
    }
    Ok(())
}

fn render_db(
    db: &mut Database,
    relation: &RelationValue,
    format: OutputFormat,
) -> Result<String, CliError> {
    match format {
        OutputFormat::Rel => db.format_relation(relation).map_err(CliError::Db),
        OutputFormat::Csv => db.format_csv(relation).map_err(CliError::Db),
    }
}

fn render_txn(
    txn: &mut Txn<'_>,
    relation: &RelationValue,
    format: OutputFormat,
) -> Result<String, CliError> {
    match format {
        OutputFormat::Rel => txn.format_relation(relation).map_err(CliError::Db),
        OutputFormat::Csv => txn.format_csv(relation).map_err(CliError::Db),
    }
}

#[derive(Clone, Copy)]
enum Expect {
    Db,
    Check,
    Script,
    Dest,
    Shell,
    Import,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum OutputFormat {
    Rel,
    Csv,
}

struct Invocation {
    path: PathBuf,
    options: OpenOptions,
    params: Vec<String>,
    positional: Option<String>,
    file: Option<String>,
    format: OutputFormat,
}

struct Parse<'a> {
    args: &'a [String],
    index: usize,
    options: OpenOptions,
    seen: u16,
    params: Vec<String>,
    path: Option<PathBuf>,
    positionals: Vec<String>,
    allow_param: bool,
    allow_format: bool,
    format: OutputFormat,
}

fn parse_args(args: &[String], expect: Expect) -> Result<Invocation, CliError> {
    let mut parse = Parse {
        args,
        index: 0,
        options: OpenOptions::default(),
        seen: 0,
        params: Vec::new(),
        path: None,
        positionals: Vec::new(),
        allow_param: matches!(expect, Expect::Script | Expect::Shell),
        allow_format: matches!(expect, Expect::Check | Expect::Script | Expect::Shell),
        format: OutputFormat::Rel,
    };
    parse.scan()?;
    let Some(path) = parse.path else {
        return Err(CliError::Usage);
    };
    let (positional, file) = match expect {
        Expect::Db | Expect::Check | Expect::Shell => {
            if !parse.positionals.is_empty() {
                return Err(CliError::Usage);
            }
            (None, None)
        }
        Expect::Script | Expect::Dest => {
            let [positional] = parse.positionals.as_slice() else {
                return Err(CliError::Usage);
            };
            (Some(positional.clone()), None)
        }
        Expect::Import => {
            let [relation, file] = parse.positionals.as_slice() else {
                return Err(CliError::Usage);
            };
            (Some(relation.clone()), Some(file.clone()))
        }
    };
    Ok(Invocation {
        path,
        options: parse.options,
        params: parse.params,
        positional,
        file,
        format: parse.format,
    })
}

impl Parse<'_> {
    fn scan(&mut self) -> Result<(), CliError> {
        while self.index < self.args.len() {
            let arg = self.args[self.index].clone();
            self.index += 1;
            if let Some(name) = arg.strip_prefix("--") {
                if name.is_empty() {
                    return Err(CliError::Usage);
                }
                self.flag(name)?;
            } else {
                self.positionals.push(arg);
            }
        }
        Ok(())
    }

    fn flag(&mut self, name: &str) -> Result<(), CliError> {
        match name {
            "db" => {
                if self.path.is_some() {
                    return Err(CliError::Usage);
                }
                self.path = Some(PathBuf::from(self.value()?));
            }
            "param" => {
                if !self.allow_param {
                    return Err(CliError::Usage);
                }
                let value = self.value()?;
                self.params.push(value);
            }
            "format" => {
                if !self.allow_format {
                    return Err(CliError::Usage);
                }
                self.mark(SEEN_FORMAT)?;
                self.format = match self.value()?.as_str() {
                    "rel" => OutputFormat::Rel,
                    "csv" => OutputFormat::Csv,
                    _ => return Err(CliError::Usage),
                };
            }
            "create" => self.options.create = true,
            "read-only" => self.options.read_only = true,
            "allow-symlink" => self.options.allow_symlink = true,
            "allow-insecure-permissions" => self.options.allow_insecure_permissions = true,
            "page-size" => {
                self.mark(SEEN_PAGE)?;
                self.options.page_size = self.number()?;
            }
            "sync" => {
                self.mark(SEEN_SYNC)?;
                self.options.sync = sync_mode(&self.value()?)?;
            }
            "busy-timeout" => {
                self.mark(SEEN_BUSY)?;
                let millis: u64 = self.number()?;
                self.options.busy_timeout = Duration::from_millis(millis);
            }
            "buffer-pages" => {
                self.mark(SEEN_BUFFER)?;
                self.options.buffer_pages = self.number()?;
            }
            "fuel" => {
                self.mark(SEEN_FUEL)?;
                self.options.fuel = self.number()?;
            }
            "sort-memory" => {
                self.mark(SEEN_SORT)?;
                self.options.sort_memory = self.number()?;
            }
            "hash-memory" => {
                self.mark(SEEN_HASH)?;
                self.options.hash_memory = self.number()?;
            }
            "overlay-spill" => {
                self.mark(SEEN_OVERLAY)?;
                self.options.overlay_spill = self.number()?;
            }
            "checkpoint-frames" => {
                self.mark(SEEN_FRAMES)?;
                self.options.checkpoint_frames = self.number()?;
            }
            _ => return Err(CliError::Usage),
        }
        Ok(())
    }

    fn mark(&mut self, bit: u16) -> Result<(), CliError> {
        if self.seen & bit != 0 {
            return Err(CliError::Usage);
        }
        self.seen |= bit;
        Ok(())
    }

    fn value(&mut self) -> Result<String, CliError> {
        let Some(value) = self.args.get(self.index) else {
            return Err(CliError::Usage);
        };
        if value.starts_with("--") {
            return Err(CliError::Usage);
        }
        self.index += 1;
        Ok(value.clone())
    }

    fn number<T: std::str::FromStr>(&mut self) -> Result<T, CliError> {
        self.value()?.parse().map_err(|_| CliError::Usage)
    }
}

fn sync_mode(text: &str) -> Result<SyncMode, CliError> {
    match text {
        "full" => Ok(SyncMode::Full),
        "normal" => Ok(SyncMode::Normal),
        "off" => Ok(SyncMode::Off),
        _ => Err(CliError::Usage),
    }
}

fn bind_params(txn: &mut Txn<'_>, texts: &[String]) -> Result<Vec<Value>, Error> {
    let mut values = Vec::with_capacity(texts.len());
    for text in texts {
        values.push(eval_scalar(txn, text)?);
    }
    Ok(values)
}

fn execute_with(txn: &mut Txn<'_>, src: &str, params: &[Value]) -> Result<Vec<Outcome>, Error> {
    if params.is_empty() {
        return txn.execute_script(src);
    }
    let program = Program::parse(src)?;
    let mut outcomes = Vec::with_capacity(program.statements.len());
    for statement in &program.statements {
        if needs_params(statement) {
            let prepared = txn.prepare(statement)?;
            outcomes.push(txn.execute(&prepared, params)?);
        } else {
            let one = Program {
                statements: vec![statement.clone()],
            };
            outcomes.extend(txn.execute_ast(&one)?);
        }
    }
    Ok(outcomes)
}

fn needs_params(statement: &Statement) -> bool {
    match statement {
        Statement::Expr(expr) => rel_has_param(expr),
        Statement::Writes(arms) => arms.iter().any(write_has_param),
        _ => false,
    }
}

fn eval_scalar(txn: &mut Txn<'_>, text: &str) -> Result<Value, Error> {
    let statement = scalar_query(text)?;
    let prepared = txn.prepare(&statement)?;
    match txn.execute(&prepared, &[])? {
        Outcome::Relation(relation) => sole_value(&relation),
        Outcome::Ack { .. } => Err(Error::new(
            ErrorKind::Internal("parameter"),
            "parameter did not return a scalar",
        )),
    }
}

fn scalar_query(text: &str) -> Result<Statement, Error> {
    let text = text.trim();
    if text.is_empty() {
        return Err(Error::type_error("parameter is not a scalar"));
    }
    let src = format!("TABLE_DEE EXTEND {{ v := {text} }};");
    let mut program = Program::parse(&src)?;
    if program.statements.len() != 1 {
        return Err(Error::type_error("parameter is not a scalar"));
    }
    let statement = program.statements.remove(0);
    if !is_scalar_extend(&statement) {
        return Err(Error::type_error("parameter is not a scalar"));
    }
    if extend_has_param(&statement) {
        return Err(Error::type_error(
            "a parameter value cannot contain a parameter",
        ));
    }
    Ok(statement)
}

fn is_scalar_extend(statement: &Statement) -> bool {
    let Statement::Expr(RelExpr::Extend { input, items }) = statement else {
        return false;
    };
    let [item] = items.as_slice() else {
        return false;
    };
    item.0.as_str() == "v" && matches!(input.as_ref(), RelExpr::Dee)
}

fn extend_has_param(statement: &Statement) -> bool {
    let Statement::Expr(RelExpr::Extend { items, .. }) = statement else {
        return false;
    };
    let [item] = items.as_slice() else {
        return false;
    };
    scalar_has_param(&item.1)
}

fn sole_value(relation: &rels::RelationValue) -> Result<Value, Error> {
    let mut tuples = relation.iter();
    let Some(tuple) = tuples.next() else {
        return Err(Error::new(
            ErrorKind::Internal("parameter"),
            "parameter did not return a scalar",
        ));
    };
    if tuples.next().is_some() {
        return Err(Error::new(
            ErrorKind::Internal("parameter"),
            "parameter did not return a scalar",
        ));
    }
    let [value] = tuple.values() else {
        return Err(Error::new(
            ErrorKind::Internal("parameter"),
            "parameter did not return a scalar",
        ));
    };
    Ok(value.clone())
}

fn write_has_param(write: &AstWrite) -> bool {
    match write {
        AstWrite::Assign { expr, .. } | AstWrite::Insert { expr, .. } => rel_has_param(expr),
        AstWrite::Delete { pred, .. } => pred.as_ref().is_some_and(bool_has_param),
        AstWrite::Update { pred, sets, .. } => {
            pred.as_ref().is_some_and(bool_has_param)
                || sets.iter().any(|(_, scalar)| scalar_has_param(scalar))
        }
    }
}

fn rel_has_param(expr: &RelExpr) -> bool {
    match expr {
        RelExpr::Var(_) | RelExpr::Dee | RelExpr::Dum | RelExpr::Current => false,
        RelExpr::Apply { args, .. } => args.iter().any(scalar_has_param),
        RelExpr::Literal { tuples, .. } => tuples.iter().any(|tuple| {
            tuple
                .fields
                .iter()
                .any(|(_, scalar)| scalar_has_param(scalar))
        }),
        RelExpr::Let { value, body, .. } => rel_has_param(value) || rel_has_param(body),
        RelExpr::Project { input, .. }
        | RelExpr::Rename { input, .. }
        | RelExpr::Group { input, .. }
        | RelExpr::Ungroup { input, .. }
        | RelExpr::Wrap { input, .. }
        | RelExpr::Unwrap { input, .. }
        | RelExpr::TClose { input, .. } => rel_has_param(input),
        RelExpr::Restrict { input, pred } => rel_has_param(input) || bool_has_param(pred),
        RelExpr::Join(left, right)
        | RelExpr::Times(left, right)
        | RelExpr::Union(left, right)
        | RelExpr::Minus(left, right)
        | RelExpr::Intersect(left, right)
        | RelExpr::Matching(left, right)
        | RelExpr::NotMatching(left, right) => rel_has_param(left) || rel_has_param(right),
        RelExpr::Extend { input, items } => {
            rel_has_param(input) || items.iter().any(|(_, scalar)| scalar_has_param(scalar))
        }
        RelExpr::Summarize { input, aggs, .. } => {
            rel_has_param(input)
                || aggs
                    .iter()
                    .any(|agg| agg.arg.as_ref().is_some_and(scalar_has_param))
        }
        RelExpr::Top {
            input, from, to, ..
        } => rel_has_param(input) || scalar_has_param(from) || scalar_has_param(to),
    }
}

fn bool_has_param(expr: &BoolExpr) -> bool {
    match expr {
        BoolExpr::Lit(_) => false,
        BoolExpr::Value(scalar) => scalar_has_param(scalar),
        BoolExpr::Not(inner) => bool_has_param(inner),
        BoolExpr::And(left, right) | BoolExpr::Or(left, right) => {
            bool_has_param(left) || bool_has_param(right)
        }
        BoolExpr::Cmp(left, _, right) | BoolExpr::StartsWith(left, right) => {
            scalar_has_param(left) || scalar_has_param(right)
        }
        BoolExpr::RelCmp(left, _, right) => rel_has_param(left) || rel_has_param(right),
        BoolExpr::Exists(inner) => rel_has_param(inner),
        BoolExpr::Is { scrutinee, .. } => scalar_has_param(scrutinee),
        BoolExpr::Case { scrutinee, arms } => {
            scalar_has_param(scrutinee) || arms.iter().any(arm_has_param)
        }
    }
}

fn scalar_has_param(expr: &ScalarExpr) -> bool {
    match expr {
        ScalarExpr::Attr { .. } | ScalarExpr::Lit(_) => false,
        ScalarExpr::ParamPos(_) | ScalarExpr::ParamNamed(_) => true,
        ScalarExpr::Selector { arg, .. }
        | ScalarExpr::The(arg)
        | ScalarExpr::Unary { expr: arg, .. } => scalar_has_param(arg),
        ScalarExpr::Cast { expr, .. } => scalar_has_param(expr),
        ScalarExpr::Binary { left, right, .. } => scalar_has_param(left) || scalar_has_param(right),
        ScalarExpr::If { cond, then_, else_ } => {
            bool_has_param(cond) || scalar_has_param(then_) || scalar_has_param(else_)
        }
        ScalarExpr::Construct { fields, .. } => {
            fields.iter().any(|(_, scalar)| scalar_has_param(scalar))
        }
        ScalarExpr::Case { scrutinee, arms } => {
            scalar_has_param(scrutinee) || arms.iter().any(arm_has_param)
        }
        ScalarExpr::Tuple(fields) => fields.iter().any(|(_, scalar)| scalar_has_param(scalar)),
        ScalarExpr::Rel(expr) => rel_has_param(expr),
        ScalarExpr::Apply { args, .. } => args.iter().any(scalar_has_param),
    }
}

fn arm_has_param(arm: &CaseArm) -> bool {
    arm.guard
        .as_ref()
        .is_some_and(|guard| bool_has_param(guard))
        || match &arm.body {
            CaseBody::Scalar(scalar) => scalar_has_param(scalar),
            CaseBody::Bool(pred) => bool_has_param(pred),
        }
}

const HELP: &str = "\
Enter Rel statements. End each one with a semicolon.
rels> starts a statement. ...> continues it.
A semicolon inside a string or a comment does not end the statement.
Each statement is its own transaction until .begin.
.help             show this message
.begin            hold later statements in one transaction
.commit           commit that transaction
.rollback         roll it back
.param SCALAR     append one parameter scalar
.params clear     drop the parameter list
.format rel       print relation results as Rel literals
.format csv       print relation results as CSV
.import REL PATH  insert CSV rows into that base relation
.quit             leave the shell
.exit             leave the shell";

#[derive(Clone, Copy, PartialEq, Eq)]
enum After {
    Continue,
    Done,
}

enum End {
    Commit,
    Rollback,
    Leave,
    Stop,
}

enum Step {
    Statement(String),
    Help,
    Quit,
    Begin,
    Commit,
    Rollback,
    Param(String),
    ClearParams,
    Format(OutputFormat),
    Import { relation: String, path: String },
    MetaError(&'static str),
    Eof,
}

struct Console<R, W, E> {
    input: R,
    out: W,
    err: E,
    interactive: bool,
    splitter: Splitter,
    pending: std::collections::VecDeque<String>,
    failed: bool,
    params: Vec<Value>,
    format: OutputFormat,
}

fn run_shell<R, W, E>(
    db: &mut Database,
    input: R,
    out: W,
    err: E,
    interactive: bool,
    param_text: &[String],
    format: OutputFormat,
) -> Result<ExitCode, CliError>
where
    R: BufRead,
    W: Write,
    E: Write,
{
    let params = load_params(db, param_text)?;
    let mut console = Console {
        input,
        out,
        err,
        interactive,
        splitter: Splitter::new(),
        pending: std::collections::VecDeque::new(),
        failed: false,
        params,
        format,
    };
    loop {
        if console.step(db)? == After::Done {
            break;
        }
    }
    Ok(console.exit_code())
}

fn load_params(db: &mut Database, texts: &[String]) -> Result<Vec<Value>, CliError> {
    if texts.is_empty() {
        return Ok(Vec::new());
    }
    db.transaction(|txn| bind_params(txn, texts))
        .map_err(CliError::Db)
}

impl<R: BufRead, W: Write, E: Write> Console<R, W, E> {
    fn exit_code(&self) -> ExitCode {
        if self.failed {
            ExitCode::from(1)
        } else {
            ExitCode::SUCCESS
        }
    }

    fn step(&mut self, db: &mut Database) -> Result<After, CliError> {
        match self.next_step()? {
            Step::Eof | Step::Quit => Ok(After::Done),
            Step::Help => {
                self.help()?;
                Ok(After::Continue)
            }
            Step::Begin => self.open_txn(db),
            Step::Commit | Step::Rollback => self.report("no transaction is open"),
            Step::Param(text) => self.append_param(db, &text),
            Step::ClearParams => {
                self.params.clear();
                Ok(After::Continue)
            }
            Step::Format(format) => {
                self.format = format;
                Ok(After::Continue)
            }
            Step::Import { relation, path } => self.import_db(db, &relation, &path),
            Step::MetaError(message) => self.report(message),
            Step::Statement(src) => self.autocommit(db, &src),
        }
    }

    fn open_txn(&mut self, db: &mut Database) -> Result<After, CliError> {
        let mut txn = db.begin().map_err(CliError::Db)?;
        match self.drive(&mut txn)? {
            End::Commit => match txn.commit() {
                Ok(()) => Ok(After::Continue),
                Err(err) => self.report(&err.to_string()),
            },
            End::Rollback => {
                txn.rollback().map_err(CliError::Db)?;
                Ok(After::Continue)
            }
            End::Leave | End::Stop => {
                txn.rollback().map_err(CliError::Db)?;
                self.notice("rels: rolled back the open transaction")?;
                Ok(After::Done)
            }
        }
    }

    fn drive(&mut self, txn: &mut Txn<'_>) -> Result<End, CliError> {
        loop {
            match self.next_step()? {
                Step::Statement(src) => {
                    let result = execute_with(txn, &src, &self.params);
                    if self.outcome(txn, result)? == After::Done {
                        return Ok(End::Stop);
                    }
                }
                Step::Help => self.help()?,
                Step::Begin => {
                    if self.report("transaction is already open")? == After::Done {
                        return Ok(End::Stop);
                    }
                }
                Step::Commit => return Ok(End::Commit),
                Step::Rollback => return Ok(End::Rollback),
                Step::Quit | Step::Eof => return Ok(End::Leave),
                Step::Param(text) => match eval_scalar(txn, &text) {
                    Ok(value) => self.params.push(value),
                    Err(err) => {
                        if self.report(&err.to_string())? == After::Done {
                            return Ok(End::Stop);
                        }
                    }
                },
                Step::ClearParams => self.params.clear(),
                Step::Format(format) => self.format = format,
                Step::Import { relation, path } => {
                    if self.import_txn(txn, &relation, &path)? == After::Done {
                        return Ok(End::Stop);
                    }
                }
                Step::MetaError(message) => {
                    if self.report(message)? == After::Done {
                        return Ok(End::Stop);
                    }
                }
            }
        }
    }

    fn outcome(
        &mut self,
        txn: &mut Txn<'_>,
        result: Result<Vec<Outcome>, Error>,
    ) -> Result<After, CliError> {
        match result {
            Ok(outcomes) => {
                self.show(txn, outcomes)?;
                Ok(After::Continue)
            }
            Err(err) => self.report(&err.to_string()),
        }
    }

    fn autocommit(&mut self, db: &mut Database, src: &str) -> Result<After, CliError> {
        let result = if self.params.is_empty() {
            db.execute_script(src)
        } else {
            let params = self.params.clone();
            db.transaction(|txn| execute_with(txn, src, &params))
        };
        match result {
            Ok(outcomes) => {
                let mut lines = Vec::new();
                for outcome in outcomes {
                    if let Outcome::Relation(relation) = outcome {
                        lines.push(render_db(db, &relation, self.format)?);
                    }
                }
                self.write_lines(&lines)?;
                Ok(After::Continue)
            }
            Err(err) => self.report(&err.to_string()),
        }
    }

    fn append_param(&mut self, db: &mut Database, text: &str) -> Result<After, CliError> {
        match db.transaction(|txn| eval_scalar(txn, text)) {
            Ok(value) => {
                self.params.push(value);
                Ok(After::Continue)
            }
            Err(err) => self.report(&err.to_string()),
        }
    }

    fn show(&mut self, txn: &mut Txn<'_>, outcomes: Vec<Outcome>) -> Result<(), CliError> {
        let mut lines = Vec::new();
        for outcome in outcomes {
            if let Outcome::Relation(relation) = outcome {
                lines.push(render_txn(txn, &relation, self.format)?);
            }
        }
        self.write_lines(&lines)
    }

    fn write_lines(&mut self, lines: &[String]) -> Result<(), CliError> {
        for line in lines {
            writeln!(self.out, "{line}").map_err(CliError::Io)?;
        }
        self.out.flush().map_err(CliError::Io)?;
        Ok(())
    }

    fn import_db(
        &mut self,
        db: &mut Database,
        relation: &str,
        path: &str,
    ) -> Result<After, CliError> {
        let text = match std::fs::read_to_string(path) {
            Ok(text) => text,
            Err(err) => return self.report(&err.to_string()),
        };
        match db.import_csv(relation, &text) {
            Ok(_) => Ok(After::Continue),
            Err(err) => self.report(&err.to_string()),
        }
    }

    fn import_txn(
        &mut self,
        txn: &mut Txn<'_>,
        relation: &str,
        path: &str,
    ) -> Result<After, CliError> {
        let text = match std::fs::read_to_string(path) {
            Ok(text) => text,
            Err(err) => return self.report(&err.to_string()),
        };
        match txn.import_csv(relation, &text) {
            Ok(_) => Ok(After::Continue),
            Err(err) => self.report(&err.to_string()),
        }
    }

    fn help(&mut self) -> Result<(), CliError> {
        writeln!(self.err, "{HELP}").map_err(CliError::Io)?;
        self.err.flush().map_err(CliError::Io)?;
        Ok(())
    }

    fn notice(&mut self, message: &str) -> Result<(), CliError> {
        writeln!(self.err, "{message}").map_err(CliError::Io)?;
        self.err.flush().map_err(CliError::Io)?;
        Ok(())
    }

    fn report(&mut self, message: &str) -> Result<After, CliError> {
        writeln!(self.err, "rels: {message}").map_err(CliError::Io)?;
        self.err.flush().map_err(CliError::Io)?;
        self.failed = true;
        Ok(if self.interactive {
            After::Continue
        } else {
            After::Done
        })
    }

    fn next_step(&mut self) -> Result<Step, CliError> {
        loop {
            if let Some(statement) = self.pending.pop_front() {
                return Ok(Step::Statement(statement));
            }
            self.prompt()?;
            let mut line = String::new();
            let n = self.input.read_line(&mut line).map_err(CliError::Io)?;
            if n == 0 {
                if let Some(statement) = self.splitter.finish() {
                    return Ok(Step::Statement(statement));
                }
                return Ok(Step::Eof);
            }
            if self.splitter.at_prompt()
                && let Some(step) = meta_command(&line)
            {
                return Ok(step);
            }
            self.pending.extend(self.splitter.push(&line));
        }
    }

    fn prompt(&mut self) -> Result<(), CliError> {
        if !self.interactive {
            return Ok(());
        }
        let text = if self.splitter.at_prompt() && self.pending.is_empty() {
            "rels> "
        } else {
            "...> "
        };
        write!(self.err, "{text}").map_err(CliError::Io)?;
        self.err.flush().map_err(CliError::Io)?;
        Ok(())
    }
}

fn meta_command(line: &str) -> Option<Step> {
    let text = line.trim();
    if let Some(scalar) = param_scalar(text) {
        return Some(Step::Param(scalar));
    }
    if let Some(step) = format_command(text) {
        return Some(step);
    }
    if let Some(step) = import_command(text) {
        return Some(step);
    }
    let bare = without_trailing_semi(text);
    match bare {
        ".help" => Some(Step::Help),
        ".quit" | ".exit" => Some(Step::Quit),
        ".begin" => Some(Step::Begin),
        ".commit" => Some(Step::Commit),
        ".rollback" => Some(Step::Rollback),
        ".params clear" => Some(Step::ClearParams),
        _ => None,
    }
}

fn dot_rest<'a>(text: &'a str, word: &str) -> Option<&'a str> {
    let bare = without_trailing_semi(text);
    let rest = bare.strip_prefix(word)?;
    if rest.is_empty() {
        return Some("");
    }
    if !rest.starts_with(|ch: char| ch.is_whitespace()) {
        return None;
    }
    Some(rest.trim())
}

fn format_command(text: &str) -> Option<Step> {
    let rest = dot_rest(text, ".format")?;
    match rest {
        "rel" => Some(Step::Format(OutputFormat::Rel)),
        "csv" => Some(Step::Format(OutputFormat::Csv)),
        _ => Some(Step::MetaError("format is rel or csv")),
    }
}

fn import_command(text: &str) -> Option<Step> {
    let rest = dot_rest(text, ".import")?;
    let mut parts = rest.splitn(2, char::is_whitespace);
    let relation = parts.next().unwrap_or("").trim();
    let path = parts.next().unwrap_or("").trim();
    if relation.is_empty() || path.is_empty() {
        return Some(Step::MetaError("import needs a relation and a file"));
    }
    Some(Step::Import {
        relation: relation.to_owned(),
        path: path.to_owned(),
    })
}

fn param_scalar(text: &str) -> Option<String> {
    let rest = text.strip_prefix(".param")?;
    if !rest.is_empty() && !rest.starts_with(|ch: char| ch.is_whitespace()) {
        return None;
    }
    Some(without_trailing_semi(rest.trim()).to_owned())
}

fn without_trailing_semi(text: &str) -> &str {
    let trimmed = text.trim_end();
    if trailing_bare_semi(trimmed) {
        trimmed[..trimmed.len() - ';'.len_utf8()].trim()
    } else {
        text.trim()
    }
}

fn trailing_bare_semi(text: &str) -> bool {
    if !text.ends_with(';') {
        return false;
    }
    let mut state = Scan::Normal;
    let mut chars = text.chars().peekable();
    let mut bare = false;
    while let Some(ch) = chars.next() {
        match state {
            Scan::Normal => match ch {
                ';' => bare = chars.peek().is_none(),
                '"' => state = Scan::String,
                '\'' => state = Scan::Quote,
                '-' if chars.peek() == Some(&'-') => {
                    chars.next();
                    state = Scan::Line;
                }
                '/' if chars.peek() == Some(&'*') => {
                    chars.next();
                    state = Scan::Block;
                }
                _ => {}
            },
            Scan::Line => {
                if ch == '\n' {
                    state = Scan::Normal;
                }
            }
            Scan::Block => {
                if ch == '*' && chars.peek() == Some(&'/') {
                    let _ = chars.next();
                    state = Scan::Normal;
                }
            }
            Scan::String => {
                if ch == '\\' {
                    let _ = chars.next();
                } else if ch == '"' {
                    state = Scan::Normal;
                }
            }
            Scan::Quote => {
                if ch == '\'' {
                    state = Scan::Normal;
                }
            }
        }
    }
    bare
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
        session_params(src, interactive, &[])
    }

    fn session_params(src: &str, interactive: bool, params: &[&str]) -> (ExitCode, String, String) {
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
        let owned: Vec<String> = params.iter().map(|text| (*text).to_owned()).collect();
        let mut out = Vec::new();
        let mut err = Vec::new();
        let code = run_shell(
            &mut db,
            Cursor::new(src),
            &mut out,
            &mut err,
            interactive,
            &owned,
            OutputFormat::Rel,
        )
        .expect("shell");
        drop(db);
        (
            code,
            String::from_utf8(out).expect("utf8"),
            String::from_utf8(err).expect("utf8"),
        )
    }

    fn kept(src: &str, interactive: bool) -> (ExitCode, String, String, String) {
        let tmp = Temp::new();
        let path = tmp.0.join("s.rels");
        let mut db = Database::open(
            &path,
            OpenOptions {
                create: true,
                ..OpenOptions::default()
            },
        )
        .expect("create");
        db.execute_script("RELATION R { id INT } { KEY { id } };")
            .expect("setup");
        let mut out = Vec::new();
        let mut err = Vec::new();
        let code = run_shell(
            &mut db,
            Cursor::new(src),
            &mut out,
            &mut err,
            interactive,
            &[],
            OutputFormat::Rel,
        )
        .expect("shell");
        let outcomes = db.execute_script("R;").expect("read");
        let relation = match outcomes.as_slice() {
            [Outcome::Relation(relation)] => relation.clone(),
            other => panic!("read, got {other:?}"),
        };
        let left = db.format_relation(&relation).expect("format");
        drop(db);
        (
            code,
            String::from_utf8(out).expect("utf8"),
            String::from_utf8(err).expect("utf8"),
            left,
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

    #[test]
    fn begin_commit_and_rollback_are_one_transaction() {
        let (code, out, err, left) = kept(
            ".begin\nINSERT R RELATION { TUPLE { id 1 } };\nR;\n.rollback\nR;\n",
            true,
        );
        assert_eq!(code, ExitCode::SUCCESS, "{err}");
        let lines: Vec<_> = out.lines().filter(|line| !line.is_empty()).collect();
        assert_eq!(lines.len(), 2, "{out}");
        assert!(lines[0].contains("TUPLE"), "{out}");
        assert!(!lines[1].contains("TUPLE"), "{out}");
        assert!(!err.contains("rolled back"), "{err}");
        assert!(!left.contains("TUPLE"), "{left}");

        let (code, out, err, left) = kept(
            ".begin\nINSERT R RELATION { TUPLE { id 2 } };\n.commit\nR;\n",
            true,
        );
        assert_eq!(code, ExitCode::SUCCESS, "{err}");
        assert!(out.contains("id 2"), "{out}");
        assert!(left.contains("id 2"), "{left}");

        let (code, out, err, left) = kept(".begin\nINSERT R RELATION { TUPLE { id 3 } };\n", false);
        assert_eq!(code, ExitCode::SUCCESS, "{err}");
        assert!(err.contains("rolled back the open transaction"), "{err}");
        assert!(!out.contains("id 3"), "{out}");
        assert!(!left.contains("TUPLE"), "{left}");
    }

    #[test]
    fn a_failed_statement_inside_a_pipe_rolls_the_transaction_back() {
        let (code, out, err, left) = kept(
            ".begin\nINSERT R RELATION { TUPLE { id 9 } };\nNOPE;\nR;\n",
            false,
        );
        assert_eq!(code, ExitCode::from(1), "{err}");
        assert!(err.contains("rolled back the open transaction"), "{err}");
        assert!(!out.contains("id 9"), "{out}");
        assert!(!left.contains("TUPLE"), "{left}");
    }

    #[test]
    fn commit_without_begin_is_an_error_and_params_can_be_cleared() {
        let (code, _, err) = session(".commit\n", false);
        assert_eq!(code, ExitCode::from(1));
        assert!(err.contains("no transaction is open"), "{err}");

        let (code, out, err) = session(
            ".param 1\nR WHERE id = $1;\n.params clear\nR WHERE id = $1;\n",
            true,
        );
        assert_eq!(code, ExitCode::from(1), "{err}");
        assert!(out.contains("id 1"), "{out}");
        assert!(err.contains("parameter $1 is not bound"), "{err}");
    }

    #[test]
    fn command_line_params_bind_dollar_one() {
        let (code, out, err) = session_params("R WHERE id = $1;\n", false, &["1"]);
        assert_eq!(code, ExitCode::SUCCESS, "{err}");
        assert!(out.contains("id 1"), "{out}");
    }
}
