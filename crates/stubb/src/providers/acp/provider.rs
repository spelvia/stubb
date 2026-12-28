use super::{Launch, config, connection, live};

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::time::Duration;

use agent_client_protocol::v1::schema as wire;

use crate::catalog::{Catalog, ProviderInfo};
use crate::core::runtime::files::{now, timestamp_millis};
use crate::process::Environment;
use crate::provider::BoxFuture;
use crate::session::{self, Session};
use crate::{Error, Provider, Result, mcp, turn};
use connection::{Connection, Connector};
use live::AcpSession;

use super::protocol::terminal;

/// How many `session/list` pages one call reads at most.
const MAX_LIST_PAGES: usize = 50;
const DEFAULT_TURN_PAGE: usize = 20;
/// How long after its session started an agent may take to report its slash
/// commands, before Stubb takes it that it has none.
const COMMANDS_GRACE: Duration = Duration::from_secs(2);

/// Which agent an [`AcpProvider`] drives, and how.
#[derive(Debug, Clone)]
pub struct AcpConfig {
    /// Stubb's provider identifier, such as a registry id (`gemini`). It
    /// must not be one of Stubb's native providers (`claude`, `codex`, `pi`).
    pub id: String,
    /// The agent's name, for people.
    pub label: String,
    pub launch: Launch,
    /// The environment of each agent process: the host's whole environment
    /// by default. [`Launch::env`] is set over it.
    pub environment: Environment,
    /// Deadline for starting the agent, `initialize` and creating or loading
    /// a session. Agents started through `npx` or `uvx` may download
    /// themselves first.
    pub startup_timeout: Duration,
    /// Deadline for other requests, such as changing a setting.
    pub request_timeout: Duration,
    /// MCP servers supplied by the host when opening or restoring a session,
    /// for every session. [`Settings::mcp_servers`](session::Settings::mcp_servers)
    /// adds a session's own.
    pub mcp_servers: Vec<wire::McpServer>,
    /// An `authMethods` id to `authenticate` with after `initialize`, for
    /// agents that require it. See [`Report::auth_methods`](super::Report::auth_methods).
    pub auth_method: Option<String>,
    /// Offer the agent terminals: Stubb then runs the commands it asks for,
    /// on this machine and with the agent's environment, and streams their
    /// output live. The agent still decides what to ask permission for. Off
    /// by default: agents then run commands themselves.
    pub terminals: bool,
}

impl AcpConfig {
    pub fn new(id: impl Into<String>, label: impl Into<String>, launch: Launch) -> Self {
        Self {
            id: id.into(),
            label: label.into(),
            launch,
            environment: Environment::inherit(),
            startup_timeout: Duration::from_secs(120),
            request_timeout: Duration::from_secs(60),
            mcp_servers: Vec::new(),
            auth_method: None,
            terminals: false,
        }
    }

    /// A configuration for a [registry](super::registry) entry, started with
    /// `launch` (see [`Entry::resolve`](super::registry::Entry::resolve)).
    pub fn from_entry(entry: &super::registry::Entry, launch: Launch) -> Self {
        Self::new(&entry.id, &entry.name, launch)
    }
}

/// A provider for one ACP agent.
pub struct AcpProvider {
    config: AcpConfig,
    id: &'static str,
    connector: Connector,
    client_file_system: bool,
    /// Live session connections, so `shutdown` can stop them.
    live: Mutex<HashMap<String, Weak<Connection>>>,
    /// Folders of sessions started or found here, to resume them.
    folders: Mutex<HashMap<String, PathBuf>>,
    /// What the agent reported in its last `initialize`.
    capabilities: Mutex<Option<wire::AgentCapabilities>>,
    /// The stored turns read last, so further pages need no other load.
    history: Mutex<Option<(String, Vec<turn::Turn>)>>,
}

/// The modes and options of a loaded session.
type Loaded = (
    Option<wire::SessionModeState>,
    Option<Vec<wire::SessionConfigOption>>,
);

impl AcpProvider {
    pub fn new(config: AcpConfig) -> Self {
        let connector = Connector::Process {
            launch: config.launch.clone(),
            environment: config.environment.clone(),
        };
        Self::with_connector(config, connector)
    }

