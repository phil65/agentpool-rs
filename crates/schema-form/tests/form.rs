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
        json!({ "anyOf": [{ "type": "string" }, { "type": "number" }] }),
        json!({ "$ref": "#/$defs/thing" }),
        json!({ "type": "array", "prefixItems": [{ "type": "string" }] }),
        json!({ "type": ["string", "integer", "null"] }),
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
    assert_eq!(form.check().0["env"], json!({ "other": 1 }));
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
        "$defs": { "size": { "allOf": [{ "type": "array", "items": { "type": "integer" } }] } },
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

#[test]
fn schema_problems_and_field_problems_are_shown_together_once() {
    let schema = json!({
        "type": "object",
        "required": ["a/b~c", "tags"],
        "properties": {
            "a/b~c": { "type": "integer" },
            "tags": { "type": "array", "minItems": 1, "items": { "enum": ["a"] } },
            "name": { "type": "string", "pattern": "^[a-z]+$" },
            "step": { "type": "integer", "multipleOf": 2 },
            "ids": { "type": "array", "items": { "type": "integer" }, "uniqueItems": true },
            "raw": { "$ref": "#/$defs/size" }
        },
        "$defs": { "size": { "type": "integer" } }
    });
    let mut form: Form = Form::with_value(
        &schema,
        &json!({
            "name": "A", "step": 3, "ids": [1, 1], "raw": false
        }),
    );
    enter(&mut form, "/a~1b~0c", "not a number");
    let (_, problems) = form.check();
    let mut paths: Vec<_> = problems.iter().map(|p| p.path.as_str()).collect();
    paths.sort_unstable();
    assert_eq!(
        paths,
        ["/a~1b~0c", "/ids", "/name", "/raw", "/step", "/tags"]
    );
    assert_eq!(problems[0].message, "Enter a whole number, e.g. 42.");
    assert_eq!(problems[1].message, "Pick at least 1.");
}

#[test]
fn an_invalid_row_does_not_hide_the_schema_problem_of_the_next_row() {
    let mut form = one(json!({
        "type": "array", "items": { "type": "integer", "multipleOf": 2 }
    }));
    let list = id(&form, "/x");
    form.add_row(list);
    form.add_row(list);
    enter(&mut form, "/x/1", "3");
    let (_, problems) = form.check();
    assert_eq!(problems.len(), 2);
    assert_eq!(problems[0].path, "/x/0");
    assert_eq!(problems[1].path, "/x/1");
}

#[test]
fn empty_optional_groups_stay_out_even_with_required_children() {
    let schema = json!({
        "type": "object",
        "properties": {
            "tls": {
                "type": "object",
                "required": ["enabled", "certs", "inner"],
                "properties": {
                    "enabled": { "type": "boolean" },
                    "certs": { "type": "array", "items": { "type": "string" } },
                    "inner": {
                        "type": "object",
                        "required": ["flags"],
                        "properties": {
                            "flags": { "type": "array", "items": { "enum": ["a"] } },
                            "host": { "type": "string" }
                        }
                    }
                }
            }
        }
    });
    let mut form: Form = Form::new(&schema);
    assert_eq!(form.submit(), Some(json!({})));
    let enabled = id(&form, "/tls/enabled");
    form.toggle(enabled);
    form.toggle(enabled);
    assert_eq!(
        form.submit(),
        Some(json!({
            "tls": { "enabled": false, "certs": [], "inner": { "flags": [] } }
        }))
    );

    let mut form = Form::with_value(
        &schema,
        &json!({
            "tls": { "certs": ["one"], "inner": { "host": "here", "flags": ["a"] } }
        }),
    );
    form.remove_row(id(&form, "/tls/certs/0"));
    form.pick(id(&form, "/tls/inner/flags"), 0);
    assert_eq!(form.check().0["tls"]["inner"]["host"], "here");
    enter(&mut form, "/tls/inner/host", "");
    assert_eq!(form.submit(), Some(json!({})));
}

#[test]
fn only_existing_choices_are_picked_and_each_at_most_once() {
    let schema = json!({
        "type": "object",
        "properties": {
            "one": { "enum": ["a", "b"] },
            "many": { "type": "array", "items": { "enum": ["a", "b", "c"] } }
        }
    });
    let mut form = Form::with_value(&schema, &json!({ "one": "a", "many": ["c", "a", "c"] }));
    form.pick(id(&form, "/one"), 2);
    form.pick(id(&form, "/many"), usize::MAX);
    assert_eq!(
        form.submit(),
        Some(json!({ "one": "a", "many": ["c", "a"] }))
    );
    form.pick(id(&form, "/many"), 2);
    assert_eq!(form.submit(), Some(json!({ "one": "a", "many": ["a"] })));
}

