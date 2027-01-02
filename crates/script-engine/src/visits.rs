//! Direct calls pass their current visit. Inline callbacks close over the
//! lexical visit at creation. Each invocation keeps a local across suspension.
//! The marker only spans dispatch from the last argument to the callee.
use std::collections::{BTreeMap, HashSet};
use std::ops::Range;

use oxc_allocator::Allocator;
use oxc_ast::{AstKind, ast::*};
use oxc_parser::{ParseOptions, Parser};
use oxc_semantic::{NodeId, Semantic, SemanticBuilder};
use oxc_span::{GetSpan, SourceType, Span};
use psychoscript::PositionMap;
use serde_json::Value;

use super::{Event, Point, site};

pub(super) struct Rewrite {
    pub code: String,
    pub positions: PositionMap,
    pub probe: String,
    pub steps: Vec<Step>,
}

pub(super) struct Step {
    id: String,
    at: (u32, u32),
    kind: Kind,
    function: Option<String>,
}

#[derive(Clone, Copy)]
enum Kind {
    Call,
    Function,
    Branch,
    Round,
    Catch,
}

impl Step {
    fn point(&self, visit: &Value, parent: &Value) -> Option<Point<'_>> {
        Some(Point {
            site: self.at,
            step: &self.id,
            visit: visit.as_u64()?,
            parent: parent.as_u64(),
        })
    }
}

// The first wrapper argument is either the usual stack or capture's tuple.
// A marker left by a non-host call is never evidence for a different site.
fn matching<'a>(text: &Value, index: &Value, steps: &'a [Step]) -> Option<&'a Step> {
    let at = site(text.as_str()?)?;
    steps.get(index.as_u64()? as usize).filter(|s| s.at == at)
}

pub(super) fn capture<'a>(stack: &mut Value, steps: &'a [Step]) -> Option<Point<'a>> {
    let Value::Array(tuple) = stack else {
        return None;
    };
    let [text, index, visit, parent] = tuple.as_mut_slice() else {
        return None;
    };
    let point = matching(text, index, steps).and_then(|s| s.point(visit, parent));
    *stack = text.take();
    point
}