    pub(super) fn with_connector(config: AcpConfig, connector: Connector) -> Self {
        Self {
            id: intern(&config.id),
            config,
            connector,
            client_file_system: true,
            live: Mutex::new(HashMap::new()),
            folders: Mutex::new(HashMap::new()),
            capabilities: Mutex::new(None),
            history: Mutex::new(None),
        }
    }

    /// Refuses file reads and writes by the agent through the ACP client.
    /// This does not change the agent process's own filesystem permissions.
    #[must_use]
    pub fn without_client_file_system(mut self) -> Self {
        self.client_file_system = false;
        self
    }

    pub fn config(&self) -> &AcpConfig {
        &self.config
    }

    /// The agent's name, for people.
    pub fn label(&self) -> &str {
        &self.config.label
    }

    pub(super) async fn connect(&self, cwd: &Path) -> Result<Connection> {
        self.connect_with(cwd, self.config.auth_method.as_deref())
            .await
    }

    async fn connect_with(&self, cwd: &Path, auth_method: Option<&str>) -> Result<Connection> {
        let terminals = self.config.terminals.then(|| terminal::Host {
            environment: self.config.environment.clone(),
            env: self.config.launch.env.clone(),
        });
        let connection = Connection::open(
            &self.connector,
            cwd,
            self.config.startup_timeout,
            auth_method,
            self.client_file_system,
            terminals,
        )
        .await?;
        *self.capabilities.lock().expect("capabilities lock") =
            Some(connection.init.agent_capabilities.clone());
        Ok(connection)
    }

    /// Models, efforts and modes the agent offers, read from a session it creates
    /// in the system's temporary folder, which is closed again at once.
    pub async fn catalog(&self) -> Result<Catalog> {
        let cwd = std::env::temp_dir();
        let connection = self.connect(&cwd).await?;
        let result = async {
            let response = connection
                .request(
                    "session/new",
                    wire::NewSessionRequest::new(cwd.clone()),
                    self.config.startup_timeout,
                )
                .await?;
            self.close(&connection, &response.session_id.0).await;
            Ok::<_, Error>((response.config_options.unwrap_or_default(), response.modes))
        }
        .await;
        connection.shutdown().await;
        let (options, modes) = result?;
        let agent = connection.init.agent_info.as_ref();
        Ok(Catalog {
            provider: ProviderInfo {
                id: self.id.to_owned(),
                version: agent.map(|agent| agent.version.clone()),
                user_agent: agent.map(|agent| format!("{}/{}", agent.name, agent.version)),
            },
            models: config::models(&options),
            modes: config::modes(&options, modes.as_ref()),
        })
    }

    /// Stored sessions, as the agent's `session/list` reports them, most
    /// recently updated first when the agent orders them so. The agent
    /// chooses its page size: this reads its pages until there are at least
    /// `limit` sessions, and only one page without a limit.
    pub async fn list_sessions(&self, query: session::Query) -> Result<session::Page> {
        self.check("list_sessions", |known| {
            known.session_capabilities.list.is_some()
        })?;
        let cwd = query.cwd.clone().unwrap_or_else(std::env::temp_dir);
        let connection = self.connect(&cwd).await?;
        let wanted = query.limit.map_or(1, |limit| limit as usize);
        let result = self.list_pages(&connection, query, wanted).await;
        connection.shutdown().await;
        let (sessions, next_cursor) = result?;
        Ok(session::Page {
            sessions,
            next_cursor,
        })
    }

    async fn list_pages(
        &self,
        connection: &Connection,
        query: session::Query,
        wanted: usize,
    ) -> Result<(Vec<session::Summary>, Option<String>)> {
        if connection
            .init
            .agent_capabilities
            .session_capabilities
            .list
            .is_none()
        {
            return Err(Error::Unsupported {
                operation: "list_sessions",
            });
        }
        let mut sessions = Vec::new();
        let mut cursor = query.cursor;
        for _ in 0..MAX_LIST_PAGES {
            let request = wire::ListSessionsRequest::new()
                .cwd(query.cwd.clone())
                .cursor(cursor.take());
            let page = connection
                .request("session/list", request, self.config.request_timeout)
                .await?;
            sessions.extend(page.sessions.iter().map(|info| self.summary(info)));
            cursor = page.next_cursor;
            if cursor.is_none() || sessions.len() >= wanted {
                break;
            }
        }
        let mut folders = self.folders.lock().expect("folders lock");
        for summary in &sessions {
            folders.insert(summary.id.clone(), summary.cwd.clone());
        }
        Ok((sessions, cursor))
    }

