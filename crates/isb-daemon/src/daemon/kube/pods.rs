//! Pod identity, revision and probe configuration live on the instance.

pub mod exposure;
mod probes;
mod vip;
use probes::Workers;

use super::*;
use crate::audit::{AuditLog, Visibility};
use crate::client::encode_segment;
use crate::lock::NameLock;
use crate::spec::{Healthcheck, RestartMode};
use crate::{plan, sandbox, supervise};
use ring::digest::{SHA256, digest};
use std::path::Path;

const KIND: &str = "user.isb.kind";
const NAME: &str = "user.isb.k8s.name";
const NS: &str = "user.isb.k8s.namespace";
const UID: &str = "user.isb.k8s.uid";
const OWNER: &str = "user.isb.pod.owner";
const REV: &str = "user.isb.pod.revision";
const PATHS: &str = "user.isb.pod.paths";
const FILES: &str = "user.isb.pod.files";
const INIT: &str = "/etc/isb/pod-init";
const RECORD: &str = "/etc/isb/pod-status";
const POLICY: &str = "user.isb.pod.restart";
const CHECK: &str = "user.isb.pod.healthcheck";

type Map = BTreeMap<String, String>;

fn hash(bytes: &[u8]) -> String {
    use std::fmt::Write;
    let mut out = String::new();
    for b in digest(&SHA256, bytes).as_ref() {
        write!(out, "{b:02x}").unwrap();
    }
    out
}

fn instance_name(namespace: &str, name: &str) -> Result<String> {
    for part in [namespace, name] {
        if part.is_empty()
            || part.starts_with('-')
            || part.ends_with('-')
            || !part
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        {
            return Err(Error::invalid(format!(
                "invalid pod namespace or name {part:?}"
            )));
        }
    }
    let mut instance = format!("pod-{namespace}-{name}");
    if instance.len() > 63 {
        instance.truncate(56);
        instance.push('-');
        instance.push_str(&hash(format!("{namespace}/{name}").as_bytes())[..6]);
    }
    Ok(instance)
}

fn identity(c: &Caller) -> String {
    match c.principal().map(|p| &p.kind) {
        Some(crate::auth::PrincipalKind::ApiToken { id, .. }) => format!("token:{id}"),
        _ => owner_label(c),
    }
}

fn owner(config: &Map, org: &OrgId, c: &Caller) -> Result<String> {
    let owner = config
        .get(OWNER)
        .ok_or_else(|| Error::Forbidden("pod has no owner".into()))?;
    if *owner != identity(c)
        && !c.is_trusted()
        && !c.principal().is_some_and(|p| p.can_manage_members(org))
    {
        return Err(Error::Forbidden(
            "only the pod owner or an org admin may change it".into(),
        ));
    }
    Ok(owner.clone())
}

fn is_pod(config: &Map) -> bool {
    config.get(KIND).is_some_and(|s| s == "pod")
}

fn path(instance: &str) -> String {
    format!("/1.0/instances/{}", encode_segment(instance))
}

// Serialize the ownership check with both creation and removal, including
// sandbox calls racing to take the same name. The normal sandbox lock nests inside.
fn lock(client: &Client, instance: &str) -> Result<NameLock> {
    plan::validate_instance_name(instance)?;
    NameLock::acquire(
        client.project_name(),
        &format!("pod.{instance}"),
        Duration::from_secs(120),
        &mut |_| {},
    )
}

