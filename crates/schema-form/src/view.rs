//! The elements of a form in Rune.

use std::rc::Rc;

use rune::{El, TextEdit, col, edit_access_opt, el, row, spacer, text};
use rune_kit::{
    Button, ButtonVariant, ControlSize, Field as Frame, Kit, Switch, TextArea, TextInput,
};

use crate::form::{Edit, Form, Input, Node, Problem, escape, row_label};
use crate::schema::{Choice, Field, Kind};

impl Edit for TextEdit {
    fn new(text: String) -> Self {
        TextEdit::new(text)
    }

    fn text(&self) -> &str {
        &self.text
    }
}

/// The elements of a form, as wide as their parent. `key` tells forms on the same screen apart, and
/// `at` finds the form in the state of the host, `None` once it is gone. The host adds its buttons, and [`Form::summary`] beside them.
pub fn form_view<S: 'static>(
    form: &Form<TextEdit>,
    key: &str,
    k: &Kit,
    at: impl Fn(&mut S) -> Option<&mut Form<TextEdit>> + 'static,
) -> El {
    let (_, problems) = form.check();
    let (root, node) = form.root();
    let view = View {
        form,
        key,
        k,
        problems: &problems,
        at: Rc::new(at),
    };
    let body = col().key(key.to_owned()).w_full().gap(16.0);
    match (&root.kind, node.input()) {
        (Kind::Group { fields }, Input::Group(nodes)) => view.fields(body, fields, nodes, ""),
        _ => body.child(view.field(root, node, "", None)),
    }
}

type At<S> = Rc<dyn Fn(&mut S) -> Option<&mut Form<TextEdit>>>;

struct View<'a, S> {
    form: &'a Form<TextEdit>,
    key: &'a str,
    k: &'a Kit,
    problems: &'a [Problem],
    at: At<S>,
}

impl<S: 'static> View<'_, S> {
    fn fields(&self, mut body: El, fields: &[Field], nodes: &[Node<TextEdit>], path: &str) -> El {
        for (field, node) in fields.iter().zip(nodes) {
            let path = format!("{path}/{}", escape(&field.name));
            body = body.child(self.field(field, node, &path, None));
        }
        body
    }

    /// One field with its label, description and problem. `row` is its name as an item of a list.
    fn field(&self, field: &Field, node: &Node<TextEdit>, path: &str, row: Option<&str>) -> El {
        let k = self.k;
        let key = format!("{}-{}", self.key, node.id());
        let problem = self.problem(node, path);
        let label = match row {
            Some(row) => row.to_owned(),
            None if field.needs_input() && !matches!(field.kind, Kind::Boolean) => {
                format!("{} *", field.label)
            }
            None => field.label.clone(),
        };
        let mut frame = Frame::new();
        let mut description = field.description.as_ref().filter(|_| row.is_none());
        let control = match (&field.kind, node.input()) {
            (Kind::Group { fields }, Input::Group(nodes)) => {
                let mut body = self.boxed().child(self.title(&label));
                if let Some(description) = description {
                    body = body.child(self.note(description));
                }
                if let Some(problem) = problem {
                    body = body.child(self.note(problem).color(k.c.danger.fg));
                }
                return self.fields(body, fields, nodes, path).key(key);
            }
            (Kind::List { item, .. }, Input::List(rows)) => {
                description = description.or(item.description.as_ref());
                self.list(field, item, node, rows, path)
            }
            (Kind::Boolean, Input::Switch(on)) => {
                let (at, id) = (self.at.clone(), node.id());
                let switch = Switch::new(on.unwrap_or(false))
                    .label(label.clone())
                    .on_toggle(move |s: &mut S| {
                        if let Some(form) = at(s) {
                            form.toggle(id);
                        }
                    })
                    .build(k);
                if let Some(description) = description {
                    frame = frame.suffix(description.clone());
                }
                return frame.control(switch).error_opt(problem).build(k).key(key);
            }
            (Kind::Choice { options } | Kind::Choices { options, .. }, Input::Picked(picked)) => {
                self.options(options, picked, node, &key)
            }
            (kind, Input::Text(edit)) => {
                self.text(field, kind, edit, node, &label, problem.is_some())
            }
            _ => unreachable!("the input of a field is of its kind"),
        };
        if row.is_none() && !field.label.is_empty() {
            frame = frame.label(label);
        }
        if let Some(description) = description {
            frame = frame.prefix(description.clone());
        }
        if row.is_none()
            && let Some(hint) = field.hint()
        {
            frame = frame.suffix(hint);
        }
        frame.control(control).error_opt(problem).build(k).key(key)
    }