    fn summary(&self, info: &wire::SessionInfo) -> session::Summary {
        let updated = info
            .updated_at
            .as_deref()
            .and_then(timestamp_millis)
            .map_or(0, |millis| millis / 1000);
        session::Summary {
            id: info.session_id.0.to_string(),
            provider: self.id.to_owned(),
            title: info.title.clone(),
            preview: String::new(),
            cwd: info.cwd.clone(),
            model: None,
            effort: None,
            status: session::Status::NotLoaded,
            created_at: updated,
            updated_at: updated,
            source: None,
        }
    }

    /// A stored session, found through `session/list`.
    pub async fn read_session(&self, id: &str) -> Result<session::Summary> {
        let connection = self.connect(&std::env::temp_dir()).await?;
        let result = self
            .list_pages(&connection, session::Query::default(), usize::MAX)
            .await;
        connection.shutdown().await;
        result?
            .0
            .into_iter()
            .find(|summary| summary.id == id)
            .ok_or_else(|| Error::SessionNotFound { id: id.to_owned() })
    }

    /// Starts a new session in `spec.cwd`.
    pub async fn start_session(&self, spec: session::Spec) -> Result<Session> {
        self.open(None, &spec.cwd, spec.settings).await
    }

    /// Loads a stored session in its own folder, which Stubb knows for
    /// sessions it started or listed, and otherwise asks the agent through
    /// `session/list`. Use [`resume_session_in`](Self::resume_session_in)
    /// for agents that cannot list sessions.
    pub async fn resume_session(&self, id: &str, settings: session::Settings) -> Result<Session> {
        let cwd = self.folder(id, "resume_session").await?;
        self.resume_session_in(id, &cwd, settings).await
    }

    /// The folder a stored session belongs to, for `operation`.
    async fn folder(&self, id: &str, operation: &'static str) -> Result<PathBuf> {
        let known = self.folders.lock().expect("folders lock").get(id).cloned();
        if let Some(cwd) = known {
            return Ok(cwd);
        }
        match self.read_session(id).await {
            Ok(summary) => Ok(summary.cwd),
            Err(Error::Unsupported { .. }) => Err(Error::Unsupported { operation }),
            Err(error) => Err(error),
        }
    }

    /// Fails with `operation` unsupported when the agent is known not to
    /// offer it, before starting the agent for nothing.
    fn check(
        &self,
        operation: &'static str,
        offers: impl Fn(&wire::AgentCapabilities) -> bool,
    ) -> Result<()> {
        let known = self.capabilities.lock().expect("capabilities lock");
        if known.as_ref().is_some_and(|known| !offers(known)) {
            return Err(Error::Unsupported { operation });
        }
        Ok(())
    }

    /// Runs `work` on an agent process of its own, which is stopped again.
    async fn briefly<T>(
        &self,
        cwd: &Path,
        operation: &'static str,
        offers: impl Fn(&wire::AgentCapabilities) -> bool,
        work: impl AsyncFnOnce(&Connection) -> Result<T>,
    ) -> Result<T> {
        let connection = self.connect(cwd).await?;
        let result = if offers(&connection.init.agent_capabilities) {
            work(&connection).await
        } else {
            Err(Error::Unsupported { operation })
        };
        connection.shutdown().await;
        result
    }

    /// Stored turns, oldest first. ACP can only replay a session by loading
    /// it, so this loads it in an agent process of its own, which is then
    /// stopped. Turns are numbered in order (`turn-1`), and have no times:
    /// ACP reports neither ids nor times for them. Pages after the first
    /// come from the same load.
    pub async fn list_turns(&self, id: &str, query: turn::Query) -> Result<turn::Page> {
        let start = query
            .cursor
            .as_deref()
            .and_then(|cursor| cursor.parse::<usize>().ok())
            .unwrap_or_default();
        let known = (start > 0)
            .then(|| self.history.lock().expect("history lock").clone())
            .flatten()
            .filter(|(known, _)| known == id);
        let turns = match known {
            Some((_, turns)) => turns,
            None => self.replay(id).await?,
        };
        let start = start.min(turns.len());
        let limit = query
            .limit
            .map_or(DEFAULT_TURN_PAGE, |limit| limit as usize);
        let end = start.saturating_add(limit).min(turns.len());
        let page = turn::Page {
            next_cursor: (end < turns.len()).then(|| end.to_string()),
            turns: turns[start..end].to_vec(),
        };
        *self.history.lock().expect("history lock") =
            page.next_cursor.is_some().then(|| (id.to_owned(), turns));
        Ok(page)
    }