pub(in crate::daemon) fn sandbox_guard(
    client: &Client,
    instance: &str,
) -> Result<Option<NameLock>> {
    if !instance.starts_with("pod-") {
        return Ok(None);
    }
    let guard = lock(client, instance)?;
    if client
        .get_opt(&path(instance))?
        .is_some_and(|v| v["config"][KIND] == "pod")
    {
        return Err(Error::Forbidden(format!(
            "{instance} is a pod, use pod_apply or pod_delete"
        )));
    }
    Ok(Some(guard))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Apply {
    name: String,
    namespace: String,
    uid: String,
    spec: Spec,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Spec {
    image: String,
    entrypoint: Option<Vec<String>>,
    command: Option<Vec<String>>,
    #[serde(default)]
    append_args: bool,
    #[serde(default)]
    prefer_cached: bool,
    #[serde(default)]
    env: Map,
    #[serde(default)]
    dns_search: Vec<String>,
    working_dir: Option<String>,
    #[serde(default, deserialize_with = "crate::flex::opt_string_or_null")]
    user: Option<String>,
    #[serde(default, deserialize_with = "crate::flex::opt_string_or_null")]
    cpus: Option<String>,
    #[serde(default, deserialize_with = "crate::flex::opt_string_or_null")]
    mem_limit: Option<String>,
    healthcheck: Option<Healthcheck>,
    startup: Option<probes::Probe>,
    readiness: Option<probes::Probe>,
    liveness: Option<probes::Probe>,
    #[serde(default)]
    files: Vec<File>,
    #[serde(default)]
    dirs: Vec<Directory>,
    #[serde(default)]
    volumes: Vec<Mount>,
    restart: Option<RestartMode>,
    #[serde(default)]
    labels: Map,
}

#[derive(Deserialize, serde::Serialize)]
#[serde(deny_unknown_fields)]
struct Mount {
    name: String,
    path: String,
    #[serde(default)]
    read_only: bool,
}

impl Mount {
    fn attach(&self, spec: SandboxSpec) -> Result<SandboxSpec> {
        crate::volume_backup::model::validate_volume_name(&self.name)?;
        let path = files::clean_path(&self.path)?;
        if let Some(why) = files::refuse_path(&path, true, &[]) {
            return Err(Error::Forbidden(why));
        }
        if Path::new(INIT).starts_with(&path) {
            return Err(Error::invalid("reserved pod supervisor path"));
        }
        Ok(spec.volume(
            path,
            crate::spec::Volume::named(&self.name)
                .external(true)
                .nocopy(true)
                .read_only(self.read_only),
        ))
    }
}

#[derive(Deserialize, serde::Serialize)]
#[serde(deny_unknown_fields)]
struct File {
    path: String,
    mode: Value,
    content_b64: String,
}

#[derive(Deserialize, serde::Serialize)]
#[serde(deny_unknown_fields)]
struct Directory {
    path: String,
    mode: Value,
}

struct Upload {
    path: String,
    mode: u32,
    data: Option<Vec<u8>>,
}

impl Directory {
    fn decode(&self) -> Result<Upload> {
        let path = files::clean_path(&self.path)?;
        if matches!(path.as_str(), INIT | RECORD) {
            return Err(Error::invalid("reserved pod supervisor path"));
        }
        if let Some(why) = files::refuse_path(&path, false, &[]) {
            return Err(Error::Forbidden(why));
        }
        let mode = match self.mode.as_u64() {
            Some(m) if m <= 0o7777 => m as u32,
            _ => files::parse_mode(&self.mode)?,
        };
        Ok(Upload {
            path,
            mode,
            data: None,
        })
    }
}

impl File {
    fn decode(&self) -> Result<Upload> {
        let mut upload = Directory {
            path: self.path.clone(),
            mode: self.mode.clone(),
        }
        .decode()?;
        upload.data = Some(
            crate::rpc::b64_decode(&self.content_b64)
                .map_err(|_| Error::invalid(format!("invalid base64 for {}", upload.path)))?,
        );
        Ok(upload)
    }
}

// Remember only paths, so removing a projected key also removes the old
// file after a daemon restart. Never enumerate or clear the mount directory.
fn prune_files(
    client: &Client,
    instance: &str,
    previous: Option<&String>,
    keep: &[&str],
) -> Result<()> {
    let Some(previous) = previous else {
        return Ok(());
    };
    let paths: Vec<String> =
        serde_json::from_str(previous).map_err(|_| Error::invalid("invalid pod file list"))?;
    for old in paths {
        let file = files::clean_path(&old)?;
        if keep.contains(&file.as_str()) || files::refuse_path(&file, false, &[]).is_some() {
            continue;
        }
        let url = format!("{}/files?path={}", path(instance), encode_segment(&file));
        if let Err(e) = client.mutate(
            "DELETE",
            &url,
            None,
            "remove projected file",
            std::time::Duration::from_secs(30),
        ) && !e.is_not_found()
        {
            return Err(e);
        }
    }
    Ok(())
}

fn deliver(client: &Client, instance: &str, uploads: &[Upload]) -> Result<()> {
    for f in uploads {
        files::make_parents(client, instance, &f.path, 0, 0)?;
        match &f.data {
            Some(data) => client.push_file(instance, &f.path, data, 0, 0, f.mode)?,
            None => client.make_dir(instance, &f.path, 0, 0, f.mode)?,
        }
    }
    Ok(())
}

impl Spec {
    fn revision(&self) -> String {
        let immutable = (
            &self.image,
            &self.entrypoint,
            &self.command,
            &self.env,
            &self.user,
            &self.working_dir,
            self.restart.unwrap_or(RestartMode::Always),
        );
        // Preserve the revision of pods without persistent mounts.
        if !self.volumes.is_empty() {
            return hash(
                &serde_json::to_vec(&(
                    immutable,
                    &self.dns_search,
                    self.append_args,
                    &self.volumes,
                ))
                .unwrap(),
            );
        }
        if self.append_args {
            return hash(&serde_json::to_vec(&(immutable, &self.dns_search, true)).unwrap());
        }
        if self.dns_search.is_empty() {
            hash(&serde_json::to_vec(&immutable).unwrap())
        } else {
            hash(&serde_json::to_vec(&(immutable, &self.dns_search)).unwrap())
        }
    }

    fn sandbox(&self, instance: &str) -> Result<SandboxSpec> {
        if self.restart == Some(RestartMode::UnlessStopped) {
            return Err(Error::invalid(
                "pod restart must be always, on-failure or no",
            ));
        }
        let mut s = SandboxSpec::new(instance, &self.image);
        s.entrypoint.clone_from(&self.entrypoint);
        if self.append_args {
            if self.entrypoint.is_some() || self.command.as_ref().is_none_or(Vec::is_empty) {
                return Err(Error::invalid(
                    "append_args needs command without entrypoint",
                ));
            }
        } else {
            s.command.clone_from(&self.command);
        }
        s.env.vars.clone_from(&self.env);
        s.working_dir.clone_from(&self.working_dir);
        s.user.clone_from(&self.user);
        s.cpus.clone_from(&self.cpus);
        s.memory.clone_from(&self.mem_limit);
        s.labels.clone_from(&self.labels);
        // The pod init owns retries. Incus autorestart cannot distinguish
        // a successful exit from a failure and would restart completed jobs.
        s.restart = Some(RestartMode::No);
        s.healthcheck.clone_from(&self.healthcheck);
        s.health_probe().map_err(Error::invalid)?;
        for mount in &self.volumes {
            s = mount.attach(s)?;
        }
        policy::RemotePolicy::default().check_spec(&s, Path::new("/"))?;
        Ok(s)
    }
}

// The pod's restart policy as the config value pod init reads.
fn restart_policy(restart: Option<RestartMode>) -> &'static str {
    match restart.unwrap_or(RestartMode::Always) {
        RestartMode::No => "no",
        RestartMode::OnFailure => "on-failure",
        _ => "always",
    }
}

// Paths of the files this apply writes, recorded so the next apply can
// remove the ones it no longer projects.
fn uploaded_paths(uploads: &[Upload]) -> Vec<&str> {
    uploads
        .iter()
        .filter(|u| u.data.is_some())
        .map(|u| u.path.as_str())
        .collect()
}

// Initial creates already check external disks in plan_desired. Before a
// replacement, do that lookup in the same org project while the old pod is
// still intact, so a missing disk cannot take a working pod down.
fn check_replacement_volumes(client: &Client, desired: &plan::Desired) -> Result<()> {
    for v in &desired.volumes {
        if crate::volume::get(client, &v.pool, &v.name)?.is_none() {
            return Err(Error::NotFound(format!("volume {}", v.name)));
        }
    }
    Ok(())
}

fn apply(
    workers: &Workers,
    base: &Client,
    audit: Option<&AuditLog>,
    org: &OrgId,
    c: &Caller,
    a: Apply,
) -> Result<Value> {
    let client = crate::org::client(base, org);
    let instance = instance_name(&a.namespace, &a.name)?;
    if a.uid.is_empty() {
        return Err(Error::invalid("pod uid is required"));
    }
    let mut spec = a.spec.sandbox(&instance)?;
    if sandboxes::project_has_disk_limit(base, org) {
        spec.raw_devices
            .entry("root".into())
            .or_default()
            .insert("size".into(), sandboxes::SANDBOX_ROOT_SIZE.into());
    }
    let uploads = a
        .spec
        .dirs
        .iter()
        .map(Directory::decode)
        .chain(a.spec.files.iter().map(File::decode))
        .collect::<Result<Vec<_>>>()?;
    let mut desired = sandbox::resolve(&client, &spec, &Default::default(), Path::new("/"))?;
    if !desired.image.is_oci() {
        return Err(Error::invalid("a pod needs an OCI image"));
    }
    if !a.spec.dns_search.is_empty() {
        if a.spec
            .dns_search
            .iter()
            .any(|s| !crate::discovery::valid_dns_name(s))
        {
            return Err(Error::invalid("invalid pod DNS search domain"));
        }
        // Incus writes these on startup and ignores DHCP search domains.
        desired
            .config
            .insert("oci.dns.search".into(), a.spec.dns_search.join(","));
    }
    let _lock = lock(&client, &instance)?;
    let old = client
        .get_opt(&path(&instance))?
        .as_ref()
        .map(SandboxInfo::from_api);
    let owner = match &old {
        None => identity(c),
        Some(i)
            if is_pod(&i.config)
                && i.config.get(NAME) == Some(&a.name)
                && i.config.get(NS) == Some(&a.namespace) =>
        {
            owner(&i.config, org, c)?
        }
        Some(_) => return Err(Error::AlreadyExists(instance)),
    };
    let rev = a.spec.revision();
    let policy = restart_policy(a.spec.restart);
    let files = hash(&serde_json::to_vec(&(&a.spec.dirs, &a.spec.files)).unwrap());
    let paths = uploaded_paths(&uploads);
    desired.config.extend([
        (PATHS.into(), serde_json::to_string(&paths).unwrap()),
        (KIND.into(), "pod".into()),
        (POLICY.into(), policy.into()),
        (NAME.into(), a.name),
        (NS.into(), a.namespace),
        (UID.into(), a.uid),
        (OWNER.into(), owner.clone()),
        ("user.isb.owner".into(), owner),
        (REV.into(), rev.clone()),
        (FILES.into(), files.clone()),
        (probes::KEY.into(), probes::config(&a.spec)?),
        (
            CHECK.into(),
            serde_json::to_string(&spec.healthcheck).unwrap(),
        ),
    ]);
    desired
        .config
        .entry("boot.autorestart".into())
        .or_insert_with(|| "false".into());
    let replace = old.as_ref().is_some_and(|i| {
        i.config.get(REV) != Some(&rev) || i.config.get(UID) != desired.config.get(UID)
    });
    if replace {
        check_replacement_volumes(&client, &desired)?;
        Sandbox::remove(&client, &instance, true)?;
    }
    if let Some(i) = old.filter(|_| !replace) {
        if i.config.get(FILES) != Some(&files) {
            prune_files(&client, &instance, i.config.get(PATHS), &paths)?;
            deliver(&client, &instance, &uploads)?;
        }
        // The pre-start hook installed the supervisor around this exact argv.
        desired.config.remove("oci.entrypoint");
        // A completed job stays completed across identical applies.
        let mut plan = sandbox::plan_desired(&client, &desired, Default::default())?;
        plan.actions
            .retain(|a| !matches!(a, plan::Action::StartInstance));
        sandbox::apply(&client, &desired, &plan, &mut |_| {})?;
    } else {
        create(&client, desired, uploads, policy, &a.spec)?;
    }
    let raw = client.get(&path(&instance))?;
    workers.observe(&client, &SandboxInfo::from_api(&raw))?;
    Ok(json!({"pods": [status(workers, &client, audit, org, &raw)?]}))
}

// Incus fills oci.entrypoint from the image at creation, before this hook.
// Preserve its quoting and the OCI uid, cwd and environment, even when the
// image contains no shell. LXC only logs nonzero exits at INFO and Incus
// defaults to WARN. The shutdown event carries no wait status.
#[cfg(target_os = "linux")]
fn install_init(client: &Client, name: &str, policy: &str, args: &str) -> Result<()> {
    let raw = client.get(&path(name))?;
    let config = &raw["config"];
    let command = config["oci.entrypoint"]
        .as_str()
        .filter(|s| !s.is_empty())
        .ok_or_else(|| Error::invalid("pod image has no entrypoint or command"))?;
    let id = |key: &str| {
        config[key]
            .as_str()
            .and_then(|v| v.parse().ok())
            .unwrap_or(0)
    };
    files::make_parents(client, name, INIT, 0, 0)?;
    client.push_file(name, INIT, supervise::POD_INIT, 0, 0, 0o555)?;
    client.push_file(name, RECORD, b"", id("oci.uid"), id("oci.gid"), 0o600)?;
    client.mutate(
        "PATCH",
        &path(name),
        Some(&json!({"config":{
            "oci.entrypoint":format!("{INIT} {policy} {command}{args}")
        }})),
        "install pod init",
        client.get_timeouts().other,
    )?;
    Ok(())
}

#[cfg(not(target_os = "linux"))]
fn install_init(_: &Client, _: &str, _: &str, _: &str) -> Result<()> {
    Err(Error::invalid("pod supervision requires a Linux daemon"))
}

// Match only Incus-managed cache entries from the same project. A tag can
// have several cached revisions, in which case let Incus resolve it.
fn cached_image<'a>(source: &plan::ImageSource, images: &'a Value) -> Option<&'a str> {
    let server = source.server.as_deref()?;
    let mut matches = images.as_array()?.iter().filter(|image| {
        let origin = &image["update_source"];
        image["cached"] == true
            && origin["protocol"] == "oci"
            && origin["server"] == server
            && origin["alias"] == source.alias
    });
    let id = matches.next()?["fingerprint"].as_str()?;
    (matches.next().is_none() && id.len() == 64 && id.bytes().all(|b| b.is_ascii_hexdigit()))
        .then_some(id)
}

