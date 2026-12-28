use super::driver::ClaudeSession;
use super::{
    PermissionMode, Permissions, fork, history, process, store, stored_tasks, title, usage,
};

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;

use serde_json::{Value, json};
use tokio::process::Command;

use crate::catalog::{self, Catalog, FastMode, ProviderInfo};
use crate::core::runtime::files::{self, blocking, cursor_offset, now};
use crate::process::Environment;
use crate::provider::BoxFuture;
use crate::session::{self, Session};
use crate::{Error, Provider, Result, turn};
use process::{ClaudeProcess, Conversation, Launch};
use store::Store;

pub(crate) const PROVIDER_ID: &str = "claude";
const DEFAULT_PAGE: u32 = 50;
const DEFAULT_TURN_PAGE: usize = 20;

/// How to reach the Claude Code installation.
#[derive(Debug, Clone)]
pub struct ClaudeConfig {
    /// The `claude` executable; a bare name is resolved through `PATH`.
    pub executable: PathBuf,
    /// Arguments placed before the provider-owned CLI options.
    pub args: Vec<String>,
    /// Overrides the local process directory when a wrapper sets the actual agent directory.
    pub process_cwd: Option<PathBuf>,
    /// Claude Code's configuration directory, where sessions are stored.
    /// Defaults to `$CLAUDE_CONFIG_DIR`, then `~/.claude`.
    pub config_dir: Option<PathBuf>,
    /// Deadline for starting Claude Code and completing the handshake.
    pub startup_timeout: Duration,
    /// Deadline for each control request, such as an interrupt.
    pub request_timeout: Duration,
    /// The environment of each `claude` process: the host's whole
    /// environment by default.
    pub environment: Environment,
    /// How sessions show the model's thinking (`--thinking-display`):
    /// `summarized` (the default) or `omitted`. Without it, Claude Code
    /// run by a program leaves the thinking of current models out, and
    /// thinking items have no text. `None` passes nothing; so do Claude
    /// Code versions without the option, which Stubb then starts again
    /// without it.
    pub thinking_display: Option<String>,
}

impl Default for ClaudeConfig {
    fn default() -> Self {
        Self {
            executable: PathBuf::from("claude"),
            args: Vec::new(),
            process_cwd: None,
            config_dir: None,
            startup_timeout: Duration::from_secs(30),
            request_timeout: Duration::from_secs(30),
            environment: Environment::inherit(),
            thinking_display: Some("summarized".to_owned()),
        }
    }
}

/// The Claude Code provider.
pub struct Claude {
    config: ClaudeConfig,
    store: Arc<Store>,
    /// Last catalog, used to validate settings.
    catalog: Mutex<Option<Catalog>>,
    /// Live session processes, so `shutdown` can stop them.
    live: Mutex<HashMap<String, Weak<ClaudeProcess>>>,
}

impl Claude {
    pub fn new(config: ClaudeConfig) -> Self {
        // Where the process will look, with the environment it gets.
        let env = &config.environment;
        let config_dir = config
            .config_dir
            .clone()
            .or_else(|| env.value("CLAUDE_CONFIG_DIR").map(PathBuf::from))
            .or_else(|| {
                env.value("HOME")
                    .map(|home| Path::new(&home).join(".claude"))
            })
            .unwrap_or_else(|| PathBuf::from(".claude"));
        Self {
            store: Arc::new(Store::new(&config_dir)),
            config,
            catalog: Mutex::new(None),
            live: Mutex::new(HashMap::new()),
        }
    }

    pub fn config(&self) -> &ClaudeConfig {
        &self.config
    }

    /// Reads account quotas through Claude Code's experimental `get_usage`
    /// control request. This short-lived process never sends a user message.
    /// Native CLIs without the operation return an RPC error.
    pub async fn account_usage(&self) -> Result<crate::usage::Account> {
        let cwd = std::env::temp_dir();
        let process = ClaudeProcess::spawn(&Launch {
            executable: &self.config.executable,
            args: &self.config.args,
            config_dir: self.config.config_dir.as_deref(),
            environment: &self.config.environment,
            cwd: self.config.process_cwd.as_deref().unwrap_or(&cwd),
            conversation: Conversation::None,
            model: None,
            effort: None,
            fast_mode: None,
            forward_requests: false,
            additional_directories: &[],
            append_system_prompt: None,
            permission_mode: None,
            thinking_display: None,
        })?;
        let result = async {
            process
                .control(json!({"subtype":"initialize"}), self.config.startup_timeout)
                .await?;
            let value = process
                .control(json!({"subtype":"get_usage"}), self.config.request_timeout)
                .await?;
            if !value.is_object() {
                return Err(Error::Unsupported {
                    operation: "account_usage",
                });
            }
            Ok(usage::account(value))
        }
        .await;
        process.close().await;
        result
    }

