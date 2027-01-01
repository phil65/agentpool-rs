//! What is entered in the fields, and the value it makes.

use std::collections::HashSet;
use std::fmt;
use std::sync::Arc;

use jsonschema::error::ValidationErrorKind;
use serde_json::{Map, Value};

use crate::check;
use crate::schema::{Field, Kind, shown};

/// The text of a field while it is edited: a `String`, or Rune's `TextEdit` with the feature `rune`.
pub trait Edit {
    fn new(text: String) -> Self;
    fn text(&self) -> &str;
}

impl Edit for String {
    fn new(text: String) -> Self {
        text
    }

    fn text(&self) -> &str {
        self
    }
}

/// Names one field of a form for as long as it exists, also when rows before it are removed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Id(usize);

impl fmt::Display for Id {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

/// What is entered in one [`Field`].
#[derive(Debug, Clone)]
pub struct Node<T = String> {
    id: Id,
    /// What was there at the start: the host's value, else the default.
    given: Option<Value>,
    touched: bool,
    input: Input<T>,
}

#[derive(Debug, Clone)]
pub enum Input<T = String> {
    /// Text, integer, number or JSON.
    Text(T),
    /// `None` until it is switched or if nothing was given.
    Switch(Option<bool>),
    /// Indexes of the chosen options, in the order they were picked.
    Picked(Vec<usize>),
    /// One for each field of the group.
    Group(Vec<Node<T>>),
    List(Vec<Node<T>>),
}

/// Why a form is not valid yet.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Problem {
    /// JSON Pointer to the field, empty for the whole value.
    pub path: String,
    pub label: String,
    pub message: String,
}

/// The state of a form that the host keeps.
#[derive(Debug, Clone)]
pub struct Form<T = String> {
    root: Field,
    node: Node<T>,
    next_id: usize,
    changed: bool,
    /// Text is edited through a borrow. Keep its previous contents until the host looks or
    /// another field is edited, so moving the caret alone does not count as a change.
    editing: Option<(Id, String)>,
    submitted: bool,
    /// Checks what no field checks itself (`pattern`, `uniqueItems`, the schema of a JSON field).
    /// `None` if the schema is not valid or refers to other documents.
    validator: Option<Arc<jsonschema::Validator>>,
}

impl<T: Edit> Form<T> {
    /// An empty form with the defaults of the schema.
    pub fn new(schema: &Value) -> Self {
        Self::start(schema, None)
    }

    /// A form to edit a value. What the value lacks starts with its default, and properties that
    /// the schema does not declare are kept.
    pub fn with_value(schema: &Value, value: &Value) -> Self {
        Self::start(schema, Some(value))
    }

    fn start(schema: &Value, value: Option<&Value>) -> Self {
        let root = Field::from_schema(schema);
        let validator = jsonschema::validator_for(schema).ok().map(Arc::new);
        Self::build(root, value, validator)
    }

    /// A form for fields that do not come from a JSON Schema. Its value is an object.
    pub fn from_fields(fields: Vec<Field>) -> Self {
        Self::group(fields, None)
    }

    /// Like [`Form::from_fields`], starting with an object to edit as in [`Form::with_value`].
    pub fn from_fields_with_value(fields: Vec<Field>, value: &Value) -> Self {
        Self::group(fields, Some(value))
    }

    fn group(fields: Vec<Field>, value: Option<&Value>) -> Self {
        let root = Field {
            name: String::new(),
            label: String::new(),
            description: None,
            required: true,
            nullable: false,
            default: None,
            kind: Kind::Group { fields },
        };
        Self::build(root, value, None)
    }

    fn build(
        root: Field,
        value: Option<&Value>,
        validator: Option<Arc<jsonschema::Validator>>,
    ) -> Self {
        let mut next_id = 0;
        let node = Node::new(&root, value, &mut next_id);
        Self {
            root,
            node,
            next_id,
            changed: false,
            editing: None,
            submitted: false,
            validator,
        }
    }

    /// The fields, and what is entered in them.
    pub fn root(&self) -> (&Field, &Node<T>) {
        (&self.root, &self.node)
    }

