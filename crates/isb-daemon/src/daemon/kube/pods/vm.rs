//! A multi-container pod has a single pinned NIC and one VM lifecycle.
//! Only the guest receives the process manifest and pull credentials.
use super::*;
use serde::Serialize;
use std::collections::BTreeSet;
use std::io::Read;

pub(super) const KEY: &str = "user.isb.pod.vm";
const ROOT: &str = "/etc/isb/vm";
const IMAGE: &str = "deb13-cloud-vm";
#[derive(Serialize, Deserialize)]
pub(super) struct Member {
    pub name: String,
    init: bool,
    sidecar: bool,
    pub checks: String,
}

pub(super) struct Pod {
    desired: plan::Desired,
    uploads: Vec<Upload>,
    manifest: Vec<u8>,
}

pub(super) fn extend_schema(spec: &mut Value, string: Value, map: Value) {
    spec["properties"]["ports"] = json!({"type":"array","items":{"type":"integer"}});
    for k in ["stdin", "tty"] {
        spec["properties"][k] = json!({"type":"boolean"});
    }
    let init = json!({"type":"object","required":["name","spec"],"additionalProperties":false,"properties":{"name":string,"spec":spec,"sidecar":{"type":"boolean"}}});
    spec.as_object_mut().unwrap().remove("required");
    spec["oneOf"] = json!([{"required":["image"]},{"required":["containers"]}]);
    spec["properties"]["containers"] = json!({"type":"array","minItems":1,"items":init});
    spec["properties"]["registry_auth"] = map;
    spec["properties"]["init_containers"] = json!({"type":"array","items":init});
}

fn label(name: &str) -> Result<()> {
    if name.len() > 63 || instance_name("x", name).is_err() {
        return Err(Error::invalid("invalid VM container or emptyDir name"));
    }
    Ok(())
}
fn destination(path: &str) -> Result<()> {
    if files::clean_path(path)? != path || path.contains(':') {
        return Err(Error::invalid("invalid VM mount path"));
    }
    Ok(())
}
fn reference(image: &str) -> Result<String> {
    let source = plan::ImageSource::parse(image)?;
    let host = source
        .server
        .as_deref()
        .and_then(|v| v.strip_prefix("https://"))
        .filter(|s| {
            source.is_oci()
                && !s.is_empty()
                && !s.starts_with('-')
                && !s.contains(['@', '/'])
                && !s.contains(char::is_whitespace)
        })
        .ok_or_else(|| Error::invalid("VM needs a remote OCI image"))?;
    Ok(format!("{host}/{}", source.alias))
}
fn project(c: &mut stages::Init, uploads: &mut Vec<Upload>) -> Result<()> {
    let root = format!("{ROOT}/projected/{}", c.name);
    for d in &c.spec.dirs {
        destination(&d.path)?;
        // A projected subPath binds one file at the mount target.
        if c.spec.files.iter().any(|f| f.path == d.path) {
            continue;
        }
        let mut u = d.decode()?;
        u.path.insert_str(0, &root);
        uploads.push(u);
    }
    for f in std::mem::take(&mut c.spec.files) {
        let mut u = f.decode()?;
        if !c
            .spec
            .dirs
            .iter()
            .any(|d| Path::new(&u.path).starts_with(&d.path))
        {
            return Err(Error::invalid(
                "VM files must be under a projected directory",
            ));
        }
        u.path.insert_str(0, &root);
        uploads.push(u);
    }
    Ok(())
}

