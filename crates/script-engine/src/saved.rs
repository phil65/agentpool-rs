//! Saved programs. Read the declarations without running any code from the repository.
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use anyhow::{Context as _, Result, anyhow, bail, ensure};
use oxc_allocator::Allocator;
use oxc_ast::ast::{
    Declaration, ExportDefaultDeclarationKind, Expression, ObjectPropertyKind, Statement,
    VariableDeclarationKind,
};
use oxc_parser::Parser;
use oxc_span::{GetSpan as _, SourceType};
use psychoscript::{CompileOptions, Compiled, DiagnosticKind, Limits, ProgramOptions, Runtime};
use serde_json::{Map, Value, json};

/// A file found in a folder labelled by the caller.
pub struct File<'a> {
    pub folder: &'a str,
    pub path: PathBuf,
}

/// Supply a distinct label per folder. Later folders win, then TypeScript within a folder.
/// Resolve names only from directory entries.
pub fn files<'a>(
    folders: impl IntoIterator<Item = (&'a str, PathBuf)>,
) -> Result<BTreeMap<String, File<'a>>> {
    let mut files = BTreeMap::<String, File>::new();
    for (folder, dir) in folders {
        let entries = match std::fs::read_dir(&dir) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            result => result.with_context(|| format!("Cannot list {}", dir.display()))?,
        };
        for entry in entries {
            let path = entry?.path();
            let Some("ts" | "js") = path.extension().and_then(|s| s.to_str()) else {
                continue;
            };
            let Some(name) = path.file_stem().and_then(|s| s.to_str()) else {
                continue;
            };
            if !path.is_file() {
                continue;
            }
            // Within a folder TypeScript wins, independent of directory order.
            if let Some(old) = files.get(name)
                && old.folder == folder
                && old.path.extension().is_some_and(|s| s == "ts")
            {
                continue;
            }
            files.insert(name.to_owned(), File { folder, path });
        }
    }
    Ok(files)
}

pub type Fields = Map<String, Value>;

/// Declarations and runnable source with the original line numbers.
pub struct Program {
    pub about: String,
    /// Triggers named by the file. The host decides which ones it supports.
    pub on: Vec<String>,
    pub input: Option<Fields>,
    pub options: Fields,
    pub gives: Option<Fields>,
    /// The file as written, before adapting its exports for execution.
    pub source: String,
    pub code: String,
}

/// Also compile and validate declarations for listing, without supplying inputs.
pub fn inspect(path: &Path) -> Result<Program> {
    let program = read(path)?;
    Runtime::make()
        .compile_with(&program.code, &CompileOptions::new().typescript(true))
        .map_err(|error| anyhow!("{}", error.message_lossy()))?;
    check(&program.options, None, "option")?;
    if let Some(fields) = &program.input {
        check(fields, None, "input")?;
    }
    Ok(program)
}

/// Listing checks schemas and defaults without requiring a caller's input.
fn check(fields: &Fields, supplied: Option<&Value>, kind: &str) -> Result<()> {
    for (name, schema) in fields {
        ensure!(schema.is_object(), "Give {kind} `{name}` a schema.");
        let validator = jsonschema::validator_for(schema)
            .map_err(|e| anyhow!("Fix the schema for {kind} `{name}`: {e}"))?;
        let default = schema.get("default");
        for value in default
            .into_iter()
            .chain(supplied.and_then(|v| v.get(name)))
        {
            validator
                .validate(value)
                .map_err(|e| anyhow!("Invalid {kind} `{name}`: {e}. Use {schema}."))?;
        }
    }
    Ok(())
}

pub fn required(field: &Value) -> bool {
    field.get("default").is_none() && field["optional"] != true
}

