//! One scheduler per probed pod. Results outlive individual status requests.
mod tls;
use super::*;
use crate::monitor::probe::{HttpProbe, http};
use serde::Serialize;
use std::net::{IpAddr, SocketAddr, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, Weak};
use std::time::Instant;

pub(super) const KEY: &str = "user.isb.pod.probes";

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Http {
    port: u16,
    #[serde(default)]
    path: String,
    #[serde(default)]
    scheme: String,
    #[serde(default)]
    headers: Vec<(String, String)>,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(super) struct Probe {
    exec: Option<Vec<String>>,
    http_get: Option<Http>,
    tcp_socket: Option<u16>,
    initial_delay_seconds: u32,
    period_seconds: u32,
    timeout_seconds: u32,
    failure_threshold: u32,
    success_threshold: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    termination_grace_period_seconds: Option<u32>,
}
impl Default for Probe {
    fn default() -> Self {
        Self {
            exec: None,
            http_get: None,
            tcp_socket: None,
            initial_delay_seconds: 0,
            period_seconds: 10,
            timeout_seconds: 1,
            failure_threshold: 3,
            success_threshold: 1,
            termination_grace_period_seconds: None,
        }
    }
}
impl Probe {
    fn validate(&self, readiness: bool) -> Result<()> {
        if self.period_seconds == 0
            || self.timeout_seconds == 0
            || self.failure_threshold == 0
            || self.success_threshold == 0
            || self
                .termination_grace_period_seconds
                .is_some_and(|s| readiness || s == 0)
            || (!readiness && self.success_threshold != 1)
        {
            return Err(Error::invalid(
                "invalid pod probe interval, timeout or threshold",
            ));
        }
        match (&self.exec, &self.http_get, self.tcp_socket) {
            (Some(cmd), None, None) if cmd.first().is_some_and(|s| !s.is_empty()) => Ok(()),
            (None, None, Some(1..)) => Ok(()),
            (None, Some(h), None) if h.port > 0 => {
                if !matches!(h.scheme.as_str(), "" | "HTTP" | "HTTPS")
                    || (!h.path.is_empty() && !h.path.starts_with('/'))
                    || h.path.bytes().any(|b| b <= 32 || b == 127)
                {
                    return Err(Error::invalid("invalid pod probe HTTP scheme or path"));
                }
                for (key, value) in &h.headers {
                    if key.is_empty()
                        || !key
                            .bytes()
                            .all(|b| b.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&b))
                        || matches!(
                            key.to_ascii_lowercase().as_str(),
                            "host" | "connection" | "content-length" | "transfer-encoding"
                        )
                        || value.contains(['\r', '\n'])
                    {
                        return Err(Error::invalid(
                            "invalid or unsupported pod probe HTTP header",
                        ));
                    }
                }
                Ok(())
            }
            _ => Err(Error::invalid(
                "expected one pod probe action: exec, http_get or tcp_socket with valid port",
            )),
        }
    }
    fn run(&self, sb: &Sandbox, target: &Target) -> bool {
        let timeout = Duration::from_secs(self.timeout_seconds.into());
        if let Some(argv) = &self.exec {
            let mut command = Vec::new();
            if let Some(name) = &target.member {
                command.extend(["podman".into(), "exec".into(), name.clone()]);
            }
            command.extend_from_slice(argv);
            return sb
                .exec_stream(command, target.exec.clone().timeout(timeout))
                .and_then(crate::ExecStream::wait)
                .is_ok_and(|code| code == 0);
        }
        let Some(ip) = target.ip else { return false };
        if let Some(port) = self.tcp_socket {
            return TcpStream::connect_timeout(&SocketAddr::new(ip, port), timeout).is_ok();
        }
        let Some(h) = &self.http_get else {
            return false;
        };
        h.run(ip, timeout)
    }
}