// A synchronous observer, also when the first traced call returns a promise.
// This guarantees a visit precedes every entry carrying its ID.
pub(super) fn report(tuple: &[Value], steps: &[Step], notify: &dyn Fn(Event<'_>)) {
    let [stack, index, Value::Array(points)] = tuple else {
        return;
    };
    if matching(stack, index, steps).is_none() {
        return;
    }
    for p in points.iter().rev() {
        let Some(s) = p[0].as_u64().and_then(|i| steps.get(i as usize)) else {
            continue;
        };
        let Some(point) = s.point(&p[1], &p[2]) else {
            continue;
        };
        if let Some(definition) = p[3].as_u64().and_then(|i| steps.get(i as usize)) {
            let Some(via) = p[4].as_str() else { continue };
            notify(Event::Visit {
                point,
                function: definition.function.as_deref(),
                via,
                args: p[5].as_array().map(Vec::as_slice),
            });
        } else {
            notify(match s.kind {
                Kind::Branch => Event::Branch(point),
                Kind::Round => Event::Round(point),
                Kind::Catch => Event::Catch(point),
                _ => continue,
            });
        }
    }
}

// A wrapper around an expression or unbraced statement. At shared boundaries
// close the innermost first, then open the outermost first.
struct Insert {
    at: u32,
    order: i64,
    text: String,
}

struct Plan<'a> {
    prefix: String,
    entry_line: Option<u32>,
    steps: Vec<Step>,
    inserts: Vec<Insert>,
    locals: BTreeMap<u32, usize>,
    functions: HashSet<u32>,
    // Byte offsets in executable code to original one-based UTF-16 locations.
    sites: BTreeMap<u32, (u32, u32)>,
    exports: Vec<(Range<u32>, &'a str)>,
}

pub(super) fn rewrite(code: &str, source: &str, reserved: &[String]) -> Option<Rewrite> {
    let arena = Allocator::default();
    let parsed = Parser::new(&arena, code, SourceType::ts().with_module(true))
        .with_options(ParseOptions {
            allow_return_outside_function: true,
            ..Default::default()
        })
        .parse();
    if !parsed.diagnostics.is_empty() {
        return None;
    }
    let program = parsed.program;
    let built = SemanticBuilder::new_compiler()
        .with_build_nodes(true)
        .build(&program);
    if !built.diagnostics.is_empty() {
        return None;
    }
    let semantic = built.semantic;
    // Compare decoded identifiers, including names written with Unicode
    // escapes. Reserve the entire prefix for locals and boot bindings.
    let mut prefixes = HashSet::new();
    let mut reserve = |name: &str| {
        if let Some((head, _)) = name.split_once('_') {
            prefixes.insert(head.to_owned());
        }
    };
    for name in reserved {
        reserve(name);
    }
    for node in semantic.nodes().iter() {
        let name = match node.kind() {
            AstKind::BindingIdentifier(id) => id.name.as_str(),
            AstKind::IdentifierReference(id) if id.name.as_str() == "require" => return None,
            AstKind::IdentifierReference(id) => id.name.as_str(),
            // No dynamic lookup of the private boot binding.
            AstKind::ImportDeclaration(_)
            | AstKind::TSImportEqualsDeclaration(_)
            | AstKind::ImportExpression(_)
            | AstKind::WithStatement(_) => return None,
            _ => continue,
        };
        reserve(name);
    }
    let head = (0..)
        .map(|n| format!("$v{n}"))
        .find(|head| !prefixes.contains(head))?;
    let prefix = format!("{head}_");

    let exports = if code == source {
        Vec::new()
    } else {
        super::saved::positions(source)?
    };
    let mut plan = Plan {
        prefix,
        entry_line: if exports.is_empty() {
            None
        } else {
            Some(code.rfind('\n')? as u32)
        },
        steps: Vec::new(),
        inserts: Vec::new(),
        locals: BTreeMap::new(),
        functions: HashSet::new(),
        sites: BTreeMap::new(),
        exports,
    };
    for (id, node) in semantic.nodes().iter_enumerated() {
        if let AstKind::CallExpression(call) = node.kind() {
            plan.call(&semantic, id, call);
        }
    }
    if plan.steps.is_empty() {
        return None;
    }
    plan.finish(code, source)
}

// Only a direct identifier with a single immutable definition can pass a
// parent. A callback, alias, method or shadowed reference cannot borrow it.
fn target(semantic: &Semantic<'_>, call: &CallExpression<'_>) -> Option<u32> {
    let Expression::Identifier(id) = &call.callee else {
        return None;
    };
    let scopes = semantic.scoping();
    let symbol = scopes.get_reference(id.reference_id.get()?).symbol_id()?;
    if scopes.symbol_is_mutated(symbol) || scopes.symbol_declarations(symbol).count() != 1 {
        return None;
    }
    match semantic.symbol_declaration(symbol).kind() {
        AstKind::Function(f) if !f.generator => Some(f.span.start),
        AstKind::VariableDeclarator(var) if var.id.is_binding_identifier() => {
            match var.init.as_ref()? {
                Expression::ArrowFunctionExpression(f) => Some(f.span.start),
                Expression::FunctionExpression(f) if !f.generator => Some(f.span.start),
                _ => None,
            }
        }
        _ => None,
    }
}

// Keep only simple parameter values. There is no implicit arguments
// object for arrows, and defaults and destructuring would mislabel lanes.
fn simple_arguments(params: &FormalParameters<'_>) -> Option<String> {
    if params.rest.is_some() || params.items.len() > 32 {
        return None;
    }
    let mut names = Vec::new();
    for p in &params.items {
        if p.initializer.is_some() || !p.pattern.is_binding_identifier() {
            return None;
        }
        names.push(p.pattern.get_binding_identifier()?.name.as_str());
    }
    Some(format!("[{}]", names.join(",")))
}

impl Plan<'_> {
    fn wrap(&mut self, span: Span, prefix: String, suffix: String) {
        self.inserts.push(Insert {
            at: span.start,
            order: i64::from(u32::MAX - span.end),
            text: prefix,
        });
        self.inserts.push(Insert {
            at: span.end,
            order: -1 - i64::from(span.start),
            text: suffix,
        });
    }

    fn step(&mut self, at: u32, kind: Kind) -> usize {
        let index = self.steps.len();
        self.sites.insert(at, (0, 0));
        self.steps.push(Step {
            id: format!("s{index}"),
            at: (at, 0),
            kind,
            function: None,
        });
        index
    }

    fn call(&mut self, semantic: &Semantic<'_>, id: NodeId, call: &CallExpression<'_>) {
        if call.optional {
            return;
        }
        let value = match call.arguments.last() {
            Some(Argument::SpreadElement(_)) => return,
            Some(arg) => arg.span(),
            None if matches!(call.callee, Expression::Identifier(_)) => call.callee.span(),
            None => return,
        };
        let Some(context) = self.context(semantic, id, call.span) else {
            return;
        };
        let index = self.step(call.span.start, Kind::Call);
        let target = target(semantic, call).map_or_else(|| "null".into(), |n| n.to_string());
        // The appended entry call is not a call site in the file.
        let step = if self
            .entry_line
            .is_some_and(|offset| call.span.start > offset)
        {
            "null".to_owned()
        } else {
            index.to_string()
        };
        self.wrap(
            value,
            format!("{}probe.mark(", self.prefix),
            format!(",{context},{step},{target})"),
        );
    }

    fn context(
        &mut self,
        semantic: &Semantic<'_>,
        id: NodeId,
        span_of_use: Span,
    ) -> Option<String> {
        let mut controls = Vec::new();
        let mut context = format!("{}probe.root", self.prefix);
        for ancestor in semantic.nodes().ancestor_kinds(id) {
            let body = match ancestor {
                AstKind::Function(_) | AstKind::ArrowFunctionExpression(_) => {
                    context = self.function(semantic, ancestor)?;
                    break;
                }
                AstKind::Class(_)
                | AstKind::FormalParameters(_)
                | AstKind::SwitchStatement(_)
                | AstKind::ChainExpression(_) => return None,
                AstKind::IfStatement(s) => {
                    for arm in [Some(&s.consequent), s.alternate.as_ref()]
                        .into_iter()
                        .flatten()
                    {
                        if arm.span().contains_inclusive(span_of_use) {
                            controls.push((
                                arm.span(),
                                matches!(arm, Statement::BlockStatement(_)),
                                Kind::Branch,
                                arm.span().start,
                            ));
                        }
                    }
                    continue;
                }
                AstKind::CatchClause(c) => {
                    if c.body.span.contains_inclusive(span_of_use) {
                        controls.push((c.body.span, true, Kind::Catch, c.span.start));
                    }
                    continue;
                }
                AstKind::ForStatement(s) => (&s.body, s.span.start),
                AstKind::ForOfStatement(s) => (&s.body, s.span.start),
                AstKind::ForInStatement(s) => (&s.body, s.span.start),
                AstKind::WhileStatement(s) => (&s.body, s.span.start),
                AstKind::DoWhileStatement(s) => (&s.body, s.span.start),
                _ => continue,
            };
            if !body.0.span().contains_inclusive(span_of_use) {
                return None;
            }
            controls.push((
                body.0.span(),
                matches!(body.0, Statement::BlockStatement(_)),
                Kind::Round,
                body.1,
            ));
        }
        let probe = format!("{}probe", self.prefix);
        for (span, block, kind, at) in controls.into_iter().rev() {
            let index = if let Some(index) = self.locals.get(&span.start) {
                *index
            } else {
                let index = self.step(at, kind);
                self.locals.insert(span.start, index);
                let local = format!("let {}c{index};", self.prefix);
                if block {
                    self.inserts.push(Insert {
                        at: span.start + 1,
                        order: 0,
                        text: local,
                    });
                } else {
                    self.wrap(span, format!("{{{local}"), "}".into());
                }
                index
            };
            let round = matches!(kind, Kind::Round);
            context = format!(
                "({}c{index} ||= {probe}.control({context},{index},{round}))",
                self.prefix
            );
        }
        Some(context)
    }

    // Only inline expressions close over their creating context. A function
    // stored in a binding must be entered via a statically matched call.
    fn function<'a>(&mut self, semantic: &Semantic<'a>, node: AstKind<'a>) -> Option<String> {
        let span = node.span();
        let start = span.start;
        let local = format!("{}f{start}", self.prefix);
        if self.functions.contains(&start) {
            return Some(local);
        }
        let (params, body, mut name, expression) = match node {
            AstKind::Function(f) if !f.generator => (
                f.params.as_ref(),
                Some(f.body.as_deref()?),
                f.id.as_ref().map(|id| id.name.as_str()),
                f.is_expression(),
            ),
            AstKind::ArrowFunctionExpression(f) => (
                f.params.as_ref(),
                match &f.body {
                    ArrowFunctionBody::FunctionBody(block) => Some(block.as_ref()),
                    _ => None,
                },
                None,
                true,
            ),
            _ => return None,
        };
        let owner = semantic
            .nodes()
            .ancestor_kinds(node.node_id())
            .find(|parent| {
                !matches!(
                    parent,
                    AstKind::ParenthesizedExpression(_)
                        | AstKind::TSAsExpression(_)
                        | AstKind::TSSatisfiesExpression(_)
                        | AstKind::TSNonNullExpression(_)
                )
            })?;
        let mut inline = expression;
        match owner {
            AstKind::VariableDeclarator(var) => {
                inline = false;
                if let Some(id) = var.id.get_binding_identifier()
                    && !self
                        .exports
                        .iter()
                        .any(|(range, _)| range.contains(&id.span.start))
                {
                    name = name.or(Some(id.name.as_str()));
                }
            }
            AstKind::AssignmentExpression(_) | AstKind::MethodDefinition(_) => inline = false,
            AstKind::ObjectProperty(p) if p.method || p.kind != PropertyKind::Init => return None,
            _ => {}
        }
        let created = if inline {
            self.context(semantic, node.node_id(), span)?
        } else {
            "null".into()
        };
        self.functions.insert(start);
        let definition = self.step(start, Kind::Function);
        self.steps[definition].function = name.map(str::to_owned);
        let args = simple_arguments(params).unwrap_or_else(|| "null".into());
        let enter = format!(
            "const {local}={}probe.enter({start},{created},{definition},{args});",
            self.prefix
        );
        if let Some(body) = body {
            let at = body
                .directives
                .last()
                .map_or(body.span.start + 1, |d| d.span.end);
            self.inserts.push(Insert {
                at,
                order: 0,
                text: format!(";{enter}"),
            });
        } else if let AstKind::ArrowFunctionExpression(f) = node {
            self.wrap(f.body.span(), format!("{{{enter}return ("), ");}".into());
        }
        Some(local)
    }

    fn finish(mut self, code: &str, source: &str) -> Option<Rewrite> {
        // Calculate original positions in a single pass, including the
        // variable-length prefix and terminator of a saved default export.
        let mut original = 0;
        let (mut line, mut column) = (1, 1);
        for (&offset, site) in &mut self.sites {
            let mut end = offset as usize;
            for (range, written) in &self.exports {
                if range.end <= offset {
                    end = end + written.len() - range.len();
                }
            }
            // The final synthetic __main call has no written position.
            let end = end.min(source.len());
            for ch in source.get(original..end)?.chars() {
                if ch == '\n' {
                    line += 1;
                    column = 1;
                } else {
                    column += ch.len_utf16() as u32;
                }
            }
            *site = (line, column);
            original = end;
        }
        for step in &mut self.steps {
            step.at = self.sites[&step.at.0];
        }

        self.inserts.sort_by_key(|i| (i.at, i.order));
        let mut lowered = String::new();
        let mut edits = Vec::new();
        let mut last = 0;
        let mut exports = self.exports.into_iter().peekable();
        for insert in self.inserts {
            let shift = lowered.len() as u32 - last;
            while let Some((range, _)) = exports.peek()
                && range.end <= insert.at
            {
                let (range, written) = exports.next()?;
                edits.push((range.start + shift..range.end + shift, written));
            }
            lowered.push_str(&code[last as usize..insert.at as usize]);
            last = insert.at;
            let at = lowered.len() as u32;
            lowered.push_str(&insert.text);
            edits.push((at..lowered.len() as u32, ""));
        }
        lowered.push_str(&code[last as usize..]);
        if lowered.len() > psychoscript::DEFAULT_MAX_SOURCE_BYTES {
            return None;
        }
        let positions = PositionMap::new(&lowered, edits, []);
        Some(Rewrite {
            code: lowered,
            positions,
            probe: format!("{}probe", self.prefix),
            steps: self.steps,
        })
    }
}