impl Program {
    /// Split the caller's object into the program's `args` and `set`, filling defaults.
    pub fn arguments(&self, mut args: Fields) -> Result<(Value, Value)> {
        for name in args.keys() {
            if !self.options.contains_key(name)
                && !self
                    .input
                    .as_ref()
                    .is_some_and(|fields| fields.contains_key(name))
            {
                let allowed = self
                    .input
                    .iter()
                    .flat_map(|fields| fields.keys())
                    .chain(self.options.keys())
                    .cloned()
                    .collect::<Vec<_>>()
                    .join(", ");
                if allowed.is_empty() {
                    bail!(
                        "Unknown argument `{name}`. This program takes no arguments. Leave out `args`."
                    )
                }
                bail!("Unknown argument `{name}`. Choose from {allowed}.");
            }
        }
        let set = self.settings(&mut args)?;
        let input = match &self.input {
            Some(fields) => {
                let input = inputs(fields, args, "")?;
                check(fields, Some(&input), "input")?;
                input
            }
            // Before input declarations, programs got the options in both positions.
            None => set.clone(),
        };
        Ok((input, set))
    }

    /// The host supplies the whole input, and only the option defaults are needed.
    pub fn defaults(&self) -> Result<Value> {
        self.settings(&mut Fields::new())
    }

    fn settings(&self, args: &mut Fields) -> Result<Value> {
        let mut set = Fields::new();
        for (name, schema) in &self.options {
            let value = args
                .remove(name)
                .unwrap_or_else(|| schema["default"].clone());
            set.insert(name.clone(), value);
        }
        let set = Value::Object(set);
        check(&self.options, Some(&set), "option")?;
        Ok(set)
    }
}

/// Apply the same missing-field rules to object properties inside the input.
/// Only declared names pass through an object with a properties map.
fn inputs(fields: &Fields, mut args: Fields, prefix: &str) -> Result<Value> {
    let mut result = Fields::new();
    for (name, schema) in fields {
        let path = format!("{prefix}{name}");
        let Some(value) = args
            .remove(name)
            .filter(|v| !v.is_null())
            .or_else(|| schema.get("default").cloned())
        else {
            ensure!(
                !required(schema),
                "Missing input `{path}`. Give it in `args` using {schema}."
            );
            continue;
        };
        result.insert(name.clone(), fill(value, schema, &path)?);
    }
    Ok(Value::Object(result))
}

fn fill(value: Value, schema: &Value, path: &str) -> Result<Value> {
    match (value, schema["properties"].as_object(), schema.get("items")) {
        (Value::Object(values), Some(fields), _) => inputs(fields, values, &format!("{path}.")),
        (Value::Array(values), _, Some(items)) => values
            .into_iter()
            .enumerate()
            .map(|(i, v)| fill(v, items, &format!("{path}[{i}]")))
            .collect(),
        (value, _, _) => Ok(value),
    }
}

// Keep the replacement prefix the same width even if the program uses
// our usual entry name, including as a free or escaped identifier.
fn entry_name(program: &oxc_ast::ast::Program<'_>) -> String {
    if !program.source_text.contains("__main") && !program.source_text.contains("\\u") {
        return "__main".into();
    }
    let built = oxc_semantic::SemanticBuilder::new().build(program);
    let scopes = built.semantic.scoping();
    let names = scopes
        .symbol_names()
        .chain(
            scopes
                .root_unresolved_references()
                .keys()
                .map(|id| id.as_str()),
        )
        .collect::<std::collections::HashSet<_>>();
    // Each distinct six-byte name needs at least six bytes of a 256 KiB file.
    (0..)
        .map(|i| format!("$m{i:04x}"))
        .find(|name| !names.contains(name.as_str()))
        .expect("a fresh entry name")
}

// Psychoscript rejects ESM exports. Rewrite only the parsed declaration prefixes,
// leaving line numbers, comments in functions and strings containing "export" alone.
pub fn read(path: &Path) -> Result<Program> {
    // Check the engine's own source limit before allocating a syntax tree.
    ensure!(
        path.metadata()?.len() <= psychoscript::DEFAULT_MAX_SOURCE_BYTES as u64,
        "The program is too large. Keep it under {} bytes.",
        psychoscript::DEFAULT_MAX_SOURCE_BYTES
    );
    read_source(std::fs::read_to_string(path)?)
}

/// Parse an already-loaded saved program source without touching disk.
pub fn read_source(source: String) -> Result<Program> {
    ensure!(
        source.len() <= psychoscript::DEFAULT_MAX_SOURCE_BYTES,
        "The program is too large. Keep it under {} bytes.",
        psychoscript::DEFAULT_MAX_SOURCE_BYTES
    );
    parse(source, None)
}