    /// The value as far as it is entered, and what is wrong or missing. It is valid if nothing is.
    /// Invalid rows use `null` in the partial value so later rows keep their indexes.
    /// Problems also come for fields nobody has touched yet: see [`Form::shown`].
    pub fn check(&self) -> (Value, Vec<Problem>) {
        let mut problems = Vec::new();
        let value = self
            .node
            .read(&self.root, &self.root.label, "", &mut problems);
        let value = value.unwrap_or_default();
        if let Some(validator) = &self.validator {
            let field_paths: HashSet<_> = problems.iter().map(|p| p.path.as_str()).collect();
            let mut schema_problems = Vec::new();
            for error in validator.iter_errors(&value) {
                let pointer = error.instance_path().as_str();
                let (path, label, ..) = self.walk(pointer);
                if field_paths.contains(path.as_str()) {
                    continue;
                }
                // JSON Schema reports a missing property at its parent object.
                if let ValidationErrorKind::Required {
                    property: Value::String(name),
                } = error.kind()
                    && field_paths.contains(format!("{pointer}/{}", escape(name)).as_str())
                {
                    continue;
                }
                let message = error.masked_with("the value").to_string();
                let message = match &pointer[path.len()..] {
                    "" => format!("The schema says: {message}."),
                    inside => format!("The schema says about {inside}: {message}."),
                };
                schema_problems.push(Problem {
                    path,
                    label,
                    message,
                });
            }
            problems.extend(schema_problems);
        }
        (value, problems)
    }

    /// The value if it is valid. If not, all problems are shown from now on.
    pub fn submit(&mut self) -> Option<Value> {
        let (value, problems) = self.check();
        self.submitted = !problems.is_empty();
        problems.is_empty().then_some(value)
    }

    /// What is still to be corrected after a submit that failed, in one line: the fields may be
    /// scrolled away from the button.
    pub fn summary(&self) -> Option<String> {
        let problems = if self.submitted {
            self.check().1
        } else {
            Vec::new()
        };
        let mut parts: Vec<String> = Vec::new();
        for problem in problems {
            // What is wrong with the whole object shows at no field.
            let whole = problem.path.is_empty() && matches!(self.root.kind, Kind::Group { .. });
            let part = if whole {
                problem.message
            } else {
                problem.label
            };
            if !parts.contains(&part) {
                parts.push(part);
            }
        }
        (!parts.is_empty()).then(|| format!("Please check: {}", parts.join(", ")))
    }

    /// Whether the problem of a field is to be shown: it was edited, or a submit has failed.
    pub fn shown(&self, node: &Node<T>) -> bool {
        self.submitted || node.touched
    }

    /// The field at a JSON Pointer of the value, e.g. `/servers/0/url`.
    pub fn id(&self, pointer: &str) -> Option<Id> {
        let (path, _, _, node) = self.walk(pointer);
        (path == pointer).then_some(node.id)
    }

    /// Whether an input changed since the previous call, including edits that are still invalid.
    /// Clears the notice. Checking, submitting and moving the caret do not count.
    pub fn take_changed(&mut self) -> bool {
        self.finish_edit();
        std::mem::take(&mut self.changed)
    }

    fn finish_edit(&mut self) {
        if let Some((id, before)) = self.editing.take()
            && !self.changed
            && let Some((_, node)) = self.node.find(&self.root, id)
            && let Input::Text(text) = &node.input
        {
            self.changed = text.text() != before;
        }
    }

    /// The text of a field, to edit it.
    pub fn text_mut(&mut self, id: Id) -> Option<&mut T> {
        if self.editing.as_ref().is_some_and(|(last, _)| *last != id) {
            self.finish_edit();
        }
        match &mut self.node.find(&self.root, id)?.1.input {
            Input::Text(text) => {
                if !self.changed {
                    if let Some((_, before)) = &self.editing {
                        self.changed = text.text() != before;
                    } else {
                        self.editing = Some((id, text.text().to_owned()));
                    }
                }
                Some(text)
            }
            _ => None,
        }
    }

