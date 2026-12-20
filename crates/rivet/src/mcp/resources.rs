//! MCP 2026-07-28 resources and long-lived subscriptions on a shared JSON-RPC stream.

use super::*;
use crate::actions::{
    Action,
    news::{Subscription, WaitForNews},
};
use tokio::sync::mpsc;

/// Root for the live feeds. The resource namespace is independent of app navigation links.
const ROOT: &str = "rivet://news/";

/// Accept only complete, canonical IDs. Never echo an arbitrary URI in a notification.
fn filter(uri: &str) -> Option<WaitForNews> {
    let parts = uri.strip_prefix(ROOT)?.split('/').collect::<Vec<_>>();
    if parts.iter().any(|part| part.len() > 36 || !part.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'-')) {
        return None;
    }
    let workspace = parts.first()?.parse().ok()?;
    let mut request = WaitForNews { workspace: Some(workspace), seconds: Some(0), ..Default::default() };
    match parts.as_slice() {
        [_, "mentions"] => request.mentions = true,
        [_, "replies"] => request.replies = true,
        [_, "messages"] => {}
        [_, "channels", channel] => request.channel = Some(channel.parse().ok()?),
        [_, "channels", channel, "threads", root] => {
            request.channel = Some(channel.parse().ok()?);
            request.thread = Some(root.parse().ok()?);
        }
        _ => return None,
    }
    Some(request)
}

/// A resource lookup uses exactly the same window path as a zero-second wait.
pub(super) enum Request {
    /// The workspace-wide feeds.
    List,
    /// Channel and thread URI patterns.
    Templates,
    /// Latest live pointer for this filter.
    Read(String),
}

impl Request {
    /// Converts a tool reply into the resource envelope without disclosing the tool error.
    pub(super) fn response(self, id: &Value, answer: Value, modern: bool) -> Value {
        let data = &answer["structuredContent"]["data"];
        let Some(workspace) = data["workspace"].as_str() else {
            return error(id, -32602, "Resource unavailable. Check the workspace and channel.");
        };
        let root = format!("{ROOT}{workspace}");
        let mut result = match self {
            Self::List => json!({"resources":[
                {"uri":format!("{root}/messages"),"name":"Latest live post","mimeType":"application/json"},
                {"uri":format!("{root}/replies"),"name":"Latest live reply","mimeType":"application/json"},
                {"uri":format!("{root}/mentions"),"name":"Latest live mention","mimeType":"application/json"}
            ]}),
            Self::Templates => json!({"resourceTemplates":[
                {"uriTemplate":format!("{root}/channels/{{channel}}"),"name":"Latest channel post","mimeType":"application/json"},
                {"uriTemplate":format!("{root}/channels/{{channel}}/threads/{{thread}}"),"name":"Latest thread reply","mimeType":"application/json"}
            ]}),
            Self::Read(uri) => json!({"contents":[{"uri":uri,"mimeType":"application/json","text":answer["content"][0]["text"]}]}),
        };
        result["ttlMs"] = json!(0);
        result["cacheScope"] = json!("private");
        success(id, result, modern)
    }
}

/// The session owns the future, so cancellation drops the socket or the window receiver immediately.
pub(super) struct Stream {
    /// Also the subscription ID in every frame.
    pub(super) id: Value,
    /// Backpressure limits outstanding frames even if the agent stops reading.
    frames: mpsc::Receiver<Value>,
    /// Owns the forwarding socket or the change receiver.
    driver: Pin<Box<dyn Future<Output = ()> + Send>>,
}

impl Stream {
    /// Advances one stream only when its transport or its notification queue wakes.
    pub(super) fn poll(&mut self, cx: &mut std::task::Context<'_>) -> Poll<Option<Value>> {
        if !self.frames.is_closed() {
            let _ = self.driver.as_mut().poll(cx);
        }
        self.frames.poll_recv(cx)
    }
}