fn prefer_cached(client: &Client, source: &mut plan::ImageSource) {
    if let Ok(images) = client.get("/1.0/images?recursion=1")
        && let Some(id) = cached_image(source, &images)
    {
        source.server = None;
        source.alias = id.to_owned();
    }
}

fn create(
    client: &Client,
    mut desired: plan::Desired,
    uploads: Vec<Upload>,
    policy: &'static str,
    spec: &Spec,
) -> Result<()> {
    use std::sync::atomic::{AtomicBool, Ordering};
    if spec.prefer_cached {
        prefer_cached(client, &mut desired.image);
    }
    let args = match spec.append_args.then_some(spec.command.as_ref()).flatten() {
        None => String::new(),
        Some(argv) => format!(" {}", plan::oci_command_line(argv).map_err(Error::invalid)?),
    };
    let created = Arc::new(AtomicBool::new(false));
    let seen = created.clone();
    desired.before_start = Some(plan::BeforeStart(Arc::new(move |client, name| {
        seen.store(true, Ordering::Release);
        deliver(client, name, &uploads)?;
        install_init(client, name, policy, &args)
    })));
    let plan = sandbox::plan_desired(client, &desired, Default::default())?;
    if !plan
        .actions
        .iter()
        .any(|a| matches!(a, plan::Action::CreateInstance { .. }))
    {
        return Err(Error::AlreadyExists(desired.name));
    }
    if let Err(e) = sandbox::apply(client, &desired, &plan, &mut |_| {}) {
        // The hook runs only after this call won the create race.
        if created.load(Ordering::Acquire) {
            Sandbox::remove(client, &desired.name, true)?;
        }
        return Err(e);
    }
    Ok(())
}