    async fn replay(&self, id: &str) -> Result<Vec<turn::Turn>> {
        let offers = |known: &wire::AgentCapabilities| known.load_session;
        self.check("list_turns", offers)?;
        let cwd = self.folder(id, "list_turns").await?;
        self.briefly(&cwd, "list_turns", offers, async |connection| {
            connection.state.begin_replay();
            let request = wire::LoadSessionRequest::new(id.to_owned(), cwd.clone());
            connection
                .request("session/load", request, self.config.startup_timeout)
                .await
                .map_err(not_found(id))?;
            self.close(connection, id).await;
            Ok(connection.state.end_replay())
        })
        .await
    }

    /// Copies a stored session with the agent's `session/fork`, in an agent
    /// process of its own. ACP copies whole conversations, so a fork at a
    /// turn is unsupported.
    pub async fn fork_session(&self, id: &str, fork: session::Fork) -> Result<session::Summary> {
        if fork.at_turn.is_some() {
            return Err(Error::Unsupported {
                operation: "fork_at_turn",
            });
        }
        let offers = |known: &wire::AgentCapabilities| known.session_capabilities.fork.is_some();
        self.check("fork_session", offers)?;
        let cwd = self.folder(id, "fork_session").await?;
        self.briefly(&cwd, "fork_session", offers, async |connection| {
            // Agents fork a session they have open, so load it first when
            // that is possible. A replay is not for anybody here.
            connection.state.begin_replay();
            self.load(connection, id, &cwd, Vec::new(), Vec::new())
                .await?;
            let request = wire::ForkSessionRequest::new(id.to_owned(), cwd.clone());
            let response = connection
                .request("session/fork", request, self.config.startup_timeout)
                .await
                .map_err(not_found(id))?;
            let fork = response.session_id.0.to_string();
            let options = response.config_options.unwrap_or_default();
            self.close(connection, &fork).await;
            self.close(connection, id).await;
            self.folders
                .lock()
                .expect("folders lock")
                .insert(fork.clone(), cwd.clone());
            Ok(session::Summary {
                id: fork,
                provider: self.id.to_owned(),
                title: None,
                preview: String::new(),
                cwd: cwd.clone(),
                model: config::current(&options, &wire::SessionConfigOptionCategory::Model),
                effort: config::current(&options, &wire::SessionConfigOptionCategory::ThoughtLevel),
                status: session::Status::NotLoaded,
                created_at: now(),
                updated_at: now(),
                source: None,
            })
        })
        .await
    }

    /// Deletes a stored session with the agent's `session/delete`.
    pub async fn delete_session(&self, id: &str) -> Result<()> {
        let offers = |known: &wire::AgentCapabilities| known.session_capabilities.delete.is_some();
        self.check("delete_session", offers)?;
        let known = self.folders.lock().expect("folders lock").get(id).cloned();
        let cwd = known.unwrap_or_else(std::env::temp_dir);
        self.briefly(&cwd, "delete_session", offers, async |connection| {
            let request = wire::DeleteSessionRequest::new(id.to_owned());
            connection
                .request("session/delete", request, self.config.request_timeout)
                .await
                .map_err(not_found(id))
        })
        .await?;
        self.folders.lock().expect("folders lock").remove(id);
        Ok(())
    }

    /// Signs the agent out of its account, for agents that offer it
    /// ([`Capabilities::logout`](super::Capabilities::logout)).
    pub async fn logout(&self) -> Result<()> {
        // Signing in first, as sessions do, would defeat the purpose.
        let connection = self.connect_with(&std::env::temp_dir(), None).await?;
        let result = if connection.init.agent_capabilities.auth.logout.is_some() {
            connection
                .request(
                    "logout",
                    wire::LogoutRequest::new(),
                    self.config.request_timeout,
                )
                .await
                .map(|_| ())
        } else {
            Err(Error::Unsupported {
                operation: "logout",
            })
        };
        connection.shutdown().await;
        result
    }