impl Http {
    fn run(&self, ip: IpAddr, timeout: Duration) -> bool {
        let addr = SocketAddr::new(ip, self.port);
        let scheme = if self.scheme == "HTTPS" {
            "https"
        } else {
            "http"
        };
        let path = if self.path.is_empty() {
            "/"
        } else {
            &self.path
        };
        http(&HttpProbe {
            url: format!("{scheme}://{addr}{path}"),
            method: "GET".into(),
            headers: self.headers.clone(),
            timeout,
            follow_redirects: false,
            allow_private: false,
            connect_to: Some(addr),
            tls: tls::probe_config(),
        })
        .is_ok_and(|a| (200..400).contains(&a.status))
    }
}

#[derive(Serialize, Deserialize)]
struct Checks {
    startup: Option<Probe>,
    readiness: Option<Probe>,
    liveness: Option<Probe>,
    restart: bool,
}
impl Checks {
    fn validate(&self) -> Result<()> {
        for p in [&self.startup, &self.liveness].into_iter().flatten() {
            p.validate(false)?;
        }
        if let Some(p) = &self.readiness {
            p.validate(true)?;
        }
        Ok(())
    }
}
pub(super) fn config(s: &Spec) -> Result<String> {
    if s.startup.is_none() && s.readiness.is_none() && s.liveness.is_none() {
        return Ok("null".into());
    }
    if s.healthcheck.is_some() {
        return Err(Error::invalid(
            "cannot combine healthcheck with Kubernetes probes",
        ));
    }
    let checks = Checks {
        startup: s.startup.clone(),
        readiness: s.readiness.clone(),
        liveness: s.liveness.clone(),
        restart: s.restart != Some(RestartMode::No),
    };
    checks.validate()?;
    Ok(serde_json::to_string(&checks).unwrap())
}

#[derive(Default)]
struct Streak {
    last: Option<bool>,
    count: u32,
}
impl Streak {
    fn record(&mut self, p: &Probe, ok: bool) -> Option<bool> {
        if self.last != Some(ok) {
            self.count = 0;
            self.last = Some(ok);
        }
        self.count = self.count.saturating_add(1);
        (self.count
            >= if ok {
                p.success_threshold
            } else {
                p.failure_threshold
            })
        .then_some(ok)
    }
}

// Only dial the NIC address pinned by Incus. Guest-reported addresses can
// include arbitrary additional interfaces and must not choose a daemon target.
#[derive(Clone)]
struct Target {
    member: Option<String>,
    ip: Option<IpAddr>,
    exec: crate::ExecOptions,
}
impl Target {
    fn new(i: &SandboxInfo) -> Self {
        let ip = i
            .devices
            .get("eth0")
            .and_then(|nic| nic.get("ipv4.address"))
            .and_then(|s| s.parse().ok());
        let mut exec = crate::ExecOptions::default();
        if let Some(uid) = i
            .config
            .get(super::hostname::APP_UID)
            .or_else(|| i.config.get("oci.uid"))
        {
            let gid = i.config.get("oci.gid").map_or("0", String::as_str);
            exec = exec.user(format!("{uid}:{gid}"));
        }
        exec.cwd = i.config.get("oci.cwd").cloned();
        Self {
            ip,
            exec,
            member: None,
        }
    }
}

