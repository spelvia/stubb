//! Model Context Protocol servers: the ones a session's agent connects to
//! ([`Server`]), and prompt discovery and retrieval on a connected one.
use std::path::PathBuf;

use serde::{Deserialize, Serialize};

/// An MCP prompt as exposed by the current session. Some providers publish
/// only an invocation name and delegate argument parsing to their runtime.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Prompt {
    pub server: String,
    pub name: String,
    pub description: String,
    pub arguments: Option<Vec<Argument>>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Argument {
    pub name: String,
    pub description: Option<String>,
    pub required: bool,
}

/// An MCP server a session's agent connects to; see
/// [`Settings::mcp_servers`](crate::session::Settings::mcp_servers).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
#[non_exhaustive]
pub struct Server {
    /// The name the agent shows for it, and names its tools after.
    pub name: String,
    pub transport: Transport,
}

/// How an agent reaches a [`Server`]. Its `Debug` output leaves out the
/// values of variables and headers, which often hold credentials.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(
    tag = "type",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
#[non_exhaustive]
pub enum Transport {
    /// A program the agent starts.
    Stdio {
        /// Its path; a bare name is looked up like an agent's program.
        command: PathBuf,
        #[serde(default)]
        args: Vec<String>,
        /// Variables set for it.
        #[serde(default)]
        env: Vec<(String, String)>,
    },
    /// A streamable HTTP server.
    Http {
        url: String,
        /// Headers sent with every request.
        #[serde(default)]
        headers: Vec<(String, String)>,
    },
    /// A server of MCP's older HTTP transport, with server-sent events.
    Sse {
        url: String,
        #[serde(default)]
        headers: Vec<(String, String)>,
    },
}

impl Server {
    /// A program the agent starts.
    pub fn stdio<I, S>(name: impl Into<String>, command: impl Into<PathBuf>, args: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        Self {
            name: name.into(),
            transport: Transport::Stdio {
                command: command.into(),
                args: args.into_iter().map(Into::into).collect(),
                env: Vec::new(),
            },
        }
    }

    /// A streamable HTTP server.
    pub fn http(name: impl Into<String>, url: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            transport: Transport::Http {
                url: url.into(),
                headers: Vec::new(),
            },
        }
    }

    /// A server of MCP's older HTTP transport.
    pub fn sse(name: impl Into<String>, url: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            transport: Transport::Sse {
                url: url.into(),
                headers: Vec::new(),
            },
        }
    }

    /// Adds a variable for a program, or a header for a remote server.
    #[must_use]
    pub fn with(mut self, name: impl Into<String>, value: impl Into<String>) -> Self {
        let values = match &mut self.transport {
            Transport::Stdio { env, .. } => env,
            Transport::Http { headers, .. } | Transport::Sse { headers, .. } => headers,
        };
        values.push((name.into(), value.into()));
        self
    }
}

impl std::fmt::Debug for Transport {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        fn names(values: &[(String, String)]) -> Vec<&str> {
            values.iter().map(|(name, _)| name.as_str()).collect()
        }
        match self {
            Self::Stdio { command, args, env } => f
                .debug_struct("Stdio")
                .field("command", command)
                .field("args", args)
                .field("env", &names(env))
                .finish(),
            Self::Http { url, headers } => f
                .debug_struct("Http")
                .field("url", url)
                .field("headers", &names(headers))
                .finish(),
            Self::Sse { url, headers } => f
                .debug_struct("Sse")
                .field("url", url)
                .field("headers", &names(headers))
                .finish(),
        }
    }
}

#[cfg(feature = "mcp")]
pub use connected::*;

#[cfg(feature = "mcp")]
mod connected {
    use super::{Argument, Prompt};
    use crate::{Error, Result};
    use rmcp::{
        RoleClient, ServiceExt, model::GetPromptRequestParams, service::RunningService,
        transport::TokioChildProcess,
    };
    use std::{collections::BTreeMap, path::Path, time::Duration};

    pub use rmcp::model::PromptMessage;

    /// A host-owned stdio connection. Listing and retrieving use the same initialized peer.
    pub struct PromptClient {
        name: String,
        service: RunningService<RoleClient, ()>,
    }

    async fn bounded<T, E: std::fmt::Display>(
        method: &'static str,
        f: impl Future<Output = std::result::Result<T, E>>,
    ) -> Result<T> {
        let timeout = Duration::from_secs(10);
        tokio::time::timeout(timeout, f)
            .await
            .map_err(|_| Error::Timeout(timeout))?
            .map_err(|err| Error::Io(std::io::Error::other(format!("{method}: {err}"))))
    }