    /// Models Claude Code offers, read from a short-lived `claude` process.
    /// Claude also accepts full model ids that are not listed.
    pub async fn catalog(&self) -> Result<Catalog> {
        let cwd = std::env::temp_dir();
        let process = ClaudeProcess::spawn(&Launch {
            executable: &self.config.executable,
            args: &self.config.args,
            config_dir: self.config.config_dir.as_deref(),
            environment: &self.config.environment,
            cwd: self.config.process_cwd.as_deref().unwrap_or(&cwd),
            conversation: Conversation::None,
            model: None,
            effort: None,
            fast_mode: None,
            forward_requests: false,
            additional_directories: &[],
            append_system_prompt: None,
            permission_mode: None,
            thinking_display: None,
        })?;
        let version = tokio::spawn(version(
            self.config.executable.clone(),
            self.config.environment.clone(),
        ));
        let init = process
            .control(
                json!({ "subtype": "initialize" }),
                self.config.startup_timeout,
            )
            .await;
        process.close().await;
        let init = init?;
        let version = version.await.ok().flatten();

        // An opt-in reason only means "not requested"; others mean fast mode
        // is unavailable to this account right now.
        let fast_note = init
            .get("fast_mode_disabled_reason")
            .and_then(Value::as_str)
            .filter(|reason| !reason.starts_with("sdk_opt_in"))
            .map(|reason| format!("Currently unavailable: {reason}"));
        let models = init.get("models").and_then(Value::as_array);
        let catalog = Catalog {
            provider: ProviderInfo {
                id: PROVIDER_ID.to_owned(),
                version,
                user_agent: None,
            },
            models: models
                .into_iter()
                .flatten()
                .map(|model| catalog_model(model, &fast_note))
                .collect(),
        };
        *self.catalog.lock().expect("catalog lock") = Some(catalog.clone());
        Ok(catalog)
    }

    /// Stored sessions, most recently modified first.
    pub async fn list_sessions(&self, query: session::Query) -> Result<session::Page> {
        let store = Arc::clone(&self.store);
        let limit = query.limit.unwrap_or(DEFAULT_PAGE) as usize;
        let offset = cursor_offset(query.cursor.as_deref());
        blocking(move || {
            let files = store.list(query.cwd.as_deref())?;
            // A cursor past the end (even `usize::MAX`) is an empty page.
            let start = offset.min(files.len());
            let end = start.saturating_add(limit).min(files.len());
            let page = &files[start..end];
            let sessions = files::parallel_map(page, store::read_summary)
                .into_iter()
                .collect::<std::io::Result<Vec<_>>>()?;
            let next = start + sessions.len();
            Ok(session::Page {
                next_cursor: (next < files.len()).then(|| next.to_string()),
                sessions,
            })
        })
        .await
    }

    pub async fn read_session(&self, id: &str) -> Result<session::Summary> {
        let (file, entries) = self.load(id).await?;
        Ok(store::summary(&file, &entries))
    }

    /// Stored turns, oldest first.
    pub async fn list_turns(&self, id: &str, query: turn::Query) -> Result<turn::Page> {
        let (_, entries) = self.load(id).await?;
        let turns = history::turns(&entries);
        let start = cursor_offset(query.cursor.as_deref()).min(turns.len());
        let end = (start
            + query
                .limit
                .map_or(DEFAULT_TURN_PAGE, |limit| limit as usize))
        .min(turns.len());
        Ok(turn::Page {
            next_cursor: (end < turns.len()).then(|| end.to_string()),
            turns: turns.into_iter().skip(start).take(end - start).collect(),
        })
    }

    /// Starts a new session. Claude Code stores it after its first turn.
    pub async fn start_session(&self, spec: session::Spec) -> Result<Session> {
        self.validate(&spec.settings).await?;
        let id = uuid::Uuid::new_v4().to_string();
        let summary = session::Summary {
            id: id.clone(),
            provider: PROVIDER_ID.to_owned(),
            title: None,
            preview: String::new(),
            cwd: spec.cwd.clone(),
            model: spec.settings.model.clone(),
            effort: spec.settings.effort.clone(),
            status: session::Status::Idle,
            created_at: now(),
            updated_at: now(),
            source: None,
        };
        self.open(
            Conversation::New { id: &id },
            summary,
            spec.settings,
            false,
            false,
        )
        .await
    }