    /// Closes a session this connection opened only for a moment.
    async fn close(&self, connection: &Connection, id: &str) {
        let capabilities = &connection.init.agent_capabilities.session_capabilities;
        if capabilities.close.is_some() {
            let close = wire::CloseSessionRequest::new(id.to_owned());
            let _ = connection
                .request("session/close", close, self.config.request_timeout)
                .await;
        }
    }

    /// Loads a stored session with `session/resume` or `session/load`,
    /// whichever the agent offers; `None` when it offers neither.
    async fn load(
        &self,
        connection: &Connection,
        id: &str,
        cwd: &Path,
        directories: Vec<PathBuf>,
        servers: Vec<wire::McpServer>,
    ) -> Result<Option<Loaded>> {
        let capabilities = &connection.init.agent_capabilities;
        let timeout = self.config.startup_timeout;
        if capabilities.session_capabilities.resume.is_some() {
            let request = wire::ResumeSessionRequest::new(id.to_owned(), cwd.to_path_buf())
                .additional_directories(directories)
                .mcp_servers(servers);
            let response = connection
                .request("session/resume", request, timeout)
                .await
                .map_err(not_found(id))?;
            return Ok(Some((response.modes, response.config_options)));
        }
        if capabilities.load_session {
            let request = wire::LoadSessionRequest::new(id.to_owned(), cwd.to_path_buf())
                .additional_directories(directories)
                .mcp_servers(servers);
            let response = connection
                .request("session/load", request, timeout)
                .await
                .map_err(not_found(id))?;
            return Ok(Some((response.modes, response.config_options)));
        }
        Ok(None)
    }

    /// Loads a stored session that belongs to `cwd`: with `session/resume`
    /// when the agent offers it, otherwise with `session/load`, which
    /// replays its history (Stubb passes the replay on as raw events, before
    /// the session is returned).
    pub async fn resume_session_in(
        &self,
        id: &str,
        cwd: &Path,
        settings: session::Settings,
    ) -> Result<Session> {
        self.open(Some(id), cwd, settings).await
    }

    /// Stops every live session's agent.
    pub async fn shutdown(&self) {
        let live: Vec<_> = self
            .live
            .lock()
            .expect("live lock")
            .drain()
            .filter_map(|(_, connection)| connection.upgrade())
            .collect();
        for connection in live {
            connection.state.withdraw_requests();
            connection.shutdown().await;
            connection.state.emit(session::Event::Closed {
                reason: session::CloseReason::Client,
            });
        }
    }

    async fn open(
        &self,
        resume: Option<&str>,
        cwd: &Path,
        settings: session::Settings,
    ) -> Result<Session> {
        if settings.permissions.is_some() {
            return Err(Error::Unsupported {
                operation: "permission_configuration",
            });
        }
        if settings.fast_mode == Some(true) {
            return Err(Error::InvalidSetting {
                setting: "fast_mode",
                value: "true".to_owned(),
                reason: "ACP agents have no fast mode".to_owned(),
            });
        }
        let connection = Arc::new(self.connect(cwd).await?);
        match self.attach(&connection, resume, cwd, &settings).await {
            Ok(session) => Ok(session),
            Err(error) => {
                connection.shutdown().await;
                Err(error)
            }
        }
    }

