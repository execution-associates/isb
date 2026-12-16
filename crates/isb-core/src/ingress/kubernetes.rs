//! Kubernetes hosts participate in the same claims and tunnel sync as stacks.
use super::*;

impl Manager {
    /// Replace the bridge owner's routes. Reject individual invalid entries
    /// without leaving deleted hosts live or delaying unrelated Services.
    pub fn set_ingress(
        &self,
        org: &OrgId,
        mut routes: Vec<Route>,
    ) -> Result<BTreeMap<String, String>> {
        let mut errors = BTreeMap::new();
        if !routes.is_empty() {
            let oi = self.org_settings(org, true)?;
            routes.retain(|r| {
                let reason = if !domain::allowed(&r.host, &oi.domains) {
                    not_allowed(&r.host, org, &oi.domains)
                } else if !oi.tunnel
                    && (if r.https {
                        self.cfg.https
                    } else {
                        self.cfg.http
                    })
                    .is_none()
                {
                    "no matching ingress listener".into()
                } else {
                    return true;
                };
                errors.insert(r.service.clone(), reason);
                false
            });
        }
        let mut st = self.state.lock().unwrap();
        if !routes.is_empty() {
            let mut all: Vec<_> = st
                .ingress
                .iter()
                .filter(|(o, _)| *o != org)
                .flat_map(|(_, rs)| rs.iter().cloned())
                .collect();
            for d in &st.defs {
                for (svc, spec) in &d.file.services {
                    if let Ok(rs) =
                        domain::routes_for(&d.org, &d.name, svc, &spec.domains, self.cfg.public_ip)
                    {
                        all.extend(rs)
                    }
                }
            }
            all.extend(routes);
            let res = domain::resolve(&all, &st.claims, crate::stack::now_secs());
            let mine = |r: &Route| r.org == *org && r.vip.is_some();
            for c in res.conflicts {
                if mine(&c.route) {
                    errors.insert(c.route.service, c.reason);
                }
            }
            routes = res.accepted.into_iter().filter(mine).collect();
        }
        routes.retain(|r| !errors.contains_key(&r.service));
        if st
            .ingress
            .get(org)
            .map_or(routes.is_empty(), |current| *current == routes)
        {
            return Ok(errors);
        }
        if routes.is_empty() {
            st.ingress.remove(org);
        } else {
            st.ingress.insert(org.clone(), routes);
        }
        st.generation += 1;
        self.wake.notify_all();
        Ok(errors)
    }
}
