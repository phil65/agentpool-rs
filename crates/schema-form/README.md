# schema-form

A form from a JSON Schema: a schema goes in, and the host gets the value and whether it is valid.

```rust
use schema_form::Form;
use serde_json::json;

let schema = json!({
    "type": "object",
    "required": ["task"],
    "properties": {
        "task": { "type": "string", "title": "Task", "minLength": 1 },
        "rounds": { "type": "integer", "minimum": 1, "maximum": 5, "default": 2 },
        "tags": { "type": "array", "items": { "type": "string" } },
    },
});
let mut form: Form = Form::new(&schema); // `Form::with_value` edits a value.
assert_eq!(form.submit(), None);

let (value, problems) = form.check();
assert_eq!(value, json!({ "rounds": 2 }));
assert_eq!((problems[0].path.as_str(), problems[0].message.as_str()), ("/task", "Fill this in."));

let task = form.id("/task").unwrap();
*form.text_mut(task).unwrap() = "Fix the parser.".into();
form.add_row(form.id("/tags").unwrap());
*form.text_mut(form.id("/tags/0").unwrap()).unwrap() = "bug".into();
assert!(form.take_changed());
assert!(!form.take_changed());
assert_eq!(
    form.submit(),
    Some(json!({ "task": "Fix the parser.", "rounds": 2, "tags": ["bug"] })),
);
```

Call `Form::take_changed(&mut self) -> bool` to see whether any input has changed since the last
call. It starts at `false` and clears on read. Typing (even invalid text), toggling, picking and
adding or removing rows count. Moving the caret, checking and submitting don't. The form compares
the borrowed text when you switch fields or poll, so you can poll while a field still has focus.

For fields you build yourself, use `Form::from_fields(fields: Vec<Field>)` or
`Form::from_fields_with_value(fields: Vec<Field>, value: &Value)`. Both make an object. As with
`Form::with_value`, a supplied property wins over the default and extra properties are kept.
Set `nullable: false` in a `Field` literal for the usual non-nullable input.

## In Rune

With the feature `rune`, the host keeps a `Form<TextEdit>`, and `form_view` gives the elements and
does the rest: what is typed, switched, picked, added and removed.

```rust,ignore
struct App { form: Option<Form<TextEdit>> }

app.form = Some(Form::new(&schema));

// In the view. The last argument finds the form in the state again when something is entered.
if let Some(form) = &app.form {
    body = body
        .child(form_view(form, "start", k, |app: &mut App| app.form.as_mut()))
        .child(Button::new("Start").on_press(|app: &mut App| {
            // `None` shows what is missing or wrong at the fields.
            if let Some(args) = app.form.as_mut().and_then(Form::submit) {
                app.start(args);
            }
        }).build(k));
}
```

The problem of a field shows once the person has changed it, and after a submit that failed. Then
`Form::summary` names the fields in one line to put beside the button.

## Fields

| Schema | Field |
| --- | --- |
| `string` with `minLength`, `maxLength`, `format` (`email`, `uri`, `date`, `date-time`) | text |
| `integer`, `number` with `minimum`, `maximum` | text |
| `boolean` | switch |
| `enum`; `oneOf` or `anyOf` of `const` with `title` | one of the options |
| `array` of such a choice, with `minItems`, `maxItems` | several of the options |
| `object` with `properties` | group of fields |
| other `array` with `items`, `minItems`, `maxItems` | rows to add and remove |
| local `$ref` such as `#/$defs/address` or `#/definitions/address` | the referenced field |
| `"type": ["string", "null"]` or `anyOf` / `oneOf` pairing a schema with `{"type": "null"}` | the non-null field, in either order |
| other unions, `allOf`, tuples, objects without `properties` and unsupported schemas | JSON text |

References use JSON Pointers from the document root. A missing target, an external reference or a
reference back to a schema on the current path gets a JSON box. You can reuse a definition in
several fields. A `title`, `description` or `default` on a reference or nullable wrapper overrides
the one inside.

`Field::required` says whether the property must be present. `Field::nullable` lets the user leave
the input blank even then, so it has no required mark. Blank means `null` for a required property,
the whole form or a list row. An optional blank property is omitted. For example, if only `city`
is required and both `city` and `street` are nullable strings, leaving both blank gives
`{"city": null}`.

`title`, `description`, `default` and `required` are those of JSON Schema. The form checks the whole
value against the schema even when a field has a problem. This covers `pattern`, `uniqueItems` and
the schema behind a local `$ref`. It skips this check for invalid schemas and external references.

What is not entered is left out of the value:

- An empty optional field or a switch nobody has set. An empty list given as `[]` stays `[]`.
  Clearing a nullable list makes it blank.
- An optional group that is empty, even after clearing an initial value. An incomplete optional
  group with only its field defaults is also left out.
- Spaces around typed text. A given text that was not changed stays as it is.
- An empty text in a required, non-nullable field counts as missing, unless it was given as the default or value.