struct Worker {
    revision: String,
    ready: AtomicBool,
    pid: std::sync::atomic::AtomicU64,
}
#[derive(Default)]
pub(super) struct Workers(Mutex<BTreeMap<String, Arc<Worker>>>);
fn key(client: &Client, name: &str) -> String {
    format!("{}/{}", client.project_name(), name)
}
fn revision(i: &SandboxInfo) -> String {
    hash(&serde_json::to_vec(&(&i.created_at, i.config.get(UID), i.config.get(KEY))).unwrap())
}
impl Workers {
    pub(super) fn remove(&self, client: &Client, name: &str) {
        let id = key(client, name);
        let prefix = format!("{id}/");
        self.0
            .lock()
            .unwrap()
            .retain(|k, _| *k != id && !k.starts_with(&prefix));
    }
    pub(super) fn member_ready(
        &self,
        client: &Client,
        i: &SandboxInfo,
        m: &vm::Member,
        pid: u64,
    ) -> bool {
        if m.checks == "null" {
            return true;
        }
        let id = format!("{}/{}", key(client, &i.name), m.name);
        self.0.lock().unwrap().get(&id).is_some_and(|w| {
            w.revision == revision(i)
                && w.pid.load(Ordering::Acquire) == pid
                && w.ready.load(Ordering::Acquire)
        })
    }
    pub(super) fn ready(&self, client: &Client, i: &SandboxInfo, pid: u64) -> Option<bool> {
        i.config.get(KEY).filter(|v| *v != "null")?;
        let id = key(client, &i.name);
        let workers = self.0.lock().unwrap();
        Some(workers.get(&id).is_some_and(|w| {
            w.revision == revision(i)
                && w.pid.load(Ordering::Acquire) == pid
                && w.ready.load(Ordering::Acquire)
        }))
    }
    // Called with the instance lock held by apply or daemon adoption. A status
    // snapshot can be stale and must never start, replace or cancel probes.
    pub(super) fn observe(&self, client: &Client, i: &SandboxInfo) -> Result<()> {
        if i.config.contains_key(vm::KEY) {
            for m in vm::members(i)? {
                if m.checks != "null" {
                    self.schedule(client, i, &m.checks, Some(m.name))?;
                }
            }
            return Ok(());
        }
        let Some(raw) = i.config.get(KEY).filter(|v| *v != "null") else {
            self.remove(client, &i.name);
            return Ok(());
        };
        self.schedule(client, i, raw, None)
    }
    fn schedule(
        &self,
        client: &Client,
        i: &SandboxInfo,
        raw: &str,
        member: Option<String>,
    ) -> Result<()> {
        let mut id = key(client, &i.name);
        if let Some(m) = &member {
            id.push('/');
            id.push_str(m);
        }
        let rev = revision(i);
        if self
            .0
            .lock()
            .unwrap()
            .get(&id)
            .is_some_and(|w| w.revision == rev)
        {
            return Ok(());
        }
        let checks: Checks =
            serde_json::from_str(raw).map_err(|e| Error::invalid(format!("pod probes: {e}")))?;
        checks.validate()?;
        let ready = checks.startup.is_none() && checks.readiness.is_none();
        let w = Arc::new(Worker {
            revision: rev,
            ready: AtomicBool::new(ready),
            pid: 0.into(),
        });
        let mut target = Target::new(i);
        target.member = member;
        let weak = Arc::downgrade(&w);
        let sb = Sandbox::get(client, &i.name)?;
        std::thread::Builder::new()
            .name("pod-probe".into())
            .spawn(move || supervise_pod(&weak, &sb, &checks, &target))?;
        self.0.lock().unwrap().insert(id, w);
        Ok(())
    }
}

// Use the Incus process ID to discard results from a previous container start.
fn process_id(sb: &Sandbox, target: &Target) -> Result<u64> {
    if let Some(name) = &target.member {
        return vm::process(sb, name);
    }
    state(sb).map(|s| pid(&s))
}
fn state(sb: &Sandbox) -> Result<Value> {
    sb.client().get(&format!("{}/state", path(sb.name())))
}
fn pid(state: &Value) -> u64 {
    state["pid"].as_u64().unwrap_or(0)
}
fn wait(w: &Weak<Worker>, until: Instant) -> bool {
    while let Some(left) = until.checked_duration_since(Instant::now()) {
        if w.strong_count() == 0 {
            return false;
        }
        std::thread::sleep(left.min(Duration::from_secs(1)));
    }
    w.strong_count() > 0
}

#[derive(Clone, Copy, PartialEq)]
enum Role {
    Startup,
    Readiness,
    Liveness,
}
// A readiness timeout must never delay liveness. Each runs its own clock.
fn poll(
    w: &Weak<Worker>,
    sb: &Sandbox,
    process: u64,
    p: &Probe,
    role: Role,
    target: &Target,
) -> bool {
    let mut streak = Streak::default();
    let mut next = Instant::now() + Duration::from_secs(p.initial_delay_seconds.into());
    while wait(w, next) {
        next = Instant::now() + Duration::from_secs(p.period_seconds.into());
        let Ok(current) = process_id(sb, target) else {
            continue;
        };
        if current != process {
            return false;
        }
        let Some(ok) = streak.record(p, p.run(sb, target)) else {
            continue;
        };
        if role == Role::Readiness {
            let Some(worker) = w.upgrade() else {
                return false;
            };
            if worker.pid.load(Ordering::Acquire) != process {
                return false;
            }
            worker.ready.store(ok, Ordering::Release);
        } else if !ok || role == Role::Startup {
            return ok;
        }
    }
    false
}