impl Session {
    /// Validates the URI before sending the request through the normal tool dispatcher.
    pub(super) fn resource(&mut self, id: Value, method: &str, params: &Value, modern: bool, dispatch: &Option<Dispatch>) -> Option<Value> {
        let invalid = || Some(error(&id, -32602, "Check the resource URI and cursor."));
        if params.get("cursor").is_some() {
            return invalid();
        }
        let mut request = WaitForNews { seconds: Some(0), ..Default::default() };
        let kind = match method {
            "resources/list" => Request::List,
            "resources/templates/list" => Request::Templates,
            _ => {
                let Some(uri) = params["uri"].as_str() else { return invalid() };
                let Some(parsed) = filter(uri) else { return invalid() };
                request = parsed;
                Request::Read(uri.into())
            }
        };
        self.call(id, json!({"name":WaitForNews::NAME,"arguments":request}), modern, dispatch, Some(kind))
    }

    /// Starts up to two streams per connection, each with up to eight distinct URI filters.
    pub(super) fn listen(&mut self, message: Value, dispatch: Option<Dispatch>) -> Option<Value> {
        let id = message["id"].clone();
        let notifications = &message["params"]["notifications"];
        let invalid = || Some(error(&id, -32602, "Check the subscription filters. Request up to eight resources."));
        if !notifications.is_object()
            || ["toolsListChanged", "resourcesListChanged", "promptsListChanged"]
                .iter()
                .any(|key| notifications.get(key).is_some_and(|v| !v.is_boolean()))
        {
            return invalid();
        }
        let mut uris = Vec::new();
        let mut filters = Vec::new();
        if let Some(requested) = notifications.get("resourceSubscriptions") {
            let Some(list) = requested.as_array().filter(|a| a.len() <= 8) else { return invalid() };
            for value in list {
                let Some(uri) = value.as_str() else { return invalid() };
                let Some(parsed) = filter(uri) else { return invalid() };
                if !uris.contains(value) {
                    uris.push(value.clone());
                    filters.push(parsed);
                }
            }
        }
        if self.streams.len() >= 2 || !self.rate.admit(60) {
            return Some(error(&id, -32000, "Too many subscriptions. Try again later."));
        }
        let (frames, receiver) = mpsc::channel(1);
        let key = id.clone();
        let client = self.client.clone().unwrap_or_else(|| "Unnamed agent".into());
        let driver = Box::pin(async move {
            if let Some(dispatch) = dispatch {
                watch(&key, &client, dispatch, uris, filters, frames).await;
            } else {
                let mut message = message;
                message["params"]["clientInfo"] = json!({"name":client});
                if relay(message, &frames).await.is_err() {
                    let _ = frames.send(error(&key, -32603, OFFLINE)).await;
                }
            }
        });
        self.streams.push(Stream { id, frames: receiver, driver });
        None
    }
}

/// Registers before acknowledgment and sends only the requested, previously validated URIs.
async fn watch(id: &Value, client: &str, dispatch: Dispatch, uris: Vec<Value>, filters: Vec<WaitForNews>, frames: mpsc::Sender<Value>) {
    let Some(spec) = actions::find(WaitForNews::NAME).filter(|spec| allowed(spec)) else { return };
    let (changes, mut updates) = mpsc::channel(16);
    let registration = dispatch.submit(client, spec, json!({}), Some(Subscription { filters, changes }));
    if !matches!(timeout(CALL_TIMEOUT, registration).await, Ok(Ok(_))) {
        let _ = frames.send(error(id, -32602, "Cannot subscribe. Check the workspace and channels.")).await;
        return;
    }
    let meta = json!({"io.modelcontextprotocol/subscriptionId":id});
    let notifications = if uris.is_empty() { json!({}) } else { json!({"resourceSubscriptions":uris}) };
    let ack =
        json!({"jsonrpc":"2.0","method":"notifications/subscriptions/acknowledged","params":{"_meta":meta,"notifications":notifications}});
    if frames.send(ack).await.is_err() {
        return;
    }
    while let Some(index) = updates.recv().await {
        // Revocation drops the only sender. Discard queued indices from the old grant.
        if updates.is_closed() {
            break;
        }
        let update = json!({"jsonrpc":"2.0","method":"notifications/resources/updated","params":{"_meta":meta,"uri":uris[index]}});
        if frames.send(update).await.is_err() {
            return;
        }
    }
    let _ = frames.send(success(id, json!({"_meta":meta}), true)).await;
}

