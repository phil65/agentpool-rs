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
assert_eq!(
    form.submit(),
    Some(json!({ "task": "Fix the parser.", "rounds": 2, "tags": ["bug"] })),
);
```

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
| all others: `$ref`, `anyOf`, `allOf`, tuples, several types, objects without `properties` | JSON text |

`title`, `description`, `default` and `required` are those of JSON Schema. The form checks the whole
value against the schema even when a field has a problem. This covers `pattern`, `uniqueItems` and
the schema behind a local `$ref`. It skips this check for invalid schemas and external references.

What is not entered is left out of the value:

- An empty optional field or a switch nobody has set. An empty list is `[]` if there was a default or value.
- An optional group that is empty, even after clearing an initial value. An incomplete optional
  group with only its field defaults is also left out.
- Spaces around typed text. A given text that was not changed stays as it is.
- An empty text in a required field counts as missing, unless it was given as the default or value.

`Form::from_fields` takes fields that do not come from a schema.
