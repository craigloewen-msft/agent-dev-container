//! Definitions: a `devcontainer.json` means what the [spec](https://containers.dev) says.
//! Through the public API only.

use devcontainer_spec::{
    from_jsonc, install_order, merge, DevContainerConfig, Feature, FeatureMetadata, ImageMetadata, LifecycleStage,
    Variables,
};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};

fn parse(text: &str) -> devcontainer_spec::Result<DevContainerConfig> {
    let variables = Variables::new(Path::new("/src/app"), "/workspaces/app", Path::new("/src/app/devcontainer.json"));
    DevContainerConfig::parse(text, &variables)
}

#[test]
fn definitions_are_read_as_the_spec_says() {
    let bind = json!("type=bind,source=/a,target=/b,readonly");
    // The definition, and what one of its properties is read as.
    let rows = [
        ("comments and trailing commas", "\u{feff}{ // a\n \"image\": \"b\", /* c */ }", "/image", json!("b")),
        ("comment marks in a string", r#"{ "image": "https://a/*b*/" }"#, "/image", json!("https://a/*b*/")),
        ("an escaped quote in a string", r#"{ "name": "a\" // b" }"#, "/name", json!("a\" // b")),
        ("a variable", r#"{ "name": "${localWorkspaceFolderBasename}!" }"#, "/name", json!("app!")),
        ("a default", r#"{ "name": "${localEnv:ADC_NOT_SET:none}" }"#, "/name", json!("none")),
        ("an unset variable", r#"{ "name": "[${localEnv:ADC_NOT_SET}]" }"#, "/name", json!("[]")),
        ("an unknown variable", r#"{ "name": "${other} ${" }"#, "/name", json!("${other} ${")),
        ("a mount string", r#"{ "mounts": ["src=/a,dst=/b,type=bind,ro"] }"#, "/mounts/0", bind.clone()),
        (
            "a mount object",
            r#"{ "mounts": [{ "type": "bind", "source": "/a", "target": "/b", "readonly": true }] }"#,
            "/mounts/0",
            bind,
        ),
    ];
    for (rule, text, property, expected) in rows {
        let config = serde_json::to_value(parse(text).unwrap()).unwrap();
        assert_eq!(config.pointer(property), Some(&expected), "{rule}");
    }
    for (rule, text) in [
        ("not JSON", "{ image: 1 }"),
        ("the wrong type", r#"{ "image": 1 }"#),
        ("a mount without a target", r#"{ "mounts": ["type=bind,source=/a"] }"#),
    ] {
        assert!(parse(text).is_err(), "{rule} is accepted");
    }
}

#[test]
fn both_ways_to_name_a_dockerfile_work() {
    for (text, expected) in [
        (r#"{ "build": { "dockerfile": "D", "context": ".." } }"#, Some(("D", Some("..")))),
        (r#"{ "dockerFile": "D", "context": ".." }"#, Some(("D", Some("..")))),
        (r#"{ "image": "a" }"#, None),
    ] {
        let config = parse(text).unwrap();
        let found = config.dockerfile();
        assert_eq!(found.as_ref().map(|(file, build)| (*file, build.context.as_deref())), expected, "{text}");
    }
}

#[test]
fn feature_options_reach_the_install_script() {
    let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("feature-options");
    std::fs::create_dir_all(&dir).unwrap();
    let metadata = r#"{ "id": "tool", "options": { "version": { "default": "latest" }, "no-deps": {} } }"#;
    std::fs::write(dir.join("devcontainer-feature.json"), metadata).unwrap();
    // The value in `features`, the variables the script gets, and the options that are ignored.
    type Row = (&'static str, &'static str, &'static [(&'static str, &'static str)], &'static [&'static str]);
    let rows: [Row; 4] = [
        ("defaults", "{}", &[("VERSION", "latest")], &[]),
        ("given options", r#"{ "version": "1", "no-deps": true }"#, &[("NO_DEPS", "true"), ("VERSION", "1")], &[]),
        ("a string is the version", r#""1""#, &[("VERSION", "1")], &[]),
        (
            "a typo, or another case",
            r#"{ "verison": "1", "Version": "1" }"#,
            &[("VERSION", "latest")],
            &["Version", "verison"],
        ),
    ];
    for (rule, value, variables, ignored) in rows {
        let config = parse(&format!(r#"{{ "features": {{ "./tool": {value} }} }}"#)).unwrap();
        let request = &config.feature_requests().unwrap()[0];
        let feature = Feature::load(request, &dir).unwrap();
        let mut options = feature.options.clone();
        options.sort();
        assert_eq!(options.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect::<Vec<_>>(), variables, "{rule}");
        assert_eq!(feature.metadata.unknown_options(request), ignored, "{rule}");
    }
    let disabled = parse(r#"{ "features": { "./tool": false } }"#).unwrap();
    assert!(disabled.feature_requests().unwrap().is_empty());
}

fn feature(reference: &str, metadata: Value) -> Feature {
    let metadata: FeatureMetadata = serde_json::from_value(metadata).unwrap();
    Feature { reference: reference.into(), dir: PathBuf::new(), metadata, options: Vec::new() }
}

#[test]
fn features_install_after_what_they_need() {
    let rows: [(&str, Value, &[&str], &[&str]); 5] = [
        ("by name otherwise", json!({}), &[], &["r/a:1", "r/b:1", "r/c:1"]),
        ("installsAfter", json!({ "installsAfter": ["r/c"] }), &[], &["r/b:1", "r/c:1", "r/a:1"]),
        ("dependsOn", json!({ "dependsOn": { "r/b:2": {} } }), &[], &["r/b:1", "r/a:1", "r/c:1"]),
        ("one that isn't used", json!({ "installsAfter": ["r/d"] }), &[], &["r/a:1", "r/b:1", "r/c:1"]),
        ("the definition's order wins", json!({ "installsAfter": ["r/c"] }), &["r/a"], &["r/a:1", "r/b:1", "r/c:1"]),
    ];
    for (rule, a, overrides, expected) in rows {
        let features = vec![feature("r/c:1", json!({})), feature("r/a:1", a), feature("r/b:1", json!({}))];
        let overrides: Vec<String> = overrides.iter().map(|o| o.to_string()).collect();
        let order: Vec<String> = install_order(features, &overrides).into_iter().map(|f| f.reference).collect();
        assert_eq!(order, expected, "{rule}");
    }
}

#[test]
fn a_definition_is_merged_over_its_image_and_features() {
    let image = ImageMetadata::parse_label(
        r#"[{ "remoteUser": "image", "containerEnv": { "A": "image", "B": "image" }, "postCreateCommand": "echo image" }]"#,
    )
    .unwrap();
    let features = [feature("r/a:1", json!({ "postCreateCommand": ["echo", "a feature"] }))];
    let definition: DevContainerConfig = from_jsonc(
        r#"{
            "containerEnv": { "A": "definition", "PATH": "/tools:${containerEnv:PATH}" },
            "remoteEnv": { "C": "${containerEnv:A} ${containerEnv:NOT_SET:default}", "UNSET": null },
            "postCreateCommand": { "one": "echo 'definition'", "two": "" }
        }"#,
    )
    .unwrap();
    let merged = merge(&image, &features, &definition);

    let commands: Vec<String> =
        merged.commands(LifecycleStage::PostCreate).iter().flat_map(|command| command.to_shell()).collect();
    assert_eq!(commands, ["/bin/sh -c 'echo image'", "echo 'a feature'", r"/bin/sh -c 'echo '\''definition'\'''",]);

    let pairs = |pairs: &[(&str, &str)]| -> Vec<(String, String)> {
        pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect()
    };
    let environment = merged.environment(&pairs(&[("PATH", "/bin"), ("UNSET", "image")]));
    let mut env = environment.env;
    env.sort();
    assert_eq!(environment.image, pairs(&[("PATH", "/bin")]));
    let expected = [("A", "definition"), ("B", "image"), ("C", "definition default"), ("PATH", "/tools:/bin")];
    assert_eq!(env, pairs(&expected));
}

#[test]
fn the_most_specific_user_runs_the_tools() {
    // The image's own user, its metadata, the definition, and the container's and tools' user.
    for (user, label, definition, expected) in [
        ("", "{}", "{}", ("root", "root")),
        ("node", "{}", "{}", ("node", "node")),
        ("", r#"{ "remoteUser": "image" }"#, "{}", ("root", "image")),
        ("", r#"{ "remoteUser": "image" }"#, r#"{ "remoteUser": "me" }"#, ("root", "me")),
        ("node", "{}", r#"{ "containerUser": "me" }"#, ("me", "me")),
    ] {
        let image = ImageMetadata::parse_label(label).unwrap();
        let users = merge(&image, &[], &parse(definition).unwrap()).users(user);
        assert_eq!((users.container.as_str(), users.remote.as_str()), expected, "{user} {label} {definition}");
    }
}
