//! One leased snapshot per org, authorized like service_vip_set. No caller
//! supplied listen addresses or arbitrary host-network proxy destinations.
use super::*;
use crate::balance::Balancer;
use crate::ingress::{
    Manager,
    domain::{self, Route},
};
use crate::ipam::Subnet;
use std::net::{Ipv4Addr, SocketAddr};
use std::sync::Mutex;
use std::time::Instant;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Snapshot {
    routes: Vec<Rule>,
    ports: Vec<Port>,
}
#[derive(Deserialize)]
struct Port {
    id: String,
    ip: Ipv4Addr,
    port: u16,
}
#[derive(Deserialize)]
struct Rule {
    #[serde(flatten)]
    backend: Port,
    host: String,
    path: String,
    path_type: String,
    tls: bool,
}
impl Port {
    fn target(&self, subnet: &Subnet) -> Result<SocketAddr> {
        if !subnet.reserved_vip(self.ip)
            || !(193..=254).contains(&self.ip.octets()[3])
            || self.port == 0
        {
            return Err(Error::invalid(
                "expected a reserved org ClusterIP and nonzero port",
            ));
        }
        Ok(SocketAddr::from((self.ip, self.port)))
    }
}
impl Rule {
    fn route(self, org: &OrgId, subnet: &Subnet) -> Result<Route> {
        let addr = self.backend.target(subnet)?;
        domain::check_host(&self.host).map_err(Error::invalid)?;
        let path = domain::normalize_path(Some(&self.path)).map_err(Error::invalid)?;
        if !self.path.starts_with('/') || self.path.trim() != self.path || self.path.contains('\\')
        {
            return Err(Error::invalid("expected absolute path"));
        }
        let exact = match self.path_type.as_str() {
            "Exact" => true,
            "Prefix" | "ImplementationSpecific" => false,
            _ => return Err(Error::invalid("unknown path type")),
        };
        Ok(Route {
            org: org.clone(),
            stack: "@ingress".into(),
            service: self.backend.id,
            host: self.host,
            path: if exact { self.path } else { path },
            exact,
            vip: Some(addr.ip()),
            port: Some(addr.port()),
            https: self.tls,
            redirect: None,
            strip_prefix: false,
            generated: false,
            auto: false,
        })
    }
}

struct Lease {
    refreshed: Instant,
    keys: Vec<String>,
}
struct Publisher {
    ingress: Option<Arc<Manager>>,
    balancer: Balancer,
    leases: Mutex<BTreeMap<OrgId, Lease>>,
}
impl Publisher {
    fn expire(&self) {
        self.leases.lock().unwrap().retain(|org, lease| {
            if lease.refreshed.elapsed() < Duration::from_secs(180) {
                return true;
            }
            for key in &lease.keys {
                self.balancer.remove_route(key);
            }
            if let Some(m) = &self.ingress {
                let _ = m.set_ingress(org, Vec::new());
            }
            false
        });
    }
    fn set(&self, org: &OrgId, net: &Value, c: &Caller, snapshot: Snapshot) -> Result<Value> {
        let who = net["config"]["user.isb.vip.owner"]
            .as_str()
            .filter(|s| !s.is_empty())
            .ok_or_else(|| Error::Forbidden("org bridge has no user.isb.vip.owner".into()))?;
        owner(&Map::from([(OWNER.into(), who.into())]), org, c)?;
        let subnet = vip::subnet(net)?;
        let mut errors = Map::new();
        let mut routes = Vec::new();
        for rule in snapshot.routes {
            let id = rule.backend.id.clone();
            match rule.route(org, &subnet) {
                Ok(r) if self.ingress.is_some() => routes.push(r),
                Ok(_) => {
                    errors.insert(id, "daemon ingress disabled".into());
                }
                Err(e) => {
                    errors.insert(id, e.to_string());
                }
            }
        }
        routes.retain(|r| !errors.contains_key(&r.service));
        let mut leases = self.leases.lock().unwrap();
        if let Some(m) = &self.ingress {
            errors.extend(m.set_ingress(org, routes)?);
        }
        let mut keys = Vec::new();
        let mut ports = std::collections::BTreeSet::new();
        for p in snapshot.ports {
            let key = format!("@k8s/{org}/{}", p.port);
            let mut publish = || {
                let target = p.target(&subnet)?;
                if !ports.insert(p.port) {
                    return Err(Error::invalid("duplicate published TCP port"));
                }
                self.balancer.set_route(
                    &key,
                    SocketAddr::from((Ipv4Addr::LOCALHOST, p.port)),
                    vec![target],
                )
            };
            match publish() {
                Ok(_) => keys.push((p.id, key)),
                Err(e) => {
                    errors.insert(p.id, e.to_string());
                }
            }
        }
        // A multi-port Service is advertised only when all its ports bind.
        let keys: Vec<_> = keys
            .into_iter()
            .filter_map(|(id, key)| {
                if errors.contains_key(&id) {
                    self.balancer.remove_route(&key);
                    None
                } else {
                    Some(key)
                }
            })
            .collect();
        if let Some(old) = leases.remove(org) {
            for key in old.keys {
                if !keys.contains(&key) {
                    self.balancer.remove_route(&key);
                }
            }
        }
        leases.insert(
            org.clone(),
            Lease {
                refreshed: Instant::now(),
                keys,
            },
        );
        Ok(json!({"owner":who,"ip":Ipv4Addr::LOCALHOST,"errors":errors}))
    }
}