/// A short, repeatable decision. Each call gets a fresh VM with just the input
/// and option defaults, without the host's functions or prelude.
pub struct Decision {
    runtime: Runtime,
    compiled: Compiled,
    set: Value,
}

impl Decision {
    pub fn compile(source: String) -> Result<Self> {
        ensure!(
            source.len() <= psychoscript::DEFAULT_MAX_SOURCE_BYTES,
            "The program is too large. Keep it under {} bytes.",
            psychoscript::DEFAULT_MAX_SOURCE_BYTES
        );
        let program = parse(source, Some("args, set"))?;
        let set = program.defaults()?;
        let runtime = Runtime::make().limits(Limits {
            timeout_ms: Some(100),
            max_heap_bytes: Some(16 << 20),
            max_result_bytes: Some(64 << 10),
            ..Limits::default()
        });
        let compiled = runtime
            .compile_with(&program.code, &CompileOptions::new().typescript(true))
            .map_err(|error| anyhow!("{}", error.message_lossy()))?;
        Ok(Self {
            runtime,
            compiled,
            set,
        })
    }

    pub fn run(&self, input: Value) -> Result<Value> {
        let options = ProgramOptions::new()
            .typescript(true)
            .bindings(vec![("args", input), ("set", self.set.clone())]);
        let outcome = self
            .runtime
            .program(&self.compiled, &options)
            .run()
            .map_err(|_| anyhow!("The program was interrupted."))?;
        outcome.json().map_err(|error| match error.kind {
            DiagnosticKind::TimeoutExceeded => anyhow!("The program timed out (limit: 100 ms)."),
            DiagnosticKind::MemoryLimitExceeded => {
                anyhow!("The program used too much memory (limit: 16 MB).")
            }
            DiagnosticKind::ResultLimitExceeded => {
                anyhow!("The program returned too much data (limit: 64 KB).")
            }
            _ => anyhow!("{}", error.message_lossy()),
        })
    }
}

fn parse(source: String, arguments: Option<&str>) -> Result<Program> {
    let arena = Allocator::default();
    let parsed = Parser::new(&arena, &source, SourceType::ts()).parse();
    if let Some(diagnostic) = parsed.diagnostics.first() {
        bail!("Syntax error: {diagnostic}")
    }
    let entry = entry_name(&parsed.program);
    let mut code = source.clone();
    let mut about = String::new();
    let mut on = Vec::new();
    let mut options = Fields::new();
    let mut input = None;
    let mut gives = None;
    let mut found = false;
    for statement in parsed.program.body.iter().rev() {
        match statement {
            Statement::ExportDeclaration(export) => {
                let Declaration::VariableDeclaration(vars) = &export.declaration else {
                    bail!("Use `export const` for meta, input, options and gives.")
                };
                ensure!(
                    vars.kind == VariableDeclarationKind::Const,
                    "Use `export const` for meta, input, options and gives."
                );
                for var in &vars.declarations {
                    let name = var
                        .id
                        .get_binding_identifier()
                        .context("Give the exported constant a name.")?
                        .name
                        .as_str();
                    let value = literal(
                        var.init
                            .as_ref()
                            .context("Give the exported constant a value.")?,
                    )?;
                    match name {
                        "meta" => {
                            about = value["about"]
                                .as_str()
                                .context("Give `meta.about` as text.")?
                                .to_owned();
                            on = match value.get("on") {
                                None => Vec::new(),
                                Some(Value::String(name)) => vec![name.clone()],
                                Some(names) => serde_json::from_value(names.clone())
                                    .context("Give `meta.on` as a string or a list of strings.")?,
                            };
                        }
                        "input" => {
                            input = Some(
                                serde_json::from_value::<Fields>(value)
                                    .context("Give `input` as an object.")?,
                            )
                        }
                        "gives" => {
                            gives = Some(
                                serde_json::from_value::<Fields>(value)
                                    .context("Give `gives` as an object.")?,
                            )
                        }
                        "options" => {
                            options = serde_json::from_value(value)
                                .context("Give `options` as an object.")?
                        }
                        _ => bail!(
                            "Unknown export `{name}`. Export only meta, input, options, gives and the default function."
                        ),
                    }
                }
                code.replace_range(
                    export.span.start as usize..export.span.start as usize + 6,
                    "      ",
                );
            }
            Statement::ExportDefaultDeclaration(export) => {
                ensure!(
                    !found
                        && matches!(
                            export.declaration,
                            ExportDefaultDeclarationKind::FunctionDeclaration(_)
                                | ExportDefaultDeclarationKind::ArrowFunctionExpression(_)
                        ),
                    "Use one `export default function`."
                );
                found = true;
                let start = export.span.start as usize;
                let end = export.declaration.span().start as usize;
                let lines = source[start..end].matches('\n').count();
                code.insert(export.span.end as usize, ';');
                code.replace_range(
                    start..end,
                    &format!("const {entry} = {}", "\n".repeat(lines)),
                );
            }
            _ => {}
        }
    }
    ensure!(
        found,
        "Give the program an `export default function(args)`."
    );
    if let Some(fields) = &input {
        for name in fields.keys() {
            ensure!(
                !options.contains_key(name),
                "Declare `{name}` in either `input` or `options`. It occurs in both."
            );
        }
    }
    for (name, schema) in &options {
        ensure!(
            schema.get("default").is_some(),
            "Give option `{name}` a default or declare it in `input`."
        );
    }
    let arguments = arguments.unwrap_or_else(|| {
        if on.iter().any(|trigger| trigger == "queue") {
            "args, set"
        } else {
            "args, undefined, set"
        }
    });
    code.push_str(&format!("\n;return await {entry}({arguments});"));
    Ok(Program {
        about,
        on,
        input,
        options,
        gives,
        source,
        code,
    })
}