// A replacement reuses the name. Count starts only since this instance was created.
fn restarts(audit: Option<&AuditLog>, org: &OrgId, i: &SandboxInfo) -> Result<usize> {
    let Some(audit) = audit else { return Ok(0) };
    let q = crate::history::HistoryQuery {
        org: Some(org.to_string()),
        object: Some(i.name.clone()),
        exact: true,
        kind: Some("instance-started".into()),
        source: Some("incus".into()),
        since: crate::history::rfc3339_ms(&i.created_at),
        ..Default::default()
    };
    let rows = audit.history_list(
        &q,
        &Visibility::Orgs(vec![org.to_string()]),
        None,
        None,
        1000,
    )?;
    Ok(rows.len().saturating_sub(1))
}

// Nonnegative codes are final. -1 means running and -2 waiting for retry.
fn read_record(data: &[u8]) -> Option<(usize, i64)> {
    if data.len() != 16 || data.last() != Some(&b'\n') {
        return None;
    }
    let (count, code) = std::str::from_utf8(data).ok()?.trim_end().split_once(' ')?;
    let count = count.parse::<u32>().ok()?;
    let code = code.parse().ok()?;
    (count <= i32::MAX as u32 && (-2..=255).contains(&code)).then_some((count as usize, code))
}

// A guest can replace the status file. Read at most the fixed record plus
// one byte to detect a longer response. A missing file during create is OK.
fn pod_record(client: &Client, name: &str) -> Result<Option<(usize, i64)>> {
    use std::io::Read;
    let url = format!("{}/files?path={RECORD}", path(name));
    let mut data = Vec::with_capacity(17);
    match client.get_stream(&url, Duration::from_secs(5)) {
        Ok(body) => body.take(17).read_to_end(&mut data)?,
        Err(e) if e.is_not_found() => return Ok(None),
        Err(e) => return Err(e),
    };
    Ok(read_record(&data))
}