/// Keeps one local socket open for this subscription only. Never reconnect or replay it.
///
/// # Errors
/// Reports transport failure or an oversized frame.
async fn relay(message: Value, frames: &mpsc::Sender<Value>) -> io::Result<()> {
    let mut stream = local::connect().await?;
    let mut request = serde_json::to_vec(&message)?;
    request.push(b'\n');
    stream.write_all(&request).await?;
    let mut reader = BufReader::new(stream);
    loop {
        let mut line = Vec::new();
        (&mut reader).take(RESPONSE_BYTES as u64 + 1).read_until(b'\n', &mut line).await?;
        if !line.ends_with(b"\n") || line.len() > RESPONSE_BYTES {
            return Err(ErrorKind::InvalidData.into());
        }
        let response: Value = serde_json::from_slice(&line)?;
        let finished = response.get("id").is_some();
        if frames.send(response).await.is_err() || finished {
            return Ok(());
        }
    }
}

#[cfg(test)]
mod tests {
    //! Drive the protocol and the window queue without opening a socket.
    use super::*;
    use crate::mcp::{self, run};
    use rivet_core::{Event, event::Mentions, samples};

    /// Malformed URIs fail locally. A third stream cannot displace the active pair.
    #[test]
    fn resource_limits_and_validation() {
        let mut session = Session::default();
        let meta = json!({"io.modelcontextprotocol/protocolVersion":MODERN,"io.modelcontextprotocol/clientCapabilities":{}});
        let read = json!({"jsonrpc":"2.0","id":1,"method":"resources/read","params":{"_meta":meta,"uri":"rivet://news/../mentions"}});
        assert_eq!(session.receive(read, &None).unwrap()["error"]["code"], -32602);
        let uri = format!("{ROOT}{}/messages", rivet_core::WorkspaceId::new());
        let listen = |id, uris: Vec<String>| json!({"jsonrpc":"2.0","id":id,"method":"subscriptions/listen","params":{"_meta":meta,"notifications":{"resourceSubscriptions":uris}}});
        assert_eq!(session.receive(listen(1, vec![uri.clone(); 9]), &None).unwrap()["error"]["code"], -32602);
        for id in 1..=2 {
            assert!(session.receive(listen(id, vec![uri.clone()]), &None).is_none());
        }
        assert_eq!(session.receive(listen(3, vec![uri]), &None).unwrap()["error"]["code"], -32000);
    }

