//! Per-NIC bridge ACLs. The node resolves selectors and additive exceptions.
use super::*;
use crate::org::pod_acl;
use std::net::Ipv4Addr;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Snapshot {
    pods: Vec<Pod>,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Pod {
    namespace: String,
    name: String,
    uid: String,
    ingress: Direction,
    egress: Direction,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Direction {
    isolated: bool,
    #[serde(default)]
    rules: Vec<Rule>,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Rule {
    peers: Vec<String>,
    protocol: Option<String>,
    port: Option<u16>,
    end_port: Option<u16>,
}

pub(super) fn schema() -> Value {
    let entry = |properties: Value, required: &[&str]| json!({"type":"object","properties":properties,"required":required,"additionalProperties":false});
    let string = json!({"type":"string"});
    let number = json!({"type":"integer","minimum":1,"maximum":65535});
    let rule = entry(
        json!({"peers":{"type":"array","items":string,"minItems":1},"protocol":{"enum":["TCP","UDP"]},"port":number,"end_port":number}),
        &["peers"],
    );
    let dir = entry(
        json!({"isolated":{"type":"boolean"},"rules":{"type":"array","items":rule}}),
        &["isolated"],
    );
    let pod = entry(
        json!({"namespace":string,"name":string,"uid":string,"ingress":dir,"egress":dir}),
        &["namespace", "name", "uid", "ingress", "egress"],
    );
    obj(json!({"pods":{"type":"array","items":pod}}), &["pods"])
}

fn valid_peer(s: &str) -> bool {
    let (addr, prefix) = s.split_once('/').unwrap_or((s, "32"));
    addr.parse::<Ipv4Addr>().is_ok()
        && prefix.bytes().all(|b| b.is_ascii_digit())
        && prefix.parse::<u8>().is_ok_and(|v| v <= 32)
}
impl Rule {
    fn render(&self, key: &str) -> Result<Value> {
        if self.peers.is_empty() || !self.peers.iter().all(|s| valid_peer(s)) {
            return Err(Error::invalid("expected IPv4 peers"));
        }
        let mut rule = json!({"action":"allow","state":"enabled",(key):self.peers.join(",")});
        match self.protocol.as_deref() {
            Some(p @ ("TCP" | "UDP")) => rule["protocol"] = json!(p.to_ascii_lowercase()),
            None if self.port.is_none() => {}
            _ => return Err(Error::invalid("expected TCP or UDP for a port")),
        }
        match (self.port, self.end_port) {
            (None, None) => {}
            (Some(p), None) if p > 0 => rule["destination_port"] = json!(p.to_string()),
            (Some(p), Some(q)) if p > 0 && q >= p => {
                rule["destination_port"] = json!(format!("{p}-{q}"))
            }
            _ => return Err(Error::invalid("invalid ACL port range")),
        }
        Ok(rule)
    }
}
impl Direction {
    fn render(&self, key: &str) -> Result<Vec<Value>> {
        let mut rules = self
            .rules
            .iter()
            .map(|r| r.render(key))
            .collect::<Result<Vec<_>>>()?;
        rules.sort_by_cached_key(Value::to_string);
        rules.dedup();
        Ok(rules)
    }
    fn default_action(&self) -> &'static str {
        if self.isolated { "drop" } else { "allow" }
    }
}
struct Infrastructure {
    gateway: Ipv4Addr,
    sources: Vec<String>,
}
impl Infrastructure {
    fn discover(base: &Client, client: &Client, bridge: &str) -> Result<Self> {
        if !base.has_extension("network_bridge_acl_devices")? {
            return Err(Error::invalid(
                "pod isolation needs Incus network_bridge_acl_devices",
            ));
        }
        let net = base.get(&format!("/1.0/networks/{bridge}"))?;
        let gateway: Ipv4Addr = crate::egress::plumb::bridge_ip(&net)
            .and_then(|s| s.parse().ok())
            .ok_or_else(|| Error::invalid("expected IPv4 bridge"))?;
        let mut sources = vec![gateway.to_string()];
        for (stack, svc) in [("k8s", "vip"), ("vk", "node")] {
            for i in crate::stack::controller::list_instances(client, stack, Some(svc))?
                .iter()
                .filter(|i| i.is_running())
            {
                let raw = client.get(&path(&i.name))?;
                let nic = &raw["devices"]["eth0"];
                if nic["network"] == bridge
                    && let Some(ip) = nic["ipv4.address"]
                        .as_str()
                        .and_then(|s| s.parse::<Ipv4Addr>().ok())
                {
                    sources.push(ip.to_string());
                }
            }
        }
        Ok(Self { gateway, sources })
    }
    fn render(&self, p: &Pod) -> Result<Value> {
        let mut ingress = p.ingress.render("source")?;
        let mut egress = p.egress.render("destination")?;
        if p.ingress.isolated {
            ingress
                .push(json!({"action":"allow","state":"enabled","source":self.sources.join(",")}));
        }
        if p.egress.isolated {
            for proto in ["udp", "tcp"] {
                egress.push(json!({"action":"allow","state":"enabled","protocol":proto,"destination":self.gateway,"destination_port":"53"}));
            }
        }
        Ok(json!({"ingress":ingress,"egress":egress}))
    }
}

const ACL: &str = "security.acls";
const IN: &str = "security.acls.default.ingress.action";
const OUT: &str = "security.acls.default.egress.action";

fn change_nic(nic: &mut Value, bridge: &str, acl: &str, p: Option<&Pod>) -> Result<()> {
    if nic["type"] != "nic"
        || nic["network"] != bridge
        || nic[ACL].as_str().is_some_and(|v| !v.is_empty() && v != acl)
    {
        return Err(Error::Forbidden(
            "expected pod NIC on the org bridge with no foreign ACLs".into(),
        ));
    }
    if let Some(p) = p {
        nic[ACL] = json!(acl);
        nic[IN] = json!(p.ingress.default_action());
        nic[OUT] = json!(p.egress.default_action());
    } else if nic[ACL] == acl {
        for key in [ACL, IN, OUT] {
            nic.as_object_mut().unwrap().remove(key);
        }
    }
    Ok(())
}

fn reconcile(
    client: &Client,
    bridge: &str,
    raw: &Value,
    desired: Option<&(Pod, Value)>,
) -> Result<()> {
    let instance = raw["name"]
        .as_str()
        .ok_or_else(|| Error::invalid("missing pod instance"))?;
    let acl = pod_acl::name(client, instance);
    let mut nic = raw["devices"]["eth0"].clone();
    let p = desired.map(|(p, _)| p);
    change_nic(&mut nic, bridge, &acl, p)?;
    if let Some((_, body)) = desired {
        pod_acl::reconcile(client, instance, Some(body.clone()))?;
    }
    if nic != raw["devices"]["eth0"] {
        let result = sandbox::update_instance(
            client,
            instance,
            "update pod ACL attachment",
            &mut |cfg, devices| {
                for k in [KIND, OWNER, NS, NAME, UID] {
                    if cfg.get(k) != Some(&raw["config"][k]) {
                        return Err(Error::Forbidden("pod identity changed".into()));
                    }
                }
                let device = devices
                    .get_mut("eth0")
                    .ok_or_else(|| Error::invalid("missing pod eth0"))?;
                change_nic(device, bridge, &acl, p)
            },
        );
        if let Err(e) = result {
            if raw["devices"]["eth0"][ACL] != acl {
                let _ = pod_acl::reconcile(client, instance, None);
            }
            return Err(e);
        }
    }
    if desired.is_none() {
        pod_acl::reconcile(client, instance, None)?;
    }
    Ok(())
}

pub(super) fn set(
    base: &Client,
    client: &Client,
    org: &OrgId,
    who: &str,
    a: Snapshot,
) -> Result<Value> {
    let _snapshot = NameLock::acquire(
        client.project_name(),
        "pod.acl",
        Duration::from_secs(120),
        &mut |_| {},
    )?;
    let bridge = crate::org::bridge_name(org);
    let mut targets = BTreeMap::new();
    if !a.pods.is_empty() {
        let infra = Infrastructure::discover(base, client, &bridge)?;
        for p in a.pods {
            let key = (p.namespace.clone(), p.name.clone());
            let body = infra.render(&p)?;
            if p.uid.is_empty() || targets.insert(key, (p, body)).is_some() {
                return Err(Error::invalid("missing UID or duplicate pod"));
            }
        }
    }
    for row in find(client, None, None)? {
        if row["config"][OWNER] != who {
            continue;
        }
        let key = (&row["config"][NS], &row["config"][NAME]);
        let (Some(ns), Some(name)) = (key.0.as_str(), key.1.as_str()) else {
            continue;
        };
        let desired = targets.get(&(ns.to_owned(), name.to_owned()));
        if desired.is_none() && row["devices"]["eth0"][ACL].is_null() {
            continue;
        }
        let _guard = lock(client, &instance_name(ns, name)?)?;
        let instance = row["name"]
            .as_str()
            .ok_or_else(|| Error::invalid("missing instance"))?;
        let Some(raw) = client.get_opt(&path(instance))? else {
            continue;
        };
        let cfg = &raw["config"];
        if cfg[KIND] != "pod"
            || cfg[OWNER] != who
            || cfg[NS] != ns
            || cfg[NAME] != name
            || cfg[UID] != row["config"][UID]
            || desired.is_some_and(|(p, _)| cfg[UID] != p.uid)
        {
            continue;
        }
        let isolated = desired.filter(|(p, _)| p.ingress.isolated || p.egress.isolated);
        if isolated.is_some() || raw["devices"]["eth0"][ACL] == pod_acl::name(client, instance) {
            reconcile(client, &bridge, &raw, isolated)?;
        }
    }
    Ok(json!({"owner":who}))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn render_isolation() {
        let mut p:Pod=serde_json::from_value(json!({"namespace":"app","name":"server","uid":"u","ingress":{"isolated":true,"rules":[{"peers":["10.0.0.2","10.1.0.0/16"],"port":80,"end_port":90,"protocol":"TCP"}]},"egress":{"isolated":true,"rules":[{"peers":["0.0.0.0/0"],"protocol":"UDP"}]}})).unwrap();
        let infra = Infrastructure {
            gateway: "10.0.0.1".parse().unwrap(),
            sources: vec!["10.0.0.1".into(), "10.0.0.4".into()],
        };
        let body = infra.render(&p).unwrap();
        assert_eq!(
            body["ingress"][0],
            json!({"action":"allow","state":"enabled","source":"10.0.0.2,10.1.0.0/16","destination_port":"80-90","protocol":"tcp"})
        );
        assert_eq!(body["ingress"][1]["source"], "10.0.0.1,10.0.0.4");
        assert_eq!(body["egress"][0]["destination"], "0.0.0.0/0");
        assert_eq!(body["egress"][1]["destination_port"], "53");
        let mut nic = json!({"type":"nic","network":"org","ipv4.address":"10.0.0.3"});
        let before = nic.clone();
        p.egress.isolated = false;
        change_nic(&mut nic, "org", "ours", Some(&p)).unwrap();
        assert_eq!(nic[IN], "drop");
        assert_eq!(nic[OUT], "allow");
        assert!(change_nic(&mut nic, "org", "other", Some(&p)).is_err());
        assert!(change_nic(&mut nic, "other", "ours", None).is_err());
        change_nic(&mut nic, "org", "ours", None).unwrap();
        assert_eq!(nic, before);
    }
    #[test]
    fn no_wildcard_from_bad_peers_or_ports() {
        for raw in [
            json!({"peers":[]}),
            json!({"peers":["@internal"]}),
            json!({"peers":["10.1.2.3,0.0.0.0/0"]}),
            json!({"peers":["10.0.0.1/33"]}),
            json!({"peers":["10.0.0.1"],"protocol":"TCP","port":3,"end_port":2}),
            json!({"peers":["10.0.0.1"],"port":80}),
        ] {
            assert!(
                serde_json::from_value::<Rule>(raw)
                    .unwrap()
                    .render("destination")
                    .is_err()
            );
        }
    }
}
