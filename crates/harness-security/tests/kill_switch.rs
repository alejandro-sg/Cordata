//! H-12: the kill switch is a file under the Cordata home, read on every call.

#[test]
fn the_halt_file_stops_and_its_removal_resumes() {
    let dir = tempfile::tempdir().unwrap();
    assert!(harness_security::policy::halted_in(dir.path()).is_none());
    std::fs::write(dir.path().join(harness_security::policy::HALT_FILE), "").unwrap();
    let why = harness_security::policy::halted_in(dir.path()).unwrap();
    assert!(why.contains("halted") && why.contains("HALT"), "{why}");
    std::fs::remove_file(dir.path().join("HALT")).unwrap();
    assert!(harness_security::policy::halted_in(dir.path()).is_none(), "read every time, never cached");
}