    /// Arm the filter before acknowledgment. A cancellation drops the update receiver.
    #[tokio::test]
    async fn acknowledge_update_and_cancel() {
        let (mut app, stream) = mcp::tests::enabled();
        let (jobs, mut window) = mpsc::channel(1);
        let dispatch = Some(Dispatch { jobs, window: Default::default(), program: "/opt/test".into(), stream });
        let mut session = Session::default();
        let uri = format!("{ROOT}{}/mentions", app.home.as_ref().unwrap().store.workspace().id);
        let listen = json!({"jsonrpc":"2.0","id":"listen","method":"subscriptions/listen","params":{
            "_meta":{"io.modelcontextprotocol/protocolVersion":MODERN,"io.modelcontextprotocol/clientCapabilities":{},"io.modelcontextprotocol/clientInfo":{"name":"test","version":"1"}},
            "notifications":{"toolsListChanged":true,"resourceSubscriptions":[uri]}
        }});
        assert!(session.receive(listen, &dispatch).is_none());
        let task = async {
            let ack = session.completed();
            let register = async {
                let mcp::Request::Call(job) = window.recv().await.unwrap() else { panic!("Expected a subscription.") };
                run(&mut app, *job, None);
                assert!(app.agents.question.is_some());
                mcp::answer(&mut app, true);
            };
            let ((_, ack), ()) = tokio::join!(ack, register);
            assert_eq!(ack["method"], "notifications/subscriptions/acknowledged");
            assert_eq!(ack["params"]["notifications"], json!({"resourceSubscriptions":[uri]}));
            let mut message = samples::message("");
            message.channel = app.home.as_ref().unwrap().channel().unwrap().id;
            actions::news::publish(
                &mut app,
                &Event::MessagePosted { message, mentions: Mentions { everyone: true, ..Default::default() }, nonce: None },
            );
            let (_, update) = session.completed().await;
            assert_eq!(update["method"], "notifications/resources/updated");
            assert_eq!(update["params"]["uri"], uri);
            for frame in [ack, update] {
                assert_eq!(frame["params"]["_meta"]["io.modelcontextprotocol/subscriptionId"], "listen");
            }
            session.receive(json!({"jsonrpc":"2.0","method":"notifications/cancelled","params":{"requestId":"listen"}}), &dispatch);
            assert!(session.streams.is_empty());
        };
        timeout(Duration::from_secs(2), task).await.unwrap();
    }

    /// Listing, describing and reading a feed each use the same first question and grant.
    #[tokio::test]
    async fn resource_grants() {
        for method in ["resources/list", "resources/templates/list", "resources/read"] {
            let (mut app, stream) = mcp::tests::enabled();
            let workspace = app.home.as_ref().unwrap().store.workspace().id;
            let channel = app.home.as_ref().unwrap().channel().unwrap().id;
            let (jobs, mut window) = mpsc::channel(1);
            let dispatch = Some(Dispatch { jobs, window: Default::default(), program: "/opt/test".into(), stream });
            let mut session = Session::default();
            let uri = format!("{ROOT}{workspace}/channels/{channel}");
            let frame = json!({"jsonrpc":"2.0","id":1,"method":method,"params":{"uri":uri,
                "_meta":{"io.modelcontextprotocol/protocolVersion":MODERN,"io.modelcontextprotocol/clientCapabilities":{}}}});
            for state in ["first", "hidden", "blocked"] {
                if state == "hidden" {
                    if method == "resources/read" {
                        app.agents.book.channels.insert(channel);
                    } else {
                        app.agents.book.workspaces.insert(workspace);
                    }
                } else if state == "blocked" {
                    app.agents.book.channels.clear();
                    app.agents.book.workspaces.clear();
                    app.agents.book.grants[0].1 = mcp::Level::Blocked;
                }
                assert!(session.receive(frame.clone(), &dispatch).is_none());
                let register = async {
                    let mcp::Request::Call(job) = window.recv().await.unwrap() else { panic!("Expected a resource request.") };
                    run(&mut app, *job, None);
                    assert_eq!(app.agents.question.is_some(), state == "first");
                    if state == "first" {
                        mcp::answer(&mut app, true);
                    }
                };
                let ((_, response), ()) =
                    timeout(Duration::from_secs(2), async { tokio::join!(session.completed(), register) }).await.unwrap();
                if state == "first" {
                    assert!(response["result"].is_object());
                    if method == "resources/list" {
                        let replies = format!("{ROOT}{workspace}/replies");
                        assert!(response["result"]["resources"].as_array().unwrap().iter().any(|r| r["uri"] == replies));
                        assert!(filter(&replies).unwrap().replies);
                    }
                } else {
                    assert_eq!(response["error"]["code"], -32602);
                    assert!(!response.to_string().contains(&workspace.to_string()));
                }
            }
        }
    }
}
