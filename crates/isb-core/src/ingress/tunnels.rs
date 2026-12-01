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

/// How soon a refused or withholding sync runs again.
const RETRY_SOON: u64 = 60;

/// The account and tunnel a sync may write. A platform-managed org's come
/// from its settings, which only a platform admin (or isb itself) writes, and
/// its token must name that same tunnel: the token is the org's own secret,
/// and pointing the platform's credential at another org's tunnel would
/// otherwise take nothing but rewriting it.
fn target(oi: &OrgIngress, token: &cloudflare::TunnelToken) -> Result<(String, String)> {
    if oi.manage.is_none() {
        let account = oi.account.clone().unwrap_or_else(|| token.account.clone());
        return Ok((account, token.tunnel.clone()));
    }
    let Some(account) = &oi.account else {
        return Err(Error::Forbidden(
            "cloudflare_manage needs cloudflare_account: the platform's credential is never chosen by the org's token".into(),
        ));
    };
    let Some(tunnel) = &oi.tunnel_id else {
        return Err(Error::Forbidden(
            "cloudflare_manage needs cloudflare_tunnel, the tunnel id the org's sync may write"
                .into(),
        ));
    };
    if !tunnel.eq_ignore_ascii_case(&token.tunnel) || !account.eq_ignore_ascii_case(&token.account)
    {
        return Err(Error::Forbidden(format!(
            "the org's {} names tunnel {} in account {}, not its recorded tunnel {tunnel} in {account}",
            cloudflare::TOKEN_SECRET,
            token.tunnel,
            token.account
        )));
    }
    Ok((account.clone(), tunnel.clone()))
}

/// What keeps an org's claimed hostnames off the internet: the tunnel's
/// error, else the hostnames its last sync withheld.
fn problem(ts: &TunnelStatus) -> Option<String> {
    if let Some(e) = &ts.error {
        return Some(e.clone());
    }
    let skipped = &ts.last_sync.as_ref()?.skipped;
    (!skipped.is_empty()).then(|| format!("hostnames not published: {}", skipped.join("; ")))
}

