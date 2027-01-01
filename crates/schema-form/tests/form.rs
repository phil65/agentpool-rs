use schema_form::{Field, Form, Id, Kind, Problem};
use serde_json::{Value, json};

/// A form with one field `x`.
fn one(schema: Value) -> Form {
    Form::new(&json!({ "type": "object", "properties": { "x": schema } }))
}

fn one_required(schema: Value) -> Form {
    Form::new(&json!({ "type": "object", "required": ["x"], "properties": { "x": schema } }))
}

fn id(form: &Form, pointer: &str) -> Id {
    form.id(pointer)
        .unwrap_or_else(|| panic!("no field {pointer}"))
}

fn enter(form: &mut Form, pointer: &str, text: &str) {
    let id = id(form, pointer);
    *form.text_mut(id).expect("a text field") = text.into();
}

fn kind(schema: Value) -> Kind {
    let form = one(schema);
    let Kind::Group { fields } = &form.root().0.kind else {
        panic!("not a group")
    };
    fields[0].kind.clone()
}

/// What is wrong with `x` after entering a text in it, empty if it is fine.
fn said(schema: &Value, text: &str) -> String {
    let mut form = one(schema.clone());
    enter(&mut form, "/x", text);
    let (_, problems) = form.check();
    assert!(problems.iter().all(|problem| problem.path == "/x"));
    problems.into_iter().map(|p| p.message).collect()
}

#[test]
fn fields_come_from_the_schema_in_its_order() {
    let form: Form = Form::new(&json!({
        "type": "object",
        "required": ["url"],
        "properties": {
            "url": { "type": "string", "title": "Address", "description": "Where it runs" },
            "amount": { "type": "number" },
        },
    }));
    let Kind::Group { fields } = &form.root().0.kind else {
        panic!("not a group")
    };
    let about = |f: &Field| (f.name.clone(), f.label.clone(), f.required);
    assert_eq!(about(&fields[0]), ("url".into(), "Address".into(), true));
    assert_eq!(fields[0].description.as_deref(), Some("Where it runs"));
    assert_eq!(about(&fields[1]), ("amount".into(), "amount".into(), false));
}

#[test]
fn every_schema_has_a_field() {
    let choice = json!({ "oneOf": [{ "const": 1, "title": "One" }, { "const": 2 }] });
    assert!(matches!(kind(json!({ "type": "boolean" })), Kind::Boolean));
    assert!(matches!(
        kind(json!({ "enum": ["a", 2] })),
        Kind::Choice { .. }
    ));
    let Kind::Choice { options } = kind(choice.clone()) else {
        panic!("not a choice")
    };
    assert_eq!(
        options.iter().map(|o| &*o.label).collect::<Vec<_>>(),
        ["One", "2"]
    );
    // MCP writes the items of a titled multi-select with `anyOf`.
    for items in [choice, json!({ "anyOf": [{ "const": "a", "title": "A" }] })] {
        let several = json!({ "type": "array", "items": items });
        assert!(matches!(kind(several), Kind::Choices { .. }));
    }
    let list = json!({ "type": "array", "items": { "type": "object", "properties": { "a": {} } } });
    assert!(matches!(kind(list), Kind::List { .. }));
    for other in [
        json!({ "anyOf": [{ "type": "string" }, { "type": "null" }] }),
        json!({ "$ref": "#/$defs/thing" }),
        json!({ "type": "array", "prefixItems": [{ "type": "string" }] }),
        json!({ "type": ["string", "null"] }),
        json!({ "type": "object" }),
        json!({ "type": "object", "properties": {}, "additionalProperties": { "type": "string" } }),
        json!({ "type": "something" }),
        json!({}),
        json!(true),
    ] {
        assert_eq!(kind(other.clone()), Kind::Json, "{other}");
    }
}

