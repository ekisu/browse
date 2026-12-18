//! Page events on Chromium extension tabs. Keep the binding in a private world,
//! constrain it to one execution context and treat all its data as untrusted.
use crate::{
    browser::RelayBrowser,
    relay::{EventPayload, Relay},
    serve::{CLIENT, RELAY},
};
use anyhow::{Context, Result, bail, ensure};
use async_trait::async_trait;
use browse_cdp::Cdp;
use browse_core::{Tool, ToolContext, ToolOutput, ToolSpec};
use serde_json::{Value, json};
use std::{sync::Arc, time::Duration};
use tokio::sync::oneshot;

pub struct Subscribe;
pub struct Unsubscribe;
pub(crate) struct Listener {
    pub pid: Option<u32>,
    pub tab: i64,
    // Dropping this sender also stops the task when the MCP process exits.
    stop: oneshot::Sender<oneshot::Sender<()>>,
}

fn relay() -> Result<Arc<Relay>> {
    RELAY.try_with(Arc::clone).context("Requires the browse relay")
}

#[async_trait]
impl Tool for Subscribe {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "subscribe".into(),
            description: "Install a synchronous ({emit}) => cleanup function in an isolated top-frame world on a Chromium extension tab. Return a function to clean up listeners. Emits untrusted JSON as page.event; use the returned subscriptionId in MCP event arguments. Ends on navigation, disconnect or TTL (default 900s). Max 4096 bytes, 4 events/s. Use keepOpen when opening long-lived agent tabs.".into(),
            input_schema: json!({"type":"object","additionalProperties":false,"required":["tab","expression"],"properties":{
                "tab":browse_core::tab_schema(),"expression":{"type":"string","minLength":1,"maxLength":32768},
                "ttlSeconds":{"type":"integer","minimum":1,"maximum":86400},"once":{"type":"boolean"}
            }}),
            output_schema: Some(browse_core::output_schema(json!({"tab":{"type":"integer"},"subscriptionId":{"type":"string"},"cursor":{"type":"string"}}),&["tab","subscriptionId","cursor"])),
        }
    }

    async fn call(&self, ctx: ToolContext, args: Value) -> Result<ToolOutput> {
        let relay = relay()?;
        let tab = browse_core::require_tab(&args)?;
        let expr = args["expression"]
            .as_str()
            .filter(|s| !s.trim().is_empty() && s.len() <= 32768)
            .context("Expected 1..32768 bytes of JavaScript")?
            .to_owned();
        let ttl = args
            .get("ttlSeconds")
            .unwrap_or(&json!(900))
            .as_u64()
            .filter(|s| (1..=86400).contains(s))
            .context("ttlSeconds must be 1..86400")?;
        let once = args
            .get("once")
            .unwrap_or(&Value::Bool(false))
            .as_bool()
            .context("once must be boolean")?;
        let cdp = RelayBrowser(relay.clone()).cdp(tab).await?;
        ctx.check_input(tab, "subscribe", false).await?;
        let id = browse_core::rand::random_hex(16);
        let pid = CLIENT.try_with(|p| *p).ok().flatten();
        let (stop, mut cancelled) = oneshot::channel();
        let cursor = {
            let mut st = relay.st();
            ensure!(st.page_listeners.len() < 32, "Too many page listeners");
            let entry = st.tabs.get(&tab).context("Tab closed")?;
            ensure!(
                crate::observe::url_allowed(&entry.options, &entry.url) && !crate::guardrails::is_restricted_url(&entry.url),
                "Page not allowed"
            );
            st.page_listeners.insert(id.clone(), Listener { pid, tab, stop });
            crate::format_handoff_cursor(&relay.instance_id, st.handoff_event_seq)
        };
        let (ready, registered) = oneshot::channel();
        let key = id.clone();
        tokio::spawn(async move {
            let mut events = cdp.events();
            let binding = format!("__browse_{key}");
            let mut context = None;
            let setup = install(&*cdp, &binding, &expr, ttl, once, &mut context);
            let result = tokio::time::timeout(Duration::from_secs(10), setup)
                .await
                .context("Listener installation timed out")
                .and_then(|r| r);
            let ok = result.is_ok();
            let mut ack = None;
            if ready.send(result).is_ok() && ok {
                let deadline = tokio::time::Instant::now() + Duration::from_secs(ttl);
                let mut last = None;
                loop {
                    tokio::select! {
                        biased;
                        done = &mut cancelled => { ack = done.ok(); break },
                        _ = tokio::time::sleep_until(deadline) => break,
                        event = events.recv() => {
                            // Fail closed on lag: a lost message may have been a navigation.
                            let Ok(event) = event else { break };
                            if event.session_id.is_some() { continue }
                            let p = &event.params;
                            match event.method.as_str() {
                                "Page.frameNavigated" if p["frame"].get("parentId").is_none() => break,
                                "Inspector.targetCrashed" | "Target.targetCrashed" | "Inspector.detached" => break,
                                "Runtime.bindingCalled" if p["name"] == binding && p["executionContextId"].as_i64() == context => {
                                    let Some(raw) = p["payload"].as_str().filter(|s| s.len() <= 4096) else { continue };
                                    let Ok(data) = serde_json::from_str(raw) else { continue };
                                    let now = tokio::time::Instant::now();
                                    if last.is_some_and(|t| now.duration_since(t) < Duration::from_millis(250)) { continue }
                                    last = Some(now);
                                    relay.record_event(key.clone(), tab, EventPayload::Page(data));
                                    if once { break }
                                },
                                _ => {}
                            }
                        }
                    }
                }
            }
            relay.st().page_listeners.remove(&key);
            relay.handoff_events_notify.notify_waiters();
            if let Some(context) = context {
                let _ = tokio::time::timeout(
                    Duration::from_secs(2),
                    cdp.send(
                        "Runtime.evaluate",
                        json!({
                            "contextId":context,"expression":format!("globalThis.{binding}_stop?.()"),"timeout":1000
                        }),
                        None,
                    ),
                )
                .await;
                let _ = tokio::time::timeout(Duration::from_secs(2), cdp.send("Runtime.removeBinding", json!({"name":binding}), None)).await;
            }
            if let Some(done) = ack {
                let _ = done.send(());
            }
        });
        registered.await??;
        Ok(ToolOutput::text(json!({"tab":tab,"subscriptionId":id,"cursor":cursor}).to_string()))
    }
}