fn restart(
    w: &Weak<Worker>,
    sb: &Sandbox,
    process: u64,
    restart: bool,
    probe: &Probe,
    target: &Target,
) -> Result<()> {
    let _lock = lock(sb.client(), sb.name())?;
    let Some(worker) = w.upgrade() else {
        return Ok(());
    };
    if revision(&sb.info()?) != worker.revision || process_id(sb, target)? != process {
        return Ok(());
    }
    worker.ready.store(false, Ordering::Release);
    worker.pid.store(0, Ordering::Release);
    if let Some(name) = &target.member {
        let grace = probe
            .termination_grace_period_seconds
            .map(|s| s.to_string());
        let ok = match &grace {
            Some(secs) => sb.exec(["podman", "stop", "-t", secs, name])?.success(),
            None => sb.exec(["podman", "kill", name])?.success(),
        };
        if !ok {
            return Err(Error::invalid("podman stop failed"));
        }
        return Ok(());
    }
    if let Some(seconds) = probe.termination_grace_period_seconds {
        let _ = sb.stop(false, Duration::from_secs(seconds.into()));
    }
    if probe.termination_grace_period_seconds.is_none() || pid(&state(sb)?) == process {
        sb.stop(true, Duration::ZERO)?;
    }
    if restart {
        sb.start()?;
    }
    Ok(())
}

fn supervise_pod(w: &Weak<Worker>, sb: &Sandbox, checks: &Checks, target: &Target) {
    let mut last = 0;
    while w.strong_count() > 0 {
        let process = process_id(sb, target).unwrap_or(0);
        if process == 0 || process == last {
            std::thread::sleep(Duration::from_secs(5));
            continue;
        }
        last = process;
        let Some(worker) = w.upgrade() else { return };
        worker.ready.store(false, Ordering::Release);
        worker.pid.store(process, Ordering::Release);
        drop(worker);
        let failed = if checks
            .startup
            .as_ref()
            .is_none_or(|p| poll(w, sb, process, p, Role::Startup, target))
        {
            // A restartable init with a startup probe holds the next init
            // (or the apps) until this exact attempt passes startup.
            if checks.startup.is_some()
                && let Some(name) = &target.member
            {
                let path = format!("/run/isb-started-{name}");
                if sb
                    .client()
                    .push_file(
                        sb.name(),
                        &path,
                        process.to_string().as_bytes(),
                        0,
                        0,
                        0o600,
                    )
                    .is_err()
                {
                    last = 0;
                    continue;
                }
            }
            if let Some(p) = checks.readiness.clone() {
                let weak = w.clone();
                let handle = sb.clone();
                let target = target.clone();
                std::thread::spawn(move || {
                    poll(&weak, &handle, process, &p, Role::Readiness, &target);
                });
            } else if let Some(worker) = w.upgrade() {
                worker.ready.store(true, Ordering::Release);
            }
            let Some(p) = &checks.liveness else { continue };
            poll(w, sb, process, p, Role::Liveness, target);
            p
        } else {
            checks.startup.as_ref().unwrap()
        };
        if let Err(e) = restart(w, sb, process, checks.restart, failed, target) {
            eprintln!("pod {} probe restart failed: {e}", sb.name());
        }
        last = 0;
    }
}

