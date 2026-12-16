//! A full snapshot for the org's single ClusterIP range. The bridge owner
//! selects the publishing token and reserves the range before deploying K3s.
use super::*;
use crate::ipam::Subnet;
use std::collections::BTreeSet;
use std::net::{Ipv4Addr, SocketAddr};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Snapshot {
    services: Vec<Service>,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Service {
    namespace: String,
    name: String,
    ip: Ipv4Addr,
    ports: Vec<Port>,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Port {
    port: u16,
    backends: Vec<Backend>,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Backend {
    ip: Ipv4Addr,
    port: u16,
}

type Routes = BTreeMap<SocketAddr, BTreeSet<SocketAddr>>;

pub(super) fn schema() -> Value {
    let entry = |props: Value, required: &[&str]| json!({"type":"object","properties":props,"required":required,"additionalProperties":false});
    let ip = json!({"type":"string","format":"ipv4"});
    let port = json!({"type":"integer","minimum":1,"maximum":65535});
    let backend = entry(json!({"ip":ip,"port":port}), &["ip", "port"]);
    let listener = entry(
        json!({"port":port,"backends":{"type":"array","items":backend}}),
        &["port", "backends"],
    );
    let svc = entry(
        json!({"name":{"type":"string"},"namespace":{"type":"string"},"ip":ip,"ports":{"type":"array","items":listener}}),
        &["name", "namespace", "ip", "ports"],
    );
    obj(
        json!({"services":{"type":"array","items":svc}}),
        &["services"],
    )
}

pub(super) fn subnet(net: &Value) -> Result<Subnet> {
    let subnet =
        Subnet::from_network(net).ok_or_else(|| Error::invalid("expected managed IPv4 bridge"))?;
    let gateway = net["config"]["ipv4.address"]
        .as_str()
        .and_then(|s| s.strip_suffix(".1/24"))
        .ok_or_else(|| Error::invalid("ClusterIPs require an org /24 with gateway .1"))?;
    if net["config"]["ipv4.dhcp.ranges"] != format!("{gateway}.2-{gateway}.191") {
        return Err(Error::invalid(
            "reserve .192/26 for Services by limiting DHCP to .2 through .191",
        ));
    }
    Ok(subnet)
}

fn routes(net: &Value, snapshot: Snapshot) -> Result<Routes> {
    let subnet = subnet(net)?;
    let mut routes = Routes::new();
    let mut seen = BTreeSet::new();
    let mut names = BTreeSet::new();
    for svc in snapshot.services {
        instance_name(&svc.namespace, &svc.name)?;
        if !names.insert((svc.namespace, svc.name)) {
            return Err(Error::invalid("duplicate Service name"));
        }
        if !subnet.reserved_vip(svc.ip)
            || !(193..=254).contains(&svc.ip.octets()[3])
            || !seen.insert(svc.ip)
        {
            return Err(Error::invalid(format!(
                "duplicate or out-of-range ClusterIP {}",
                svc.ip
            )));
        }
        for p in svc.ports {
            let addr = SocketAddr::from((svc.ip, p.port));
            if p.port == 0 || routes.contains_key(&addr) {
                return Err(Error::invalid("invalid or duplicate Service port"));
            }
            let backends = routes.entry(addr).or_default();
            for b in p.backends {
                if b.port == 0 || !subnet.contains(b.ip) || !(2..=191).contains(&b.ip.octets()[3]) {
                    return Err(Error::invalid(format!(
                        "invalid org backend {}:{}",
                        b.ip, b.port
                    )));
                }
                backends.insert(SocketAddr::from((b.ip, b.port)));
            }
        }
    }
    Ok(routes)
}

pub(super) fn set(
    base: &Client,
    client: &Client,
    org: &OrgId,
    c: &Caller,
    a: Snapshot,
) -> Result<Value> {
    let _guard = NameLock::acquire(
        client.project_name(),
        "service.vip",
        Duration::from_secs(120),
        &mut |_| {},
    )?;
    let net = base.get(&format!("/1.0/networks/{}", crate::org::bridge_name(org)))?;
    let who = net["config"]["user.isb.vip.owner"]
        .as_str()
        .filter(|s| !s.is_empty())
        .ok_or_else(|| Error::Forbidden("org bridge has no user.isb.vip.owner".into()))?;
    owner(&Map::from([(OWNER.into(), who.into())]), org, c)?;
    let routes = routes(&net, a)?;
    let instances = crate::stack::controller::list_instances(client, "k8s", Some("vip"))?;
    let mut workers = instances.iter().filter(|i| i.is_running());
    let replica = workers
        .next()
        .ok_or_else(|| Error::invalid("k8s stack needs a running vip service"))?;
    if workers.next().is_some() {
        return Err(Error::invalid("expected one k8s vip replica"));
    }
    let worker = crate::Sandbox::get(client, &replica.name)?;
    let result = worker.exec_with(
        ["/isb-vip", "apply"],
        crate::ExecOptions::default()
            .timeout(Duration::from_secs(30))
            .stdin(crate::Stdin::Bytes(serde_json::to_vec(&routes)?)),
    )?;
    if !result.success() {
        return Err(Error::invalid(format!(
            "applying ClusterIPs: {}",
            result.stderr_text()
        )));
    }
    Ok(json!({"owner":who}))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn validate_addresses_before_changing_routes() {
        let mut net = json!({"type":"bridge","config":{"ipv4.address":"10.1.2.1/24","user.isb.vip.owner":"token:node","ipv4.dhcp.ranges":"10.1.2.2-10.1.2.191"}});
        let make = |vip: &str, backend: &str| {
            serde_json::from_value(json!({"services":[{"name":"api","namespace":"default","ip":vip,"ports":[{"port":443,"backends":[{"ip":backend,"port":6443}]},{"port":80,"backends":[]}]}]})).unwrap()
        };
        let valid = || make("10.1.2.193", "10.1.2.2");
        let r = routes(&net, valid()).unwrap();
        assert!(r[&"10.1.2.193:80".parse::<SocketAddr>().unwrap()].is_empty());
        for ip in ["10.1.2.1", "10.1.2.193", "10.1.3.2", "127.0.0.1"] {
            assert!(routes(&net, make("10.1.2.193", ip)).is_err());
        }
        for ip in ["10.1.2.191", "10.1.2.192", "10.1.2.255", "10.1.3.193"] {
            assert!(routes(&net, make(ip, "10.1.2.2")).is_err());
        }
        net["config"]["ipv4.dhcp.ranges"] = json!("");
        assert!(routes(&net, valid()).is_err());
    }
}
