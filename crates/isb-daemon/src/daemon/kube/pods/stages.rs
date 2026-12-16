//! A stopped init is the durable completion record. Its console is still
//! addressable, but its disks must be detached before Incus can remap them.
use super::*;
use crate::volume;
use std::collections::BTreeSet;

pub(super) const INDEX: &str = "user.isb.pod.index";
const CONTAINER: &str = "user.isb.pod.container";
const EMPTY: &str = "user.isb.pod.empty";

#[derive(Deserialize, serde::Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Init {
    pub(super) name: String,
    pub(super) spec: Spec,
    #[serde(default)]
    pub(super) sidecar: bool,
}

fn ordinal(raw: &Value) -> usize {
    raw["config"][INDEX]
        .as_str()
        .and_then(|s| s.parse().ok())
        .unwrap_or(usize::MAX)
}

fn combine(mut rows: Vec<(usize, Value)>) -> Value {
    rows.sort_by_key(|r| r.0);
    let (last, current) = rows.last().unwrap();
    let mut pod = current.clone();
    if *last != usize::MAX {
        pod["initializing"] = json!(true);
        pod["phase"] = json!(if current["phase"] == "Failed" {
            "Failed"
        } else {
            "Pending"
        });
        pod["ready"] = json!(false);
        pod["ip"] = Value::Null;
        pod["message"] = json!("PodInitializing");
    }
    pod.as_object_mut().unwrap().remove("container");
    pod["init_statuses"] = Value::Array(
        rows.into_iter()
            .filter(|(i, _)| *i != usize::MAX)
            .map(|(_, mut row)| {
                row["name"] = row["container"].take();
                row
            })
            .collect(),
    );
    pod
}

pub(super) fn list(
    workers: &Workers,
    client: &Client,
    audit: Option<&AuditLog>,
    org: &OrgId,
    rows: Vec<Value>,
) -> Result<Value> {
    let mut groups = BTreeMap::new();
    for raw in rows {
        let mut row = status(workers, client, audit, org, &raw)?;
        let key = (
            row["namespace"].to_string(),
            row["name"].to_string(),
            row["uid"].to_string(),
        );
        row["container"] = raw["config"][CONTAINER].clone();
        groups
            .entry(key)
            .or_insert_with(Vec::new)
            .push((ordinal(&raw), row));
    }
    Ok(json!({"pods":groups.into_values().map(combine).collect::<Vec<_>>()}))
}

fn detach(client: &Client, info: &SandboxInfo) -> Result<()> {
    for (key, device) in &info.devices {
        if device.get("type").is_some_and(|t| t == "disk")
            && device.contains_key("source")
            && key != "root"
        {
            Sandbox::get(client, &info.name)?.remove_device(key)?;
        }
    }
    Ok(())
}

fn remove_disks(client: &Client, pool: &str, names: &BTreeSet<String>) -> Result<()> {
    for name in names {
        if let Some(v) = volume::get(client, pool, name)? {
            if v.config.get(EMPTY) != Some(name) {
                return Err(Error::AlreadyExists(name.clone()));
            }
            volume::remove(client, pool, name)?;
        }
    }
    Ok(())
}

fn remove_group(workers: &Workers, client: &Client, rows: &[Value], grace: u32) -> Result<()> {
    let mut disks = BTreeSet::new();
    let mut instances = Vec::new();
    for raw in rows {
        let info = SandboxInfo::from_api(raw);
        if let Some(names) = info.config.get(EMPTY) {
            disks.extend(names.split_whitespace().map(String::from));
        }
        if grace > 0 && info.status == "Running" {
            if info.config.contains_key(vm::KEY) {
                vm::stop(client, &info.name, grace);
            } else {
                let _ = Sandbox::get(client, &info.name)?
                    .stop(false, Duration::from_secs(grace.into()));
            }
        }
        instances.push(info);
    }
    // Keep the records until disk removal succeeds, so a retry can finish.
    if !disks.is_empty() {
        for info in &instances {
            let sb = Sandbox::get(client, &info.name)?;
            if sb.info()?.status == "Running" {
                sb.stop(true, Duration::ZERO)?;
            }
            detach(client, info)?;
        }
        remove_disks(
            client,
            &sandbox::host_facts(client)?.pick_pool(None)?,
            &disks,
        )?;
    }
    for info in instances {
        Sandbox::remove(client, &info.name, true)?;
        workers.remove(client, &info.name);
    }
    Ok(())
}

fn group(client: &Client, org: &OrgId, c: &Caller, ns: &str, name: &str) -> Result<Vec<Value>> {
    let mut rows = find(client, Some(name), Some(ns))?;
    for raw in &rows {
        owner(&SandboxInfo::from_api(raw).config, org, c)?;
    }
    rows.sort_by_key(ordinal);
    Ok(rows)
}