    async fn attach(
        &self,
        connection: &Arc<Connection>,
        resume: Option<&str>,
        cwd: &Path,
        settings: &session::Settings,
    ) -> Result<Session> {
        let capabilities = &connection.init.agent_capabilities;
        let directories = if capabilities
            .session_capabilities
            .additional_directories
            .is_some()
        {
            settings.additional_directories.clone()
        } else {
            Vec::new()
        };
        let timeout = self.config.startup_timeout;
        // The provider's own for every session, then this session's.
        let mut servers = self.config.mcp_servers.clone();
        servers.extend(mcp_servers(&settings.mcp_servers, &capabilities.mcp_capabilities).await?);
        let (session_id, modes, options) = match resume {
            None => {
                let request = wire::NewSessionRequest::new(cwd.to_path_buf())
                    .additional_directories(directories)
                    .mcp_servers(servers);
                let response = connection.request("session/new", request, timeout).await?;
                (response.session_id, response.modes, response.config_options)
            }
            Some(id) => {
                let (modes, options) = self
                    .load(connection, id, cwd, directories, servers)
                    .await?
                    .ok_or(Error::Unsupported {
                        operation: "resume_session",
                    })?;
                (wire::SessionId::new(id.to_owned()), modes, options)
            }
        };
        let state = &connection.state;
        state.attach(
            &session_id.0,
            cwd,
            &settings.additional_directories,
            settings.forward_requests,
        );
        state.set_config(modes, options);
        self.apply(connection, &session_id, settings).await?;

        let options = state.config_options();
        let model = config::current(&options, &wire::SessionConfigOptionCategory::Model)
            .unwrap_or_else(|| config::DEFAULT_MODEL.to_owned());
        let effort = config::current(&options, &wire::SessionConfigOptionCategory::ThoughtLevel);
        let id = session_id.0.to_string();
        let summary = session::Summary {
            id: id.clone(),
            provider: self.id.to_owned(),
            title: None,
            preview: String::new(),
            cwd: cwd.to_path_buf(),
            model: Some(model.clone()),
            effort: effort.clone(),
            status: session::Status::Idle,
            created_at: now(),
            updated_at: now(),
            source: None,
        };
        let info = session::Info {
            model,
            effort,
            fast_mode: false,
            cwd: cwd.to_path_buf(),
            permissions: None,
            approval_policy: None,
            sandbox: None,
            restored: resume.is_some(),
            persisted: resume.is_some(),
            summary,
        };
        {
            let mut live = self.live.lock().expect("live lock");
            live.retain(|_, connection| connection.strong_count() > 0);
            live.insert(id.clone(), Arc::downgrade(connection));
        }
        self.folders
            .lock()
            .expect("folders lock")
            .insert(id, cwd.to_path_buf());
        let driver = AcpSession {
            connection: Arc::clone(connection),
            session_id,
            request_timeout: self.config.request_timeout,
            commands_by: tokio::time::Instant::now() + COMMANDS_GRACE,
            instructions: std::sync::Mutex::new(
                resume
                    .is_none()
                    .then(|| settings.append_system_prompt.clone())
                    .flatten()
                    .filter(|text| !text.trim().is_empty()),
            ),
        };
        Ok(Session::new(info, Arc::new(driver)))
    }

    /// Applies the requested model and effort through the session's
    /// configuration options.
    async fn apply(
        &self,
        connection: &Connection,
        session_id: &wire::SessionId,
        settings: &session::Settings,
    ) -> Result<()> {
        let wanted = [
            (
                "model",
                &settings.model,
                wire::SessionConfigOptionCategory::Model,
            ),
            (
                "effort",
                &settings.effort,
                wire::SessionConfigOptionCategory::ThoughtLevel,
            ),
        ];
        for (setting, value, category) in wanted {
            let Some(value) = value else { continue };
            let options = connection.state.config_options();
            let invalid = |reason: &str| Error::InvalidSetting {
                setting,
                value: value.clone(),
                reason: reason.to_owned(),
            };
            let Some((option, current, choices)) = config::select(&options, &category) else {
                if setting == "model" && value == config::DEFAULT_MODEL {
                    continue;
                }
                return Err(invalid("the agent offers no choice"));
            };
            if !choices.iter().any(|choice| choice.value == *value) {
                return Err(invalid("the agent does not offer this value"));
            }
            if current == *value {
                continue;
            }
            let request = wire::SetSessionConfigOptionRequest::new(
                session_id.clone(),
                option.id.clone(),
                wire::SessionConfigValueId::new(value.clone()),
            );
            let response = connection
                .request(
                    "session/set_config_option",
                    request,
                    self.config.request_timeout,
                )
                .await?;
            connection
                .state
                .set_config(None, Some(response.config_options));
        }
        Ok(())
    }
}

/// The agent's answer for a session it does not have.
fn not_found(id: &str) -> impl FnOnce(Error) -> Error + '_ {
    move |error| match error {
        Error::Rpc { code: -32002, .. } => Error::SessionNotFound { id: id.to_owned() },
        error => error,
    }
}