    impl PromptClient {
        /// Connect to a host-approved executable. Arguments are passed directly to it.
        pub async fn stdio(
            name: String,
            executable: &Path,
            args: &[String],
            cwd: &Path,
        ) -> Result<Self> {
            let mut command = tokio::process::Command::new(executable);
            command.args(args).current_dir(cwd);
            let transport = TokioChildProcess::new(command)?;
            let service = bounded("initialize", ().serve(transport)).await?;
            Ok(Self { name, service })
        }

        pub async fn prompts(&self) -> Result<Vec<Prompt>> {
            if self
                .service
                .peer_info()
                .is_none_or(|info| info.capabilities.prompts.is_none())
            {
                return Ok(Vec::new());
            }
            Ok(bounded("prompts/list", self.service.list_all_prompts())
                .await?
                .into_iter()
                .map(|p| Prompt {
                    server: self.name.clone(),
                    name: p.name,
                    description: p.description.unwrap_or_default(),
                    arguments: Some(
                        p.arguments
                            .unwrap_or_default()
                            .into_iter()
                            .map(|a| Argument {
                                name: a.name,
                                description: a.description,
                                required: a.required.unwrap_or(false),
                            })
                            .collect(),
                    ),
                })
                .collect())
        }

        /// Return the original ordered messages and content blocks. The host controls delivery.
        pub async fn get(
            &self,
            name: &str,
            arguments: &BTreeMap<String, String>,
        ) -> Result<Vec<PromptMessage>> {
            let params = GetPromptRequestParams::new(name).with_arguments(
                arguments
                    .iter()
                    .map(|(k, v)| (k.clone(), v.clone().into()))
                    .collect(),
            );
            Ok(bounded("prompts/get", self.service.get_prompt(params))
                .await?
                .messages)
        }
    }
}

#[cfg(all(test, unix, feature = "mcp"))]
mod tests {
    use super::PromptClient;
    use std::{collections::BTreeMap, path::Path};

    #[tokio::test]
    async fn two_servers_can_serve_the_same_name_with_different_arguments() {
        let fixture = r#"
import json,sys
for line in sys.stdin:
    req=json.loads(line)
    if "id" not in req: continue
    method=req["method"]
    if method=="initialize":
        result={"protocolVersion":req["params"]["protocolVersion"],"capabilities":{"prompts":{}},"serverInfo":{"name":sys.argv[1],"version":"1"}}
    elif method=="prompts/list":
        result={"prompts":[{"name":"audit","arguments":[{"name":"issue","required":True}]}]}
    elif method=="prompts/get":
        result={"messages":[{"role":"user","content":{"type":"text","text":sys.argv[1]+" "+req["params"]["arguments"]["issue"]}}]}
    else: result={}
    print(json.dumps({"jsonrpc":"2.0","id":req["id"],"result":result}),flush=True)
"#;
        for server in ["one", "two"] {
            let client = PromptClient::stdio(
                server.into(),
                Path::new("python3"),
                &["-c".into(), fixture.into(), server.into()],
                Path::new("."),
            )
            .await
            .unwrap();
            let prompts = client.prompts().await.unwrap();
            assert_eq!(prompts[0].server, server);
            assert_eq!(prompts[0].name, "audit");
            assert!(prompts[0].arguments.as_ref().unwrap()[0].required);
            let result = client
                .get(
                    "audit",
                    &BTreeMap::from([("issue".into(), "hello world".into())]),
                )
                .await
                .unwrap();
            assert_eq!(
                serde_json::to_value(result).unwrap()[0]["content"]["text"],
                format!("{server} hello world")
            );
        }
    }
}

#[cfg(test)]
mod server_tests {
    use super::Server;

    #[test]
    fn servers_round_trip_and_hide_credentials_from_debug_output() {
        let servers = [
            Server::stdio("files", "/bin/mcp", ["--stdio"]).with("TOKEN", "s3cret"),
            Server::http("web", "https://example.com/mcp").with("Authorization", "s3cret"),
            Server::sse("old", "https://example.com/sse"),
        ];
        assert_eq!(
            serde_json::to_value(&servers[0]).unwrap(),
            serde_json::json!({ "name": "files", "transport": {
                "type": "stdio", "command": "/bin/mcp", "args": ["--stdio"], "env": [["TOKEN", "s3cret"]]
            } })
        );
        for server in servers {
            let json = serde_json::to_value(&server).unwrap();
            assert_eq!(serde_json::from_value::<Server>(json).unwrap(), server);
            assert!(!format!("{server:?}").contains("s3cret"));
        }
    }
}