    fn text(
        &self,
        field: &Field,
        kind: &Kind,
        edit: &TextEdit,
        node: &Node<TextEdit>,
        label: &str,
        invalid: bool,
    ) -> El {
        let id = node.id();
        let (at, left) = (self.at.clone(), self.at.clone());
        let edited = edit_access_opt(move |s: &mut S| at(s)?.text_mut(id));
        let focus = move |s: &mut S, focused: bool, _: &mut rune::Tx| {
            if let Some(form) = left(s).filter(|_| !focused) {
                form.leave(id);
            }
        };
        let placeholder = field.placeholder().unwrap_or_default();
        // Free text may have several lines (a prompt), what has a format or a limit has one.
        let lines = match kind {
            Kind::Json => Some((2, 10)),
            Kind::Text {
                format: None,
                max_length: None | Some(200..),
                ..
            } => Some((1, 8)),
            _ => None,
        };
        let Some((min, max)) = lines else {
            return TextInput::new(edit)
                .label(label)
                .placeholder(placeholder)
                .width(None)
                .invalid(invalid)
                .on_edit_opt(edited)
                .on_focus_change(focus)
                .build(self.k);
        };
        TextArea::new(edit)
            .label(label)
            .placeholder(placeholder)
            .width(None)
            .auto_grow(min, max)
            .return_inserts_newline(true)
            .invalid(invalid)
            .on_edit_opt(edited)
            .on_focus_change(focus)
            .build(self.k)
    }

    fn options(
        &self,
        options: &[Choice],
        picked: &[usize],
        node: &Node<TextEdit>,
        key: &str,
    ) -> El {
        let mut pills = row().w_full().gap(6.0).flex_wrap();
        for (ix, option) in options.iter().enumerate() {
            let (at, id) = (self.at.clone(), node.id());
            let variant = if picked.contains(&ix) {
                ButtonVariant::Contrast
            } else {
                ButtonVariant::Outline
            };
            let pill = Button::new(option.label.clone())
                .variant(variant)
                .control_size(ControlSize::Regular)
                .on_press(move |s: &mut S| {
                    if let Some(form) = at(s) {
                        form.pick(id, ix);
                    }
                })
                .build(self.k);
            pills = pills.child(el().key(format!("{key}-{ix}")).child(pill));
        }
        // What the options mean, for those that are chosen.
        let mut body = col().w_full().gap(6.0).child(pills);
        for ix in picked {
            if let Some(about) = &options[*ix].description {
                let about = format!("{}: {about}", options[*ix].label);
                body = body.child(self.note(&about).key(format!("{key}-about-{ix}")));
            }
        }
        body
    }

    fn list(
        &self,
        list: &Field,
        item: &Field,
        node: &Node<TextEdit>,
        rows: &[Node<TextEdit>],
        path: &str,
    ) -> El {
        let mut body = col().w_full().gap(6.0);
        for (ix, node) in rows.iter().enumerate() {
            let (at, id) = (self.at.clone(), node.id());
            let key = format!("{}-row-{id}", self.key);
            let label = row_label(&list.label, item, ix);
            let path = format!("{path}/{ix}");
            let remove = Button::new("Remove")
                .variant(ButtonVariant::GhostMuted)
                .control_size(ControlSize::Regular)
                .on_press(move |s: &mut S| {
                    if let Some(form) = at(s) {
                        form.remove_row(id);
                    }
                })
                .build(self.k);
            let remove = el().key(format!("{key}-remove")).child(remove);
            body = body.child(match (&item.kind, node.input()) {
                (Kind::Group { fields }, Input::Group(nodes)) => {
                    let title = row()
                        .w_full()
                        .center_y()
                        .child(self.title(&label))
                        .child(spacer())
                        .child(remove);
                    let mut card = self.boxed().child(title);
                    if let Some(problem) = self.problem(node, &path) {
                        card = card.child(self.note(problem).color(self.k.c.danger.fg));
                    }
                    self.fields(card, fields, nodes, &path).key(key)
                }
                _ => row()
                    .key(key)
                    .w_full()
                    .gap(6.0)
                    .child(el().grow(1.0).min_w(0.0).child(self.field(
                        item,
                        node,
                        &path,
                        Some(&label),
                    )))
                    .child(remove),
            });
        }
        let Kind::List { max_items, .. } = &list.kind else {
            return body;
        };
        if max_items.is_some_and(|max| rows.len() as u64 >= max) {
            return body;
        }
        let (at, id) = (self.at.clone(), node.id());
        let add = Button::new("Add")
            .variant(ButtonVariant::Outline)
            .control_size(ControlSize::Regular)
            .on_press(move |s: &mut S| {
                if let Some(form) = at(s) {
                    form.add_row(id);
                }
            })
            .build(self.k);
        body.child(row().key(format!("{}-add-{id}", self.key)).child(add))
    }

    /// What is wrong with a field, once it is to be shown.
    fn problem(&self, node: &Node<TextEdit>, path: &str) -> Option<&str> {
        let problem = self.problems.iter().find(|problem| problem.path == path)?;
        self.form.shown(node).then_some(problem.message.as_str())
    }

    fn boxed(&self) -> El {
        col()
            .w_full()
            .min_w(0.0)
            .padding(10.0)
            .gap(10.0)
            .radius(self.k.radius.md)
            .border(1.0, self.k.c.border_muted)
    }

    fn title(&self, title: &str) -> El {
        text(title.to_owned())
            .font(self.k.ty.small_medium)
            .color(self.k.c.text_base)
    }

    fn note(&self, note: &str) -> El {
        text(note.to_owned())
            .font(self.k.ty.small)
            .color(self.k.c.text_muted)
            .w_full()
            .wrap()
    }
}