#[derive(Default)]
struct Layout {
    members: Vec<Member>,
    disks: BTreeSet<String>,
    uploads: Vec<Upload>,
    cpu: u64,
    memory: u64,
}
impl Layout {
    fn add(&mut self, c: &mut stages::Init, init: bool) -> Result<()> {
        label(&c.name)?;
        if self.members.iter().any(|m| m.name == c.name)
            || (!init && c.sidecar)
            || !c.spec.containers.is_empty()
            || !c.spec.init_containers.is_empty()
            || c.spec.healthcheck.is_some()
            || !c.spec.registry_auth.is_empty()
        {
            return Err(Error::invalid(
                "invalid VM container, nesting or healthcheck",
            ));
        }
        c.spec.image = reference(&c.spec.image)?;
        project(c, &mut self.uploads)?;
        let s = &c.spec;
        for m in &s.empty_dirs {
            label(&m.name)?;
            destination(&m.path)?;
        }
        for m in &s.volumes {
            crate::volume_backup::model::validate_volume_name(&m.name)?;
            destination(&m.path)?;
            self.disks.insert(m.name.clone());
        }
        if s.user.as_ref().is_some_and(|v| v.parse::<u32>().is_err())
            || s.env
                .keys()
                .any(|k| k.is_empty() || k.contains(['=', '\0']))
        {
            return Err(Error::invalid("invalid user or environment"));
        }
        for (total, value) in [(&mut self.cpu, &s.cpus), (&mut self.memory, &s.mem_limit)] {
            if let Some(value) = value {
                *total = value
                    .parse::<u64>()
                    .ok()
                    .filter(|n| *n > 0)
                    .and_then(|n| total.checked_add(n))
                    .ok_or_else(|| Error::invalid("invalid VM resource limit"))?;
            }
        }
        self.members.push(Member {
            name: c.name.clone(),
            init,
            sidecar: c.sidecar,
            checks: probes::config(s)?,
        });
        Ok(())
    }
}
impl Pod {
    pub(super) fn new(
        base: &Client,
        org: &OrgId,
        client: &Client,
        instance: &str,
        a: &mut Apply,
    ) -> Result<Self> {
        let s = &mut a.spec;
        if a.uid.is_empty()
            || !s.image.is_empty()
            || s.restart == Some(RestartMode::UnlessStopped)
            || (s.containers.len() < 2 && !s.init_containers.iter().any(|c| c.sidecar))
        {
            return Err(Error::invalid("expected uid and multiple VM containers"));
        }
        let host = hostname::identity(s, &a.name, &a.namespace)?.unwrap_or_else(|| a.name.clone());
        hostname::configure_search(&s.dns_search, &mut Map::new())?;
        let mut layout = Layout::default();
        for c in &mut s.init_containers {
            layout.add(c, true)?;
        }
        for c in &mut s.containers {
            layout.add(c, false)?;
        }
        let mut spec = SandboxSpec::new(instance, IMAGE)
            // Nested KVM can spend several minutes just loading the initrd.
            .ready_timeout("15m")
            .cpus(layout.cpu.max(1))
            .memory(
                layout
                    .memory
                    .saturating_add(512 << 20)
                    .max(1 << 30)
                    .to_string(),
            );
        spec.instance_type = crate::InstanceType::VirtualMachine;
        spec.labels.clone_from(&s.labels);
        for disk in layout.disks {
            spec = Mount {
                fs_group: None,
                name: disk.clone(),
                path: format!("/mnt/isb/{disk}"),
                read_only: false,
            }
            .attach(spec)?;
        }
        policy::RemotePolicy::default().check_spec(&spec, Path::new("/"))?;
        if sandboxes::project_has_disk_limit(base, org) {
            spec.raw_devices
                .entry("root".into())
                .or_default()
                .insert("size".into(), sandboxes::SANDBOX_ROOT_SIZE.into());
        }
        let mut desired = sandbox::resolve(client, &spec, &Default::default(), Path::new("/"))?;
        let manifest = serde_json::to_vec(&json!({
            "host":host,"search":s.dns_search,"restart":restart_policy(s.restart),
            "apps":s.containers,"init":s.init_containers
        }))
        .unwrap();
        let files = hash(
            &serde_json::to_vec(
                &layout
                    .uploads
                    .iter()
                    .map(|u| (&u.path, u.mode, &u.data))
                    .collect::<Vec<_>>(),
            )
            .unwrap(),
        );
        desired.config.extend([
            (KEY.into(), serde_json::to_string(&layout.members).unwrap()),
            (KIND.into(), "pod".into()),
            (NAME.into(), a.name.clone()),
            (NS.into(), a.namespace.clone()),
            (UID.into(), a.uid.clone()),
            (REV.into(), hash(&manifest)),
            (FILES.into(), files),
            (
                PATHS.into(),
                serde_json::to_string(&uploaded_paths(&layout.uploads)).unwrap(),
            ),
        ]);
        Ok(Self {
            desired,
            uploads: layout.uploads,
            manifest,
        })
    }
    pub(super) fn apply(
        mut self,
        workers: &Workers,
        client: &Client,
        org: &OrgId,
        c: &Caller,
        a: &Apply,
        name: &str,
    ) -> Result<Value> {
        let mut who = identity(c);
        if let Some(raw) = client.get_opt(&path(name))? {
            if !matches(&raw, &a.name, Some(&a.namespace)) {
                return Err(Error::AlreadyExists(name.into()));
            }
            let info = SandboxInfo::from_api(&raw);
            who = owner(&info.config, org, c)?;
            if info.config.get(REV) == self.desired.config.get(REV)
                && info.config.get(UID) == Some(&a.uid)
                && info.status == "Running"
                && client.read_file(name, "/run/isb-vm-launched")?.is_some()
            {
                if info.config.get(FILES) != self.desired.config.get(FILES) {
                    prune_files(
                        client,
                        name,
                        info.config.get(PATHS),
                        &uploaded_paths(&self.uploads),
                    )?;
                    deliver(client, name, &self.uploads)?;
                    let patch = json!({"config":{
                         (PATHS):self.desired.config[PATHS],(FILES):self.desired.config[FILES]
                    }});
                    client.mutate(
                        "PATCH",
                        &path(name),
                        Some(&patch),
                        "refresh VM projection",
                        Duration::from_secs(30),
                    )?;
                }
                workers.observe(client, &info)?;
                return Ok(raw);
            }
            check_replacement_volumes(client, &self.desired)?;
            Sandbox::remove(client, name, true)?;
            workers.remove(client, name);
        }
        self.desired
            .config
            .extend([(OWNER.into(), who.clone()), ("user.isb.owner".into(), who)]);
        let plan = sandbox::plan_desired(client, &self.desired, Default::default())?;
        if !plan
            .actions
            .iter()
            .any(|a| matches!(a, plan::Action::CreateInstance { .. }))
        {
            return Err(Error::AlreadyExists(name.into()));
        }
        sandbox::apply(client, &self.desired, &plan, &mut |_| {})?;
        if let Err(e) = self.launch(client, name, &a.spec.registry_auth) {
            Sandbox::remove(client, name, true)?;
            return Err(e);
        }
        let raw = client.get(&path(name))?;
        workers.observe(client, &SandboxInfo::from_api(&raw))?;
        Ok(raw)
    }
    fn launch(&self, client: &Client, name: &str, auth: &Map) -> Result<()> {
        let sb = Sandbox::get(client, name)?;
        sandbox::wait_ready(
            client,
            name,
            &self.desired.ready,
            self.desired.ready_timeout,
            &self.desired.exec,
        )?;
        files::make_parents(client, name, ROOT, 0, 0)?;
        client.make_dir(name, ROOT, 0, 0, 0o700)?;
        deliver(client, name, &self.uploads)?;
        let auths: BTreeMap<_, _> = auth
            .iter()
            .map(|(host, value)| (host, json!({"auth":value})))
            .collect();
        client.push_file(
            name,
            "/run/isb-pull.json",
            &serde_json::to_vec(&json!({"auths":auths})).unwrap(),
            0,
            0,
            0o600,
        )?;
        client.push_file(name, &format!("{ROOT}/spec"), &self.manifest, 0, 0, 0o600)?;
        client.push_file(
            name,
            &format!("{ROOT}/run.py"),
            include_bytes!("vm.py"),
            0,
            0,
            0o700,
        )?;
        if !sb
            .exec([
                "systemd-run",
                "--unit=isb-pod",
                "--working-directory=/etc/isb/vm",
                "/usr/bin/python3",
                "run.py",
            ])?
            .success()
        {
            return Err(Error::invalid("cannot start pod VM supervisor"));
        }
        client.push_file(name, "/run/isb-vm-launched", b"1", 0, 0, 0o600)
    }
}
pub(super) fn stop(client: &Client, name: &str, grace: u32) {
    if let Ok(sb) = Sandbox::get(client, name) {
        let _ = client.push_file(name, "/run/isb-stopping", b"1", 0, 0, 0o600);
        let _ = sb.exec_with(
            [
                "podman",
                "pod",
                "stop",
                "--time",
                &grace.to_string(),
                "isb-pod",
            ],
            crate::ExecOptions::default().timeout(Duration::from_secs(grace.into())),
        );
    }
}

