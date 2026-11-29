//! The Cloudflare Tunnel provider's side of the applier: each tunnel org's
//! cloudflared stack, and its tunnel synced through the API ([`cloudflare`]).

use super::*;

/// Who deploys the tunnel stacks.
const TUNNEL_DEPLOYER: &str = "isb ingress";

/// The token a tunnel org's sync runs with, and how far it may go.
#[derive(Debug, PartialEq)]
struct Credential {
    token: String,
    mode: cloudflare::Mode,
    /// The platform's credential: the org did not supply it, so the sync
    /// refuses to delete rows the org does not claim.
    platform: bool,
}

/// Which credential a tunnel org syncs with. A platform-managed org uses
/// the platform's token for its account, and an org's own
/// `cloudflare-api-token` is refused on an account the platform manages:
/// such a token reaches every other org's tunnels and DNS there.
fn credential(
    account: &str,
    manage: Option<cloudflare::Mode>,
    platform: Option<&String>,
    org_token: Option<&String>,
) -> Result<Credential> {
    match (manage, platform, org_token) {
        (_, Some(_), Some(_)) => Err(Error::Forbidden(format!(
            "the org holds a {} for Cloudflare account {account}, which isb serve manages; \
             delete the org's secret, and set cloudflare_manage instead",
            cloudflare::API_TOKEN_SECRET
        ))),
        (Some(mode), Some(p), None) => Ok(Credential {
            token: p.clone(),
            mode,
            platform: true,
        }),
        (Some(_), None, _) => Err(Error::Forbidden(format!(
            "cloudflare_manage is set, but isb serve holds no credential for Cloudflare account {account} (--cloudflare-account)"
        ))),
        (None, _, Some(t)) => Ok(Credential {
            token: t.clone(),
            mode: cloudflare::Mode::Sync,
            platform: false,
        }),
        (None, _, None) => Err(Error::invalid("no Cloudflare API credential".to_string())),
    }
}

impl Manager {
    /// A platform-managed org in `sync` without a tunnel token gets a new
    /// remotely managed tunnel, `<prefix><org>`, in its account, and the
    /// token as its `cloudflare-tunnel-token`. In `plan` it is reported.
    fn create_tunnel_if_missing(
        &self,
        ctl: &Controller,
        org: &OrgId,
        oi: &OrgIngress,
    ) -> Result<()> {
        let Some(mode) = oi.manage else { return Ok(()) };
        match self.secrets.get(org, cloudflare::TOKEN_SECRET) {
            Err(Error::NotFound(_)) => {}
            Ok(_) => return Ok(()),
            Err(e) => return Err(e),
        }
        let Some(account) = &oi.account else {
            return Err(Error::invalid(format!(
                "no {}: set the org's cloudflare_account so isb can create its tunnel",
                cloudflare::TOKEN_SECRET
            )));
        };
        let Some(token) = self.cfg.cloudflare_accounts.get(account) else {
            return Err(Error::Forbidden(format!(
                "no {} and isb serve holds no credential for Cloudflare account {account}",
                cloudflare::TOKEN_SECRET
            )));
        };
        let name = format!("{}{org}", self.cfg.cloudflare_tunnel_prefix);
        if mode == cloudflare::Mode::Plan {
            return Err(Error::invalid(format!(
                "no {}: in sync, isb creates the tunnel {name} in account {account}",
                cloudflare::TOKEN_SECRET
            )));
        }
        let api = cloudflare::Api::new(&self.cfg.cloudflare_api, token);
        let tunnel_token = api.create_tunnel(account, &name)?;
        self.secrets
            .set(org, cloudflare::TOKEN_SECRET, tunnel_token.as_bytes())?;
        ctl.note(
            "info",
            &crate::stack::qualified(org, cloudflare::TUNNEL_STACK),
            format!("created the Cloudflare tunnel {name} in account {account}"),
        );
        Ok(())
    }

