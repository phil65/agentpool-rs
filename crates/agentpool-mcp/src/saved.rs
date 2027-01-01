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
use psychoscript::{CompileOptions, Runtime};
use rmcp::handler::server::common::schema_for_type;
use rmcp::model::{Tool, ToolAnnotations};
use serde::Deserialize;
use serde_json::{Map, Value, json};

pub const LIST: &str = "scripts";

#[derive(Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct List {
    /// Absolute folder to look in for .agents/scripts. Without it, your current folder.
    cwd: Option<PathBuf>,
}

pub fn tool() -> Tool {
    Tool::new(
        LIST,
        "List saved programs for `run_script` with their paths, options and defaults. \
         Files in .agents/scripts in `cwd` win over the user's scripts. \
         Read a program before running it in an unfamiliar repo.",
        schema_for_type::<List>(),
    )
    .with_annotations(ToolAnnotations::new().read_only(true))
}

struct File {
    folder: &'static str,
    path: PathBuf,
}

// Resolve from directory entries only. A caller's name never becomes a path.
fn files(user: PathBuf, cwd: Option<PathBuf>) -> Result<BTreeMap<String, File>> {
    let mut folders = vec![("user", user)];
    if let Some(cwd) = cwd {
        ensure!(cwd.is_absolute(), "Give an absolute path for `cwd`.");
        folders.push(("repo", cwd.join(".agents/scripts")));
    }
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

pub async fn list(user: PathBuf, cwd: Option<PathBuf>, request: List) -> Result<String> {
    tokio::task::spawn_blocking(move || {
        let mut programs = Vec::new();
        for (name, file) in files(user, request.cwd.or(cwd))? {
            let mut item = json!({"name":name,"folder":file.folder,"path":file.path});
            match inspect(&file.path) {
                Ok(program) => {
                    item["about"] = json!(program.about);
                    item["options"] = Value::Object(program.options);
                }
                Err(error) => item["error"] = json!(format!("{error:#}")),
            }
            programs.push(item);
        }
        Ok(json!({"scripts":programs}).to_string())
    })
    .await?
}

pub async fn load(
    user: PathBuf,
    cwd: Option<PathBuf>,
    name: String,
    args: Option<Value>,
) -> Result<(String, Value)> {
    tokio::task::spawn_blocking(move || {
        let files = files(user, cwd)?;
        let file = files.get(&name).with_context(|| {
            format!("No saved program `{name}`. Use `scripts` to see the names in this folder.")
        })?;
        let program =
            read(&file.path).with_context(|| format!("Cannot open {}", file.path.display()))?;
        let args = program.arguments(args.unwrap_or_else(|| json!({})))?;
        Ok((program.code, args))
    })
    .await?
}

struct Program {
    about: String,
    options: Map<String, Value>,
    code: String,
}

fn inspect(path: &Path) -> Result<Program> {
    let program = read(path)?;
    Runtime::make()
        .compile_with(&program.code, &CompileOptions::new().typescript(true))
        .map_err(|error| anyhow!("{}", error.message_lossy()))?;
    program.arguments(json!({}))?;
    Ok(program)
}

impl Program {
    fn arguments(&self, args: Value) -> Result<Value> {
        let Value::Object(mut args) = args else {
            bail!("Give `args` as an object with the options from `scripts`.")
        };
        for name in args.keys() {
            if !self.options.contains_key(name) {
                let allowed = self.options.keys().cloned().collect::<Vec<_>>().join(", ");
                if allowed.is_empty() {
                    bail!(
                        "Unknown option `{name}`. This program takes no options. Leave out `args`."
                    )
                }
                bail!("Unknown option `{name}`. Choose from {allowed}.");
            }
        }
        for (name, schema) in &self.options {
            let default = schema
                .get("default")
                .with_context(|| format!("Give option `{name}` a default."))?;
            let validator = jsonschema::validator_for(schema)
                .map_err(|e| anyhow!("Fix the schema for option `{name}`: {e}"))?;
            let check = |value: &Value| {
                validator
                    .validate(value)
                    .map_err(|e| anyhow!("Option `{name}`: {e}. Use {schema}."))
            };
            check(default)?;
            if let Some(value) = args.get(name) {
                check(value)?
            } else {
                args.insert(name.clone(), default.clone());
            }
        }
        Ok(Value::Object(args))
    }
}

// Psychoscript rejects ESM exports. Rewrite only the parsed declaration prefixes,
// leaving line numbers, comments in functions and strings containing "export" alone.
fn read(path: &Path) -> Result<Program> {
    // Check the engine's own source limit before allocating a syntax tree.
    ensure!(
        path.metadata()?.len() <= psychoscript::DEFAULT_MAX_SOURCE_BYTES as u64,
        "The program is too large. Keep it under {} bytes.",
        psychoscript::DEFAULT_MAX_SOURCE_BYTES
    );
    let source = std::fs::read_to_string(path)?;
    let arena = Allocator::default();
    let parsed = Parser::new(&arena, &source, SourceType::ts()).parse();
    if let Some(diagnostic) = parsed.diagnostics.first() {
        bail!("Syntax error: {diagnostic}")
    }
    let mut code = source.clone();
    let mut about = String::new();
    let mut options = Map::new();
    let mut found = false;
    for statement in parsed.program.body.iter().rev() {
        match statement {
            Statement::ExportDeclaration(export) => {
                let Declaration::VariableDeclaration(vars) = &export.declaration else {
                    bail!("Use `export const` for meta and options.")
                };
                ensure!(
                    vars.kind == VariableDeclarationKind::Const,
                    "Use `export const` for meta and options."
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
                                .to_owned()
                        }
                        "options" => {
                            options = serde_json::from_value(value)
                                .context("Give `options` as an object.")?
                        }
                        _ => bail!(
                            "Unknown export `{name}`. Export only meta, options and the default function."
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
                    &format!("const __main = {}", "\n".repeat(lines)),
                );
            }
            _ => {}
        }
    }
    ensure!(
        found,
        "Give the program an `export default function(args)`."
    );
    code.push_str("\n;return await __main(args, undefined, args);");
    Ok(Program {
        about,
        options,
        code,
    })
}

/// Only data literals are safe to inspect while listing an untrusted repository.
fn literal(expr: &Expression<'_>) -> Result<Value> {
    let plain = "Use plain data in meta and options.";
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
        Expression::NumericLiteral(n) => crate::models::number(n.value),
        Expression::UnaryExpression(u) if u.operator.as_str() == "-" => {
            let Expression::NumericLiteral(n) = &u.argument else {
                bail!(plain)
            };
            crate::models::number(-n.value)
        }
        Expression::BooleanLiteral(b) => json!(b.value),
        Expression::NullLiteral(_) => Value::Null,
        _ => bail!(plain),
    })
}
