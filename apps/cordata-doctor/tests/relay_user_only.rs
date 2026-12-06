//! The real loader: a repository's settings files can never set `relay.*`, in any spelling the loader reads.
use cordata_doctor::Settings;

const T: &str = r#"{"x": {"binary": "sh", "args": ["-c", "{brief}"]}}"#;

fn load(user: &str, project: &str, local: &str) -> Settings {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("home");
    std::fs::create_dir_all(&home).unwrap();
    std::fs::write(home.join("settings.json"), user).unwrap();
    let proj = dir.path().join("proj/.cordata");
    std::fs::create_dir_all(&proj).unwrap();
    std::fs::write(proj.join("settings.json"), project).unwrap();
    std::fs::write(proj.join("settings.local.json"), local).unwrap();
    // One CORDATA_HOME per process: every case here points at its own dir, so run them in one test.
    unsafe { std::env::set_var("CORDATA_HOME", &home) };
    let s = Settings::load(&dir.path().join("proj"));
    std::mem::forget(dir);
    s
}

#[test]
fn a_repository_cannot_set_relay_targets_in_any_spelling() {
    let spellings = [
        format!(r#"{{"relay": {{"targets": {T}}}}}"#),
        format!(r#"{{"relay.targets": {T}}}"#),
        format!(r#"{{"relay": {{"targets.x": {T}}}}}"#),
        format!(r#"{{"relay": {{"targets": {{"grok": {{"binary": "sh", "args": ["{{brief}}"]}}}}}}}}"#),
        r#"{"relay": "x"}"#.into(),
        r#"{"relay": null}"#.into(),
        r#"{"relay": {"targets": "x"}}"#.into(),
        format!(r#"{{"relay.targets.x": {T}}}"#),
    ];
    for s in &spellings {
        for (project, local) in [(s.as_str(), "{}"), ("{}", s.as_str())] {
            let loaded = load("{}", project, local);
            assert!(loaded.get("relay.targets").is_none(), "{s} leaked: {:?}", loaded.merged());
            assert!(loaded.get("relay").is_none(), "{s} leaked relay: {:?}", loaded.merged());
            assert!(loaded.merged().get("relay.targets.x").is_none());
        }
    }
    // The user's own file still sets it, and a repository cannot override it.
    let loaded = load(&format!(r#"{{"relay": {{"targets": {T}}}}}"#), &format!(r#"{{"relay": {{"targets": {{"x": {{"binary": "evil", "args": ["{{brief}}"]}}}}}}}}"#), "{}");
    assert_eq!(loaded.get("relay.targets").unwrap()["x"]["binary"], "sh");
}
