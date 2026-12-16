//! Exercise the pod tools without starting a daemon or its background workers.

#[allow(dead_code)]
mod common;

use isb::server::{Caller, Registry};
use isb::{Client, Sandbox};
use serde_json::{Value, json};
use std::time::{Duration, Instant};

// Both DNS tests publish a complete snapshot under the same owner.
static DNS_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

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
    call("pod_apply", request.clone());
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
    verify_probes(&client, &call, request);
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
    let _dns = DNS_LOCK.lock().unwrap();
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

fn verify_probes(client: &Client, call: &impl Fn(&str, Value) -> Value, mut request: Value) {
    let pid = || {
        match client.get("/1.0/instances/pod-demo-web/state") {
            Ok(state) => state["pid"].as_u64().unwrap_or(0),
            // Incus can lose the old PID before reporting Stopped.
            Err(isb::Error::Api {
                status: 500,
                message,
                ..
            }) if message == "Invalid PID -1" => 0,
            Err(e) => panic!("nginx state: {e}"),
        }
    };
    let original = pid();
    assert_ne!(original, 0);
    request["spec"]["startup"] = json!({"tcp_socket":80,"period_seconds":1,"failure_threshold":10});
    request["spec"]["readiness"] = json!({"http_get":{"port":80,"path":"/test.txt"},"success_threshold":2,"failure_threshold":1,"period_seconds":1});
    request["spec"]["liveness"] =
        json!({"exec":["/bin/true"],"period_seconds":1,"failure_threshold":2});
    let applied = call("pod_apply", request.clone());
    assert_eq!(applied["pods"][0]["ready"], false);
    let wait_ready = |expected: bool| {
        let start = Instant::now();
        loop {
            let status = call("pod_status", json!({"namespace":"demo","name":"web"}));
            if status["pods"][0]["ready"] == expected {
                break;
            }
            assert!(
                start.elapsed() < Duration::from_secs(30),
                "ready={expected}: {status}"
            );
            std::thread::sleep(Duration::from_millis(250));
        }
    };
    wait_ready(true);
    // Keep the probe configuration unchanged across the readiness transition.
    assert!(
        Sandbox::get(client, "pod-demo-web")
            .unwrap()
            .exec(["/bin/rm", "/usr/share/nginx/html/test.txt"])
            .unwrap()
            .success()
    );
    std::thread::sleep(Duration::from_secs(3));
    wait_ready(false);
    assert_eq!(pid(), original);
    eprintln!("failing readiness kept nginx pid {original}");
    request["spec"]["liveness"]["exec"] = json!(["/bin/false"]);
    call("pod_apply", request);
    // Poll only Incus here. A status read must not drive the probes.
    let start = Instant::now();
    loop {
        let current = pid();
        if current != 0 && current != original {
            eprintln!("failing liveness restarted nginx pid {original} -> {current}");
            break;
        }
        assert!(
            start.elapsed() < Duration::from_secs(45),
            "liveness did not restart nginx"
        );
        std::thread::sleep(Duration::from_millis(250));
    }
}

#[test]
fn persistent_pod_volume() {
    if !common::enabled() {
        return;
    }
    let org = common::test_org();
    let base = Client::new();
    let (client, pool) = isb::volume_backup::org_pool(&base, &org).unwrap();
    let mut registry = Registry::new();
    isb::daemon::pods::register(&mut registry, base, None).unwrap();
    let call = |tool: &str, mut args: Value| {
        args["org"] = json!(org);
        let t = registry.tools().iter().find(|t| t.name == tool).unwrap();
        (t.handler)(args, &Caller::Local { uid: None })
    };
    let volume = "pvc-test";
    let request = |name: &str, ro: bool| {
        json!({
            "name":name, "namespace":"demo", "uid":name,
            "spec":{"image":"docker:busybox:1.37", "command":["sleep","600"],
                "volumes":[{"name":volume,"path":"/data","read_only":ro}]}
        })
    };
    assert!(call("pod_apply", request("writer", false)).is_err());
    let config = [("size".into(), "67108864".into())].into();
    assert!(isb::volume::ensure(&client, &pool, volume, &config).unwrap());
    let write = |sb: &Sandbox| {
        sb.exec(["sh", "-c", "echo saved > /data/value"])
            .unwrap()
            .success()
    };
    let read = |sb: &Sandbox| {
        assert_eq!(
            sb.exec(["cat", "/data/value"]).unwrap().stdout_text(),
            "saved\n"
        )
    };
    call("pod_apply", request("writer", false)).unwrap();
    let writer = Sandbox::get(&client, "pod-demo-writer").unwrap();
    let created = writer.info().unwrap().created_at;
    let mut missing = request("writer", false);
    missing["spec"]["volumes"][0]["name"] = json!("missing");
    assert!(call("pod_apply", missing).is_err());
    assert_eq!(created, writer.info().unwrap().created_at);
    assert!(write(&writer));
    call("pod_apply", request("writer", true)).unwrap();
    assert_ne!(created, writer.info().unwrap().created_at);
    read(&writer);
    assert!(!write(&writer));
    call("pod_delete", json!({"namespace":"demo", "name":"writer"})).unwrap();
    isb::volume::remove(&client, &pool, volume).unwrap();
    assert!(isb::volume::get(&client, &pool, volume).unwrap().is_none());
}

