//! Build with cargo test --test service_vip --no-run in the sandbox. Run
//! the binary on the host with ISB_INTEGRATION=1 and ISB_TEST_VIP_BIN
//! pointing to the sandbox-built target/debug/isb-vip.
#[allow(dead_code)]
mod common;
use isb::server::{Caller, Registry};
use isb::{Client, ReadyCheck, Sandbox, SandboxSpec};
use serde_json::{Value, json};
use std::time::{Duration, Instant};

fn worker(base: &Client, client: &Client, org: &isb::org::OrgId) -> String {
    let path = format!("/1.0/networks/{}", isb::org::bridge_name(org));
    let net = base.get(&path).unwrap();
    let prefix = net["config"]["ipv4.address"]
        .as_str()
        .unwrap()
        .strip_suffix(".1/24")
        .unwrap();
    let config = json!({"config":{"user.isb.vip.owner":"token:test-node","ipv4.dhcp.ranges":format!("{prefix}.2-{prefix}.191")}});
    base.mutate(
        "PATCH",
        &path,
        Some(&config),
        "reserve test ClusterIPs",
        Duration::from_secs(90),
    )
    .unwrap();
    let spec = SandboxSpec::new("vip-worker", common::image())
        .label("isb.stack", "k8s")
        .label("isb.service", "vip")
        .ready(vec![ReadyCheck::DefaultRoute]);
    let worker = Sandbox::create(client, &spec).unwrap();
    let bin = std::env::var_os("ISB_TEST_VIP_BIN")
        .unwrap_or_else(|| env!("CARGO_BIN_EXE_isb-vip").into());
    client
        .push_file(
            "vip-worker",
            "/isb-vip",
            &std::fs::read(bin).unwrap(),
            0,
            0,
            0o755,
        )
        .unwrap();
    let start = worker
        .exec(["systemd-run", "--unit=isb-vip", "/isb-vip", "serve"])
        .unwrap();
    assert!(start.success(), "{}", start.stderr_text());
    format!("{prefix}.193")
}

fn pod(call: &impl Fn(&str, Value) -> Value, name: &str, body: &str) -> String {
    call(
        "pod_apply",
        json!({"name":name,"namespace":"demo","uid":name,"spec":{"image":"docker:nginx:1.27","files":[{"path":"/usr/share/nginx/html/test.txt","mode":420,"content_b64":body}]}}),
    );
    let deadline = Instant::now() + Duration::from_secs(90);
    loop {
        let status = call("pod_status", json!({"namespace":"demo","name":name}));
        let p = &status["pods"][0];
        if let Some(ip) = p["ip"]
            .as_str()
            .filter(|ip| !ip.is_empty() && p["ready"] == true)
        {
            return ip.to_owned();
        }
        assert!(Instant::now() < deadline, "waiting for {name}: {status}");
        std::thread::sleep(Duration::from_millis(300));
    }
}

#[test]
fn cluster_ip_spreads_drains_and_refuses() {
    if !common::enabled() {
        return;
    }
    let org = common::create_test_org(false);
    let base = Client::new();
    let client = isb::org::client(&base, &org);
    let vip = worker(&base, &client, &org);
    let mut registry = Registry::new();
    isb::daemon::pods::register(&mut registry, base, None).unwrap();
    let call = |tool: &str, mut args: Value| {
        args["org"] = json!(org);
        let t = registry.tools().iter().find(|t| t.name == tool).unwrap();
        (t.handler)(args, &Caller::Local { uid: None }).unwrap_or_else(|e| panic!("{tool}: {e}"))
    };
    let a = pod(&call, "a", "b25l");
    let b = pod(&call, "b", "dHdv");
    pod(&call, "client", "dHdv");
    let client_pod = Sandbox::get(&client, "pod-demo-client").unwrap();
    let set = |ready: &[&str]| {
        let backends: Vec<_> = ready.iter().map(|ip| json!({"ip":ip,"port":80})).collect();
        call(
            "service_vip_set",
            json!({"services":[{"name":"web","namespace":"demo","ip":vip,"ports":[{"port":443,"backends":backends}]}]}),
        );
    };
    let url = format!("http://{vip}:443/test.txt");
    let curl = || {
        client_pod
            .exec(["curl", "-fsS", "--max-time", "3", &url])
            .unwrap()
    };
    let responses = || {
        (0..8)
            .map(|_| {
                let out = curl();
                assert!(out.success(), "{}", out.stderr_text());
                out.stdout_text()
            })
            .collect::<std::collections::BTreeSet<_>>()
    };
    set(&[&a, &b]);
    assert_eq!(responses(), ["one".to_string(), "two".to_string()].into());
    // isb-vk omits endpoints whose Ready condition is false.
    set(&[&b]);
    assert_eq!(responses(), ["two".to_string()].into());
    set(&[]);
    assert!(matches!(curl().exit_code, 52 | 56));
    call("service_vip_set", json!({"services":[]}));
    assert_eq!(curl().exit_code, 7);
}
