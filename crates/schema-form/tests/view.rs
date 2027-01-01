//! The elements of a form in a host of its own, without a window.

use rune::{Cx, El, Env, Runtime, TextEdit, col};
use rune_kit::{Button, Kit};
use schema_form::{Form, form_view};
use serde_json::{Value, json};

struct Host {
    form: Form<TextEdit>,
    sent: Option<Value>,
}

fn view(s: &Host, _: &mut Cx<Host>) -> El {
    let k = Kit::neutral(true);
    col()
        .w_full()
        .child(form_view(&s.form, "form", &k, |s: &mut Host| {
            Some(&mut s.form)
        }))
        .child(
            Button::new("Send")
                .on_press(|s: &mut Host| s.sent = s.form.submit())
                .build(&k),
        )
}

fn runtime(schema: &Value, width: f32) -> Runtime<Host> {
    let host = Host {
        form: Form::new(schema),
        sent: None,
    };
    let env = Env {
        system_dark: true,
        scale: 1.0,
    };
    let mut rt = Runtime::new(host, view, (width, 1600.0), env);
    rt.frame(0.0);
    rt
}

/// Presses a control by its name, as a person who sees it would.
fn press(rt: &mut Runtime<Host>, role: &str, name: &str) {
    rt.click_by_role(role, name);
    for _ in 0..30 {
        rt.frame(1.0 / 60.0);
    }
}

fn enter(rt: &mut Runtime<Host>, name: &str, text: &str) {
    press(rt, "text-input", name);
    rt.paste(text);
    rt.frame(1.0 / 60.0);
}

#[test]
fn a_person_fills_in_a_form() {
    let schema = json!({
        "type": "object",
        "required": ["mail", "size"],
        "properties": {
            "mail": { "type": "string", "title": "Mail", "format": "email" },
            "size": { "enum": ["small", "large"] },
            "sure": { "type": "boolean", "title": "Sure" },
            "ports": { "type": "array", "items": { "type": "integer" } },
            "more": {
                "type": "object", "title": "More",
                "properties": { "note": { "type": "string", "title": "Note", "maxLength": 20 } },
            },
        },
    });
    for width in [300.0, 900.0] {
        let mut rt = runtime(&schema, width);
        press(&mut rt, "button", "Send");
        assert_eq!(rt.state.sent, None);
        assert_eq!(
            rt.state.form.summary().as_deref(),
            Some("Please check: Mail, size")
        );
        assert!(!rt.state.form.take_changed());

        enter(&mut rt, "Mail *", "me@example.com");
        assert!(rt.state.form.take_changed());
        press(&mut rt, "button", "small");
        assert!(rt.state.form.take_changed());
        press(&mut rt, "button", "large");
        assert!(rt.state.form.take_changed());
        press(&mut rt, "switch", "Sure");
        assert!(rt.state.form.take_changed());
        press(&mut rt, "button", "Add");
        assert!(rt.state.form.take_changed());
        press(&mut rt, "button", "Add");
        enter(&mut rt, "ports 2", "8080");
        enter(&mut rt, "Note", "hello");
        // The first of the two rows.
        let row = rt.state.form.id("/ports/0").expect("a row");
        assert!(rt.state.form.take_changed());
        press_in(&mut rt, &format!("form-row-{row}"), "Remove");
        assert!(rt.state.form.take_changed());
        press(&mut rt, "button", "Send");
        assert!(!rt.state.form.take_changed());
        assert_eq!(
            rt.state.sent,
            Some(json!({
                "mail": "me@example.com", "size": "large", "sure": true, "ports": [8080],
                "more": { "note": "hello" },
            })),
            "{:?}",
            rt.state.form.check().1
        );
        assert_eq!(rt.state.form.summary(), None);
        let ([x, _, w, _], _) = rt.presented("form").expect("the form");
        assert!(x >= 0.0 && w <= width, "{w} of {width}");
        assert!(rt.overflow_warnings().is_empty());
    }
}

#[test]
fn a_required_nullable_reference_has_no_required_mark() {
    let mut rt = runtime(
        &json!({
            "$defs": { "port": { "type": "integer", "title": "Port" } },
            "required": ["port"],
            "properties": {
                "port": { "anyOf": [{ "$ref": "#/$defs/port" }, { "type": "null" }] }
            }
        }),
        400.0,
    );
    press(&mut rt, "button", "Send");
    assert_eq!(rt.state.sent, Some(json!({ "port": null })));
    press(&mut rt, "text-input", "Port");
    assert!(!rt.state.form.take_changed());
    rt.paste("443");
    rt.frame(1.0 / 60.0);
    assert!(rt.state.form.take_changed());
    press(&mut rt, "button", "Send");
    assert_eq!(rt.state.sent, Some(json!({ "port": 443 })));
}

fn press_in(rt: &mut Runtime<Host>, within: &str, name: &str) {
    rt.click_by_role_in(within, "button", name);
    rt.frame(1.0 / 60.0);
}