fn status(
    workers: &Workers,
    client: &Client,
    audit: Option<&AuditLog>,
    org: &OrgId,
    raw: &Value,
) -> Result<Value> {
    let i = SandboxInfo::from_api(raw);
    let config = &i.config;
    let supervised = config.contains_key(POLICY);
    let record = if supervised {
        pod_record(client, &i.name)?
    } else {
        None
    };
    let running = i.status == "Running" && (!supervised || matches!(record, Some((_, -1))));
    let code = record
        .map(|(_, code)| code)
        .filter(|code| *code >= 0)
        .or_else(|| raw["exit_code"].as_i64());
    let phase = match i.status.as_str() {
        // The supervisor publishes a final code before the Incus shutdown
        // hook finishes. Direct GET and list can disagree during that window.
        _ if supervised && code == Some(0) => "Succeeded",
        _ if supervised && code.is_some() => "Failed",
        "Running" if running => "Running",
        "Running" | "Starting" | "Creating" => "Pending",
        "Stopped" if code == Some(0) => "Succeeded",
        "Error" | "Aborted" => "Failed",
        "Stopped" if code.is_some() => "Failed",
        _ => "Unknown",
    };
    let mut ready = running;
    let mut message = if matches!(record, Some((_, -2))) {
        "CrashLoopBackOff".to_owned()
    } else {
        String::new()
    };
    let mut ip = None;
    let mut started = raw["last_used_at"].as_str();
    let state;
    if running {
        state = client.get(&format!("{}/state", path(&i.name)))?;
        ip = crate::metrics::first_ip(&state);
        started = state["started_at"].as_str().or(started);
        if let Some(ok) = workers.ready(client, &i, state["pid"].as_u64().unwrap_or(0)) {
            ready = ok;
            if !ok {
                message = "waiting for startup or readiness probe".into();
            }
        }
        let check: Option<Healthcheck> =
            serde_json::from_str(config.get(CHECK).map_or("null", String::as_str))
                .map_err(|e| Error::invalid(format!("read {} healthcheck: {e}", i.name)))?;
        if let Some(probe) = check
            .map(|h| h.probe())
            .transpose()
            .map_err(Error::invalid)?
            .flatten()
        {
            let result = supervise::probe(&Sandbox::get(client, &i.name)?, &probe);
            ready = result.ok;
            if !ready {
                message = "healthcheck failed".into();
            }
        }
    } else if phase == "Unknown" {
        message.clone_from(&i.status);
    }
    Ok(json!({
        "name": config.get(NAME), "namespace": config.get(NS), "uid": config.get(UID),
        "instance": i.name, "phase": phase, "ready": ready, "ip": ip,
        "started_at": started.and_then(crate::history::rfc3339_ms).unwrap_or(0).max(0) / 1000,
        "restarts": if supervised {record.map_or(0, |(count,_)|count)} else {restarts(audit, org, &i)?},
        "exit_code": code.unwrap_or(if phase == "Failed" { 1 } else { 0 }), "message": message
    }))
}

fn find(client: &Client, name: Option<&str>, namespace: Option<&str>) -> Result<Vec<Value>> {
    let list = client.get("/1.0/instances?recursion=1&filter=config.user.isb.kind%20eq%20pod")?;
    let mut pods = Vec::new();
    for v in list
        .as_array()
        .ok_or_else(|| Error::invalid("list pods: expected an instance array"))?
    {
        let cfg = &v["config"];
        if cfg[KIND] == "pod"
            && name.is_none_or(|n| cfg[NAME] == n)
            && namespace.is_none_or(|n| cfg[NS] == n)
        {
            pods.push(v.clone());
        }
    }
    Ok(pods)
}

fn target(name: &str, namespace: Option<&str>) -> Result<String> {
    if let Some(ns) = namespace {
        return instance_name(ns, name);
    }
    plan::validate_instance_name(name)?;
    Ok(name.to_owned())
}

fn matches(raw: &Value, name: &str, namespace: Option<&str>) -> bool {
    let cfg = &raw["config"];
    cfg[KIND] == "pod" && namespace.is_none_or(|ns| cfg[NS] == ns && cfg[NAME] == name)
}

