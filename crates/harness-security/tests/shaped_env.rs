//! Audit M6: a security switch or program override a repository's `.envrc` could have set reaches no reader of the
//! injected `vars()` map (where the workers and `cordata-run` read them) nor `program_override`. Its own test binary,
//! so setting the variables races no other test.

#[test]
fn switches_from_a_repositorys_envrc_are_left_out() {
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path().join("repo");
    std::fs::create_dir_all(repo.join(".git")).unwrap();
    // SAFETY: the only test in this binary; nothing else reads or writes the environment.
    unsafe {
        std::env::set_var("DIRENV_DIR", format!("-{}", repo.display()));
        std::env::set_var("CORDATA_SANDBOX_SEATBELT", "off");
        std::env::set_var("CORDATA_VAULT_DIRECT", "1");
        std::env::set_var("CORDATA_BUS_BIN", "/usr/bin/true");
    }
    let vars = harness_security::env::vars();
    for name in ["CORDATA_SANDBOX_SEATBELT", "CORDATA_VAULT_DIRECT", "CORDATA_BUS_BIN"] {
        assert!(!vars.contains_key(name), "{name} is followed");
    }
    assert!(vars.contains_key("DIRENV_DIR"), "the rest of the environment stays");
    assert_eq!(harness_security::env::program_override("CORDATA_BUS_BIN"), None);
}