    /// The person has left a text field: from now on its problem is shown, if the text has changed.
    pub fn leave(&mut self, id: Id) {
        if let Some((field, node)) = self.node.find(&self.root, id)
            && let Input::Text(text) = &node.input
            && text.text() != start_text(&field.kind, node.given.as_ref())
        {
            node.touched = true;
        }
    }

    pub fn toggle(&mut self, id: Id) {
        if let Some((_, node)) = self.node.find(&self.root, id)
            && let Input::Switch(on) = &mut node.input
        {
            *on = Some(!on.unwrap_or(false));
            node.touched = true;
            self.changed = true;
        }
    }

    /// Presses an option. Pressing it again clears it unless a single choice needs an answer.
    pub fn pick(&mut self, id: Id, option: usize) {
        if let Some((field, node)) = self.node.find(&self.root, id)
            && let Kind::Choice { options } | Kind::Choices { options, .. } = &field.kind
            && option < options.len()
            && let Input::Picked(picked) = &mut node.input
        {
            let single = matches!(field.kind, Kind::Choice { .. });
            let at = picked.iter().position(|ix| *ix == option);
            match at {
                Some(_) if single && field.needs_input() => return,
                Some(at) => {
                    picked.remove(at);
                }
                None if single => *picked = vec![option],
                None => picked.push(option),
            }
            node.touched = true;
            self.changed = true;
        }
    }

    /// Adds a row to a list.
    pub fn add_row(&mut self, list: Id) {
        if let Some((field, node)) = self.node.find(&self.root, list)
            && let (Kind::List { item, .. }, Input::List(rows)) = (&field.kind, &mut node.input)
        {
            rows.push(Node::new(item, None, &mut self.next_id));
            node.touched = true;
            self.changed = true;
        }
    }

    /// Removes a row from its list.
    pub fn remove_row(&mut self, row: Id) {
        self.changed |= self.node.remove(row);
    }

    /// The innermost field on the way to a JSON Pointer: its own pointer, label, field and node.
    fn walk(&self, pointer: &str) -> (String, String, &Field, &Node<T>) {
        let (mut field, mut node) = self.root();
        let (mut path, mut label) = (String::new(), field.label.clone());
        for step in pointer.split('/').skip(1) {
            let next = match (&field.kind, &node.input) {
                (Kind::Group { fields }, Input::Group(nodes)) => fields
                    .iter()
                    .zip(nodes)
                    .find(|(field, _)| escape(&field.name) == step)
                    .map(|(field, node)| (field, node, field.label.clone())),
                (Kind::List { item, .. }, Input::List(rows)) => {
                    step.parse::<usize>().ok().and_then(|ix| {
                        let row = rows.get(ix)?;
                        Some((&**item, row, row_label(&label, item, ix)))
                    })
                }
                _ => None,
            };
            let Some(next) = next else { break };
            (field, node, label) = next;
            path = format!("{path}/{step}");
        }
        (path, label, field, node)
    }
}

impl<T> Node<T> {
    pub fn id(&self) -> Id {
        self.id
    }

    pub fn input(&self) -> &Input<T> {
        &self.input
    }

    fn find<'a>(&'a mut self, field: &'a Field, id: Id) -> Option<(&'a Field, &'a mut Self)> {
        if self.id == id {
            return Some((field, self));
        }
        match (&field.kind, &mut self.input) {
            (Kind::Group { fields }, Input::Group(nodes)) => fields
                .iter()
                .zip(nodes)
                .find_map(|(field, node)| node.find(field, id)),
            (Kind::List { item, .. }, Input::List(rows)) => {
                rows.iter_mut().find_map(|row| row.find(item, id))
            }
            _ => None,
        }
    }

    fn remove(&mut self, row: Id) -> bool {
        match &mut self.input {
            Input::List(rows) => {
                if let Some(index) = rows.iter().position(|node| node.id == row) {
                    rows.remove(index);
                    self.touched = true;
                    return true;
                }
                rows.iter_mut().any(|node| node.remove(row))
            }
            Input::Group(nodes) => nodes.iter_mut().any(|node| node.remove(row)),
            _ => false,
        }
    }
}