/// The host's MCP servers as ACP names them, when the agent accepts them.
async fn mcp_servers(
    servers: &[mcp::Server],
    accepts: &wire::McpCapabilities,
) -> Result<Vec<wire::McpServer>> {
    let headers = |headers: &[(String, String)]| -> Vec<wire::HttpHeader> {
        headers
            .iter()
            .map(|(name, value)| wire::HttpHeader::new(name, value))
            .collect()
    };
    let mut out = Vec::with_capacity(servers.len());
    for server in servers {
        out.push(match &server.transport {
            mcp::Transport::Stdio { command, args, env } => {
                // ACP asks for the program's full path.
                let program = crate::core::discovery::executable::resolve(command)
                    .await
                    .ok_or_else(|| Error::ExecutableNotFound {
                        executable: command.clone(),
                    })?;
                wire::McpServer::Stdio(
                    wire::McpServerStdio::new(&server.name, program)
                        .args(args.clone())
                        .env(
                            env.iter()
                                .map(|(name, value)| wire::EnvVariable::new(name, value))
                                .collect(),
                        ),
                )
            }
            mcp::Transport::Http { url, headers: own } if accepts.http => wire::McpServer::Http(
                wire::McpServerHttp::new(&server.name, url).headers(headers(own)),
            ),
            mcp::Transport::Sse { url, headers: own } if accepts.sse => wire::McpServer::Sse(
                wire::McpServerSse::new(&server.name, url).headers(headers(own)),
            ),
            mcp::Transport::Http { .. } => {
                return Err(Error::Unsupported {
                    operation: "mcp_http",
                });
            }
            mcp::Transport::Sse { .. } => {
                return Err(Error::Unsupported {
                    operation: "mcp_sse",
                });
            }
        });
    }
    Ok(out)
}

/// A `'static` copy of a provider id, made once per distinct id, so ACP
/// providers can report ids chosen at run time through
/// [`Provider::id`].
pub(super) fn intern(id: &str) -> &'static str {
    static IDS: OnceLock<Mutex<HashSet<&'static str>>> = OnceLock::new();
    let mut ids = IDS.get_or_init(Default::default).lock().expect("ids lock");
    if let Some(id) = ids.get(id) {
        return id;
    }
    let id: &'static str = Box::leak(id.to_owned().into_boxed_str());
    ids.insert(id);
    id
}

impl Provider for AcpProvider {
    fn id(&self) -> &'static str {
        self.id
    }

    /// Known once this provider has reached the agent, for example by
    /// listing its sessions or reading its catalog; none before that
    /// ([`probe`](super::probe) connects on its own and tells nothing here).
    /// ACP forks whole sessions, so `fork_at_turn` is always `false`.
    fn capabilities(&self) -> crate::provider::Capabilities {
        let known = self.capabilities.lock().expect("capabilities lock");
        let Some(known) = known.as_ref() else {
            return Default::default();
        };
        let sessions = &known.session_capabilities;
        crate::provider::Capabilities {
            list_sessions: sessions.list.is_some(),
            list_turns: known.load_session,
            fork_session: sessions.fork.is_some(),
            fork_at_turn: false,
            delete_session: sessions.delete.is_some(),
        }
    }

    fn catalog(&self) -> BoxFuture<'_, Result<Catalog>> {
        Box::pin(AcpProvider::catalog(self))
    }

    fn list_sessions(&self, query: session::Query) -> BoxFuture<'_, Result<session::Page>> {
        Box::pin(AcpProvider::list_sessions(self, query))
    }

    fn read_session<'a>(&'a self, id: &'a str) -> BoxFuture<'a, Result<session::Summary>> {
        Box::pin(AcpProvider::read_session(self, id))
    }

    fn list_turns<'a>(
        &'a self,
        id: &'a str,
        query: turn::Query,
    ) -> BoxFuture<'a, Result<turn::Page>> {
        Box::pin(AcpProvider::list_turns(self, id, query))
    }

    fn fork_session<'a>(
        &'a self,
        id: &'a str,
        fork: session::Fork,
    ) -> BoxFuture<'a, Result<session::Summary>> {
        Box::pin(AcpProvider::fork_session(self, id, fork))
    }

    fn delete_session<'a>(&'a self, id: &'a str) -> BoxFuture<'a, Result<()>> {
        Box::pin(AcpProvider::delete_session(self, id))
    }

    fn start_session(&self, spec: session::Spec) -> BoxFuture<'_, Result<Session>> {
        Box::pin(AcpProvider::start_session(self, spec))
    }

    fn resume_session<'a>(
        &'a self,
        id: &'a str,
        settings: session::Settings,
    ) -> BoxFuture<'a, Result<Session>> {
        Box::pin(AcpProvider::resume_session(self, id, settings))
    }

    fn shutdown(&self) -> BoxFuture<'_, ()> {
        Box::pin(AcpProvider::shutdown(self))
    }
}