fn delete(workers: &Workers, client: &Client, org: &OrgId, c: &Caller, a: Delete) -> Result<Value> {
    let instance = target(&a.name, a.namespace.as_deref())?;
    let grace = a.grace_seconds.unwrap_or(30);
    let _lock = lock(client, &instance)?;
    if let Some(raw) = client.get_opt(&path(&instance))? {
        let i = SandboxInfo::from_api(&raw);
        if !matches(&raw, &a.name, a.namespace.as_deref()) {
            return Err(Error::AlreadyExists(instance));
        }
        owner(&i.config, org, c)?;
        if grace > 0 && i.status == "Running" {
            // Incus stops an OCI init gracefully. Force deletion also handles
            // an init that ignored the signal until its deadline.
            let sb = Sandbox::get(client, &instance)?;
            let _ = sb.stop(false, Duration::from_secs(grace.into()));
        }
        Sandbox::remove(client, &instance, true)?;
    }
    workers.remove(client, &instance);
    Ok(json!({"ok": true}))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Delete {
    name: String,
    namespace: Option<String>,
    grace_seconds: Option<u32>,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Filter {
    name: Option<String>,
    namespace: Option<String>,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Logs {
    name: String,
    namespace: Option<String>,
    tail: Option<usize>,
    since: Option<String>,
    #[serde(default)]
    timestamps: bool,
    #[serde(default)]
    previous: bool,
    #[serde(default)]
    follow: bool,
    cursor: Option<u64>,
    run: Option<String>,
}

mod output;

fn logs(client: &Client, a: Logs) -> Result<Value> {
    let instance = target(&a.name, a.namespace.as_deref())?;
    let _lock = lock(client, &instance)?;
    let raw = client.get(&path(&instance))?;
    if !matches(&raw, &a.name, a.namespace.as_deref()) {
        return Err(Error::NotFound(format!("pod {}", a.name)));
    }
    let run = format!(
        "{}:{}:{}",
        raw["config"][UID], raw["created_at"], raw["last_used_at"]
    );
    if a.run.as_ref().is_some_and(|prior| prior != &run) {
        return Ok(json!({"lines":[],"done":true}));
    }
    let cutoff = a.since.as_deref().map(since_cutoff).transpose()?;
    let (_, end) = client.console_since(&instance, u64::MAX)?;
    let chunks = |previous| {
        crate::client::console::pod_chunks(
            client.project_name(),
            &instance,
            &run,
            previous,
            a.cursor.unwrap_or(0),
            end,
        )
    };
    let done = a.previous || raw["status"] != "Running";
    let mut output = output::Output::read(chunks(false)?, a.follow && !done, a.cursor.is_some());
    if a.previous && !output.previous() {
        let previous = chunks(true)?;
        if previous.is_empty() {
            return Err(Error::NotFound("no previous pod logs retained".into()));
        }
        output = output::Output::read(previous, false, false);
    }
    Ok(output.page(&a, run, end, done, cutoff))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct DnsSet {
    owner: Option<String>,
    records: BTreeMap<String, Vec<std::net::IpAddr>>,
}

fn dns_set(client: &Client, org: &OrgId, c: &Caller, a: DnsSet) -> Result<Value> {
    let who = a.owner.unwrap_or_else(|| identity(c));
    owner(&Map::from([(OWNER.into(), who.clone())]), org, c)?;
    let _guard = NameLock::acquire(
        client.project_name(),
        "pod.dns",
        Duration::from_secs(120),
        &mut |_| {},
    )?;
    let dir = crate::discovery::org_dir(org);
    let key = digest(&SHA256, who.as_bytes());
    crate::discovery::publish_pods(&dir, key.as_ref().try_into().unwrap(), &a.records)?;
    Ok(json!({"owner": who}))
}

fn call(
    workers: &Workers,
    base: &Client,
    audit: Option<&AuditLog>,
    tool: &str,
    mut a: Value,
    c: &Caller,
) -> Result<Value> {
    let org = arg_org(&a)?;
    crate::org::check_exists(base, &org)?;
    if let Some(map) = a.as_object_mut() {
        map.remove("org");
    }
    let client = crate::org::client(base, &org);
    match tool {
        "pod_apply" => {
            if let Some(spec) = a["spec"].as_object_mut() {
                spec.retain(|_, v| {
                    !(v.is_null()
                        || v == ""
                        || v.as_array().is_some_and(Vec::is_empty)
                        || v.as_object().is_some_and(serde_json::Map::is_empty))
                });
            }
            apply(workers, base, audit, &org, c, args(a)?)
        }
        "service_vip_set" => vip::set(base, &client, &org, c, args(a)?),
        "pod_dns_set" => dns_set(&client, &org, c, args(a)?),
        "pod_delete" => delete(workers, &client, &org, c, args(a)?),
        "pod_logs" => logs(&client, args(a)?),
        "pod_status" => {
            let a: Filter = args(a)?;
            let pods = find(&client, a.name.as_deref(), a.namespace.as_deref())?
                .iter()
                .map(|v| status(workers, &client, audit, &org, v))
                .collect::<Result<Vec<_>>>()?;
            Ok(json!({"pods": pods}))
        }
        _ => Err(Error::invalid("unknown pod tool")),
    }
}

/// Register just the pod tools, also used with an isolated test org.
pub fn register(r: &mut Registry, base: Client, audit: Option<Arc<AuditLog>>) -> Result<()> {
    let workers = Arc::new(Workers::default());
    if audit.is_some() {
        probes::adopt(&workers, base.clone());
    }
    let string = json!({"type":"string"});
    let argv = json!({"type":"array", "items":string});
    let map = json!({"type":"object", "additionalProperties":string});
    let scalar = json!({"type":["integer","string"]});
    let spec = json!({"type":"object", "required":["image"], "additionalProperties":false, "properties":{
        "image":string, "prefer_cached":{"type":"boolean"}, "entrypoint":argv, "command":argv, "append_args":{"type":"boolean"}, "env":map, "labels":map, "dns_search":argv,
        "working_dir":string, "user":scalar, "cpus":scalar, "mem_limit":scalar,
        "startup":{"type":"object"},"readiness":{"type":"object"},"liveness":{"type":"object"},
        "healthcheck":{"type":"object"}, "restart":{"enum":["always","on-failure","no"]},
        "volumes":{"type":"array", "items":{"type":"object", "required":["name","path"], "additionalProperties":false,
            "properties":{"name":string,"path":string,"read_only":{"type":"boolean"}}}},
        "dirs":{"type":"array", "items":{"type":"object", "required":["path","mode"], "properties":{"path":string,"mode":scalar}}},
        "files":{"type":"array", "items":{"type":"object", "required":["path","mode","content_b64"],
            "properties":{"path":string,"mode":scalar,"content_b64":string}}}
    }});
    for (name, description, schema) in [
        (
            "pod_apply",
            "Create or reconcile a Kubernetes pod. Only its owner or an org admin may update it.",
            obj(
                json!({"name":string,"namespace":string,"uid":string,"spec":spec}),
                &["name", "namespace", "uid", "spec"],
            ),
        ),
        (
            "service_vip_set",
            "Replace the org Kubernetes TCP Service routes. Omit a Service to remove it.",
            vip::schema(),
        ),
        (
            "pod_dns_set",
            "Replace the owner's cluster.local records. Only an org admin may specify another owner.",
            obj(
                json!({"owner":string, "records":{"type":"object", "additionalProperties":argv}}),
                &["records"],
            ),
        ),
        (
            "pod_delete",
            "Stop and delete an owned pod by instance or namespace and pod name. A missing pod succeeds.",
            obj(
                json!({"name":string,"namespace":string,"grace_seconds":{"type":"integer","minimum":0,"default":30}}),
                &["name"],
            ),
        ),
        (
            "pod_status",
            "List Kubernetes pods and readiness in this org.",
            obj(json!({"name":string,"namespace":string}), &[]),
        ),
        (
            "pod_logs",
            "Read a pod's main process stdout and stderr by instance or namespace and pod name.",
            obj(
                json!({"name":string,"namespace":string,"tail":{"type":"integer","minimum":0},"since":string,"follow":{"type":"boolean"},"previous":{"type":"boolean"},"timestamps":{"type":"boolean"}}),
                &["name"],
            ),
        ),
    ] {
        let client = base.clone();
        let audit = audit.clone();
        let workers = workers.clone();
        r.register(Tool::new(name, description, schema, move |a,c| call(&workers, &client, audit.as_deref(), name, a, c))
            .annotations(json!({"readOnlyHint": READS.contains(&name), "destructiveHint": name == "pod_delete", "openWorldHint": false})))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::auth::{PrincipalKind, Role};
    use crate::daemon::tests::{token, user};

    #[test]
    fn instance_names_fit_and_keep_the_namespace() {
        let short = instance_name("demo", "nginx").unwrap();
        assert_eq!(short, "pod-demo-nginx");
        assert_eq!(target(&short, None).unwrap(), short);
        assert_eq!(target("nginx", Some("demo")).unwrap(), short);
        let full = "x".repeat(57);
        assert_eq!(instance_name("a", &full).unwrap(), format!("pod-a-{full}"));
        let long = instance_name("a", &format!("{full}1")).unwrap();
        assert_eq!(long.len(), 63);
        assert_eq!(&long[56..57], "-");
        assert!(long[57..].bytes().all(|b| b.is_ascii_hexdigit()));
        assert_ne!(long, instance_name("a", &format!("{full}2")).unwrap());
        assert!(instance_name("demo", "../other").is_err());
    }

    #[test]
    fn tokens_of_the_same_user_are_distinct_owners() {
        let org = OrgId::new("acme").unwrap();
        let caller = token(&[("acme", Role::Member)], &[]);
        let config = Map::from([(OWNER.into(), identity(&caller))]);
        let mut other = caller.clone();
        let Caller::User { principal } = &mut other else {
            unreachable!()
        };
        let PrincipalKind::ApiToken { id, .. } = &mut Arc::make_mut(principal).kind else {
            unreachable!()
        };
        *id += 1;
        assert!(owner(&config, &org, &other).is_err());
        assert_eq!(owner(&config, &org, &caller).unwrap(), "token:3");
        let admin = user(&[("acme", Role::Admin)], false);
        assert_eq!(owner(&config, &org, &admin).unwrap(), "token:3");
        assert!(owner(&Map::new(), &org, &caller).is_err());
    }

    #[test]
    fn cached_images_match_exactly_one_oci_source() {
        let source = plan::ImageSource::parse("docker:nginx:1.28").unwrap();
        let id = "a".repeat(64);
        let image = json!({"cached":true, "fingerprint":id, "update_source":{
            "protocol":"oci", "server":"https://docker.io", "alias":"library/nginx:1.28"
        }});
        assert_eq!(cached_image(&source, &json!([image])), Some(id.as_str()));
        assert!(cached_image(&source, &json!([image, image])).is_none());
        for (key, value) in [
            ("protocol", "simplestreams"),
            ("server", "https://other"),
            ("alias", "library/nginx:latest"),
        ] {
            let mut other = image.clone();
            other["update_source"][key] = json!(value);
            assert!(cached_image(&source, &json!([other])).is_none());
        }
    }

    #[test]
    fn image_args_leave_the_image_command_for_incus() {
        let mut spec = args::<Spec>(json!({
            "image":"docker:busybox:1.37", "command":["check", "api"], "append_args":true
        }))
        .unwrap();
        let rev = spec.revision();
        assert!(spec.sandbox("pod-demo-test").unwrap().command.is_none());
        spec.entrypoint = Some(vec!["other".into()]);
        assert!(spec.sandbox("pod-demo-test").is_err());
        spec.entrypoint = None;
        spec.append_args = false;
        assert_ne!(spec.revision(), rev);
        assert_eq!(spec.sandbox("pod-demo-test").unwrap().command, spec.command);
    }

    #[test]
    fn external_volumes_are_named_and_part_of_the_revision() {
        let spec = |mount: Value| {
            args::<Spec>(json!({"image":"docker:nginx", "volumes":[mount]})).unwrap()
        };
        let mount = json!({"name":"pvc-test","path":"/data"});
        let original = spec(mount.clone());
        let sandbox = original.sandbox("pod-demo-test").unwrap();
        let v = &sandbox.volumes[0];
        assert_eq!(v.mount_type, crate::spec::MountType::Volume);
        assert!(v.external && v.volume.nocopy && !v.read_only && v.pool.is_none());
        for (key, value) in [
            ("read_only", json!(true)),
            ("name", json!("other")),
            ("path", json!("/other")),
        ] {
            let mut changed = mount.clone();
            changed[key] = value;
            assert_ne!(original.revision(), spec(changed).revision());
        }
        for (key, value) in [
            ("name", "/host"),
            ("name", "../other"),
            ("path", "/etc"),
            ("path", "/proc"),
            ("path", "/"),
            ("path", "/data/../etc"),
        ] {
            let mut bad = mount.clone();
            bad[key] = json!(value);
            assert!(spec(bad).sandbox("pod-demo-test").is_err());
        }
        assert!(args::<Spec>(json!({"image":"docker:nginx", "volumes":[{"name":"vol","path":"/data","pool":"other"}]})).is_err());
    }

    #[test]
    fn only_process_changes_replace_a_pod() {
        let revision = |v: Value| args::<Spec>(v).unwrap().revision();
        let base = json!({"image":"docker:nginx:1.27"});
        for (key, value) in [
            ("image", json!("docker:nginx:1.28")),
            ("entrypoint", json!(["sh"])),
            ("command", json!(["sleep", "10"])),
            ("env", json!({"A":"a"})),
            ("user", json!("1000")),
            ("dns_search", json!(["svc.cluster.local"])),
            ("working_dir", json!("/srv")),
        ] {
            let mut changed = base.clone();
            changed[key] = value;
            assert_ne!(revision(base.clone()), revision(changed), "{key}");
        }
        let mut updated = base.clone();
        updated["dirs"] = json!([{"path":"/scratch","mode":511}]);
        let dir = args::<Spec>(updated.clone()).unwrap().dirs[0]
            .decode()
            .unwrap();
        assert_eq!(dir.mode, 0o777);
        assert!(dir.data.is_none());
        assert!(
            args::<Directory>(json!({"path":"/proc/x","mode":511}))
                .unwrap()
                .decode()
                .is_err()
        );
        updated["files"] = json!([{"path":"/tmp/test","mode":420,"content_b64":"eA=="}]);
        updated["labels"] = json!({"app":"web"});
        updated["cpus"] = json!("2");
        assert_eq!(revision(base), revision(updated));
    }

    #[test]
    fn even_stale_deadlines_cannot_reap_a_pod() {
        let labels = Map::from([
            ("isb.kind".into(), "pod".into()),
            ("isb.stack".into(), "old".into()),
            ("isb.expires_at".into(), "2".into()),
            ("isb.idle_timeout".into(), "1".into()),
        ]);
        assert_eq!(crate::sandbox_life::kind_of(&labels), "pod");
        assert_eq!(crate::sandbox_life::reap_reason(&labels, 10, 1), None);
    }

    #[test]
    fn pod_status_record() {
        assert_eq!(read_record(b"0000000001 0003\n"), Some((1, 3)));
        assert_eq!(read_record(b"0000000000 -002\n"), Some((0, -2)));
        for bad in [
            "",
            "1",
            "0000000001 -003\n",
            "0000000002 0256\n",
            "4294967295 0000\n",
        ] {
            assert_eq!(read_record(bad.as_bytes()), None);
        }
    }

    #[test]
    fn pod_exit_codes() {
        if std::env::var("ISB_INTEGRATION").as_deref() != Ok("1") {
            return;
        }
        let base = Client::new().timeouts(isb_core::Timeouts {
            request: Duration::from_secs(180),
            ..Default::default()
        });
        let org = OrgId::new(format!("isbt-k11-{}", std::process::id())).unwrap();
        crate::org::ensure(&base, &org, &Default::default(), &mut |l| eprintln!("{l}")).unwrap();
        struct Cleanup<'a>(&'a Client, &'a OrgId);
        impl Drop for Cleanup<'_> {
            fn drop(&mut self) {
                crate::org::remove(self.0, self.1, true, &mut |_| {}).unwrap();
            }
        }
        let _cleanup = Cleanup(&base, &org);
        let workers = Workers::default();
        let invoke = |tool: &str, mut request: Value| {
            request["org"] = json!(org);
            call(
                &workers,
                &base,
                None,
                tool,
                request,
                &Caller::Local { uid: None },
            )
            .unwrap()["pods"][0]
                .clone()
        };
        for (name, policy, script, phase, code, restarts) in [
            ("bad", "no", "exit 3", "Failed", 3, 0),
            ("good", "no", "exit 0", "Succeeded", 0, 0),
            (
                "retry",
                "on-failure",
                "test -f /done && exec sleep 4; touch /done; exit 3",
                "Succeeded",
                0,
                1,
            ),
            (
                "always",
                "always",
                "test -f /done && exec sleep 60; touch /done; exit 0",
                "Running",
                0,
                1,
            ),
        ] {
            let request = json!({"namespace":"demo","name":name,"uid":name,"spec":{"image":"docker:busybox:1.37","command":["sh","-c",script],"restart":policy}});
            invoke("pod_apply", request.clone());
            let start = std::time::Instant::now();
            let mut saw_marker = false;
            loop {
                let pod = invoke("pod_status", json!({"name":name,"namespace":"demo"}));
                // Incus can refuse console reads during shutdown. Inspect the
                // second attempt while it is live, as a log follower would.
                if pod["phase"] == "Running" && pod["restarts"] == 1 && !saw_marker {
                    let client = crate::org::client(&base, &org);
                    let console = client
                        .console_log(pod["instance"].as_str().unwrap())
                        .unwrap();
                    let text = String::from_utf8_lossy(&console);
                    let markers = text
                        .lines()
                        .filter(|line| line.starts_with("\x1eisb-pod-restart:"))
                        .collect::<Vec<_>>();
                    assert_eq!(markers, ["\x1eisb-pod-restart:1\x1f"], "{text:?}");
                    eprintln!("{policy} restart marker count {}", markers.len());
                    saw_marker = true;
                }
                if pod["phase"] == phase && pod["restarts"] == restarts {
                    eprintln!("{policy} {pod}");
                    assert_eq!(pod["exit_code"], code);
                    assert_eq!(saw_marker, restarts > 0);
                    let reapplied = invoke("pod_apply", request.clone());
                    assert_eq!(reapplied["phase"], phase, "{reapplied}");
                    assert_eq!(reapplied["restarts"], restarts);
                    break;
                }
                assert!(start.elapsed() < Duration::from_secs(60), "{pod}");
                std::thread::sleep(Duration::from_millis(300));
            }
        }
    }
}