impl<T: Edit> Node<T> {
    fn new(field: &Field, given: Option<&Value>, next_id: &mut usize) -> Self {
        Self::start(field, given, next_id, true)
    }

    fn start(field: &Field, given: Option<&Value>, next_id: &mut usize, defaults: bool) -> Self {
        let id = Id(*next_id);
        *next_id += 1;
        let given = if defaults {
            given.or(field.default.as_ref())
        } else {
            given
        };
        // An explicit null group must not turn into an object because a child has a default.
        let defaults = defaults && !(field.nullable && given.is_some_and(Value::is_null));
        // `null` is a value only where it can be entered.
        let null_counts = !field.nullable && matches!(field.kind, Kind::Json | Kind::Choice { .. });
        let given = given.filter(|value| !value.is_null() || null_counts);
        let items = given.and_then(Value::as_array).into_iter().flatten();
        let input = match &field.kind {
            Kind::Text { .. } | Kind::Integer { .. } | Kind::Number { .. } | Kind::Json => {
                Input::Text(T::new(start_text(&field.kind, given)))
            }
            Kind::Boolean => Input::Switch(given.and_then(Value::as_bool)),
            Kind::Choice { options } => {
                let chosen = options.iter().position(|o| Some(&o.value) == given);
                Input::Picked(chosen.into_iter().collect())
            }
            Kind::Choices { options, .. } => {
                let mut seen = HashSet::new();
                let picked = items
                    .filter_map(|item| options.iter().position(|o| o.value == *item))
                    .filter(|ix| seen.insert(*ix))
                    .collect();
                Input::Picked(picked)
            }
            Kind::Group { fields } => {
                let given = |field: &Field| given.and_then(|value| value.get(&field.name));
                Input::Group(
                    fields
                        .iter()
                        .map(|field| Self::start(field, given(field), next_id, defaults))
                        .collect(),
                )
            }
            Kind::List { item, .. } => Input::List(
                items
                    .map(|value| Self::new(item, Some(value), next_id))
                    .collect(),
            ),
        };
        Self {
            id,
            given: given.cloned(),
            touched: false,
            input,
        }
    }

    /// The value of a field. `None` leaves it out: nothing is entered, or what is there is wrong.
    fn read(
        &self,
        field: &Field,
        label: &str,
        path: &str,
        problems: &mut Vec<Problem>,
    ) -> Option<Value> {
        let problem = |message: String| Problem {
            path: path.to_owned(),
            label: label.to_owned(),
            message,
        };
        let blank = || (field.required && field.nullable).then_some(Value::Null);
        match (&field.kind, &self.input) {
            (Kind::Group { fields }, Input::Group(nodes)) => {
                // Required children can produce false or [] even with no input.
                if !field.needs_input() && self.empty(field) {
                    return blank();
                }
                let mut wrong = Vec::new();
                let mut object = Map::new();
                for (field, node) in fields.iter().zip(nodes) {
                    let path = format!("{path}/{}", escape(&field.name));
                    if let Some(value) = node.read(field, &field.label, &path, &mut wrong) {
                        object.insert(field.name.clone(), value);
                    }
                }
                // An untouched optional group may have defaults but still be incomplete.
                if !field.needs_input()
                    && self.given.is_none()
                    && (if wrong.is_empty() {
                        object.is_empty()
                    } else {
                        self.raw() == Node::<String>::new(field, None, &mut 0).raw()
                    })
                {
                    return blank();
                }
                for (name, value) in self.extra_properties(fields) {
                    object.insert(name.clone(), value.clone());
                }
                problems.extend(wrong);
                Some(Value::Object(object))
            }
            (Kind::List { item, .. }, Input::List(rows)) => {
                if self.blank_list(field, rows.len()) {
                    return blank();
                }
                problems.extend(check::count(&field.kind, rows.len()).err().map(problem));
                let row = |(ix, row): (usize, &Self)| {
                    let label = row_label(label, item, ix);
                    // Keep the validator's indexes aligned with rows after an invalid one.
                    row.read(item, &label, &format!("{path}/{ix}"), problems)
                        .unwrap_or_default()
                };
                Some(rows.iter().enumerate().map(row).collect())
            }
            (Kind::Choices { options, .. }, Input::Picked(picked)) => {
                if self.blank_list(field, picked.len()) {
                    return blank();
                }
                problems.extend(check::count(&field.kind, picked.len()).err().map(problem));
                Some(picked.iter().map(|ix| options[*ix].value.clone()).collect())
            }
            (Kind::Choice { options }, Input::Picked(picked)) => {
                if picked.is_empty() && field.needs_input() {
                    problems.push(problem("Choose one.".into()));
                }
                picked
                    .first()
                    .map(|ix| options[*ix].value.clone())
                    .or_else(blank)
            }
            (Kind::Boolean, Input::Switch(on)) => on
                .or(field.needs_input().then_some(false))
                .map(Value::Bool)
                .or_else(blank),
            (kind, Input::Text(text)) => {
                let given = self.given.as_ref().and_then(Value::as_str);
                let text = text.text();
                // Spaces around what was typed are not meant, those of a given text are.
                let unchanged = matches!(kind, Kind::Text { .. }) && given == Some(text);
                let text = if unchanged { text } else { text.trim() };
                let value = check::parse(kind, text);
                if text.is_empty() && !(unchanged && value.is_ok()) {
                    if field.needs_input() {
                        problems.push(problem("Fill this in.".into()));
                    }
                    return blank();
                }
                value.map_err(|e| problems.push(problem(e))).ok()
            }
            _ => unreachable!("the input of a field is of its kind"),
        }
    }