fn read(client: &Client, name: &str, file: &str, limit: u64) -> Result<Vec<u8>> {
    let url = format!("{}/files?path={ROOT}/{file}", path(name));
    let mut data = Vec::new();
    match client.get_stream(&url, Duration::from_secs(5)) {
        Ok(body) => body.take(limit).read_to_end(&mut data)?,
        Err(e) if e.is_not_found() => 0,
        Err(e) => return Err(e),
    };
    Ok(data)
}
pub(super) fn members(i: &SandboxInfo) -> Result<Vec<Member>> {
    let items: Vec<Member> =
        serde_json::from_str(&i.config[KEY]).map_err(|_| Error::invalid("invalid VM metadata"))?;
    for item in &items {
        label(&item.name)?;
    }
    Ok(items)
}
fn record(client: &Client, instance: &str, name: &str) -> Result<Value> {
    let data = read(client, instance, &format!("{name}.json"), 1024)?;
    if data.is_empty() {
        return Ok(json!({"state":"Pending","restarts":0}));
    }
    // Never relay arbitrary guest fields to VK. One malformed row could
    // otherwise make the entire pod_status response undecodable.
    #[derive(Deserialize, Serialize)]
    struct Record {
        state: String,
        restarts: i32,
        started_at: i64,
        exit_code: Option<i32>,
        #[serde(default)]
        message: String,
    }
    let row: Record =
        serde_json::from_slice(&data).map_err(|_| Error::invalid("invalid pod VM record"))?;
    if !matches!(
        row.state.as_str(),
        "Pending" | "Running" | "Succeeded" | "Failed"
    ) || row.restarts < 0
        || row.exit_code.is_some_and(|v| !(0..=255).contains(&v))
        || !matches!(row.message.as_str(), "" | "CrashLoopBackOff")
    {
        return Err(Error::invalid("invalid pod VM state"));
    }
    Ok(json!(row))
}
fn generation(row: &Value) -> u64 {
    if row["state"] == "Running" {
        row["restarts"].as_u64().unwrap_or(0).saturating_add(1)
    } else {
        0
    }
}
pub(super) fn process(sb: &Sandbox, name: &str) -> Result<u64> {
    Ok(generation(&record(sb.client(), sb.name(), name)?))
}