#[test]
fn floating_bounds_are_rounded_inwards() {
    for (min, max, lower, upper) in [(0.0, 10.0, 0, 10), (0.5, 3.9, 1, 3)] {
        assert_eq!(
            kind(json!({ "type": "integer", "minimum": min, "maximum": max })),
            Kind::Integer {
                minimum: Some(lower),
                maximum: Some(upper)
            }
        );
        assert_eq!(
            kind(json!({ "type": "string", "minLength": min, "maxLength": max })),
            Kind::Text {
                min_length: Some(lower as u64),
                max_length: Some(upper as u64),
                format: None
            }
        );
        for items in [json!({ "enum": ["a"] }), json!({ "type": "string" })] {
            let array = kind(json!({
                "type": "array", "items": items, "minItems": min, "maxItems": max
            }));
            let (Kind::Choices {
                min_items,
                max_items,
                ..
            }
            | Kind::List {
                min_items,
                max_items,
                ..
            }) = array
            else {
                panic!("expected array")
            };
            assert_eq!(
                (min_items, max_items),
                (Some(lower as u64), Some(upper as u64))
            );
        }
    }
    let negative = json!({ "type": "integer", "minimum": -2.5, "maximum": -0.5 });
    assert_eq!(said(&negative, "0"), "Enter a value between -2 and -1.");
}

#[test]
fn local_references_reuse_fields_and_keep_annotations_at_the_use_site() {
    let schema = json!({
        "$ref": "#/$defs/form",
        "$defs": {
            "form": {
                "required": ["home"],
                "properties": {
                    "home": { "$ref": "#/$defs/address", "title": "Home" },
                    "work": { "$ref": "#/$defs/address", "default": { "zip": "123" } },
                    "other": { "type": "array", "items": { "$ref": "#/$defs/address" } },
                    "colors": { "type": "array", "items": { "$ref": "#/definitions/colors" } }
                }
            },
            "address": {
                "type": "object", "title": "Address", "description": "Where",
                "required": ["zip"],
                "properties": { "zip": { "$ref": "#/definitions/zip~1code~0" } }
            }
        },
        "definitions": {
            "zip/code~": { "type": "string", "pattern": "^[0-9]+$" },
            "colors": { "enum": ["red", "green"] }
        }
    });
    let mut form: Form = Form::new(&schema);
    let Kind::Group { fields } = &form.root().0.kind else {
        panic!("expected the referenced object")
    };
    assert_eq!(fields[0].label, "Home");
    assert_eq!(fields[0].description.as_deref(), Some("Where"));
    assert_eq!(fields[1].label, "Address");
    assert_eq!(form.check().1[0].path, "/home/zip");
    enter(&mut form, "/home/zip", "bad");
    assert!(form.check().1[0].message.starts_with("The schema says"));
    enter(&mut form, "/home/zip", "012");
    form.add_row(id(&form, "/other"));
    enter(&mut form, "/other/0/zip", "345");
    form.pick(id(&form, "/colors"), 1);
    assert_eq!(
        form.submit(),
        Some(json!({
            "home": { "zip": "012" }, "work": { "zip": "123" },
            "other": [{ "zip": "345" }], "colors": ["green"]
        }))
    );
}