/// Only data literals are safe to inspect while listing an untrusted repository.
fn literal(expr: &Expression<'_>) -> Result<Value> {
    let plain = "Use plain data in meta, input, options and gives.";
    Ok(match expr.get_inner_expression() {
        Expression::ObjectExpression(object) => {
            let mut fields = Map::new();
            for prop in &object.properties {
                let ObjectPropertyKind::ObjectProperty(prop) = prop else {
                    bail!(plain)
                };
                let name = prop.key.static_name().context(plain)?;
                fields.insert(name.as_str().context(plain)?.into(), literal(&prop.value)?);
            }
            Value::Object(fields)
        }
        Expression::ArrayExpression(array) => Value::Array(
            array
                .elements
                .iter()
                .map(|item| literal(item.as_expression().context(plain)?))
                .collect::<Result<_>>()?,
        ),
        Expression::StringLiteral(s) => json!(s.value.as_str().context(plain)?),
        Expression::NumericLiteral(n) => number(n.value),
        Expression::UnaryExpression(u) if u.operator.as_str() == "-" => {
            let Expression::NumericLiteral(n) = &u.argument else {
                bail!(plain)
            };
            number(-n.value)
        }
        Expression::BooleanLiteral(b) => json!(b.value),
        Expression::NullLiteral(_) => Value::Null,
        _ => bail!(plain),
    })
}

// Keep whole numeric literals as integers in schemas and defaults.
fn number(number: f64) -> Value {
    if number.fract() == 0.0 {
        json!(number as i64)
    } else {
        json!(number)
    }
}

/// The two edits in `read` that can change columns, in executable byte offsets.
pub(crate) fn positions(source: &str) -> Option<Vec<(std::ops::Range<u32>, &str)>> {
    let arena = Allocator::default();
    let parsed = Parser::new(&arena, source, SourceType::ts()).parse();
    parsed.program.body.iter().find_map(|statement| {
        let Statement::ExportDefaultDeclaration(export) = statement else {
            return None;
        };
        let start = export.span.start;
        let end = export.declaration.span().start;
        let written = &source[start as usize..end as usize];
        let lowered = start + "const __main = ".len() as u32 + written.matches('\n').count() as u32;
        let semicolon = export.span.end - end + lowered;
        Some(vec![
            (start..lowered, written),
            (semicolon..semicolon + 1, ""),
        ])
    })
}