pub(super) fn status(
    workers: &Workers,
    client: &Client,
    i: &SandboxInfo,
    raw: &Value,
) -> Result<Value> {
    let mut rows = Vec::new();
    let mut ready = true;
    let mut done = true;
    let mut failed = false;
    let mut init_failed = false;
    let mut initializing = false;
    let mut active = false;
    let running = i.status == "Running";
    let failure = if running {
        read(client, &i.name, "_failure.json", 256).unwrap_or_default()
    } else {
        vec![]
    };
    let error = !failure.is_empty();
    let message = if error {
        let data: Value = serde_json::from_slice(&failure).unwrap_or_default();
        let reason = match data["category"].as_u64() {
            Some(1) => "registry rate limit",
            Some(2) => "access denied",
            Some(3) => "network failure",
            Some(4) => "certificate failure",
            Some(5) => "image not found or invalid",
            _ => "setup or supervisor failed",
        };
        format!(
            "pod VM {reason} at guest line {} (exit {})",
            data["line"].as_u64().unwrap_or(0),
            data["code"].as_i64().unwrap_or(-1)
        )
    } else {
        String::new()
    };
    for m in members(i)? {
        let mut row = if running {
            record(client, &i.name, &m.name).unwrap_or_else(|_| json!({"state":"Pending"}))
        } else {
            json!({"state":"Pending"})
        };
        row["name"] = json!(m.name);
        let pid = generation(&row);
        let ok = pid != 0 && workers.member_ready(client, i, &m, pid);
        row["ready"] = json!(ok);
        if m.init {
            initializing |= if m.sidecar {
                pid == 0
            } else {
                row["state"] != "Succeeded"
            };
        }
        if !m.sidecar {
            failed |= row["state"] == "Failed";
            init_failed |= m.init && row["state"] == "Failed";
            done &= row["state"] == "Succeeded" || row["state"] == "Failed";
        }
        if !m.init || m.sidecar {
            ready &= ok;
        }
        if !m.init {
            active |= pid != 0 || row["message"] == "CrashLoopBackOff";
        }
        rows.push(row);
    }
    let phase = if error || init_failed || (failed && done) || i.status == "Stopped" {
        "Failed"
    } else if done {
        "Succeeded"
    } else if active {
        "Running"
    } else {
        "Pending"
    };
    let cfg = &i.config;
    Ok(
        json!({"name":cfg.get(NAME),"namespace":cfg.get(NS),"uid":cfg.get(UID),
            "instance":i.name,"phase":phase,"ready":ready && phase=="Running","initializing":initializing && !done && !active,
            "ip":i.devices.get("eth0").and_then(|n|n.get("ipv4.address")),
            "started_at":raw["last_used_at"].as_str().and_then(crate::history::rfc3339_ms).unwrap_or(0)/1000,
            "containers":rows,"message":message}),
    )
}