#[test]
fn defaults_are_filled_in() {
    let form: Form = Form::new(&json!({
        "type": "object",
        "properties": {
            "text": { "type": "string", "default": " · " },
            "empty": { "type": "string", "default": "" },
            "count": { "type": "integer", "default": 3 },
            "on": { "type": "boolean", "default": false },
            "one": { "enum": ["a", "b"], "default": "b" },
            "some": { "type": "array", "items": { "enum": ["a", "b"] }, "default": ["b", "a"] },
            "none": { "type": "array", "items": { "type": "string" }, "default": [] },
            "group": {
                "type": "object",
                "default": { "b": 2 },
                "properties": { "a": { "type": "number", "default": 1.5 }, "b": { "type": "integer" } },
            },
            "any": { "anyOf": [{ "type": "object" }, { "type": "null" }], "default": { "k": [1] } },
            "nothing": { "type": "string", "default": null },
            "untouched": { "type": "boolean" },
        },
    }));
    let (value, problems) = form.check();
    assert_eq!(problems, []);
    assert_eq!(
        value,
        json!({
            "text": " · ", "empty": "", "count": 3, "on": false, "one": "b", "some": ["b", "a"],
            "none": [], "group": { "a": 1.5, "b": 2 }, "any": { "k": [1] },
        })
    );
}

#[test]
fn a_value_is_edited_and_keeps_what_the_schema_does_not_know() {
    let schema = json!({
        "type": "object",
        "properties": {
            "name": { "type": "string" },
            "args": { "type": "array", "items": { "type": "string" } },
            "env": { "type": "object", "properties": { "a/b": { "type": "string" } } },
        },
    });
    let mut form = Form::with_value(
        &schema,
        &json!({ "name": "x", "args": ["-v", ""], "env": { "other": 1 }, "extra": true }),
    );
    enter(&mut form, "/name", "  y ");
    enter(&mut form, "/env/a~1b", "c");
    assert_eq!(
        form.submit(),
        Some(json!({
            "name": "y", "args": ["-v", ""], "env": { "a/b": "c", "other": 1 }, "extra": true,
        }))
    );
}

#[test]
fn required_fields_must_be_filled_and_others_are_left_out() {
    for schema in [
        json!({ "type": "string" }),
        json!({ "type": "integer" }),
        json!({ "enum": ["a", "b"] }),
        json!({ "$ref": "#/$defs/x" }),
    ] {
        assert_eq!(one(schema.clone()).submit(), Some(json!({})), "{schema}");
        let (value, problems) = one_required(schema.clone()).check();
        assert_eq!((value, problems.len()), (json!({}), 1), "{schema}");
        assert_eq!(problems[0].path, "/x");
    }
    // A switch shows that it is off, and an empty list is a list.
    let switch = json!({ "type": "boolean" });
    assert_eq!(one_required(switch).submit(), Some(json!({ "x": false })));
    let list = json!({ "type": "array", "items": { "type": "string" } });
    assert_eq!(one_required(list).submit(), Some(json!({ "x": [] })));
}

#[test]
fn texts_are_checked() {
    let length = json!({ "type": "string", "minLength": 2, "maxLength": 4 });
    assert_eq!(said(&length, "a"), "Enter at least 2 characters.");
    assert_eq!(said(&length, "äöü"), "");
    assert_eq!(
        said(&length, "abcde"),
        "Enter at most 4 characters (5 entered)."
    );
    for (format, right, wrong) in [
        (
            "email",
            &["ada@example.com"][..],
            &[
                "ada",
                "ada@",
                "@example.com",
                "ada@example",
                "a b@x.de",
                "a@b@c.de",
            ][..],
        ),
        (
            "uri",
            &["https://example.com/x?y=1", "mailto:ada@example.com"],
            &["example.com", "https:", "1http://x", "http://exa mple.com"],
        ),
        (
            "date",
            &["2026-02-28"],
            &[
                "2026-02-30",
                "2026-2-3",
                "31.01.2026",
                "2026-01-31T00:00:00Z",
            ],
        ),
        (
            "date-time",
            &["2026-01-31T14:00:00+01:00", "2026-01-31T14:00:00Z"],
            &["2026-01-31 14:00"],
        ),
        ("hostname", &["an unknown format is only a note"], &[]),
    ] {
        let schema = json!({ "type": "string", "format": format });
        for text in right {
            assert_eq!(said(&schema, text), "", "{format}: {text}");
        }
        for text in wrong {
            assert!(said(&schema, text).contains("e.g."), "{format}: {text}");
        }
    }
}

