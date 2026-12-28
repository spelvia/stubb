//! A long-lived `codex app-server` process shared by every request and
//! session of one [`Codex`](crate::providers::codex::Codex) provider. Sessions are routed by
//! Codex thread id.

use std::ops::Deref;
use std::sync::Arc;
use std::time::Duration;

use serde_json::Value;
use tokio::process::Command;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;

use super::rpc::{self, Handler};
use super::types::{ClientInfo, InitializeCapabilities, InitializeParams, InitializeResponse};
use crate::providers::codex::live::{Attachment, Router, tasks};
use crate::providers::codex::{events, requests};
use crate::{Result, session};

pub(in crate::providers::codex) struct AppServer {
    rpc: Arc<rpc::Connection>,
    user_agent: Option<String>,
    routing: Arc<Router>,
    metadata_task: JoinHandle<()>,
    terminal_task: JoinHandle<()>,
}

impl AppServer {
    /// Spawns `codex app-server` and completes the initialize handshake.
    pub(crate) async fn start(
        config: &super::super::CodexConfig,
        request_timeout: Duration,
    ) -> Result<Self> {
        let mut command = Command::new(&config.executable);
        command.args(&config.args).arg("app-server");
        if let Some(cwd) = &config.cwd {
            command.current_dir(cwd);
        }
        config.environment.apply(&mut command);
        let (metadata_tx, mut metadata_rx) = mpsc::channel::<String>(128);
        let routing = Arc::new(Router::new(metadata_tx));
        let rpc = Arc::new(rpc::Connection::spawn(
            command,
            "codex app-server",
            Arc::new(CodexHandler(Arc::clone(&routing))),
        )?);
        let init: InitializeResponse = rpc
            .request(
                "initialize",
                &InitializeParams {
                    client_info: ClientInfo {
                        name: "stubb".to_owned(),
                        title: Some("Stubb".to_owned()),
                        version: env!("CARGO_PKG_VERSION").to_owned(),
                    },
                    // Descendant discovery and background-terminal APIs require
                    // this opt-in. It exposes protocol methods, not tool permissions.
                    capabilities: InitializeCapabilities {
                        experimental_api: true,
                    },
                },
                request_timeout,
            )
            .await?;
        rpc.notify("initialized").await?;
        let metadata_task = tokio::spawn({
            let rpc = Arc::clone(&rpc);
            let routing = Arc::clone(&routing);
            async move {
                while let Some(id) = metadata_rx.recv().await {
                    match rpc
                        .request::<_, super::types::ThreadReadResponse>(
                            "thread/read",
                            &super::types::ThreadIdParams { thread_id: &id },
                            request_timeout,
                        )
                        .await
                    {
                        Ok(response) => routing.metadata(response.thread),
                        Err(error) => routing.metadata_failed(&id, &error.to_string()),
                    }
                }
            }
        });
        let terminal_task = tokio::spawn({
            let rpc = Arc::clone(&rpc);
            let routing = Arc::clone(&routing);
            async move {
                let mut interval = tokio::time::interval(Duration::from_secs(1));
                interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
                let mut failed = std::collections::HashSet::new();
                loop {
                    interval.tick().await;
                    for (id, attachment) in routing.terminal_targets() {
                        match terminal_list(&rpc, &id, request_timeout).await {
                            Ok(terminals) => {
                                failed.remove(&id);
                                attachment.terminals(&id, terminals);
                            }
                            Err(message) => {
                                if failed.insert(id.clone()) {
                                    attachment.terminal_failure(&id, &message.to_string());
                                }
                            }
                        }
                    }
                }
            }
        });
        Ok(Self {
            rpc,
            user_agent: init.user_agent,
            routing,
            metadata_task,
            terminal_task,
        })
    }

    /// Whether nothing uses the process: no request waits for an answer,
    /// and no session is live (`sessions_held` is false when no session
    /// object holds the connection any more).
    pub(in crate::providers::codex) fn is_idle(&self, sessions_held: bool) -> bool {
        self.rpc.pending_requests() == 0 && (!sessions_held || self.routing.live_sessions() == 0)
    }

