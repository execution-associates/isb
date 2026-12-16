//! Raw cgroup counters in one project-scoped Incus request per scrape.
use super::*;

pub(super) fn snapshot(client: &Client, owner: &str) -> Result<Value> {
    let list = client.get("/1.0/instances?recursion=2&filter=config.user.isb.kind%20eq%20pod")?;
    let timestamp = crate::audit::now_ms();
    let pods: Vec<_> = list
        .as_array()
        .ok_or_else(|| Error::invalid("pod metrics: expected an instance array"))?
        .iter()
        .filter_map(|raw| sample(raw, owner))
        .collect();
    Ok(json!({"timestamp_ms": timestamp, "pods": pods}))
}

fn sample(raw: &Value, owner: &str) -> Option<Value> {
    let cfg = &raw["config"];
    if cfg[KIND] != "pod"
        || cfg[OWNER] != owner
        || !cfg[stages::INDEX].is_null()
        || raw["status"] != "Running"
    {
        return None;
    }
    let state = &raw["state"];
    let started = state["started_at"]
        .as_str()
        .or_else(|| raw["last_used_at"].as_str())?;
    Some(json!({
        "namespace": cfg[NS].as_str()?, "name": cfg[NAME].as_str()?, "uid": cfg[UID].as_str()?,
        "started_at": crate::history::rfc3339_ms(started)? / 1000,
        "cpu_ns": state["cpu"]["usage"].as_u64()?,
        "memory_bytes": state["memory"]["usage"].as_u64()?,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_owned_running_apps_with_counters() {
        let raw = json!({
            "config": {KIND:"pod", OWNER:"token:a", NS:"ns", NAME:"web", UID:"u"},
            "status":"Running", "last_used_at":"2026-01-01T00:00:00Z",
            "state":{"cpu":{"usage":5000000001_u64}, "memory":{"usage":1024}}
        });
        assert_eq!(
            sample(&raw, "token:a").unwrap(),
            json!({
                "namespace":"ns", "name":"web", "uid":"u", "started_at":1767225600,
                "cpu_ns":5000000001_u64, "memory_bytes":1024
            })
        );
        assert!(sample(&raw, "token:b").is_none());
        for (pointer, value) in [
            ("/status", json!("Stopped")),
            ("/config/user.isb.kind", json!("replica")),
            ("/state/cpu/usage", json!(-1)),
            ("/state/memory", Value::Null),
        ] {
            let mut other = raw.clone();
            *other.pointer_mut(pointer).unwrap() = value;
            assert!(sample(&other, "token:a").is_none());
        }
        let mut init = raw;
        init["config"][stages::INDEX] = json!("0");
        assert!(sample(&init, "token:a").is_none());
    }
}