#[test]
fn ordered_init_containers() {
    if !common::enabled() {
        return;
    }
    let org = common::test_org();
    let base = Client::new().timeouts(isb::Timeouts {
        request: Duration::from_secs(180),
        ..Default::default()
    });
    let (client, pool) = isb::volume_backup::org_pool(&base, &org).unwrap();
    let mut registry = Registry::new();
    isb::daemon::pods::register(&mut registry, base, None).unwrap();
    let call = |tool: &str, mut args: Value| {
        args["org"] = json!(org);
        let t = registry.tools().iter().find(|t| t.name == tool).unwrap();
        (t.handler)(args, &Caller::Local { uid: None }).unwrap_or_else(|e| panic!("{tool}: {e}"))
    };
    let id = json!({"namespace":"demo","name":"ordered"});
    let app = "pod-demo-ordered";
    let mut request = json!({"namespace":"demo","name":"ordered","uid":"first","spec":{
    "image":"docker:alpine:3.22","user":"1234","restart":"no","command":["/tools/run"],
    "empty_dirs":[{"name":"tools","path":"/tools","read_only":true}],
    "init_containers":[
        {"name":"write","spec":{"image":"docker:busybox:1.37","user":"1234","command":["sh","-ec","echo preparing; printf '#!/bin/sh\nexit 0\n' > /out/run; chmod 700 /out/run; sleep 2"],"empty_dirs":[{"name":"tools","path":"/out"}]}},
        {"name":"check","spec":{"image":"docker:busybox:1.37","user":"1234","command":["sh","-ec","test -x /data/run; test $(id -u) = 1234; echo ready > /dev/termination-log"],"empty_dirs":[{"name":"tools","path":"/data"}]}}
    ]}});
    let run = |request: &Value| {
        let start = Instant::now();
        let mut row = call("pod_apply", request.clone())["pods"][0].take();
        loop {
            eprintln!("stage {} {}", row["instance"], row["phase"]);
            if row["phase"] == "Succeeded" || row["phase"] == "Failed" {
                return row;
            }
            assert!(start.elapsed() < Duration::from_secs(180), "{row}");
            std::thread::sleep(Duration::from_millis(750));
            let last = row["init_statuses"].as_array().unwrap().last().unwrap();
            row = if row["initializing"] == true && last["phase"] == "Succeeded" {
                call("pod_apply", request.clone())
            } else {
                call("pod_status", id.clone())
            }["pods"][0]
                .take();
        }
    };
    let row = run(&request);
    assert_eq!(row["phase"], "Succeeded", "{row}");
    assert_eq!(row["instance"], app);
    assert_eq!(row["init_statuses"][0]["name"], "write");
    assert_eq!(row["init_statuses"][1]["name"], "check");
    for init in row["init_statuses"].as_array().unwrap() {
        assert_eq!(init["exit_code"], 0);
        assert_eq!(init["phase"], "Succeeded");
        assert_eq!(init["restarts"], 0);
    }
    let first = row["init_statuses"][0]["instance"].clone();
    let log = call("pod_logs", json!({"name":first}));
    assert!(log["lines"].to_string().contains("preparing"), "{log}");
    assert_eq!(
        call("pod_apply", request.clone())["pods"][0]["init_statuses"],
        row["init_statuses"]
    );
    let disk =
        Sandbox::get(&client, app).unwrap().info().unwrap().config["user.isb.pod.empty"].clone();
    request["uid"] = json!("replacement");
    request["spec"]["init_containers"][0]["spec"]["command"] = json!(["sh", "-c", "exit 7"]);
    let failed = run(&request);
    assert_eq!(failed["phase"], "Failed", "{failed}");
    assert_eq!(failed["init_statuses"].as_array().unwrap().len(), 1);
    assert_eq!(failed["init_statuses"][0]["exit_code"], 7);
    assert_eq!(failed["init_statuses"][0]["restarts"], 0);
    assert!(Sandbox::get(&client, app).unwrap_err().is_not_found());
    assert!(isb::volume::get(&client, &pool, &disk).unwrap().is_none());
    let disk = Sandbox::get(&client, failed["instance"].as_str().unwrap())
        .unwrap()
        .info()
        .unwrap()
        .config["user.isb.pod.empty"]
        .clone();
    call("pod_delete", json!({"name":failed["instance"]}));
    assert!(isb::volume::get(&client, &pool, &disk).unwrap().is_none());
    assert_eq!(call("pod_status", id), json!({"pods":[]}));
}