    pub(crate) fn user_agent(&self) -> Option<&str> {
        self.user_agent.as_deref()
    }

    pub(in crate::providers::codex) fn stored_agent(&self, thread: super::types::Thread) {
        self.routing.metadata(thread);
    }
    pub(in crate::providers::codex) fn discovery_failed(&self, id: &str, message: &str) {
        self.routing.metadata_failed(id, message);
    }

    pub(in crate::providers::codex) fn observe(&self, info: &session::Info) -> Arc<Attachment> {
        let attachment = self.routing.observe(info);
        self.rpc
            .register_session(&info.summary.id, attachment.clone());
        attachment
    }

    pub(in crate::providers::codex) fn detach(
        &self,
        session_id: &str,
        expected: &Arc<Attachment>,
    ) -> bool {
        if !self.routing.detach(session_id, expected) {
            return false;
        }
        self.rpc.unregister_session(session_id);
        true
    }
}

pub(in crate::providers::codex) async fn terminal_list(
    rpc: &rpc::Connection,
    id: &str,
    timeout: Duration,
) -> Result<Vec<tasks::Terminal>> {
    let mut cursor = None;
    let mut seen = std::collections::HashSet::new();
    let mut terminals = vec![];
    // Never reconcile a partial pagination pass as terminal absence.
    for _ in 0..32 {
        let page: tasks::Page = rpc
            .request(
                "thread/backgroundTerminals/list",
                &tasks::ListParams {
                    thread_id: id,
                    cursor: cursor.clone(),
                    limit: 100,
                },
                timeout.min(Duration::from_secs(5)),
            )
            .await?;
        terminals.extend(page.data);
        match page.next_cursor {
            None => return Ok(terminals),
            Some(next) if seen.insert(next.clone()) => cursor = Some(next),
            Some(_) => {
                return Err(crate::Error::InvalidSetting {
                    setting: "terminal pagination",
                    value: id.into(),
                    reason: "Repeated cursor".into(),
                });
            }
        }
    }
    Err(crate::Error::InvalidSetting {
        setting: "terminal pagination",
        value: id.into(),
        reason: "Exceeded 32 pages".into(),
    })
}

impl Deref for AppServer {
    type Target = rpc::Connection;

    fn deref(&self) -> &rpc::Connection {
        &self.rpc
    }
}

impl Drop for AppServer {
    fn drop(&mut self) {
        self.metadata_task.abort();
        self.terminal_task.abort();
    }
}

struct CodexHandler(Arc<Router>);

impl Handler for CodexHandler {
    fn route_notification(&self, method: &str, params: &Value) -> bool {
        if method == "serverRequest/resolved"
            && let (Some(thread), Some(id)) = (
                params.get("threadId").and_then(Value::as_str),
                params.get("requestId"),
            )
            && let Some(root) = self.0.root(thread)
        {
            root.withdraw(&requests::key(id));
        }
        self.0.notification(method, params);
        true
    }

    fn route_event(&self, params: &Value, event: &session::Event) -> bool {
        self.0.event(params, event.clone());
        true
    }

    fn session_id<'a>(&self, params: &'a Value) -> Option<&'a str> {
        params
            .get("threadId")
            .or_else(|| params.get("thread").and_then(|thread| thread.get("id")))
            .and_then(Value::as_str)
    }

    fn notification(&self, method: &str, params: Value) -> Vec<session::Event> {
        vec![events::from_notification(method, params)]
    }

    /// Forwards the request to the host when its session asks for that,
    /// and declines it otherwise.
    fn request(
        &self,
        id: &Value,
        method: &str,
        params: &Value,
    ) -> (Option<Value>, Option<session::Event>) {
        let root = self
            .session_id(params)
            .and_then(|thread| self.0.root(thread))
            .filter(|root| root.forwards_requests());
        if let Some(root) = root
            && let Some((request, pending)) = requests::forward(id, method, params)
        {
            root.forward(request, pending);
            return (None, None);
        }
        let (reply, event) = events::decline_request(id, method, params);
        (Some(reply), Some(event))
    }
}