    /// Run each tunnel org's cloudflared stack, and sync its tunnel through
    /// the API when the org gave a token for it.
    #[expect(
        clippy::too_many_lines,
        reason = "predates the lint ratchet; split it when next changed"
    )]
    pub(super) fn tunnels(
        &self,
        orgs: &BTreeMap<OrgId, OrgIngress>,
        served: &[Served],
        listeners: &[TunnelListener],
    ) {
        let Some(ctl) = self.ctl.get() else { return };
        let mut status: BTreeMap<OrgId, TunnelStatus> = self.state.lock().unwrap().tunnels.clone();
        for (org, oi) in orgs {
            if !oi.tunnel {
                continue;
            }
            let ts = status.entry(org.clone()).or_insert_with(|| TunnelStatus {
                org: org.to_string(),
                ..Default::default()
            });
            ts.error = None;
            ts.origin = listeners
                .iter()
                .find(|l| l.org == *org)
                .map(|l| format!("http://{}", l.listen));
            if ts.origin.is_none() {
                ts.error = Some("the org's bridge has no IPv4 address".into());
                continue;
            }
            if let Err(e) = self.create_tunnel_if_missing(ctl, org, oi) {
                ts.error = Some(e.to_string());
                continue;
            }
            if let Err(e) = self.ensure_tunnel_stack(ctl, org) {
                ts.error = Some(e.to_string());
                ts.stack = false;
                continue;
            }
            ts.stack = true;
            let org_token = self
                .secrets
                .get(org, cloudflare::API_TOKEN_SECRET)
                .ok()
                .map(|(v, _)| String::from_utf8_lossy(&v).trim().to_string());
            ts.api_managed = org_token.is_some() || oi.manage.is_some();
            ts.platform_managed = oi.manage.is_some();
            if !ts.api_managed {
                continue;
            }
            let mut hosts: Vec<String> = served
                .iter()
                .filter(|s| s.via == Via::Tunnel(org.clone()))
                .map(|s| s.route.host.clone())
                .collect();
            hosts.sort();
            hosts.dedup();
            let due = ts.synced_hosts != hosts
                || crate::stack::now_secs().saturating_sub(ts.last_sync_at) > RESYNC;
            if !due {
                continue;
            }
            let r = (|| -> Result<cloudflare::SyncReport> {
                let (tok, _) = self.secrets.get(org, cloudflare::TOKEN_SECRET)?;
                let t = cloudflare::parse_token(&String::from_utf8_lossy(&tok))?;
                let account = oi.account.clone().unwrap_or(t.account);
                let c = credential(
                    &account,
                    oi.manage,
                    self.cfg.cloudflare_accounts.get(&account),
                    org_token.as_ref(),
                )?;
                let api = cloudflare::Api::new(&self.cfg.cloudflare_api, &c.token);
                cloudflare::sync(
                    &api,
                    &cloudflare::SyncPlan {
                        account,
                        tunnel: t.tunnel,
                        zone: oi.zone.clone(),
                        hosts: hosts.clone(),
                        origin: ts.origin.clone().unwrap_or_default(),
                        mode: c.mode,
                        guards: cloudflare::Guards {
                            deny_tunnels: self.cfg.cloudflare_deny_tunnels.clone(),
                            refuse_unclaimed: c.platform,
                            require_access: c.platform,
                        },
                        public: oi.public.clone(),
                    },
                )
            })();
            ts.last_sync_at = crate::stack::now_secs();
            match r {
                Ok(rep) => {
                    if !(rep.created.is_empty() && rep.updated.is_empty() && rep.deleted.is_empty())
                    {
                        ctl.note(
                            "info",
                            &crate::stack::qualified(org, cloudflare::TUNNEL_STACK),
                            format!(
                                "cloudflare tunnel synced: {} rules; DNS created {:?}, updated {:?}, deleted {:?}",
                                rep.ingress_rules, rep.created, rep.updated, rep.deleted
                            ),
                        );
                    }
                    ts.synced_hosts = hosts;
                    ts.last_sync = Some(rep);
                }
                Err(e) => {
                    // A refusal stands until something changes: retry at
                    // RESYNC, not on every pass.
                    if matches!(e, Error::Forbidden(_)) {
                        ts.synced_hosts = hosts;
                    }
                    ts.error = Some(e.to_string());
                    ctl.note(
                        "warn",
                        &crate::stack::qualified(org, cloudflare::TUNNEL_STACK),
                        format!("cloudflare tunnel sync failed: {e}"),
                    );
                }
            }
        }
        // Orgs that left the tunnel provider: their cloudflared goes.
        // (Their tunnel stays in Cloudflare: deleting one is a person's call.)
        let gone: Vec<OrgId> = status
            .keys()
            .filter(|o| !orgs.get(*o).is_some_and(|oi| oi.tunnel))
            .cloned()
            .collect();
        for o in gone {
            let q = crate::stack::qualified(&o, cloudflare::TUNNEL_STACK);
            if ctl
                .definition(&q)
                .is_ok_and(|d| d.deployed_by == TUNNEL_DEPLOYER)
            {
                let _ = ctl.remove(&q, false, Duration::from_secs(1));
                ctl.note(
                    "info",
                    &q,
                    "org left the cloudflare-tunnel provider: removed".into(),
                );
            }
            status.remove(&o);
        }
        self.state.lock().unwrap().tunnels = status;
    }

    /// Deploy (or keep) the org's cloudflared stack.
    fn ensure_tunnel_stack(&self, ctl: &Controller, org: &OrgId) -> Result<()> {
        self.secrets
            .inspect(org, cloudflare::TOKEN_SECRET)
            .map_err(|_| {
                Error::invalid(format!(
                    "no secret {} in org {org}: isb secret create {} --org {org}",
                    cloudflare::TOKEN_SECRET,
                    cloudflare::TOKEN_SECRET
                ))
            })?;
        let file = cloudflare::tunnel_stack();
        let q = crate::stack::qualified(org, cloudflare::TUNNEL_STACK);
        if let Ok(d) = ctl.definition(&q) {
            if d.file == file {
                return Ok(());
            }
            if d.deployed_by != TUNNEL_DEPLOYER {
                return Err(Error::invalid(format!(
                    "stack {} exists and is not isb's; remove it",
                    cloudflare::TUNNEL_STACK
                )));
            }
        }
        let mut def = StackDef {
            source: None,
            domains: Default::default(),
            name: cloudflare::TUNNEL_STACK.into(),
            org: org.clone(),
            file,
            base_dir: self.dir.clone(),
            secrets: BTreeMap::new(),
            force: BTreeMap::new(),
            images: BTreeMap::new(),
            deployed_at: crate::stack::now_secs(),
            deployed_by: TUNNEL_DEPLOYER.into(),
            previous: None,
        };
        ctl.validate(&def)?;
        def.secrets = crate::stack::secrets::bind(
            &self.secrets,
            org,
            &def.name,
            &def.file,
            &BTreeMap::new(),
            false,
        )?;
        ctl.deploy(def)?;
        ctl.note(
            "info",
            &q,
            "cloudflared deployed for the org's tunnel".into(),
        );
        Ok(())
    }
}