pub(super) fn delete(
    workers: &Workers,
    client: &Client,
    org: &OrgId,
    c: &Caller,
    a: Delete,
) -> Result<Value> {
    let target = target(&a.name, a.namespace.as_deref())?;
    let (ns, name) = if let Some(ns) = a.namespace {
        (ns, a.name)
    } else {
        let Some(raw) = client.get_opt(&path(&target))? else {
            return Ok(json!({"ok":true}));
        };
        if !matches(&raw, &target, None) {
            return Err(Error::AlreadyExists(target));
        }
        let cfg = SandboxInfo::from_api(&raw).config;
        (cfg[NS].clone(), cfg[NAME].clone())
    };
    let _guard = lock(client, &instance_name(&ns, &name)?)?;
    let rows = group(client, org, c, &ns, &name)?;
    if let Some(uid) = a.uid
        && rows.iter().any(|row| row["config"][UID] != uid)
    {
        return Ok(json!({"ok":true}));
    }
    remove_group(workers, client, &rows, a.grace_seconds.unwrap_or(30))?;
    Ok(json!({"ok":true}))
}

fn prepare(a: &mut Apply) -> Result<BTreeSet<String>> {
    if a.uid.is_empty() {
        return Err(Error::invalid("pod uid is required"));
    }
    let mut names = BTreeSet::new();
    let mut disks = BTreeSet::new();
    for init in &mut a.spec.init_containers {
        let s = &mut init.spec;
        if init.sidecar
            || !s.containers.is_empty()
            || init.name.is_empty()
            || !names.insert(init.name.clone())
            || !s.init_containers.is_empty()
            || s.healthcheck.is_some()
            || s.readiness.is_some()
            || s.liveness.is_some()
            || s.startup.is_some()
        {
            return Err(Error::invalid(
                "invalid init container name, nesting or probe",
            ));
        }
        s.restart = Some(if a.spec.restart == Some(RestartMode::No) {
            RestartMode::No
        } else {
            RestartMode::OnFailure
        });
    }
    let mut init = std::mem::take(&mut a.spec.init_containers);
    for spec in init
        .iter_mut()
        .map(|i| &mut i.spec)
        .chain(std::iter::once(&mut a.spec))
    {
        for mut mount in std::mem::take(&mut spec.empty_dirs) {
            crate::volume_backup::model::validate_volume_name(&mount.name)?;
            let key = json!([a.namespace, a.name, a.uid, mount.name]);
            mount.name = format!("empty-{}", &hash(key.to_string().as_bytes())[..40]);
            disks.insert(mount.name.clone());
            spec.volumes.push(mount);
        }
    }
    a.spec.init_containers = init;
    Ok(disks)
}

fn ensure_disks(client: &Client, pool: &str, disks: &BTreeSet<String>) -> Result<()> {
    for name in disks {
        let config = [
            (EMPTY.into(), name.clone()),
            ("initial.mode".into(), "0777".into()),
        ]
        .into();
        if !volume::ensure(client, pool, name, &config)?
            && volume::get(client, pool, name)?
                .and_then(|v| v.config.get(EMPTY).cloned())
                .as_ref()
                != Some(name)
        {
            return Err(Error::AlreadyExists(name.clone()));
        }
    }
    Ok(())
}

// Preserve a working pod if the replacement is invalid or lacks a PVC.
fn preflight(client: &Client, a: &Apply, instance: &str, disks: &BTreeSet<String>) -> Result<()> {
    let host = sandbox::host_facts(client)?;
    for spec in std::iter::once(&a.spec).chain(a.spec.init_containers.iter().map(|i| &i.spec)) {
        hostname::identity(spec, &a.name, &a.namespace)?;
        let sandbox = spec.sandbox(instance)?;
        let desired = plan::resolve(&sandbox, &Default::default(), &host, Path::new("/"))?;
        if !desired.image.is_oci() {
            return Err(Error::invalid("a pod needs an OCI image"));
        }
        for v in desired.volumes {
            if !disks.contains(&v.name) && volume::get(client, &v.pool, &v.name)?.is_none() {
                return Err(Error::NotFound(format!("volume {}", v.name)));
            }
        }
    }
    Ok(())
}

fn validate_replay(a: &Apply, rows: &[Value], manifest: &str) -> Result<()> {
    for (index, raw) in rows.iter().enumerate() {
        let cfg = &raw["config"];
        let valid = if ordinal(raw) == usize::MAX {
            index == a.spec.init_containers.len()
        } else {
            ordinal(raw) == index
                && a.spec
                    .init_containers
                    .get(index)
                    .is_some_and(|init| cfg[CONTAINER] == init.name)
        };
        if !valid || cfg[EMPTY].as_str().unwrap_or_default() != manifest {
            return Err(Error::invalid(
                "init sequence or shared emptyDirs changed for pod UID",
            ));
        }
    }
    Ok(())
}