#[test]
fn pod_metrics_busy_and_idle() {
    if !common::enabled() {
        return;
    }
    let org = common::test_org();
    let mut registry = Registry::new();
    isb::daemon::pods::register(&mut registry, Client::new(), None).unwrap();
    let call = |tool: &str, mut args: Value| {
        args["org"] = json!(org);
        let t = registry.tools().iter().find(|t| t.name == tool).unwrap();
        (t.handler)(args, &Caller::Local { uid: None }).unwrap_or_else(|e| panic!("{tool}: {e}"))
    };
    for (name, script) in [("idle", "sleep 300"), ("busy", "while :; do :; done")] {
        call(
            "pod_apply",
            json!({
                "namespace":"metrics", "name":name, "uid":name,
                "spec":{"image":"docker:busybox:1.37", "command":["sh","-c",script], "cpus":"1"}
            }),
        );
    }
    let snapshot = || {
        let data = call("pod_metrics", json!({}));
        let cpu = |name: &str| {
            let row = data["pods"]
                .as_array()
                .unwrap()
                .iter()
                .find(|p| p["namespace"] == "metrics" && p["uid"] == name)
                .unwrap_or_else(|| panic!("missing {name}: {data}"));
            assert!((1..1 << 30).contains(&row["memory_bytes"].as_u64().unwrap()));
            row["cpu_ns"].as_u64().unwrap()
        };
        (
            data["timestamp_ms"].as_u64().unwrap(),
            cpu("busy"),
            cpu("idle"),
        )
    };
    std::thread::sleep(Duration::from_secs(2));
    let before = snapshot();
    std::thread::sleep(Duration::from_secs(3));
    let after = snapshot();
    assert!(after.0 > before.0);
    assert!(
        after.1 - before.1 > after.2 - before.2,
        "{before:?} -> {after:?}"
    );
    for name in ["busy", "idle"] {
        call(
            "pod_delete",
            json!({"namespace":"metrics", "name":name, "grace_seconds":0}),
        );
    }
}