    /// Loads a stored session into a new `claude` process in the session's
    /// working directory.
    pub async fn resume_session(&self, id: &str, settings: session::Settings) -> Result<Session> {
        self.validate(&settings).await?;
        let mut summary = self.read_session(id).await?;
        summary.status = session::Status::Idle;
        self.open(Conversation::Resume { id }, summary, settings, true, true)
            .await
    }

    /// Resumes a known session when the launcher can access its transcript
    /// but the host application cannot read the agent's session store.
    pub async fn resume_session_in(
        &self,
        id: &str,
        cwd: PathBuf,
        settings: session::Settings,
    ) -> Result<Session> {
        self.validate(&settings).await?;
        let summary = session::Summary {
            id: id.into(),
            provider: PROVIDER_ID.into(),
            title: None,
            preview: String::new(),
            cwd,
            model: settings.model.clone(),
            effort: settings.effort.clone(),
            status: session::Status::Idle,
            created_at: now(),
            updated_at: now(),
            source: None,
        };
        self.open(Conversation::Resume { id }, summary, settings, true, false)
            .await
    }

    /// Forks a stored session by copying its transcript, up to the end of
    /// `fork.at_turn`, into a new session file next to it; see the
    /// `fork` module for what is copied. The fork is stored at once and
    /// resumes like any other session. A turn that is still running is
    /// copied as far as Claude Code has written it.
    pub async fn fork_session(&self, id: &str, fork: session::Fork) -> Result<session::Summary> {
        let store = Arc::clone(&self.store);
        let id = id.to_owned();
        blocking(move || {
            let Some(file) = store.find(&id)? else {
                return Err(Error::SessionNotFound { id });
            };
            let new_id = uuid::Uuid::new_v4().to_string();
            let lines = files::read_lines(&file.path)?;
            let Some(copy) = fork::transcript(lines, &id, &new_id, fork.at_turn.as_deref()) else {
                return Err(Error::TurnNotFound {
                    session_id: id,
                    id: fork.at_turn.unwrap_or_default(),
                });
            };
            let path = file.path.with_file_name(format!("{new_id}.jsonl"));
            // Sub-agents first: the transcript makes the fork visible.
            let folder = path.with_extension("");
            let written = fork::copy_agents(
                &copy.entries,
                &file.path.with_extension(""),
                &folder,
                &id,
                &new_id,
            )
            .and_then(|()| files::write_new_lines(&path, &copy.lines));
            if let Err(error) = written {
                let _ = std::fs::remove_dir_all(&folder);
                return Err(error.into());
            }
            let file = store::SessionFile {
                id: new_id,
                modified: files::modified_secs(&path),
                path,
            };
            Ok(store::summary(&file, &copy.entries))
        })
        .await
    }

    /// Stops every live session process.
    pub async fn shutdown(&self) {
        let live: Vec<_> = self
            .live
            .lock()
            .expect("live lock")
            .drain()
            .filter_map(|(_, process)| process.upgrade())
            .collect();
        for process in live {
            process.close().await;
        }
    }

