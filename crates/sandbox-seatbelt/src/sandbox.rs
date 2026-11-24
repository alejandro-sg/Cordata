//! `SeatbeltSandbox`: `harness_sandbox::Sandbox` on macOS's `sandbox-exec`, with the chat profile.

use harness_sandbox::{BoxFuture, Capabilities, ConfinedChild, Confinement, ExecPlan, Exit, Sandbox, SandboxError, Unavailable};

/// The Seatbelt backend. A failed probe refuses every command (H-01, fail closed).
#[derive(Debug, Default, Clone, Copy)]
pub struct SeatbeltSandbox;

fn validate_plan(plan: &ExecPlan, confinement: &Confinement) -> Result<(), SandboxError> {
    if plan.argv.is_empty() {
        return Err(SandboxError::Spawn("nothing to run".into()));
    }
    if let Some(why) = harness_sandbox::refused_env(plan) {
        return Err(SandboxError::Spawn(why));
    }
    // The plan says only where to start; what is writable is the confinement's alone. A folder outside the
    // writable roots is refused rather than made writable (a tool's plan is not trusted to widen them).
    let inside = |root: &std::path::Path| plan.cwd.starts_with(root) || real(&plan.cwd).starts_with(real(root));
    if !inside(&confinement.project) && !confinement.write_roots.iter().any(|r| inside(r)) {
        return Err(SandboxError::Spawn(format!("refused: {} is outside the confinement's writable folders", plan.cwd.display())));
    }
    Ok(())
}

impl Sandbox for SeatbeltSandbox {
    fn probe(&self) -> Result<Capabilities, Unavailable> {
        if crate::chat::available() {
            Ok(Capabilities { backend: "seatbelt", egress_rules: false })
        } else {
            Err(Unavailable(crate::chat::UNAVAILABLE.into()))
        }
    }

    fn run<'a>(&'a self, plan: ExecPlan, confinement: &'a Confinement) -> BoxFuture<'a, Result<Exit, SandboxError>> {
        Box::pin(async move {
            validate_plan(&plan, confinement)?;
            let view = crate::chat::Confinement { project: &confinement.project, network: confinement.network, writable: &confinement.write_roots };
            let timeout = plan.timeout.map_or(confinement.timeout, |t| t.min(confinement.timeout));
            crate::chat::exec(&plan.argv, &plan.cwd, &plan.env, &view, timeout).await
        })
    }

    fn spawn_stdio<'a>(&'a self, plan: ExecPlan, confinement: &'a Confinement) -> BoxFuture<'a, Result<ConfinedChild, SandboxError>> {
        Box::pin(async move {
            validate_plan(&plan, confinement)?;
            let view = crate::chat::Confinement { project: &confinement.project, network: confinement.network, writable: &confinement.write_roots };
            crate::chat::spawn_stdio(&plan.argv, &plan.cwd, &plan.env, &view).await
        })
    }
}

fn real(path: &std::path::Path) -> std::path::PathBuf {
    path.canonicalize().unwrap_or_else(|_| path.to_path_buf())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[tokio::test]
    async fn the_trait_runs_an_argv_confined_or_refuses() {
        let sandbox = SeatbeltSandbox;
        let dir = tempfile::tempdir().unwrap();
        let confinement = Confinement { project: dir.path().to_path_buf(), write_roots: vec![], network: false, timeout: Duration::from_secs(10) };
        let plan = ExecPlan::new(dir.path(), ["/bin/echo", "$(id)"]);
        match sandbox.probe() {
            Err(_) => assert!(matches!(sandbox.run(plan, &confinement).await, Err(SandboxError::Unavailable(_))), "fail closed"),
            Ok(caps) => {
                assert_eq!(caps.backend, "seatbelt");
                let exit = sandbox.run(plan, &confinement).await.unwrap();
                assert_eq!((exit.code, exit.output.as_str()), (Some(0), "$(id)\n"), "an argv, never a shell");
                let elsewhere = ExecPlan::new("/usr/local/bin", ["/usr/bin/true"]);
                assert!(matches!(sandbox.run(elsewhere, &confinement).await, Err(SandboxError::Spawn(why)) if why.contains("outside")), "a plan cannot widen the writable roots");
            }
        }
    }
}

#[cfg(test)]
mod plan_env {
    use super::*;
    use std::time::Duration;

    /// R0b review: a plan cannot reset the variables the scrub chose (PATH, HOME, loader variables).
    #[tokio::test]
    async fn a_plan_cannot_override_protected_variables() {
        let dir = tempfile::tempdir().unwrap();
        let confinement = Confinement { project: dir.path().to_path_buf(), write_roots: vec![], network: false, timeout: Duration::from_secs(5) };
        for (k, v) in [("PATH", "/tmp/evil"), ("DYLD_INSERT_LIBRARIES", "/tmp/x.dylib"), ("LD_PRELOAD", "/tmp/x.so"), ("BASH_ENV", "/tmp/rc"), ("home", "/tmp")] {
            let plan = ExecPlan::new(dir.path(), ["/usr/bin/true"]).with_env([(k.to_owned(), v.to_owned())]);
            assert!(matches!(SeatbeltSandbox.run(plan, &confinement).await, Err(SandboxError::Spawn(why)) if why.contains(k)), "{k}");
        }
        let fine = ExecPlan::new(dir.path(), ["/usr/bin/true"]).with_env([("GITHUB_TOKEN_PLACEHOLDER".to_owned(), "x".to_owned())]);
        assert!(harness_sandbox::refused_env(&fine).is_none());
    }
}