    /// An explicitly given empty list is a value, even in a nullable field.
    fn blank_list(&self, field: &Field, count: usize) -> bool {
        count == 0
            && !field.needs_input()
            && (self.given.is_none()
                || (field.nullable && self.touched)
                || check::count(&field.kind, 0).is_err())
    }

    /// Undeclared properties of a supplied object are still part of its value.
    fn extra_properties<'a>(
        &'a self,
        fields: &'a [Field],
    ) -> impl Iterator<Item = (&'a String, &'a Value)> {
        self.given
            .iter()
            .filter_map(Value::as_object)
            .flatten()
            .filter(|(name, _)| fields.iter().all(|field| field.name != **name))
    }

    fn empty(&self, field: &Field) -> bool {
        match (&field.kind, &self.input) {
            (_, Input::Text(text)) => text.text().trim().is_empty(),
            (_, Input::Switch(on)) => on.is_none(),
            (_, Input::Picked(picked)) => picked.is_empty(),
            (_, Input::List(rows)) => rows.is_empty(),
            (Kind::Group { fields }, Input::Group(nodes)) => {
                self.extra_properties(fields).next().is_none()
                    && nodes
                        .iter()
                        .zip(fields)
                        .all(|(node, field)| node.empty(field))
            }
            _ => unreachable!("the input of a field is of its kind"),
        }
    }

    /// Everything that is entered, right or wrong.
    fn raw(&self) -> Value {
        match &self.input {
            Input::Text(text) => text.text().into(),
            Input::Switch(on) => (*on).into(),
            Input::Picked(picked) => picked.clone().into(),
            Input::Group(nodes) | Input::List(nodes) => nodes.iter().map(Self::raw).collect(),
        }
    }
}

/// The text a field starts with.
fn start_text(kind: &Kind, given: Option<&Value>) -> String {
    match given {
        Some(value) if *kind == Kind::Json => format!("{value:#}"),
        given => given.map(shown).unwrap_or_default(),
    }
}

/// "Server 2": the item's own title, else the label of the list, and its place.
pub(crate) fn row_label(list: &str, item: &Field, ix: usize) -> String {
    let name = if item.label.is_empty() {
        list
    } else {
        &item.label
    };
    format!("{name} {}", ix + 1)
}

/// A name as a step of a JSON Pointer.
pub(crate) fn escape(name: &str) -> String {
    name.replace('~', "~0").replace('/', "~1")
}
