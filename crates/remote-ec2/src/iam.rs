//! The provisioner principal's tag-fenced policy (`cordata-provisioner`). Action names and condition keys are a sketch
//! to check against the Service Authorization Reference before R1 ships; the test pins what it may and may not hold.

use serde_json::{Value, json};

use crate::{TAG_KEY, TAG_VALUE};

pub fn policy() -> Value {
    let tagged = json!({ "StringEquals": { format!("aws:RequestTag/{TAG_KEY}"): TAG_VALUE } });
    let owned = json!({ "StringEquals": { format!("aws:ResourceTag/{TAG_KEY}"): TAG_VALUE } });
    json!({
        "Version": "2012-10-17",
        "Statement": [
            { "Sid": "LaunchOnlyTagged", "Effect": "Allow", "Action": "ec2:RunInstances", "Resource": "*", "Condition": tagged },
            // Tags only as part of a launch: the principal cannot tag an existing instance into the fence.
            { "Sid": "TagOnlyAtLaunch", "Effect": "Allow", "Action": "ec2:CreateTags", "Resource": "*",
              "Condition": { "StringEquals": { "ec2:CreateAction": "RunInstances", format!("aws:RequestTag/{TAG_KEY}"): TAG_VALUE } } },
            { "Sid": "LaunchDependencies", "Effect": "Allow", "Action": "ec2:RunInstances",
              "Resource": ["arn:aws:ec2:*::image/*", "arn:aws:ec2:*:*:subnet/*", "arn:aws:ec2:*:*:security-group/*",
                           "arn:aws:ec2:*:*:network-interface/*", "arn:aws:ec2:*:*:volume/*"] },
            { "Sid": "ManageOnlyTagged", "Effect": "Allow",
              "Action": ["ec2:StartInstances", "ec2:StopInstances", "ec2:TerminateInstances", "ec2:ModifyInstanceMetadataOptions"],
              "Resource": "*", "Condition": owned },
            { "Sid": "ReadOnly", "Effect": "Allow", "Action": ["ec2:DescribeInstances", "ec2:DescribeImages", "ec2:DescribeInstanceStatus"], "Resource": "*" }
        ]
    })
}