    async fn open(
        &self,
        conversation: Conversation<'_>,
        summary: session::Summary,
        settings: session::Settings,
        restored: bool,
        load_stored: bool,
    ) -> Result<Session> {
        let bootstrap = if load_stored {
            let stored = self.stored(&summary.id).await?;
            Some(
                files::blocking(move || {
                    let tasks = stored_tasks::read(&stored)?.into_values().collect();
                    Ok((stored, tasks))
                })
                .await?,
            )
        } else {
            None
        };
        let launch = |thinking_display| Launch {
            executable: &self.config.executable,
            args: &self.config.args,
            config_dir: self.config.config_dir.as_deref(),
            environment: &self.config.environment,
            cwd: self.config.process_cwd.as_deref().unwrap_or(&summary.cwd),
            conversation,
            model: settings.model.as_deref(),
            effort: settings.effort.as_deref(),
            fast_mode: settings.fast_mode,
            forward_requests: settings.forward_requests,
            additional_directories: &settings.additional_directories,
            append_system_prompt: settings.append_system_prompt.as_deref(),
            permission_mode: permission_mode(&settings),
            thinking_display,
        };
        let mut display = self.config.thinking_display.as_deref();
        let (process, init) = loop {
            let process = ClaudeProcess::spawn(&launch(display))?;
            match process
                .control(process::initialize_request(), self.config.startup_timeout)
                .await
            {
                Ok(init) => break (process, init),
                Err(error) => {
                    process.close().await;
                    // Claude Code versions without the option refuse it.
                    if display.is_some() && error.to_string().contains("--thinking-display") {
                        display = None;
                        continue;
                    }
                    return Err(error);
                }
            }
        };
        let process = Arc::new(process);
        {
            let mut live = self.live.lock().expect("live lock");
            live.retain(|_, process| process.strong_count() > 0);
            live.insert(summary.id.clone(), Arc::downgrade(&process));
        }
        self.follow_title(&process, &summary);

        let text = |key: &str| init.get(key).and_then(Value::as_str).map(str::to_owned);
        let info = session::Info {
            model: settings
                .model
                .or_else(|| summary.model.clone())
                .unwrap_or_else(|| "default".to_owned()),
            // Claude Code does not report the effort back; this is what was requested.
            effort: settings.effort,
            fast_mode: text("fast_mode_state").as_deref() == Some("on"),
            cwd: summary.cwd.clone(),
            permissions: None,
            approval_policy: text("current_permission_mode"),
            sandbox: None,
            restored,
            persisted: restored,
            summary,
        };
        process.initialize_commands(&init);
        process.configure_observation(&info);
        if let Some((stored, tasks)) = bootstrap {
            process.restore_observation(stored, tasks);
        }

        let driver = ClaudeSession {
            process,
            session_id: info.summary.id.clone(),
            request_timeout: self.config.request_timeout,
        };
        Ok(Session::new(info, Arc::new(driver)))
    }

    /// Announces the session's title when Claude Code writes a new one to
    /// the transcript (`/rename`, or a generated title), read after each turn.
    /// Ends with the process: it holds only a receiver.
    fn follow_title(&self, process: &Arc<ClaudeProcess>, summary: &session::Summary) {
        let mut events = process.subscribe();
        let announce = Arc::downgrade(process);
        let store = Arc::clone(&self.store);
        let id = summary.id.clone();
        let mut shown = summary.title.clone();
        tokio::spawn(async move {
            let mut reader = Some(title::TitleReader::default());
            loop {
                match events.recv().await {
                    Ok(session::Event::TurnEnd { .. })
                    | Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {}
                    Ok(_) => continue,
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                }
                let Some(mut taken) = reader.take() else {
                    break;
                };
                let store = Arc::clone(&store);
                let file_id = id.clone();
                let read = blocking(move || {
                    let found = store.find(&file_id)?;
                    let title = match &found {
                        Some(file) => taken.read(&file.path)?,
                        None => None,
                    };
                    Ok((taken, title))
                })
                .await;
                let Ok((taken, title)) = read else { break };
                reader = Some(taken);
                if title.is_some() && title != shown {
                    shown.clone_from(&title);
                    let Some(process) = announce.upgrade() else {
                        break;
                    };
                    process.announce(session::Event::Title {
                        title: title.unwrap_or_default(),
                    });
                }
            }
        });
    }

    pub(super) async fn load(&self, id: &str) -> Result<(store::SessionFile, Vec<Value>)> {
        let store = Arc::clone(&self.store);
        let id = id.to_owned();
        blocking(move || {
            let Some(file) = store.find(&id)? else {
                return Err(Error::SessionNotFound { id });
            };
            let entries = files::read_entries(&file.path)?;
            Ok((file, entries))
        })
        .await
    }

