//! The effective network project is shared. Derive every ACL name from the
//! instance's own project and verify provenance even during forced teardown.
use super::*;

const MARK: &str = "user.isb.pod.acl";
pub fn name(client: &Client, instance: &str) -> String {
    let key = format!("{}/{instance}", client.project_name());
    let d = ring::digest::digest(&ring::digest::SHA256, key.as_bytes());
    let suffix: String = d.as_ref()[..12]
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    format!("isbpod-{suffix}")
}

/// Create, update, or delete just this instance's ACL, leaving unrelated
/// ACLs alone. The caller serializes changes under the pod name lock.
pub fn reconcile(client: &Client, instance: &str, body: Option<Value>) -> Result<()> {
    let h = host(client);
    let acl = name(client, instance);
    let path = format!("/1.0/network-acls/{acl}");
    let marker = format!("{}/{instance}", client.project_name());
    let current = h.get_opt(&path)?;
    if current
        .as_ref()
        .is_some_and(|v| v["config"][MARK] != marker)
    {
        return Err(Error::Forbidden("foreign pod ACL".into()));
    }
    let t = h.get_timeouts().other;
    if let Some(mut body) = body {
        let revision = ring::digest::digest(&ring::digest::SHA256, &serde_json::to_vec(&body)?);
        let rev = format!("{revision:?}");
        if current
            .as_ref()
            .is_some_and(|v| v["config"]["user.isb.revision"] == rev)
        {
            return Ok(());
        }
        body["config"] = json!({MARK:marker,"user.isb.revision":rev});
        if current.is_some() {
            h.mutate("PUT", &path, Some(&body), "update pod ACL", t)?;
        } else {
            body["name"] = json!(acl);
            h.mutate(
                "POST",
                "/1.0/network-acls",
                Some(&body),
                "create pod ACL",
                t,
            )?;
        }
    } else if current.is_some() {
        h.mutate("DELETE", &path, None, "delete pod ACL", t)?;
    }
    Ok(())
}