#[test]
fn numbers_are_checked() {
    let integer = json!({ "type": "integer", "minimum": 1, "maximum": 10 });
    assert_eq!(said(&integer, " 7 "), "");
    assert_eq!(said(&integer, "2.5"), "Enter a whole number, e.g. 42.");
    assert_eq!(said(&integer, "11"), "Enter a value between 1 and 10.");
    let number = json!({ "type": "number", "minimum": 0.5 });
    assert_eq!(said(&number, "0.1"), "Enter 0.5 or more.");
    assert_eq!(said(&number, "NaN"), "Enter a number, e.g. 3.5.");
    for (text, value) in [("2", json!(2)), ("2.5", json!(2.5))] {
        let mut form = one(number.clone());
        enter(&mut form, "/x", text);
        assert_eq!(form.check().0, json!({ "x": value }));
    }
}

#[test]
fn choices_are_picked_and_counted() {
    let mut form = one(json!({ "enum": ["a", "b"] }));
    let x = id(&form, "/x");
    form.pick(x, 1);
    assert_eq!(form.check().0, json!({ "x": "b" }));
    form.pick(x, 1);
    assert_eq!(form.check().0, json!({}));

    let several = json!({
        "type": "array", "items": { "enum": ["a", "b", "c"] }, "minItems": 2, "maxItems": 2,
    });
    let mut form = one_required(several.clone());
    let x = id(&form, "/x");
    let said = |form: &Form| {
        form.check()
            .1
            .into_iter()
            .map(|p| p.message)
            .collect::<String>()
    };
    assert_eq!(said(&form), "Pick at least 2.");
    for option in [2, 0, 1] {
        form.pick(x, option);
    }
    assert_eq!(said(&form), "Pick at most 2 (now 3).");
    form.pick(x, 1);
    assert_eq!(form.submit(), Some(json!({ "x": ["c", "a"] })));
    // Nothing picked is no answer where it is optional, not a wrong one.
    assert_eq!(one(several).submit(), Some(json!({})));
}

#[test]
fn rows_are_added_and_removed() {
    let mut form = one(json!({
        "type": "array",
        "minItems": 2,
        "items": {
            "type": "object",
            "title": "Server",
            "required": ["url"],
            "properties": {
                "url": { "type": "string", "format": "uri" },
                "port": { "type": "integer", "default": 80 },
            },
        },
    }));
    let list = id(&form, "/x");
    form.add_row(list);
    let (_, problems) = form.check();
    let problem = |path: &str, label: &str, message: &str| Problem {
        path: path.into(),
        label: label.into(),
        message: message.into(),
    };
    assert_eq!(
        problems,
        [
            problem("/x", "x", "Give at least 2."),
            problem("/x/0/url", "url", "Fill this in."),
        ]
    );
    form.add_row(list);
    form.add_row(list);
    for (ix, host) in ["a", "b", "c"].iter().enumerate() {
        enter(
            &mut form,
            &format!("/x/{ix}/url"),
            &format!("http://{host}"),
        );
    }
    // A row keeps its name when one before it goes.
    let last = id(&form, "/x/2");
    form.remove_row(id(&form, "/x/0"));
    assert_eq!(id(&form, "/x/1"), last);
    assert_eq!(
        form.submit(),
        Some(json!({ "x": [
            { "url": "http://b", "port": 80 }, { "url": "http://c", "port": 80 },
        ] }))
    );
}

#[test]
fn an_optional_group_is_complete_or_left_out() {
    let mut form = one(json!({
        "type": "object",
        "required": ["host"],
        "properties": {
            "host": { "type": "string" },
            "port": { "type": "integer", "default": 80 },
        },
    }));
    assert_eq!(form.submit(), Some(json!({})));
    enter(&mut form, "/x/port", "81");
    assert_eq!(form.check().1[0].path, "/x/host");
    enter(&mut form, "/x/host", "here");
    assert_eq!(
        form.submit(),
        Some(json!({ "x": { "host": "here", "port": 81 } }))
    );
}