async fn install(cdp: &dyn Cdp, binding: &str, expr: &str, ttl: u64, once: bool, context: &mut Option<i64>) -> Result<()> {
    let tree = cdp.send("Page.getFrameTree", json!({}), None).await?;
    let frame = &tree["frameTree"]["frame"];
    let frame_id = frame["id"].as_str().context("Main frame unavailable")?;
    let world = cdp
        .send("Page.createIsolatedWorld", json!({"frameId":frame_id,"worldName":binding}), None)
        .await?;
    let id = world["executionContextId"].as_i64().context("No isolated world")?;
    *context = Some(id);
    cdp.send("Runtime.addBinding", json!({"name":binding,"executionContextId":id}), None)
        .await?;
    let script = include_str!("listener.js")
        .replace("BINDING", binding)
        .replace("TTL_MS", &(ttl * 1000).to_string())
        .replace("ONCE", &once.to_string())
        .replace("EXPRESSION", expr);
    let result = cdp
        .send(
            "Runtime.evaluate",
            json!({"expression":script,"contextId":id,"returnByValue":true,"timeout":3000}),
            None,
        )
        .await?;
    if result.get("exceptionDetails").is_some() || result["result"]["value"] != true {
        bail!("Listener setup failed; use a synchronous ({{ emit }}) => {{ ...; return cleanup }} function");
    }
    Ok(())
}

#[async_trait]
impl Tool for Unsubscribe {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "unsubscribe".into(),
            description: "Stop a page listener by subscriptionId. Returns stopped:false if already ended.".into(),
            input_schema: json!({"type":"object","additionalProperties":false,"required":["subscriptionId"],"properties":{"subscriptionId":{"type":"string"}}}),
            output_schema: Some(browse_core::output_schema(json!({"stopped":{"type":"boolean"}}), &["stopped"])),
        }
    }
    async fn call(&self, _ctx: ToolContext, args: Value) -> Result<ToolOutput> {
        let id = args["subscriptionId"].as_str().context("subscriptionId required")?;
        let listener = relay()?.st().page_listeners.remove(id);
        let stopped = listener.is_some();
        if let Some(listener) = listener {
            let (ack, done) = oneshot::channel();
            if listener.stop.send(ack).is_ok() {
                let _ = done.await;
            }
        }
        Ok(ToolOutput::text(json!({"stopped":stopped}).to_string()))
    }
}
