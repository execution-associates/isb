//! Exercise the pod tools without starting a daemon or its background workers.

#[allow(dead_code)]
mod common;

use isb::server::{Caller, Registry};
use isb::{Client, Sandbox};
use serde_json::{Value, json};
use std::time::{Duration, Instant};

#[test]
fn nginx_pod() {
    if !common::enabled() {
        return;
    }
    let org = common::test_org();
    let base = Client::new();
    let client = isb::org::client(&base, &org);
    let mut registry = Registry::new();
    isb::daemon::pods::register(&mut registry, base, None).unwrap();
    let call = |tool: &str, mut args: Value| {
        args["org"] = json!(org);
        let t = registry.tools().iter().find(|t| t.name == tool).unwrap();
        (t.handler)(args, &Caller::Local { uid: None }).unwrap_or_else(|e| panic!("{tool}: {e}"))
    };
    let mut request = json!({
        "name":"web", "namespace":"demo", "uid":"test-uid",
        "spec":{"image":"docker:nginx:1.27", "restart":"always",
            "files":[{"path":"/usr/share/nginx/html/test.txt", "mode":420, "content_b64":"b25l"}]}
    });
    let applied = call("pod_apply", request.clone());
    let name = "pod-demo-web";
    assert_eq!(applied["pods"][0]["instance"], name);
    let started = Instant::now();
    loop {
        let status = call("pod_status", json!({"namespace":"demo", "name":"web"}));
        let pod = &status["pods"][0];
        if pod["phase"] == "Running" && pod["ip"].as_str().is_some_and(|s| !s.is_empty()) {
            assert_eq!(pod["ready"], true);
            eprintln!("pod_status {pod}");
            break;
        }
        assert!(
            started.elapsed() < Duration::from_secs(60),
            "waiting for nginx: {status}"
        );
        std::thread::sleep(Duration::from_millis(500));
    }
    let sb = Sandbox::get(&client, name).unwrap();
    let info = sb.info().unwrap();
    assert_eq!(info.config["user.isb.kind"], "pod");
    assert!(!info.config.contains_key("user.isb.expires_at"));
    let file = || {
        client
            .read_file(name, "/usr/share/nginx/html/test.txt")
            .unwrap()
            .unwrap()
    };
    assert_eq!(file(), b"one");
    request["spec"]["files"][0]["content_b64"] = json!("dHdv");
    call("pod_apply", request);
    assert_eq!(file(), b"two");
    assert_eq!(info.created_at, sb.info().unwrap().created_at);
    let started = Instant::now();
    loop {
        let log = call("pod_logs", json!({"name":name, "tail":5, "since":"10s"}));
        if !log["lines"].as_array().unwrap().is_empty() {
            eprintln!("pod_logs {log}");
            break;
        }
        assert!(
            started.elapsed() < Duration::from_secs(30),
            "waiting for nginx output"
        );
        std::thread::sleep(Duration::from_millis(500));
    }
    let initial = call(
        "pod_logs",
        json!({"name":name,"follow":true,"timestamps":true,"tail":1}),
    );
    assert_eq!(initial["done"], false);
    let line = initial["lines"][0].as_str().unwrap();
    assert!(isb::history::rfc3339_ms(line.split_once(' ').unwrap().0).is_some());
    let next = call(
        "pod_logs",
        json!({"name":name,"follow":true,"cursor":initial["cursor"],"run":initial["run"]}),
    );
    assert!(next["cursor"].as_u64() >= initial["cursor"].as_u64());
    assert_eq!(next["run"], initial["run"]);
    // Attach to the existing console and detach without replacing nginx.
    let mut console = client.attach_console(name, 80, 24).unwrap();
    console.resize(90, 30).unwrap();
    drop(console);
    assert_eq!(sb.info().unwrap().status, "Running");
    sb.restart().unwrap();
    let previous = call(
        "pod_logs",
        json!({"name":name,"previous":true,"timestamps":true}),
    );
    assert!(previous["lines"].as_array().unwrap().contains(&json!(line)));
    for args in [
        json!({"name":name, "grace_seconds":5}),
        json!({"name":"web", "namespace":"demo"}),
    ] {
        let deleted = call("pod_delete", args);
        eprintln!("pod_delete {deleted}");
    }
    assert!(Sandbox::get(&client, name).unwrap_err().is_not_found());
    assert_eq!(
        call("pod_status", json!({"namespace":"demo", "name":"web"})),
        json!({"pods":[]})
    );
}

#[test]
fn pod_service_dns() {
    if !common::enabled() {
        return;
    }
    let org = common::test_org();
    let base = Client::new();
    let client = isb::org::client(&base, &org);
    let mut registry = Registry::new();
    isb::daemon::pods::register(&mut registry, base, None).unwrap();
    let call = |tool: &str, mut args: Value| {
        args["org"] = json!(org);
        let t = registry.tools().iter().find(|t| t.name == tool).unwrap();
        (t.handler)(args, &Caller::Local { uid: None }).unwrap_or_else(|e| panic!("{tool}: {e}"))
    };
    for name in ["backend", "client"] {
        call(
            "pod_apply",
            json!({"name":name,"namespace":"demo","uid":name,"spec":{
            "image":"docker:nginx:1.27", "dns_search":["demo.svc.cluster.local","svc.cluster.local","cluster.local"]}}),
        );
    }
    let deadline = Instant::now() + Duration::from_secs(60);
    let ip = loop {
        let status = call("pod_status", json!({"namespace":"demo","name":"backend"}));
        if let Some(ip) = status["pods"][0]["ip"].as_str().filter(|ip| !ip.is_empty()) {
            break ip.to_owned();
        }
        assert!(Instant::now() < deadline, "waiting for backend: {status}");
        std::thread::sleep(Duration::from_millis(250));
    };
    call(
        "pod_dns_set",
        json!({"records":{"web.demo.svc.cluster.local":[ip],"backend.web.demo.svc.cluster.local":[ip]}}),
    );
    let sb = Sandbox::get(&client, "pod-demo-client").unwrap();
    for name in [
        "web.demo.svc.cluster.local",
        "web.demo",
        "web",
        "backend.web.demo.svc.cluster.local",
    ] {
        loop {
            let out = sb.exec(["getent", "ahostsv4", name]).unwrap();
            if out.stdout_text().split_whitespace().next() == Some(&ip) {
                eprintln!("{name} -> {ip}");
                break;
            }
            assert!(
                Instant::now() < deadline,
                "{name}: {:?}",
                client
                    .read_file("pod-demo-client", "/etc/resolv.conf")
                    .unwrap()
                    .map(|b| String::from_utf8_lossy(&b).into_owned())
            );
            std::thread::sleep(Duration::from_millis(250));
        }
    }
    call("pod_dns_set", json!({"records":{}}));
    for name in ["backend", "client"] {
        call("pod_delete", json!({"namespace":"demo","name":name}));
    }
}
