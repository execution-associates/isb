//! One isolated project for the policy snapshot, DNS records and NIC changes.
#[allow(dead_code)]
mod common;
use isb::server::{Caller, Registry};
use isb::{Client, Sandbox};
use serde_json::{Value, json};
use std::time::{Duration, Instant};

#[test]
fn pod_acl() {
    if !common::enabled() {
        return;
    }
    let org = common::create_test_org(false);
    let base = Client::new();
    let client = isb::org::client(&base, &org);
    let mut registry = Registry::new();
    isb::daemon::pods::register(&mut registry, base.clone(), None).unwrap();
    let call = |tool: &str, mut args: Value| {
        args["org"] = json!(org);
        let t = registry.tools().iter().find(|t| t.name == tool).unwrap();
        (t.handler)(args, &Caller::Local { uid: None }).unwrap_or_else(|e| panic!("{tool}: {e}"))
    };
    let status =
        |name: &str| call("pod_status", json!({"namespace":"demo","name":name}))["pods"][0].clone();
    let create = |name: &str| {
        call(
            "pod_apply",
            json!({"namespace":"demo","name":name,"uid":name,"spec":{"image":"docker:busybox:1.37","prefer_cached":true,"command":["sh","-ec","echo ok > /tmp/index.html; exec httpd -f -p 8080 -h /tmp"],"readiness":{"http_get":{"port":8080,"path":"/"},"period_seconds":1,"failure_threshold":1}}}),
        );
        let deadline = Instant::now() + Duration::from_secs(60);
        loop {
            let s = status(name);
            if s["ready"] == true
                && let Some(ip) = s["ip"].as_str().filter(|v| !v.is_empty())
            {
                break (
                    Sandbox::get(&client, &format!("pod-demo-{name}")).unwrap(),
                    ip.to_owned(),
                );
            }
            assert!(Instant::now() < deadline, "waiting for {name}: {s}");
            std::thread::sleep(Duration::from_millis(300));
        }
    };
    let a = create("client");
    let b = create("other");
    let server = create("server");

    for x in [&a, &b, &server] {
        for y in [&a, &b, &server] {
            if x.1 != y.1 {
                reaches(x, y, true)
            }
        }
    }
    call(
        "pod_dns_set",
        json!({"records":{"client.demo.svc.cluster.local":[a.1]}}),
    );
    let policy = |rules: Value, egress: bool| json!({"pods":[{"namespace":"demo","name":"server","uid":"server","ingress":{"isolated":true,"rules":rules},"egress":{"isolated":egress}}]});
    call("pod_acl_set", policy(json!([]), false));
    let mut stale = policy(json!([{"peers":[b.1]}]), false);
    stale["pods"][0]["uid"] = json!("old");
    call("pod_acl_set", stale);
    reaches(&a, &server, false);
    reaches(&b, &server, false);
    reaches(&server, &a, true);
    check_dns(&server.0, &a.1);
    assert_eq!(status("server")["ready"], true);
    let allow = policy(
        json!([{"peers":[a.1],"port":8080,"end_port":8081,"protocol":"TCP"}]),
        true,
    );
    call("pod_acl_set", allow.clone());
    call("pod_acl_set", allow.clone());
    reaches(&a, &server, true);
    reaches(&b, &server, false);
    reaches(&server, &b, false);
    // Change just the rules on an attached ACL without changing NIC defaults.
    call(
        "pod_acl_set",
        policy(json!([{"peers":[b.1],"port":8080,"protocol":"TCP"}]), true),
    );
    reaches(&a, &server, false);
    reaches(&b, &server, true);
    call(
        "pod_acl_set",
        policy(json!([{"peers":["0.0.0.0/0"]}]), true),
    );
    reaches(&a, &server, true);
    check_dns(&server.0, &a.1);
    assert_eq!(status("server")["ready"], true);
    call("pod_acl_set", json!({"pods":[]}));
    reaches(&a, &server, true);
    reaches(&b, &server, true);
    reaches(&server, &b, true);
    let acl = format!(
        "/1.0/network-acls/{}",
        isb::org::pod_acl::name(&client, server.0.name())
    );
    assert!(base.get_opt(&acl).unwrap().is_none());
    call("pod_acl_set", allow);
    call(
        "pod_delete",
        json!({"namespace":"demo","name":"server","grace_seconds":0}),
    );
    assert!(base.get_opt(&acl).unwrap().is_none());
}

fn reaches(from: &(Sandbox, String), to: &(Sandbox, String), expected: bool) {
    let out = from
        .0
        .exec([
            "timeout",
            "4",
            "wget",
            "-qO-",
            &format!("http://{}:8080/", to.1),
        ])
        .unwrap();
    assert_eq!(
        out.success(),
        expected,
        "{} -> {}: {}",
        from.0.name(),
        to.0.name(),
        out.stderr_text()
    );
    if expected {
        assert_eq!(out.stdout_text(), "ok\n");
    }
}

fn check_dns(server: &Sandbox, ip: &str) {
    let dns = server
        .exec(["nslookup", "client.demo.svc.cluster.local"])
        .unwrap();
    assert!(
        dns.stdout_text().contains(ip),
        "{} {}",
        dns.stdout_text(),
        dns.stderr_text()
    );
}
