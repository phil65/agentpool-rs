use std::fs;

use script_engine::saved::{self, Fields};
use serde_json::json;

#[test]
fn later_folders_win_and_typescript_wins_within_a_folder() {
    let folder = tempfile::tempdir().unwrap();
    let first = folder.path().join("first");
    let last = folder.path().join("last");
    fs::create_dir(&first).unwrap();
    fs::create_dir(&last).unwrap();
    for path in [
        first.join("one.ts"),
        last.join("one.js"),
        last.join("two.ts"),
        last.join("two.js"),
        last.join("ignore.txt"),
    ] {
        fs::write(path, "").unwrap();
    }
    let files = saved::files([("first", first), ("last", last.clone())]).unwrap();
    assert_eq!(files.len(), 2);
    assert_eq!(files["one"].folder, "last");
    assert_eq!(files["one"].path, last.join("one.js"));
    assert_eq!(files["two"].path, last.join("two.ts"));
}

#[test]
fn inspect_reads_literals_without_running_code_and_checks_defaults() {
    let folder = tempfile::tempdir().unwrap();
    let path = folder.path().join("job.ts");
    fs::write(
        &path,
        r#"
        throw new Error('never run');
        export const meta = {about: 'Example', on: ['one', 'two']}
        export const options = {offset:{type:'integer', default:-2}}
        export const gives = {value:{type:'integer'}}
        export default function() {}
    "#,
    )
    .unwrap();
    let job = saved::inspect(&path).unwrap();
    assert_eq!(job.about, "Example");
    assert_eq!(job.on, ["one", "two"]);
    assert_eq!(job.gives.as_ref().unwrap()["value"]["type"], "integer");
    // Without an input declaration the options are supplied in both positions.
    let (args, set) = job.arguments(Fields::new()).unwrap();
    assert_eq!(args, json!({"offset":-2}));
    assert_eq!(args, set);

    fs::write(
        &path,
        "export const meta = {about: f()}; export default () => 1",
    )
    .unwrap();
    assert!(saved::read(&path).is_err());
    fs::write(
        &path,
        "export const meta = {about:'Example',on:['one',2]}; export default () => 1",
    )
    .unwrap();
    assert!(saved::read(&path).is_err());
    fs::write(
        &path,
        "export const options = {n:{type:'integer',default:false}}; export default () => 1",
    )
    .unwrap();
    assert!(saved::inspect(&path).is_err());
}

#[test]
fn inputs_keep_only_declared_properties_and_fill_nested_defaults() {
    let folder = tempfile::tempdir().unwrap();
    let path = folder.path().join("job.ts");
    fs::write(
        &path,
        r#"
        export const input = {
          rows: {type:'array', items:{type:'object', properties:{
            n:{type:'integer'}, label:{type:'string',default:'row'}
          }}},
          note: {type:'string',optional:true}
        }
        export const options = {fast:{type:'boolean',default:false}}
        export default (args) => args
    "#,
    )
    .unwrap();
    let job = saved::read(&path).unwrap();
    let args = |value| job.arguments(serde_json::from_value(value).unwrap());
    let (input, set) =
        args(json!({"rows":[{"n":1, "extra":2}], "note":null, "fast":true})).unwrap();
    assert_eq!(input, json!({"rows":[{"n":1,"label":"row"}]}));
    assert_eq!(set, json!({"fast":true}));
    let error = args(json!({"rows":[{}]})).unwrap_err();
    assert!(error.to_string().contains("rows[0].n"));
    assert!(args(json!({"rows":[], "extra":2})).is_err());
    assert!(args(json!({"rows":[{"n":"bad"}]})).is_err());
}

#[test]
fn decision_runs_pure_function_with_defaults_and_limits() {
    let decision = saved::Decision::compile(
        r#"
        export const meta = { about: "Test queue", on: "queue" }
        export const options = { most: { type: "integer", default: 2 } }
        export default function ({ waiting, running }, set) {
            if (running.length >= set.most) return
            return waiting[0]
        }
        "#
        .into(),
    )
    .unwrap();
    assert_eq!(
        decision
            .run(json!({"waiting": [{"id": 7}], "running": []}))
            .unwrap(),
        json!({"id": 7})
    );
    assert_eq!(
        decision
            .run(json!({"waiting": [{"id": 7}], "running": [{"id": 1}, {"id": 2}]}))
            .unwrap(),
        json!(null)
    );

    // Thrown error surfaces message.
    let throws = saved::Decision::compile(
        r#"
        export const meta = { about: "Broken", on: "queue" }
        export default function () { throw new Error("kaboom") }
        "#
        .into(),
    )
    .unwrap();
    assert!(
        throws
            .run(json!({}))
            .unwrap_err()
            .to_string()
            .contains("kaboom")
    );

    // Infinite loop hits the 100 ms timeout.
    let loops = saved::Decision::compile(
        r#"
        export const meta = { about: "Slow", on: "queue" }
        export default function () { while (true) {} }
        "#
        .into(),
    )
    .unwrap();
    assert!(
        loops
            .run(json!({}))
            .unwrap_err()
            .to_string()
            .contains("timed out")
    );
}