// Resume existing probes when isb serve starts, even before the first status poll.
pub(super) fn adopt(workers: &Arc<Workers>, base: Client) {
    let weak = Arc::downgrade(workers);
    std::thread::spawn(move || {
        let Ok(list) = base.get(
            "/1.0/instances?recursion=1&all-projects=true&filter=config.user.isb.kind%20eq%20pod",
        ) else {
            return;
        };
        for raw in list.as_array().into_iter().flatten() {
            let Some(workers) = weak.upgrade() else {
                return;
            };
            let Some(org) = raw["project"].as_str().and_then(OrgId::from_incus_project) else {
                continue;
            };
            let client = crate::org::client(&base, &org);
            let i = SandboxInfo::from_api(raw);
            if !is_pod(&i.config)
                || (!i.config.contains_key(KEY) && !i.config.contains_key(vm::KEY))
            {
                continue;
            }
            let Ok(_lock) = lock(&client, &i.name) else {
                continue;
            };
            if let Ok(Some(current)) = client.get_opt(&path(&i.name)) {
                let i = SandboxInfo::from_api(&current);
                if is_pod(&i.config)
                    && let Err(e) = workers.observe(&client, &i)
                {
                    eprintln!("adopt pod probes: {e}");
                }
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn https_probe_accepts_a_self_signed_cert_for_a_different_name() {
        use rustls::pki_types::PrivatePkcs8KeyDer;
        use std::io::{BufRead, BufReader, Write};
        use std::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let key = rcgen::KeyPair::generate().unwrap();
        let cert = rcgen::CertificateParams::new(vec!["example.invalid".into()])
            .unwrap()
            .self_signed(&key)
            .unwrap();
        let config = rustls::ServerConfig::builder_with_provider(Arc::new(
            rustls::crypto::ring::default_provider(),
        ))
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(
            vec![cert.der().clone()],
            PrivatePkcs8KeyDer::from(key.serialize_der()).into(),
        )
        .unwrap();
        let timeout = Duration::from_secs(5);
        let server = std::thread::spawn(move || {
            let (socket, _) = listener.accept().unwrap();
            socket.set_read_timeout(Some(timeout)).unwrap();
            let tls = rustls::ServerConnection::new(Arc::new(config)).unwrap();
            let mut stream = rustls::StreamOwned::new(tls, socket);
            let mut lines = BufReader::new(&mut stream).lines();
            assert!(lines.next().unwrap().unwrap().starts_with("GET /readyz "));
            while !lines.next().unwrap().unwrap().is_empty() {}
            stream
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok")
                .unwrap();
            stream.conn.send_close_notify();
            stream.flush().unwrap();
        });
        let probe: Http =
            serde_json::from_value(json!({"scheme":"HTTPS","port":addr.port(),"path":"/readyz"}))
                .unwrap();
        assert!(probe.run(addr.ip(), timeout));
        server.join().unwrap();
    }
    #[test]
    fn readiness_requires_consecutive_results() {
        let p: Probe =
            serde_json::from_value(json!({"tcp_socket":80,"success_threshold":2})).unwrap();
        assert_eq!(
            (
                p.initial_delay_seconds,
                p.period_seconds,
                p.timeout_seconds,
                p.failure_threshold
            ),
            (0, 10, 1, 3)
        );
        assert!(p.validate(true).is_ok());
        assert!(p.validate(false).is_err());
        let mut streak = Streak::default();
        let results = [
            true, false, true, true, false, false, true, false, false, false,
        ]
        .map(|ok| streak.record(&p, ok));
        assert_eq!(
            results,
            [
                None,
                None,
                None,
                Some(true),
                None,
                None,
                None,
                None,
                None,
                Some(false)
            ]
        );
    }
    #[test]
    fn termination_grace_only_for_restart_probes() {
        let mut p: Probe =
            serde_json::from_value(json!({"tcp_socket":8000,"termination_grace_period_seconds":5}))
                .unwrap();
        assert!(p.validate(false).is_ok());
        assert!(p.validate(true).is_err());
        p.termination_grace_period_seconds = Some(0);
        assert!(p.validate(false).is_err());
    }
    #[test]
    fn reject_invalid_actions_and_thresholds() {
        for input in [
            json!({"tcp_socket":0}),
            json!({"exec":[]}),
            json!({"exec":["true"],"tcp_socket":80}),
            json!({"http_get":{"port":80,"path":"/a\r\nHost: bad"}}),
            json!({"tcp_socket":80,"timeout_seconds":0}),
            json!({"tcp_socket":80,"failure_threshold":0}),
            json!({"http_get":{"port":80,"host":"elsewhere"}}),
        ] {
            assert!(
                !serde_json::from_value::<Probe>(input).is_ok_and(|p| p.validate(true).is_ok())
            );
        }
    }
}