pub(super) fn logs(client: &Client, instance: &str, raw: &Value, a: &Logs) -> Result<Value> {
    let name = a
        .container
        .as_deref()
        .ok_or_else(|| Error::invalid("pod VM logs need a container"))?;
    if !members(&SandboxInfo::from_api(raw))?
        .iter()
        .any(|m| m.name == name)
    {
        return Err(Error::NotFound("unknown pod container".into()));
    }
    let row = record(client, instance, name)?;
    let run = format!("{}:{}:{}", raw["created_at"], name, row["restarts"]);
    if a.run.as_ref().is_some_and(|r| *r != run) {
        return Ok(json!({"lines":[],"done":true}));
    }
    if a.previous && row["restarts"].as_u64().unwrap_or(0) == 0 {
        return Err(Error::NotFound("no previous container logs".into()));
    }
    let ext = if a.previous { "previous" } else { "log" };
    let data = read(client, instance, &format!("{name}.{ext}"), 9 << 20)?;
    let cutoff = a.since.as_deref().map(since_cutoff).transpose()?;
    let mut lines = Vec::new();
    let mut offset = 0;
    let cursor = a.cursor.filter(|c| *c <= data.len() as u64).unwrap_or(0);
    let mut partial = String::new();
    for line in data.split_inclusive(|b| *b == b'\n') {
        offset += line.len() as u64;
        if offset <= cursor {
            continue;
        }
        let text = String::from_utf8_lossy(line);
        let mut parts = text.splitn(4, ' ');
        let Some(time) = parts.next().and_then(crate::history::rfc3339_ms) else {
            continue;
        };
        if cutoff.is_some_and(|t| time < t) {
            continue;
        }
        let _stream = parts.next();
        if let (Some(tag), Some(content)) = (parts.next(), parts.next()) {
            partial.push_str(content.trim_end_matches('\n'));
            if tag == "P" {
                continue;
            }
            let msg = std::mem::take(&mut partial);
            lines.push(if a.timestamps {
                format!("{} {msg}", crate::cron::rfc3339(time / 1000))
            } else {
                msg
            });
        }
    }
    if !partial.is_empty() {
        lines.push(partial);
    }
    if a.cursor.is_none() {
        lines.drain(..lines.len().saturating_sub(a.tail.unwrap_or(5000).min(5000)));
    }
    Ok(json!({"lines":lines,"cursor":offset,"run":run,"done":a.previous||row["state"]!="Running"}))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn guest_mounts_and_image_names() {
        assert_eq!(
            reference("docker:busybox").unwrap(),
            "docker.io/library/busybox:latest"
        );
        assert!(reference("images:debian/13").is_err());
        assert!(reference("oci:--help/a").is_err());
        for path in ["/", "/dir/../file", "/mount:rw", "not-absolute"] {
            assert!(destination(path).is_err());
        }
        for name in ["-option", "../x", "a/b", ""] {
            assert!(label(name).is_err());
        }
    }
    #[test]
    fn projected_subpath_is_one_file_bind() {
        let mut c: stages::Init = args(json!({
            "name":"one", "spec":{"image":"docker:alpine",
                "dirs":[{"path":"/etc/app.ini","mode":493}],
                "files":[{"path":"/etc/app.ini","mode":420,"content_b64":"dGVzdA=="}]}
        }))
        .unwrap();
        let mut layout = Layout::default();
        layout.add(&mut c, false).unwrap();
        assert_eq!(layout.uploads.len(), 1);
        assert_eq!(layout.uploads[0].data.as_deref(), Some(b"test".as_slice()));
        assert_eq!(c.spec.dirs[0].path, "/etc/app.ini");
        assert!(c.spec.files.is_empty());
    }

    #[test]
    fn files_are_scoped_to_container_and_excluded_from_manifest() {
        let mut c:stages::Init=args(json!({"name":"one","spec":{"image":"docker:alpine","dirs":[{"path":"/etc/projected","mode":493}],"files":[{"path":"/etc/projected/key","mode":420,"content_b64":"dGVzdA=="}]}})).unwrap();
        let mut layout = Layout::default();
        layout.add(&mut c, false).unwrap();
        assert_eq!(
            layout.uploads[1].path,
            "/etc/isb/vm/projected/one/etc/projected/key"
        );
        assert!(c.spec.files.is_empty());
        assert!(layout.add(&mut c, false).is_err());
        assert_eq!(generation(&json!({"state":"Running","restarts":1})), 2);
        assert_eq!(generation(&json!({"state":"Pending","restarts":1})), 0);
    }
}