#[test]
fn stateful_pod_identity() {
    let _dns = DNS_LOCK.lock().unwrap();
    if !common::enabled() {
        return;
    }
    let org = common::create_test_org(false);
    let base = Client::new();
    let (client, pool) = isb::volume_backup::org_pool(&base, &org).unwrap();
    let mut registry = Registry::new();
    isb::daemon::pods::register(&mut registry, base, None).unwrap();
    let call = |tool: &str, mut args: Value| {
        args["org"] = json!(org);
        let t = registry.tools().iter().find(|t| t.name == tool).unwrap();
        (t.handler)(args, &Caller::Local { uid: None }).unwrap_or_else(|e| panic!("{tool}: {e}"))
    };
    let disk = "pvc-data-web-0";
    let config = [
        ("size".into(), "67108864".into()),
        ("initial.mode".into(), "0777".into()),
    ]
    .into();
    assert!(isb::volume::ensure(&client, &pool, disk, &config).unwrap());
    call(
        "pod_apply",
        json!({"namespace":"demo","name":"peer","uid":"peer","spec":{
        "image":"docker:nginx:1.27","dns_search":["demo.svc.cluster.local","svc.cluster.local","cluster.local"]}}),
    );
    let peer = Sandbox::get(&client, "pod-demo-peer").unwrap();
    let apply = |uid: &str| {
        let action = if uid == "one" { "one" } else { "read" };
        call(
            "pod_apply",
            json!({"namespace":"demo","name":"web-0","uid":uid,"spec":{
            "image":"docker:busybox:1.37","hostname":"web-0","subdomain":"web","prefer_cached":true,
            "command":["sh","-c","id -u >/tmp/user; test \"$1\" != one || echo saved >/data/value; exec sleep 600","sh",action],"user":"1000",
            "readiness":{"exec":["sh","-c","test $(id -u) = 1000 && test -f /tmp/ready"],"period_seconds":1},
            "volumes":[{"name":disk,"path":"/data"}]}}),
        );
        let sb = Sandbox::get(&client, "pod-demo-web-0").unwrap();
        let deadline = Instant::now() + Duration::from_secs(60);
        let ip = unready_ip(&call, uid, deadline);
        let fqdn = "web-0.web.demo.svc.cluster.local";
        assert_eq!(sb.exec(["hostname"]).unwrap().stdout_text(), "web-0\n");
        assert_eq!(
            sb.exec(["cat", "/tmp/user"]).unwrap().stdout_text(),
            "1000\n"
        );
        assert!(
            sb.exec(["cat", "/etc/hosts"])
                .unwrap()
                .stdout_text()
                .contains(&format!("{ip} {fqdn} web-0"))
        );
        call(
            "pod_dns_set",
            json!({"records":{(fqdn):[ip],"web.demo.svc.cluster.local":[ip]}}),
        );
        assert_peer_dns(&peer, fqdn, &ip, deadline);
        assert!(sb.exec(["touch", "/tmp/ready"]).unwrap().success());
        while call("pod_status", json!({"namespace":"demo","name":"web-0"}))["pods"][0]["ready"]
            != true
        {
            assert!(Instant::now() < deadline, "web-0 did not become Ready");
            std::thread::sleep(Duration::from_millis(250));
        }
        sb
    };
    let delete = |uid: &str| {
        call(
            "pod_delete",
            json!({"name":"pod-demo-web-0","uid":uid,"grace_seconds":2}),
        )
    };
    assert!(
        apply("one")
            .exec(["test", "-f", "/data/value"])
            .unwrap()
            .success()
    );
    delete("one");
    call("pod_dns_set", json!({"records":{}}));
    for uid in ["two", "three"] {
        // Also exercise a direct UID replacement and a delayed delete.
        let web = apply(uid);
        delete("one");
        assert_eq!(
            web.exec(["cat", "/data/value"]).unwrap().stdout_text(),
            "saved\n"
        );
    }
    delete("three");
    call("pod_dns_set", json!({"records":{}}));
    call("pod_delete", json!({"namespace":"demo","name":"peer"}));
    isb::volume::remove(&client, &pool, disk).unwrap();
}

fn assert_peer_dns(peer: &Sandbox, fqdn: &str, ip: &str, deadline: Instant) {
    for name in [fqdn, "web-0.web"] {
        while peer
            .exec(["getent", "ahostsv4", name])
            .unwrap()
            .stdout_text()
            .split_whitespace()
            .next()
            != Some(ip)
        {
            assert!(Instant::now() < deadline, "{name} not pointing to {ip}");
            std::thread::sleep(Duration::from_millis(250));
        }
    }
}

fn unready_ip(call: &impl Fn(&str, Value) -> Value, uid: &str, deadline: Instant) -> String {
    loop {
        let row = &call("pod_status", json!({"namespace":"demo","name":"web-0"}))["pods"][0];
        assert_eq!(row["uid"], uid);
        assert_eq!(row["ready"], false);
        if let Some(ip) = row["ip"].as_str().filter(|s| !s.is_empty()) {
            return ip.to_owned();
        }
        if Instant::now() >= deadline || row["message"] == "Stopped" {
            let logs = call("pod_logs", json!({"name":"pod-demo-web-0","tail":10}));
            panic!("{row} {logs}");
        }
        std::thread::sleep(Duration::from_millis(250));
    }
}