    /// Checks settings against the catalog where it can. Model ids that are
    /// not listed are passed through, since Claude accepts full model ids;
    /// their effort is then not checked.
    async fn validate(&self, settings: &session::Settings) -> Result<()> {
        if let Some(configuration) = &settings.permissions
            && configuration.get::<Permissions>()?.is_none()
        {
            return Err(Error::Unsupported {
                operation: "permission_configuration",
            });
        }
        if settings.model.is_none() && settings.effort.is_none() && settings.fast_mode != Some(true)
        {
            return Ok(());
        }
        let cached = self.catalog.lock().expect("catalog lock").clone();
        let catalog = match cached {
            Some(catalog) => catalog,
            None => self.catalog().await?,
        };
        let model = match settings.model.as_deref() {
            Some(id) => catalog.models.iter().find(|model| model.id == id),
            None => catalog.models.iter().find(|model| model.is_default),
        };
        if let (Some(effort), Some(model)) = (&settings.effort, model)
            && !model.efforts.is_empty()
            && !model.efforts.iter().any(|option| &option.id == effort)
        {
            return Err(Error::InvalidSetting {
                setting: "effort",
                value: effort.clone(),
                reason: format!("{} does not support it", model.id),
            });
        }
        if settings.fast_mode == Some(true)
            && !model.is_some_and(|model| matches!(model.fast_mode, FastMode::Available { .. }))
        {
            return Err(Error::InvalidSetting {
                setting: "fast_mode",
                value: "true".to_owned(),
                reason: "the model is not listed with fast mode support".to_owned(),
            });
        }
        Ok(())
    }
}

/// `claude --version`, e.g. `2.1.284`.
async fn version(executable: PathBuf, environment: Environment) -> Option<String> {
    let mut command = Command::new(executable);
    command.arg("--version");
    environment.apply(&mut command);
    let output = tokio::time::timeout(Duration::from_secs(10), command.output())
        .await
        .ok()?
        .ok()?;
    let text = String::from_utf8_lossy(&output.stdout);
    text.split_whitespace().next().map(str::to_owned)
}

fn catalog_model(model: &Value, fast_note: &Option<String>) -> catalog::Model {
    let text = |key: &str| {
        model
            .get(key)
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned()
    };
    let id = text("value");
    let efforts = model
        .get("supportedEffortLevels")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(|id| catalog::Effort {
            id: id.to_owned(),
            description: String::new(),
        })
        .collect();
    let fast = model.get("supportsFastMode").and_then(Value::as_bool) == Some(true);
    let (label, description) = versioned(text("displayName"), text("description"));
    catalog::Model {
        is_default: id == "default",
        label,
        description,
        efforts,
        default_effort: None,
        fast_mode: if fast {
            FastMode::Available {
                tier_id: "fast".to_owned(),
                label: "Fast".to_owned(),
                description: fast_note.clone().unwrap_or_default(),
                default_on: false,
            }
        } else {
            FastMode::Unavailable
        },
        id,
    }
}

/// Claude Code names a model by its family ("Opus") and puts the version at
/// the start of the description ("Opus 5.5 · Best for everyday, complex
/// tasks"): the label takes the versioned name, the description the rest.
/// Anything else is kept as Claude Code gave it.
fn versioned(name: String, description: String) -> (String, String) {
    let Some((head, rest)) = description.split_once(" · ") else {
        return (name, description);
    };
    let version = head
        .strip_prefix(name.as_str())
        .and_then(|tail| tail.strip_prefix(' '));
    match version {
        Some(version)
            if !name.is_empty()
                && version.chars().next().is_some_and(|c| c.is_ascii_digit())
                && !version.contains(' ') =>
        {
            (head.to_owned(), rest.to_owned())
        }
        _ => (name, description),
    }
}

/// The permission mode requested in `settings`, if any.
fn permission_mode(settings: &session::Settings) -> Option<PermissionMode> {
    let configuration = settings.permissions.as_ref()?;
    configuration.get::<Permissions>().ok().flatten()?.mode
}

impl Provider for Claude {
    fn capabilities(&self) -> crate::provider::Capabilities {
        crate::provider::Capabilities::STORED
    }