#[test]
fn json_text_is_checked_against_its_schema() {
    let mut form: Form = Form::new(&json!({
        "type": "object",
        "properties": { "size": { "$ref": "#/$defs/size" } },
        "$defs": { "size": { "type": "array", "items": { "type": "integer" } } },
    }));
    enter(&mut form, "/size", "[1, 2");
    assert!(form.check().1[0].message.starts_with("Enter valid JSON: "));
    enter(&mut form, "/size", "[1, \"2\"]");
    let (_, problems) = form.check();
    assert_eq!(problems[0].path, "/size");
    assert_eq!(
        problems[0].message,
        "The schema says about /1: the value is not of type \"integer\"."
    );
    enter(&mut form, "/size", "[1, 2]");
    assert_eq!(form.submit(), Some(json!({ "size": [1, 2] })));
}

#[test]
fn the_schema_has_the_last_word() {
    let pattern = json!({ "type": "string", "pattern": "^[a-z]+$" });
    assert_eq!(
        said(&pattern, "A1"),
        "The schema says: the value does not match \"^[a-z]+$\"."
    );
    assert_eq!(said(&pattern, "a"), "");
    // A schema that cannot be used for that still gives a form with the checks of its fields.
    let broken = json!({ "type": "string", "pattern": "(", "maxLength": 1 });
    assert_eq!(said(&broken, "a"), "");
    assert_ne!(said(&broken, "ab"), "");
}

#[test]
fn a_schema_need_not_be_an_object() {
    let mut form: Form = Form::new(&json!({ "type": "integer", "title": "Count" }));
    assert_eq!(form.check().1[0].label, "Count");
    enter(&mut form, "", "3");
    assert_eq!(form.submit(), Some(json!(3)));
}

#[test]
fn problems_show_once_a_field_was_changed_or_a_submit_failed() {
    let schema = json!({ "type": "object", "required": ["a", "b"], "properties": {
        "a": { "type": "integer" }, "b": { "type": "integer" },
    } });
    let mut form: Form = Form::new(&schema);
    let shown = |form: &Form| {
        let schema_form::Input::Group(nodes) = form.root().1.input() else {
            panic!("not a group")
        };
        nodes
            .iter()
            .map(|node| form.shown(node))
            .collect::<Vec<_>>()
    };
    let (a, b) = (id(&form, "/a"), id(&form, "/b"));
    enter(&mut form, "/a", "x");
    assert_eq!(shown(&form), [false, false]);
    form.leave(a);
    form.leave(b);
    assert_eq!(shown(&form), [true, false]);
    assert_eq!(form.submit(), None);
    assert_eq!(shown(&form), [true, true]);
}

#[test]
fn hints_say_what_may_be_entered() {
    let hint = |schema: Value| {
        let form = one(schema);
        let Kind::Group { fields } = &form.root().0.kind else {
            panic!("not a group")
        };
        fields[0].hint().unwrap_or_default()
    };
    for (schema, wanted) in [
        (json!({ "type": "string", "minLength": 1 }), ""),
        (
            json!({ "type": "string", "maxLength": 200, "format": "email" }),
            "Email address · Up to 200 characters",
        ),
        (
            json!({ "type": "integer", "minimum": 1, "maximum": 10 }),
            "Whole number · Between 1 and 10",
        ),
        (
            json!({ "type": "number", "maximum": 2.5 }),
            "Number · At most 2.5",
        ),
        (
            json!({ "type": "array", "items": { "enum": ["a"] }, "minItems": 1, "maxItems": 1 }),
            "Pick 1",
        ),
        (
            json!({ "type": "array", "items": {}, "minItems": 2 }),
            "Give at least 2",
        ),
    ] {
        assert_eq!(hint(schema.clone()), wanted, "{schema}");
    }
}