pub(super) fn apply(
    workers: &Workers,
    base: &Client,
    audit: Option<&AuditLog>,
    org: &OrgId,
    c: &Caller,
    mut a: Apply,
) -> Result<Value> {
    let client = crate::org::client(base, org);
    let mut instance = instance_name(&a.namespace, &a.name)?;
    let _guard = lock(&client, &instance)?;
    let mut rows = group(&client, org, c, &a.namespace, &a.name)?;
    if !a.spec.containers.is_empty() {
        let vm = vm::Pod::new(base, org, &client, &instance, &mut a)?;
        if rows
            .iter()
            .any(|r| r["config"][UID] != a.uid || !r["config"][vm::KEY].is_string())
        {
            remove_group(workers, &client, &rows, 0)?;
        }
        let raw = vm.apply(workers, &client, org, c, &a, &instance)?;
        return list(workers, &client, audit, org, vec![raw]);
    }
    let disks = prepare(&mut a)?;
    let manifest = disks.iter().cloned().collect::<Vec<_>>().join(" ");
    let staged = !a.spec.init_containers.is_empty()
        || !disks.is_empty()
        || rows
            .iter()
            .any(|r| r["config"][INDEX].is_string() || r["config"][EMPTY].is_string());
    if staged && rows.is_empty() && client.get_opt(&path(&instance))?.is_some() {
        return Err(Error::AlreadyExists(instance));
    }
    if staged && rows.iter().any(|r| r["config"][UID] != a.uid) {
        preflight(&client, &a, &instance, &disks)?;
        remove_group(workers, &client, &rows, 0)?;
        rows.clear();
    }
    validate_replay(&a, &rows, &manifest)?;
    let mut extra = Map::new();
    if !disks.is_empty() {
        extra.insert(EMPTY.into(), manifest);
    }
    let mut index = 0;
    for raw in &rows {
        if ordinal(raw) == usize::MAX {
            break;
        }
        let info = SandboxInfo::from_api(raw);
        if info.status != "Stopped" || !matches!(pod_record(&client, &info.name)?, Some((_, 0))) {
            break;
        }
        detach(&client, &info)?;
        index += 1;
    }
    let _stage_guard;
    if index < a.spec.init_containers.len() {
        let init = a.spec.init_containers.swap_remove(index);
        a.spec = init.spec;
        extra.insert(INDEX.into(), index.to_string());
        extra.insert(CONTAINER.into(), init.name);
        let key = json!([a.namespace, a.name, a.uid, index]);
        instance = format!("pod-{}", &hash(key.to_string().as_bytes())[..48]);
        _stage_guard = lock(&client, &instance)?;
    }
    let pool = if disks.is_empty() {
        String::new()
    } else {
        sandbox::host_facts(&client)?.pick_pool(None)?
    };
    let result = ensure_disks(&client, &pool, &disks)
        .and_then(|()| apply_stage(workers, base, org, c, a, instance, extra));
    let raw = match result {
        Ok(raw) => raw,
        Err(e) => {
            if rows.is_empty() {
                let _ = remove_disks(&client, &pool, &disks);
            }
            return Err(e);
        }
    };
    rows.truncate(index);
    rows.push(raw);
    list(workers, &client, audit, org, rows)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn stages_share_only_their_own_disks() {
        let make = |uid: &str, restart: &str| {
            let mount = json!([{"name":"tools","path":"/bin2"}]);
            let mut a:Apply=args(json!({"namespace":"demo","name":"web","uid":uid,"spec":{"image":"docker:alpine","restart":restart,"empty_dirs":mount,"init_containers":[{"name":"copy","spec":{"image":"docker:busybox","empty_dirs":mount}}]}})).unwrap();
            let disks = prepare(&mut a).unwrap();
            assert_eq!(disks.len(), 1);
            let init = &a.spec.init_containers[0].spec;
            assert_eq!(init.volumes[0].name, a.spec.volumes[0].name);
            assert_eq!(
                restart_policy(init.restart),
                if restart == "no" { "no" } else { "on-failure" }
            );
            disks
        };
        assert_eq!(make("a", "always"), make("a", "on-failure"));
        assert_ne!(make("a", "always"), make("b", "no"));
    }

    #[test]
    fn init_status_does_not_expose_an_app_before_start() {
        let row = |name: &str, phase: &str| json!({"name":"web","container":name,"phase":phase,"ready":true,"ip":"10.0.0.1"});
        let mut stages = vec![
            (1, row("second", "Running")),
            (0, row("first", "Succeeded")),
        ];
        let pending = combine(stages.clone());
        assert_eq!(pending["phase"], "Pending");
        assert_eq!(pending["ready"], false);
        assert!(pending["ip"].is_null());
        assert_eq!(pending["init_statuses"][0]["name"], "first");
        assert_eq!(pending["init_statuses"][1]["phase"], "Running");
        stages[0].1["phase"] = json!("Failed");
        assert_eq!(combine(stages.clone())["phase"], "Failed");
        stages[0].1["phase"] = json!("Succeeded");
        stages.push((usize::MAX, row("app", "Running")));
        let app = combine(stages);
        assert_eq!(app["phase"], "Running");
        assert_eq!(app["init_statuses"].as_array().unwrap().len(), 2);
    }
}