    fn fork_session<'a>(
        &'a self,
        id: &'a str,
        fork: session::Fork,
    ) -> BoxFuture<'a, Result<session::Summary>> {
        Box::pin(Claude::fork_session(self, id, fork))
    }

    fn account_usage(&self) -> BoxFuture<'_, Result<crate::usage::Account>> {
        Box::pin(self.account_usage())
    }

    fn id(&self) -> &'static str {
        PROVIDER_ID
    }

    fn catalog(&self) -> BoxFuture<'_, Result<Catalog>> {
        Box::pin(Claude::catalog(self))
    }

    fn list_sessions(&self, query: session::Query) -> BoxFuture<'_, Result<session::Page>> {
        Box::pin(Claude::list_sessions(self, query))
    }

    fn read_session<'a>(&'a self, id: &'a str) -> BoxFuture<'a, Result<session::Summary>> {
        Box::pin(Claude::read_session(self, id))
    }

    fn list_turns<'a>(
        &'a self,
        id: &'a str,
        query: turn::Query,
    ) -> BoxFuture<'a, Result<turn::Page>> {
        Box::pin(Claude::list_turns(self, id, query))
    }

    fn list_agents<'a>(
        &'a self,
        root: &'a str,
        query: crate::observation::agent::Query,
    ) -> BoxFuture<'a, Result<crate::observation::agent::Page>> {
        Box::pin(Claude::list_agents(self, root, query))
    }
    fn list_agent_turns<'a>(
        &'a self,
        root: &'a str,
        id: &'a str,
        query: turn::Query,
    ) -> BoxFuture<'a, Result<crate::observation::agent::TurnPage>> {
        Box::pin(Claude::list_agent_turns(self, root, id, query))
    }

    fn list_tasks<'a>(
        &'a self,
        root: &'a str,
        query: crate::observation::task::Query,
    ) -> BoxFuture<'a, Result<crate::observation::task::Page>> {
        Box::pin(Claude::list_tasks(self, root, query))
    }
    fn task_output<'a>(
        &'a self,
        root: &'a str,
        id: &'a str,
        query: crate::observation::task::OutputQuery,
    ) -> BoxFuture<'a, Result<crate::observation::task::OutputPage>> {
        Box::pin(Claude::task_output(self, root, id, query))
    }

    fn start_session(&self, spec: session::Spec) -> BoxFuture<'_, Result<Session>> {
        Box::pin(Claude::start_session(self, spec))
    }

    fn resume_session<'a>(
        &'a self,
        id: &'a str,
        settings: session::Settings,
    ) -> BoxFuture<'a, Result<Session>> {
        Box::pin(Claude::resume_session(self, id, settings))
    }

    fn shutdown(&self) -> BoxFuture<'_, ()> {
        Box::pin(Claude::shutdown(self))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[tokio::test]
    async fn resume_in_works_without_a_local_transcript() {
        let cwd = std::env::temp_dir().join(format!("stubb-resume-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&cwd).unwrap();
        let executable = cwd.join("claude");
        let script = r#"#!/bin/sh
printf '%s\n' "$@" > arguments
while IFS= read -r line; do
    id=$(printf '%s' "$line" | sed -n 's/.*"request_id":"\([^"]*\)".*/\1/p')
    printf '{"type":"control_response","response":{"subtype":"success","request_id":"%s","response":{"model":"fixture"}}}\n' "$id"
done
"#;
        crate::process::write_executable(&executable, script);
        let provider = Claude::new(ClaudeConfig {
            executable,
            config_dir: Some(cwd.join("missing-store")),
            ..Default::default()
        });
        let id = uuid::Uuid::new_v4().to_string();
        let session = provider
            .resume_session_in(&id, cwd.clone(), session::Settings::default())
            .await
            .unwrap();
        assert_eq!(session.id(), id);
        assert!(session.info().restored);
        assert_eq!(session.info().cwd, cwd);
        let args = std::fs::read_to_string(cwd.join("arguments")).unwrap();
        assert!(args.contains(&format!("--resume={id}\n")));
        session.close().await.unwrap();
        std::fs::remove_dir_all(cwd).unwrap();
    }

    /// As Claude Code 2.1.330 lists its models.
    #[test]
    fn labels_models_with_their_version() {
        let model = |id: &str, name: &str, description: &str| {
            catalog_model(
                &json!({ "value": id, "displayName": name, "description": description }),
                &None,
            )
        };
        let opus = model(
            "opus",
            "Opus",
            "Opus 5.5 · Best for everyday, complex tasks",
        );
        assert_eq!(opus.label, "Opus 5.5");
        assert_eq!(opus.description, "Best for everyday, complex tasks");
        let fable = model(
            "claude-fable-5-2[1m]",
            "Fable",
            "Fable 5.2 · Most capable for your hardest and longest-running tasks",
        );
        assert_eq!(fable.label, "Fable 5.2");
        let default = model(
            "default",
            "Default (recommended)",
            "Opus 5.5 · Best for everyday, complex tasks",
        );
        assert_eq!(default.label, "Default (recommended)");
        assert_eq!(
            default.description,
            "Opus 5.5 · Best for everyday, complex tasks"
        );
        let plain = model("sonnet", "Sonnet", "Efficient for routine tasks");
        assert_eq!(plain.label, "Sonnet");
        assert_eq!(plain.description, "Efficient for routine tasks");
    }
}