pub fn register(
    r: &mut Registry,
    base: Client,
    ingress: Option<Arc<Manager>>,
    balancer: Balancer,
) -> Result<()> {
    let publisher = Arc::new(Publisher {
        ingress,
        balancer,
        leases: Mutex::default(),
    });
    let weak = Arc::downgrade(&publisher);
    std::thread::Builder::new()
        .name("isb-exposure".into())
        .spawn(move || {
            loop {
                std::thread::sleep(Duration::from_secs(5));
                let Some(p) = weak.upgrade() else { break };
                p.expire();
            }
        })?;
    let target = json!({
        "id":{"type":"string"},"ip":{"type":"string","format":"ipv4"},
        "port":{"type":"integer","minimum":1,"maximum":65535}
    });
    let mut path = target.clone();
    path["host"] = json!({"type":"string"});
    path["path"] = json!({"type":"string"});
    path["path_type"] = json!({"enum":["Exact","Prefix","ImplementationSpecific"]});
    path["tls"] = json!({"type":"boolean"});
    let array = |properties: Value| {
        let keys: Vec<_> = properties.as_object().unwrap().keys().collect();
        json!({"type":"array","items":{"type":"object","properties":properties,"required":keys,"additionalProperties":false}})
    };
    let schema = obj(
        json!({"routes":array(path),"ports":array(target)}),
        &["routes", "ports"],
    );
    let tool = Tool::new(
        "ingress_set",
        "Replace Kubernetes Ingress and loopback TCP LoadBalancer routes for the org's VIP owner.",
        schema,
        move |mut a, c| {
            let org = arg_org(&a)?;
            crate::org::check_exists(&base, &org)?;
            if let Some(m) = a.as_object_mut() {
                m.remove("org");
            }
            let net = base.get(&format!("/1.0/networks/{}", crate::org::bridge_name(&org)))?;
            publisher.set(&org, &net, c, args(a)?)
        },
    );
    r.register(
        tool.annotations(
            json!({"readOnlyHint":false,"destructiveHint":false,"openWorldHint":false}),
        ),
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    fn net() -> Value {
        json!({"type":"bridge","config":{"ipv4.address":"10.2.3.1/24","ipv4.dhcp.ranges":"10.2.3.2-10.2.3.191","user.isb.vip.owner":"token:node"}})
    }
    #[test]
    fn restricted_targets_and_paths() {
        let org = OrgId::new("demo").unwrap();
        let subnet = vip::subnet(&net()).unwrap();
        let build = |ip: &str, host: &str, path: &str, typ: &str| {
            let r:Rule=serde_json::from_value(json!({"id":"app","host":host,"path":path,"path_type":typ,"tls":true,"ip":ip,"port":80})).unwrap();
            r.route(&org, &subnet)
        };
        for ip in [
            "127.0.0.1",
            "10.2.3.1",
            "10.2.3.191",
            "10.2.3.192",
            "10.2.3.255",
            "10.2.4.193",
        ] {
            assert!(build(ip, "app.example.test", "/", "Prefix").is_err());
        }
        let checked = |path, typ| build("10.2.3.194", "app.example.test", path, typ);
        assert!(build("10.2.3.194", "auto", "/", "Prefix").is_err());
        assert!(checked("/foo/../bar", "Exact").is_err());
        assert!(checked("/foo/*", "Prefix").is_err());
        assert!(checked("/foo/", "Regex").is_err());
        assert_eq!(
            checked("/foo/", "ImplementationSpecific").unwrap().path,
            "/foo"
        );
        let r = checked("/foo/", "Exact").unwrap();
        assert!(r.exact && r.https);
        assert_eq!(r.path, "/foo/");
    }
    #[test]
    fn publication_conflicts_and_lease_expiry() {
        let publisher = Publisher {
            ingress: None,
            balancer: Balancer::new(),
            leases: Mutex::default(),
        };
        let org = OrgId::new("demo").unwrap();
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let apply = || {
            let snapshot = serde_json::from_value(
                json!({"routes":[],"ports":[{"id":"web","ip":"10.2.3.194","port":addr.port()}]}),
            )
            .unwrap();
            publisher
                .set(&org, &net(), &Caller::Local { uid: None }, snapshot)
                .unwrap()
        };
        assert!(apply()["errors"]["web"].is_string());
        drop(listener);
        assert_eq!(apply()["errors"], json!({}));
        assert_eq!(apply()["errors"], json!({}));
        assert_eq!(publisher.balancer.routes()[0].listen, addr);
        publisher
            .leases
            .lock()
            .unwrap()
            .get_mut(&org)
            .unwrap()
            .refreshed -= Duration::from_secs(181);
        publisher.expire();
        assert!(publisher.balancer.routes().is_empty());
    }
}
