//! A refused `CORDATA_HOME` stays refused everywhere this process looks or hands the environment on: reads, the
//! injected `vars()` map and every child built through `for_child` (harness RFC M2a: the old `enforce` removed the
//! variable instead). Its own test binary, so setting the variable races no other test.

use std::ffi::OsStr;

#[test]
fn a_refused_home_reaches_no_reader_and_no_child() {
    // SAFETY: the only test in this binary; nothing else reads or writes the environment.
    unsafe { std::env::set_var("CORDATA_HOME", "relative/planted") };
    harness_security::env::enforce();
    assert_eq!(harness_security::env::var_cordata_home(), None, "the reads answer as if it were gone");
    assert!(!harness_security::env::vars().contains_key("CORDATA_HOME"), "the injected map leaves it out");
    let home = harness_security::env::cordata_home().unwrap_or_default();
    assert!(!home.starts_with("relative"), "{}", home.display());
    let mut child = std::process::Command::new("true");
    harness_security::env::for_child(&mut child);
    let removed = child.get_envs().any(|(k, v)| k == OsStr::new("CORDATA_HOME") && v.is_none());
    assert!(removed, "a child is started without it");
    assert!(harness_security::HarnessEnv::from_process().refused.is_some());
}
