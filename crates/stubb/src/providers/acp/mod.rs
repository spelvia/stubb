//! Agents that speak the Agent Client Protocol (ACP).
//!
//! [ACP](https://agentclientprotocol.com) is an open protocol between
//! editors and coding agents: JSON-RPC over the agent's standard input and
//! output. Many agents speak it, natively or through an adapter; the
//! [`registry`] lists them and how to start them. One
//! [`AcpProvider`] drives one such agent, given a command that starts it
//! (a [`Launch`]).
//!
//! Each live session is its own agent process. Stubb starts it, completes
//! `initialize` (protocol version 1), and creates the session with
//! `session/new` in the session's folder, or loads a stored one with
//! `session/resume` or `session/load`, whichever the agent offers. Turns are
//! `session/prompt` requests; their `session/update` notifications become
//! Stubb's turn events, `session/cancel` interrupts them, and the agent's
//! `session/request_permission` requests follow Stubb's
//! [request flow](crate::request).
//!
//! Stubb offers the agent its file system, restricted to the session's
//! folder (and, for reading, its additional folders). Agents run commands
//! themselves, unless the host offers them terminals with
//! [`AcpConfig::terminals`]. Images and audio are sent only to agents that
//! accept them; files go along as their contents or as links.
//!
//! The agent's slash commands are the session's
//! [`skills`](crate::Session::skills), its own settings are
//! [`Session::options`](crate::Session::options), and
//! [`Settings::mcp_servers`](crate::session::Settings::mcp_servers) are
//! passed on to it.
//!
//! ACP has no system prompt. A new session's
//! [`Settings::append_system_prompt`](crate::session::Settings::append_system_prompt)
//! is sent once instead, as a leading `<system-instructions>` text block of
//! its first prompt; a resumed or loaded session already holds it in its
//! history.
//!
//! Models and efforts come from the session's configuration options of
//! category `model` and `thought_level`; an agent without them has one
//! model, `default`. Its modes (a `mode` option, or ACP session modes) are
//! available through [`Session::modes`](crate::Session::modes) and [`Session::set_mode`](crate::Session::set_mode). Reading
//! models and modes before a session starts needs one too, so
//! [`AcpProvider::catalog`] starts the agent and creates a session in the
//! system's temporary folder.
//!
//! Stored sessions are listed, forked and deleted when the agent offers it
//! ([`Provider::capabilities`](crate::Provider::capabilities) tells, once the
//! agent was reached). ACP reads a stored session's turns only by loading
//! it, so [`Provider::list_turns`](crate::Provider::list_turns) does that in an agent process of its own.
//! Forks copy the whole session. Account quotas are unsupported.
//!
//! ```no_run
//! # async fn demo() -> stubb::Result<()> {
//! use stubb::providers::acp::{AcpConfig, AcpProvider, Launch};
//! use stubb::{Provider, session};
//!
//! let launch = Launch::new("npx").args(["-y", "@agentclientprotocol/claude-agent-acp"]);
//! let provider = AcpProvider::new(AcpConfig::new("claude-acp", "Claude Agent", launch));
//! let session = provider
//!     .start_session(session::Spec {
//!         cwd: "/path/to/project".into(),
//!         settings: Default::default(),
//!     })
//!     .await?;
//! # Ok(())
//! # }
//! ```

mod config;
mod live;
mod probe;
mod prompt;
#[cfg(test)]
mod tests;
pub use probe::{AgentInfo, AuthMethod, Capabilities, Report, probe};
mod protocol;
mod provider;
use protocol::connection;

mod launch;
pub mod registry;

pub use launch::Launch;
pub use provider::{AcpConfig, AcpProvider};
