use super::*;
impl Endpoint {
    /// `POST /api/v1/tools/<name>` with the arguments as the JSON body:
    /// `{"result": ...}` on success, `{"error", "message", "data"}` with a
    /// matching status otherwise.
    pub(super) fn rest_call(
        &self,
        req: &Request,
        name: &str,
        scope: Option<&crate::org::OrgId>,
    ) -> Response {
        if req.method != "POST" {
            return Response::text(405, "method not allowed").header("Allow", "POST");
        }
        self.rest_run(req, name, scope)
    }

    pub(super) fn rest_run(
        &self,
        req: &Request,
        name: &str,
        scope: Option<&crate::org::OrgId>,
    ) -> Response {
        let caller = match self.authenticate_in(req, scope) {
            Ok(c) => c,
            Err(r) => return r,
        };
        let args: Value = if req.body.is_empty() {
            json!({})
        } else {
            match serde_json::from_slice(&req.body) {
                Ok(v @ Value::Object(_)) => v,
                Ok(_) => return rest_error(400, "invalid", "the body must be a JSON object"),
                Err(e) => return rest_error(400, "invalid", &format!("bad JSON: {e}")),
            }
        };
        let origin = origin(req, &caller, false);
        let follow = name == "pod_logs" && args["follow"] == true;
        let follow_args = follow.then(|| args.clone());
        match self.call_audited(name, args, &caller, scope, &origin) {
            Some(Ok(first)) if follow => {
                // Keep the authorized, org-bound arguments for the entire stream.
                let (tool, args) = match self.admit(name, follow_args.unwrap(), &caller, scope) {
                    Ok(pair) => pair,
                    Err(Admit::Refused(e)) => return error_response(&e),
                    Err(Admit::Unknown) => return rest_error(404, "not_found", "unknown tool"),
                };
                pod_events(tool.handler.clone(), caller, args, first)
            }
            Some(Ok(v)) => Response::json(200, &json!({"result": v})),
            Some(Err(e)) => error_response(&e),
            None => rest_error(404, "not_found", &format!("unknown tool: {name}")),
        }
    }
}

fn pod_events(handler: ToolHandler, caller: Caller, mut args: Value, mut page: Value) -> Response {
    Response::stream(
        200,
        "text/event-stream",
        Box::new(move |out| {
            let started = Instant::now();
            loop {
                let done = page["done"] == true;
                let event = json!({"lines":page["lines"],"done":done});
                writeln!(out, "data: {event}\n")?;
                out.flush()?;
                if done {
                    return Ok(());
                }
                if started.elapsed().as_secs() >= 8 * 3600 {
                    return writeln!(out, "data: {}\n", json!({"error":"log stream expired"}));
                }
                args["cursor"] = page["cursor"].take();
                args["run"] = page["run"].take();
                args.as_object_mut().unwrap().remove("tail");
                std::thread::sleep(std::time::Duration::from_millis(500));
                match handler(args.clone(), &caller) {
                    Ok(next) => page = next,
                    Err(e) => return writeln!(out, "data: {}\n", json!({"error":e.to_string()})),
                }
            }
        }),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn log_pages_keep_org_and_cursor_and_apply_tail_once() {
        let handler: ToolHandler = Arc::new(|args, _| {
            assert_eq!(
                args,
                json!({"name":"pod-web","org":"alpha","follow":true,"cursor":2,"run":"a"})
            );
            Ok(json!({"lines":["b"],"done":true}))
        });
        let response = pod_events(
            handler,
            Caller::Local { uid: None },
            json!({"name":"pod-web","org":"alpha","follow":true,"tail":1}),
            json!({"lines":["a"],"cursor":2,"run":"a","done":false}),
        );
        let mut data = Vec::new();
        response.stream.unwrap().lock().unwrap().take().unwrap()(&mut data).unwrap();
        let data = String::from_utf8(data).unwrap();
        let events = data
            .lines()
            .filter_map(|l| l.strip_prefix("data: "))
            .map(|l| serde_json::from_str::<Value>(l).unwrap())
            .collect::<Vec<_>>();
        assert_eq!(
            events,
            [
                json!({"lines":["a"],"done":false}),
                json!({"lines":["b"],"done":true})
            ]
        );
    }
}