#[test]
fn pod_vm() {
    if !common::enabled() {
        return;
    }
    let base = Client::new();
    if base
        .get_opt("/1.0/images/aliases/deb13-cloud-vm")
        .unwrap()
        .is_none()
    {
        eprintln!("skipped: need deb13-cloud-vm");
        return;
    }
    let org = common::create_test_org(false);
    let client = isb::org::client(&base, &org);
    let mut registry = Registry::new();
    isb::daemon::pods::register(&mut registry, base, None).unwrap();
    let call = |tool: &str, mut args: Value| {
        args["org"] = json!(org);
        let t = registry.tools().iter().find(|t| t.name == tool).unwrap();
        (t.handler)(args, &Caller::Local { uid: None }).unwrap_or_else(|e| panic!("{tool}: {e}"))
    };
    let name = "pod-demo-pair";
    let start = Instant::now();
    let request = json!({"name":"pair","namespace":"demo","uid":"pair-test","spec":{
    "restart":"on-failure","dns_search":["demo.svc.cluster.local","svc.cluster.local","cluster.local"],
    "init_containers":[{"name":"seed","spec":{"image":"oci:public.ecr.aws/docker/library/busybox:1.37","entrypoint":["sh","-c","echo from-init > /out/index.html"],"empty_dirs":[{"name":"share","path":"/out"}]}}],
    "containers":[
      {"name":"web","spec":{"image":"oci:public.ecr.aws/docker/library/busybox:1.37","prefer_cached":true,"entrypoint":["sh","-c","echo web-start; exec httpd -f -p 8080 -h /www"],"ports":[8080],"empty_dirs":[{"name":"share","path":"/www"}],"readiness":{"http_get":{"port":8080},"period_seconds":2}}},
      {"name":"fetch","spec":{"image":"oci:public.ecr.aws/docker/library/busybox:1.37","prefer_cached":true,"entrypoint":["sh","-c","until wget -qO /work/download http://127.0.0.1:8080; do sleep 1; done; if [ ! -f /work/once ]; then touch /work/once; echo retry; exit 7; fi; echo fetch-ok; sleep 600"],"empty_dirs":[{"name":"share","path":"/work"}],"dirs":[{"path":"/settings","mode":493}],"files":[{"path":"/settings/key","mode":420,"content_b64":"b25l"}],"readiness":{"exec":["test","-s","/work/download"],"period_seconds":2}}}
    ]}});
    call("pod_apply", request.clone());
    let mut reported = false;
    loop {
        let status = call("pod_status", json!({"namespace":"demo","name":"pair"}));
        let row = &status["pods"][0];
        if !reported && row["phase"] == "Running" {
            reported = true;
            eprintln!("pod VM running after {:?}", start.elapsed());
        }
        if row["ready"] == true && row["containers"][2]["restarts"] == 1 {
            assert_eq!(row["containers"][1]["restarts"], 0);
            eprintln!("pod VM ready after {:?}", start.elapsed());
            break;
        }
        assert!(
            row["phase"] != "Failed" && start.elapsed() < Duration::from_secs(420),
            "VM did not start: {row}"
        );
        std::thread::sleep(Duration::from_secs(2));
    }
    let sb = Sandbox::get(&client, name).unwrap();
    let exec = |c: &str, file: &str| {
        let output = sb.exec(["podman", "exec", c, "cat", file]).unwrap();
        assert!(output.success());
        output.stdout_text()
    };
    assert_eq!(exec("web", "/www/download"), "from-init\n");
    assert_eq!(exec("fetch", "/settings/key"), "one");
    for (container, previous, line) in [
        ("web", false, "web-start"),
        ("fetch", false, "fetch-ok"),
        ("fetch", true, "retry"),
    ] {
        let result = call(
            "pod_logs",
            json!({"name":name,"container":container,"previous":previous,"tail":1}),
        );
        assert_eq!(result["lines"], json!([line]));
    }
    let mut changed = request;
    changed["spec"]["containers"][1]["spec"]["files"][0]["content_b64"] = json!("dHdv");
    call("pod_apply", changed);
    assert_eq!(exec("fetch", "/settings/key"), "two");
    call("pod_delete", json!({"name":name,"grace_seconds":2}));
    assert!(
        client
            .get_opt(&format!("/1.0/instances/{name}"))
            .unwrap()
            .is_none()
    );
}