/// Raise `tunnel.failed` when the org's problem changes, and
/// `tunnel.recovered` when it clears, so a notification channel hears each
/// once instead of an error that shows only on some passes.
fn raise(ctl: &Controller, org: &OrgId, ts: &mut TunnelStatus) {
    let now = problem(ts);
    if now == ts.alerted {
        return;
    }
    let q = crate::stack::qualified(org, cloudflare::TUNNEL_STACK);
    match &now {
        Some(p) => ctl.event(
            "tunnel.failed",
            "error",
            &q,
            "",
            format!("cloudflare tunnel: {p}"),
        ),
        None => ctl.event(
            "tunnel.recovered",
            "info",
            &q,
            "",
            "cloudflare tunnel: every claimed hostname is published".into(),
        ),
    }
    ts.alerted = now;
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
        // The id is recorded before the token is fetched, so a creation cut
        // short resumes on the next pass instead of colliding with itself.
        let id = match api.find_tunnel(account, &name)? {
            Some(id)
                if oi
                    .tunnel_id
                    .as_deref()
                    .is_some_and(|t| t.eq_ignore_ascii_case(&id)) =>
            {
                id
            }
            Some(id) => {
                return Err(Error::Forbidden(format!(
                    "Cloudflare account {account} already has a tunnel named {name} ({id}) that is not this org's recorded tunnel; isb adopts no tunnel by name: record it with cloudflare_tunnel if it is the org's, or remove it"
                )));
            }
            None => {
                let id = api.new_tunnel(account, &name)?;
                crate::org::set_cloudflare_tunnel(&self.client, org, &id)?;
                id
            }
        };
        let tunnel_token = api.tunnel_token(account, &id)?;
        self.secrets
            .set(org, cloudflare::TOKEN_SECRET, tunnel_token.as_bytes())?;
        ctl.note(
            "info",
            &crate::stack::qualified(org, cloudflare::TUNNEL_STACK),
            format!("created the Cloudflare tunnel {name} ({id}) in account {account}"),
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
            let key = format!(
                "{:?}|{:?}|{:?}|{:?}|{:?}",
                oi.manage, oi.account, oi.tunnel_id, oi.public, oi.zone
            );
            let every = if ts.retry_soon { RETRY_SOON } else { RESYNC };
            let due = ts.synced_hosts != hosts
                || ts.sync_key != key
                || crate::stack::now_secs().saturating_sub(ts.last_sync_at) > every;
            if !due {
                ts.error.clone_from(&ts.sync_error);
                continue;
            }
            let r = (|| -> Result<cloudflare::SyncReport> {
                let (tok, _) = self.secrets.get(org, cloudflare::TOKEN_SECRET)?;
                let t = cloudflare::parse_token(&String::from_utf8_lossy(&tok))?;
                let (account, tunnel) = target(oi, &t)?;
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
                        tunnel,
                        zone: oi.zone.clone(),
                        hosts: hosts.clone(),
                        origin: ts.origin.clone().unwrap_or_default(),
                        mode: c.mode,
                        guards: cloudflare::Guards {
                            deny_tunnels: self.cfg.cloudflare_deny_tunnels.clone(),
                            keep_foreign: c.platform,
                            require_access: c.platform,
                        },
                        public: oi.public.clone(),
                    },
                )
            })();
            ts.last_sync_at = crate::stack::now_secs();
            ts.sync_key = key;
            ts.retry_soon = match &r {
                Ok(rep) => rep.skipped.iter().any(|s| s.contains(": not published")),
                Err(e) => matches!(e, Error::Forbidden(_)),
            };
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
                    ts.sync_error = None;
                }
                Err(e) => {
                    // A refusal stands until something changes: retry at
                    // RESYNC, not on every pass.
                    if matches!(e, Error::Forbidden(_)) {
                        ts.synced_hosts = hosts;
                    }
                    ts.error = Some(e.to_string());
                    ts.sync_error.clone_from(&ts.error);
                    ctl.note(
                        "warn",
                        &crate::stack::qualified(org, cloudflare::TUNNEL_STACK),
                        format!("cloudflare tunnel sync failed: {e}"),
                    );
                }
            }
        }
        for (org, ts) in &mut status {
            if orgs.get(org).is_some_and(|oi| oi.tunnel) {
                raise(ctl, org, ts);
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

#[cfg(test)]
mod target_tests {
    use super::*;

    fn token(account: &str, tunnel: &str) -> cloudflare::TunnelToken {
        cloudflare::TunnelToken {
            account: account.into(),
            tunnel: tunnel.into(),
        }
    }

    fn managed(account: Option<&str>, tunnel: Option<&str>) -> OrgIngress {
        OrgIngress {
            manage: Some(cloudflare::Mode::Sync),
            account: account.map(str::to_string),
            tunnel_id: tunnel.map(str::to_string),
            ..Default::default()
        }
    }

    #[test]
    fn a_managed_org_writes_only_its_recorded_tunnel() {
        let t = token("acc", "tun-a");
        assert_eq!(
            target(&managed(Some("acc"), Some("TUN-A")), &t).unwrap(),
            ("acc".to_string(), "TUN-A".to_string())
        );
        // A token rewritten to another org's tunnel.
        let e = target(&managed(Some("acc"), Some("tun-a")), &token("acc", "tun-b")).unwrap_err();
        assert!(matches!(e, Error::Forbidden(_)), "{e}");
        // Nothing recorded, or no account: refused, never taken from the token.
        assert!(target(&managed(Some("acc"), None), &t).is_err());
        assert!(target(&managed(None, Some("tun-a")), &t).is_err());
    }

    #[test]
    fn an_unmanaged_org_keeps_using_its_token() {
        let oi = OrgIngress::default();
        assert_eq!(
            target(&oi, &token("acc", "tun-a")).unwrap(),
            ("acc".to_string(), "tun-a".to_string())
        );
    }

    #[test]
    fn a_problem_is_the_error_else_the_withheld_hostnames() {
        let mut ts = TunnelStatus::default();
        assert_eq!(problem(&ts), None);
        ts.last_sync = Some(cloudflare::SyncReport::default());
        assert_eq!(problem(&ts), None);
        ts.last_sync.as_mut().unwrap().skipped = vec!["a.example.com: not published".into()];
        assert_eq!(
            problem(&ts).as_deref(),
            Some("hostnames not published: a.example.com: not published")
        );
        ts.error = Some("refused".into());
        assert_eq!(problem(&ts).as_deref(), Some("refused"));
    }
}