#[cfg(test)]
mod credential_tests {
    use super::*;

    #[test]
    fn the_platform_token_serves_a_managed_org_with_the_guards_on() {
        let p = "plat".to_string();
        let c = credential("acc", Some(cloudflare::Mode::Plan), Some(&p), None).unwrap();
        assert_eq!(
            c,
            Credential {
                token: "plat".into(),
                mode: cloudflare::Mode::Plan,
                platform: true
            }
        );
    }

    #[test]
    fn an_org_token_on_a_platform_account_is_refused() {
        let (p, o) = ("plat".to_string(), "org".to_string());
        for manage in [None, Some(cloudflare::Mode::Sync)] {
            let e = credential("acc", manage, Some(&p), Some(&o)).unwrap_err();
            assert!(matches!(e, Error::Forbidden(_)), "{e}");
        }
    }

    #[test]
    fn managed_without_a_platform_credential_is_refused() {
        let e = credential("acc", Some(cloudflare::Mode::Sync), None, None).unwrap_err();
        assert!(e.to_string().contains("--cloudflare-account"), "{e}");
    }

    #[test]
    fn an_org_token_elsewhere_keeps_its_behaviour() {
        let o = "org".to_string();
        let c = credential("acc", None, None, Some(&o)).unwrap();
        assert_eq!((c.mode, c.platform), (cloudflare::Mode::Sync, false));
    }
}