#[test]
fn references_stop_at_missing_external_and_recursive_targets() {
    for schema in [
        json!({ "$ref": "#/definitions/missing" }),
        json!({ "$ref": "https://example.org/address.json" }),
        json!({ "$ref": "#" }),
        json!({
            "$defs": { "a": { "$ref": "#/$defs/b" }, "b": { "$ref": "#/$defs/a" } },
            "$ref": "#/$defs/a"
        }),
    ] {
        let form: Form = Form::new(&schema);
        assert_eq!(form.root().0.kind, Kind::Json);
    }
    let mut form: Form = Form::new(&json!({
        "type": "object",
        "properties": { "next": { "$ref": "#" }, "name": { "type": "string" } }
    }));
    assert!(form.id("/next/name").is_none());
    enter(&mut form, "/next", r#"{"name":"Ada"}"#);
    assert_eq!(form.submit(), Some(json!({ "next": { "name": "Ada" } })));
}

#[test]
fn nullable_fields_accept_blanks_but_still_check_what_is_entered() {
    for schema in [
        json!({ "type": ["string", "null"], "minLength": 2 }),
        json!({ "anyOf": [{ "type": "null" }, { "type": "string", "minLength": 2 }] }),
        json!({ "oneOf": [{ "type": "string", "minLength": 2 }, { "type": "null" }] }),
    ] {
        assert!(matches!(
            kind(schema.clone()),
            Kind::Text {
                min_length: Some(2),
                ..
            }
        ));
        for (mut form, blank) in [
            (one(schema.clone()), json!({})),
            (one_required(schema.clone()), json!({ "x": null })),
        ] {
            assert_eq!(form.submit(), Some(blank.clone()));
            enter(&mut form, "/x", "a");
            assert_eq!(form.submit(), None);
            enter(&mut form, "/x", " ok ");
            assert_eq!(form.submit(), Some(json!({ "x": "ok" })));
            enter(&mut form, "/x", " ");
            assert_eq!(form.submit(), Some(blank));
        }
    }
    // A sibling constraint can still disallow null.
    let mut form = one_required(json!({ "type": ["null", "integer"], "not": { "type": "null" } }));
    assert_eq!(form.submit(), None);
    assert!(form.check().1[0].message.starts_with("The schema says"));
}

#[test]
fn nullable_groups_choices_switches_and_lists_do_not_invent_answers() {
    let schema = json!({
        "$defs": { "color": { "enum": ["red", "green"] } },
        "required": ["address", "color", "on", "tags", "rows"],
        "properties": {
            "address": {
                "type": ["null", "object"], "required": ["street", "city"],
                "properties": { "street": { "type": "string" }, "city": { "type": "string" } }
            },
            "color": { "anyOf": [{ "$ref": "#/$defs/color" }, { "type": "null" }] },
            "on": { "type": ["boolean", "null"] },
            "tags": { "type": ["array", "null"], "items": { "enum": ["x"] }, "minItems": 1 },
            "rows": { "type": ["null", "array"], "items": { "type": ["integer", "null"] } }
        }
    });
    let mut form: Form = Form::new(&schema);
    let blank = json!({ "address": null, "color": null, "on": null, "tags": null, "rows": null });
    assert_eq!(form.submit(), Some(blank.clone()));
    let color = id(&form, "/color");
    form.pick(color, 1);
    assert_eq!(form.check().0["color"], "green");
    form.pick(color, 1);
    assert_eq!(form.submit(), Some(blank));
    enter(&mut form, "/address/street", "Main");
    assert_eq!(form.check().1[0].path, "/address/city");
    enter(&mut form, "/address/city", "Berlin");
    form.toggle(id(&form, "/on"));
    form.toggle(id(&form, "/on"));
    form.pick(id(&form, "/tags"), 0);
    form.add_row(id(&form, "/rows"));
    assert_eq!(
        form.submit(),
        Some(json!({
            "address": { "street": "Main", "city": "Berlin" }, "color": null,
            "on": false, "tags": ["x"], "rows": [null]
        }))
    );
}

#[test]
fn an_explicit_null_overrides_defaults_even_inside_a_group() {
    let schema = json!({
        "type": ["object", "null"],
        "properties": {
            "port": { "type": "integer", "default": 443 }
        }
    });
    let mut form: Form = Form::new(&schema);
    assert_eq!(form.submit(), Some(json!({ "port": 443 })));
    let mut form = Form::with_value(&schema, &Value::Null);
    assert_eq!(form.submit(), Some(Value::Null));
    enter(&mut form, "/port", "80");
    assert_eq!(form.submit(), Some(json!({ "port": 80 })));
}

#[test]
fn fields_can_start_with_an_object_and_keep_its_other_properties() {
    let field = Field {
        name: "count".into(),
        label: "Count".into(),
        description: None,
        required: true,
        nullable: false,
        default: Some(json!(3)),
        kind: Kind::Integer {
            minimum: Some(1),
            maximum: None,
        },
    };
    let mut empty: Form = Form::from_fields(vec![field.clone()]);
    assert_eq!(empty.submit(), Some(json!({ "count": 3 })));
    let value = json!({ "count": 5, "extra": true });
    let mut form = Form::from_fields_with_value(vec![field], &value);
    assert_eq!(form.submit(), Some(value));
    assert!(!form.take_changed());
    enter(&mut form, "/count", "0");
    assert_eq!(form.submit(), None);
    enter(&mut form, "/count", "2");
    assert_eq!(form.submit(), Some(json!({ "count": 2, "extra": true })));
}

#[test]
fn changes_are_observed_once_even_before_leaving_a_field() {
    let mut form: Form = Form::new(&json!({
        "required": ["pick"],
        "properties": {
            "x": { "type": "integer" }, "y": { "type": "string" },
            "on": { "type": "boolean" }, "pick": { "enum": [1, 2] },
            "rows": { "type": "array", "items": { "type": "string" } }
        }
    }));
    let (x, y, on, pick, rows) = (
        id(&form, "/x"),
        id(&form, "/y"),
        id(&form, "/on"),
        id(&form, "/pick"),
        id(&form, "/rows"),
    );
    assert_eq!(form.submit(), None);
    form.text_mut(x).unwrap();
    form.leave(x);
    assert!(!form.take_changed());
    enter(&mut form, "/x", "bad");
    form.text_mut(y).unwrap();
    assert!(form.take_changed());
    assert!(!form.take_changed());
    enter(&mut form, "/x", "bad");
    form.leave(x);
    assert!(!form.take_changed());
    form.toggle(on);
    assert!(form.take_changed());
    form.pick(pick, 0);
    assert!(form.take_changed());
    form.pick(pick, 0);
    form.pick(pick, 5);
    form.toggle(y);
    form.add_row(x);
    assert!(!form.take_changed());
    form.add_row(rows);
    assert!(form.take_changed());
    let row = id(&form, "/rows/0");
    form.remove_row(row);
    assert!(form.take_changed());
    form.remove_row(row);
    assert!(!form.take_changed());
}
