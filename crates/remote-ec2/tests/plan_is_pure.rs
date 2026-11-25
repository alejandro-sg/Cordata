//! R1 gate: `plan` calls nothing, gives the same plan for the same spec, shows the cost before anything is spent,
//! and refuses what it cannot price or would make unsafe. The launch it plans has no AWS identity on the box.

use remote_ec2::{BoxSpec, PlanError, TAG_KEY, TAG_VALUE, iam, launch, plan};

fn spec() -> BoxSpec {
    BoxSpec::new("box", "us-east-1", "sg-0123456789abcdef0", "https://example.invalid/cordata-aarch64-musl.tar.gz", &"ab".repeat(32))
}

#[test]
fn the_same_spec_gives_the_same_plan_and_its_cost() {
    let (a, b) = (plan(&spec()).unwrap(), plan(&spec()).unwrap());
    assert_eq!(a, b, "pure: no clock, no randomness, no call");
    // t4g.medium $0.0336/h + IPv4 $0.005/h; 30 GB gp3 at $0.08.
    assert_eq!(a.cost.per_running_hour, 0.0386);
    assert_eq!(a.cost.per_stopped_month, 2.4);
    assert_eq!(a.cost.at_100_hours, 6.26);
    let shown = a.render();
    assert!(shown.contains("~$0.0386/h") && shown.contains("~$2.40/mo") && shown.contains("~$6.26 at 100 h/mo"), "{shown}");
    assert!(shown.contains("no instance profile") && shown.contains(&format!("tag {TAG_KEY}={TAG_VALUE}")));
}

#[test]
fn the_planned_launch_has_no_aws_identity_and_stops_itself() {
    let p = plan(&spec()).unwrap();
    let l = &p.launch;
    assert_eq!(l.iam_instance_profile, None);
    assert!(l.metadata.http_tokens_required && l.metadata.hop_limit == 1);
    assert_eq!(l.shutdown_behavior, "stop");
    assert!(l.disk_encrypted && l.disk_type == "gp3" && l.disk_gb == 30);
    assert!(l.tags.contains(&(TAG_KEY.to_owned(), TAG_VALUE.to_owned())));
    assert!(l.image_id.is_empty(), "the AMI is looked up at apply, by owner and name");
    assert!(l.user_data.contains(launch::TAILSCALE_KEY_PLACEHOLDER), "a plan never holds the real key");
    assert!(l.user_data.contains(&format!("echo '{}''  /tmp/cordata.tar.gz' | sha256sum -c -", "ab".repeat(32))), "the binaries are checked");
    let script = &l.user_data;
    let (trap, timer, net) = (script.find("trap 'systemctl poweroff' EXIT").unwrap(), script.find("--install-idle-timer").unwrap(), script.find("tailscale up").unwrap());
    assert!(trap < timer && timer < net, "a failure powers the box off, and the idle timer is in before anything reaches out");
    assert!(script.contains("signed-by=/etc/apt/keyrings/claude-code.asc") && script.trim_end().ends_with("trap - EXIT"));
}

#[test]
fn what_cannot_be_priced_or_would_be_unsafe_is_refused() {
    let with = |f: fn(&mut BoxSpec)| {
        let mut s = spec();
        f(&mut s);
        plan(&s)
    };
    assert!(matches!(with(|s| s.instance_type = "p5.48xlarge".into()), Err(PlanError::UnknownPrice(_))));
    assert!(with(|s| s.name = "Box; rm -rf /".into()).is_err());
    assert!(with(|s| s.security_group_id = "default".into()).is_err());
    assert!(with(|s| s.binaries_sha256 = "abc".into()).is_err());
    assert!(with(|s| s.binaries_url = "http://example.invalid/x".into()).is_err());
    assert!(with(|s| s.disk_gb = 4).is_err());
    assert!(matches!(with(|s| s.region = "eu-west-1".into()), Err(PlanError::UnknownPrice(_))), "a region with no price is refused");
    assert!(with(|s| s.instance_type = "t3a.medium".into()).is_err(), "an amd64 type with the arm64 image is refused");
}

#[test]
fn the_iam_policy_is_tag_fenced_and_grants_no_inbound_or_identity() {
    let policy = iam::policy();
    let text = policy.to_string();
    for forbidden in ["AuthorizeSecurityGroupIngress", "iam:PassRole", "CreateSecurityGroup", "\"ec2:*\"", "AssociateIamInstanceProfile"] {
        assert!(!text.contains(forbidden), "{forbidden}");
    }
    let statements = policy["Statement"].as_array().unwrap();
    let tag = statements.iter().find(|s| s["Action"] == "ec2:CreateTags").unwrap();
    assert_eq!(tag["Condition"]["StringEquals"]["ec2:CreateAction"], "RunInstances", "tags only at launch: nothing can be tagged into the fence");
    assert!(!statements.iter().any(|s| s["Action"].as_array().is_some_and(|a| a.iter().any(|x| x == "ec2:CreateTags"))));
    for sid in ["LaunchOnlyTagged", "ManageOnlyTagged"] {
        let s = statements.iter().find(|s| s["Sid"] == sid).unwrap();
        assert!(s["Condition"].to_string().contains(&format!("/{TAG_KEY}\":\"{TAG_VALUE}")), "{sid} is fenced by the tag");
    }
}
