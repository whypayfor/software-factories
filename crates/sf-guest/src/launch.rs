//! Launching an ACP agent process.

use std::{collections::BTreeMap, path::Path};

use sf_proto::GatewayApi;
use url::Url;

/// A program and its arguments and extra environment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentCommand {
    /// Executable to run.
    pub program: String,
    /// Arguments passed to the executable.
    pub args: Vec<String>,
    /// Extra environment variables set for the process.
    pub env: BTreeMap<String, String>,
}

/// Why an agent command could not be built.
#[derive(Debug, thiserror::Error)]
pub enum LaunchError {
    /// The agent name is not one this guest can launch.
    #[error("unknown agent {0:?}")]
    UnknownAgent(String),
    /// The command override environment variable is not a JSON array of strings.
    #[error("invalid command override {name}: {message}")]
    InvalidCommandOverride {
        /// Name of the environment variable.
        name: String,
        /// Why it was rejected.
        message: String,
    },
    /// The provider config could not be encoded.
    #[error("failed to encode agent config: {0}")]
    Config(#[from] serde_json::Error),
}

/// Rewrites a gateway URL to use the local gateway proxy address, keeping its path.
pub fn rewrite_gateway_url(gateway_url: &str, gateway_override: &str) -> Result<String, String> {
    let parsed =
        Url::parse(gateway_url).map_err(|error| format!("invalid gateway url: {error}"))?;
    let mut rewritten = format!("http://{gateway_override}{}", parsed.path());
    if let Some(query) = parsed.query() {
        rewritten.push('?');
        rewritten.push_str(query);
    }
    Ok(rewritten)
}

/// Builds the command that launches `agent` with its model pointed at the gateway.
///
/// The provider config follows OpenCode's custom provider shape
/// (https://opencode.ai/docs/providers and https://opencode.ai/docs/config).
/// The Anthropic package appends `/messages` to `baseURL`, which already ends in `/v1`.
/// A standing instructions file is named in the `instructions` config array
/// (https://opencode.ai/docs/rules#configuration), passed per agent process
/// through `OPENCODE_CONFIG_CONTENT`
/// (https://opencode.ai/docs/en/config#precedence-order).
pub fn agent_command(
    agent: &str,
    model: &str,
    gateway_url: &str,
    gateway_token: &str,
    gateway_api: GatewayApi,
    instructions: Option<&Path>,
) -> Result<AgentCommand, LaunchError> {
    agent_command_with_tools(
        agent,
        model,
        gateway_url,
        gateway_token,
        gateway_api,
        instructions,
        false,
        false,
    )
}

/// Builds the command that launches `agent`, optionally adding the goal MCP server.
pub fn agent_command_with_goal_tools(
    agent: &str,
    model: &str,
    gateway_url: &str,
    gateway_token: &str,
    gateway_api: GatewayApi,
    instructions: Option<&Path>,
    goal_tools: bool,
) -> Result<AgentCommand, LaunchError> {
    agent_command_with_tools(
        agent,
        model,
        gateway_url,
        gateway_token,
        gateway_api,
        instructions,
        goal_tools,
        false,
    )
}

/// Builds the command that launches `agent`, optionally adding the goal and memory MCP servers.
#[allow(clippy::too_many_arguments)]
pub fn agent_command_with_tools(
    agent: &str,
    model: &str,
    gateway_url: &str,
    gateway_token: &str,
    gateway_api: GatewayApi,
    instructions: Option<&Path>,
    goal_tools: bool,
    memory_tools: bool,
) -> Result<AgentCommand, LaunchError> {
    if agent != "opencode" {
        return Err(LaunchError::UnknownAgent(agent.to_string()));
    }

    let (package, base_url) = match gateway_api {
        GatewayApi::OpenAiChat => (
            "@opencode/ai/providers/openai-compatible",
            format!("{}/openai/v1", gateway_url.trim_end_matches('/')),
        ),
        GatewayApi::AnthropicMessages => (
            "@opencode/ai/providers/anthropic",
            format!("{}/anthropic/v1", gateway_url.trim_end_matches('/')),
        ),
    };
    let mut config = serde_json::json!({
        "$schema": "https://opencode.ai/config.json",
        "providers": {
            "sf": {
                "name": "Software Factories",
                "package": package,
                "settings": {
                    "baseURL": base_url,
                    "apiKey": gateway_token,
                },
                "models": {
                    model: {},
                },
            },
        },
    });
    if let Some(path) = instructions {
        config["instructions"] = serde_json::json!([path.to_string_lossy()]);
    }
    if goal_tools || memory_tools {
        let mut servers = serde_json::Map::new();
        if goal_tools {
            let url = format!("{}/goal/mcp", gateway_url.trim_end_matches('/'));
            servers.insert(
                "goal".to_string(),
                mcp_server_entry(url, gateway_token, GOAL_MCP_TIMEOUT_MS),
            );
        }
        if memory_tools {
            let url = format!("{}/memory/mcp", gateway_url.trim_end_matches('/'));
            servers.insert(
                "memory".to_string(),
                mcp_server_entry(url, gateway_token, MEMORY_MCP_TIMEOUT_MS),
            );
        }
        config["mcp"] = serde_json::json!({"servers": servers});
    }
    let mut env = BTreeMap::new();
    env.insert(
        "OPENCODE_CONFIG_CONTENT".to_string(),
        serde_json::to_string(&config)?,
    );
    env.insert("GIT_TERMINAL_PROMPT".to_string(), "0".to_string());
    env.insert("OPENCODE_DISABLE_MODELS_FETCH".to_string(), "1".to_string());

    let mut program = "opencode".to_string();
    let mut args = vec!["acp".to_string()];

    let override_name = format!("SF_AGENT_COMMAND_{}", agent.to_uppercase());
    if let Ok(raw) = std::env::var(&override_name) {
        let argv: Vec<String> =
            serde_json::from_str(&raw).map_err(|error| LaunchError::InvalidCommandOverride {
                name: override_name.clone(),
                message: error.to_string(),
            })?;
        let mut argv = argv.into_iter();
        program = argv
            .next()
            .ok_or_else(|| LaunchError::InvalidCommandOverride {
                name: override_name.clone(),
                message: "command array is empty".to_string(),
            })?;
        args = argv.collect();
    }

    Ok(AgentCommand { program, args, env })
}

/// How long OpenCode waits for the goal tools, which a goal session cannot work without.
const GOAL_MCP_TIMEOUT_MS: u64 = 10_000;
/// How long OpenCode waits for the memory tools before going on without them.
const MEMORY_MCP_TIMEOUT_MS: u64 = 1_500;

fn mcp_server_entry(url: String, gateway_token: &str, timeout_ms: u64) -> serde_json::Value {
    serde_json::json!({
        "type": "remote",
        "url": url,
        "oauth": false,
        "codemode": false,
        "protocol": "legacy",
        "timeout": {
            "startup": timeout_ms,
            "catalog": timeout_ms,
        },
        "headers": {
            "Authorization": format!("Bearer {gateway_token}"),
        },
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn opencode_command_configures_openai_chat_provider() {
        let command = agent_command(
            "opencode",
            "anthropic/claude-sonnet",
            "http://127.0.0.1:8080",
            "secret-token",
            GatewayApi::OpenAiChat,
            None,
        )
        .expect("opencode command builds");
        assert_eq!(command.program, "opencode");
        assert_eq!(command.args, vec!["acp".to_string()]);

        let raw = command
            .env
            .get("OPENCODE_CONFIG_CONTENT")
            .expect("config is set");
        let config: serde_json::Value = serde_json::from_str(raw).expect("config is json");
        assert_eq!(
            config,
            serde_json::json!({
                "$schema": "https://opencode.ai/config.json",
                "providers": {
                    "sf": {
                        "name": "Software Factories",
                        "package": "@opencode/ai/providers/openai-compatible",
                        "settings": {
                            "baseURL": "http://127.0.0.1:8080/openai/v1",
                            "apiKey": "secret-token",
                        },
                        "models": {
                            "anthropic/claude-sonnet": {},
                        },
                    },
                },
            })
        );
    }

    #[test]
    fn opencode_command_configures_anthropic_messages_provider() {
        let command = agent_command(
            "opencode",
            "anthropic/claude-sonnet",
            "http://127.0.0.1:8080/gateway/",
            "secret-token",
            GatewayApi::AnthropicMessages,
            None,
        )
        .expect("opencode command builds");
        assert_eq!(command.program, "opencode");
        assert_eq!(command.args, vec!["acp".to_string()]);

        let raw = command
            .env
            .get("OPENCODE_CONFIG_CONTENT")
            .expect("config is set");
        let config: serde_json::Value = serde_json::from_str(raw).expect("config is json");
        assert_eq!(
            config,
            serde_json::json!({
                "$schema": "https://opencode.ai/config.json",
                "providers": {
                    "sf": {
                        "name": "Software Factories",
                        "package": "@opencode/ai/providers/anthropic",
                        "settings": {
                            "baseURL": "http://127.0.0.1:8080/gateway/anthropic/v1",
                            "apiKey": "secret-token",
                        },
                        "models": {
                            "anthropic/claude-sonnet": {},
                        },
                    },
                },
            })
        );
    }

    #[test]
    fn opencode_command_names_the_instructions_file_in_its_config() {
        let command = agent_command(
            "opencode",
            "anthropic/claude-sonnet",
            "http://127.0.0.1:8080",
            "secret-token",
            GatewayApi::OpenAiChat,
            Some(Path::new("/.sf/sessions/ses_test/instructions.md")),
        )
        .expect("opencode command builds");
        let raw = command
            .env
            .get("OPENCODE_CONFIG_CONTENT")
            .expect("config is set");
        let config: serde_json::Value = serde_json::from_str(raw).expect("config is json");
        assert_eq!(
            config["instructions"],
            serde_json::json!(["/.sf/sessions/ses_test/instructions.md"])
        );
    }

    #[test]
    fn opencode_command_adds_goal_mcp_server_only_when_goal_tools_is_set() {
        let with_tools = agent_command_with_goal_tools(
            "opencode",
            "test/model",
            "http://127.0.0.1:8080/gateway",
            "secret-token",
            GatewayApi::OpenAiChat,
            None,
            true,
        )
        .expect("opencode command builds");
        let raw = with_tools
            .env
            .get("OPENCODE_CONFIG_CONTENT")
            .expect("config is set");
        let config: serde_json::Value = serde_json::from_str(raw).expect("config is json");
        assert_eq!(
            config["mcp"],
            serde_json::json!({
                "servers": {
                    "goal": {
                        "type": "remote",
                        "url": "http://127.0.0.1:8080/gateway/goal/mcp",
                        "oauth": false,
                        "codemode": false,
                        "protocol": "legacy",
                        "timeout": {
                            "startup": 10000,
                            "catalog": 10000,
                        },
                        "headers": {
                            "Authorization": "Bearer secret-token",
                        },
                    },
                },
            })
        );

        let without_tools = agent_command(
            "opencode",
            "test/model",
            "http://127.0.0.1:8080/gateway",
            "secret-token",
            GatewayApi::OpenAiChat,
            None,
        )
        .expect("opencode command builds");
        let raw = without_tools
            .env
            .get("OPENCODE_CONFIG_CONTENT")
            .expect("config is set");
        let config: serde_json::Value = serde_json::from_str(raw).expect("config is json");
        assert!(config.get("mcp").is_none());
    }

    #[test]
    fn opencode_command_adds_memory_mcp_server_only_when_memory_tools_is_set() {
        let with_memory = agent_command_with_tools(
            "opencode",
            "test/model",
            "http://127.0.0.1:8080/gateway",
            "secret-token",
            GatewayApi::OpenAiChat,
            None,
            false,
            true,
        )
        .expect("opencode command builds");
        let raw = with_memory
            .env
            .get("OPENCODE_CONFIG_CONTENT")
            .expect("config is set");
        let config: serde_json::Value = serde_json::from_str(raw).expect("config is json");
        assert_eq!(
            config["mcp"],
            serde_json::json!({
                "servers": {
                    "memory": {
                        "type": "remote",
                        "url": "http://127.0.0.1:8080/gateway/memory/mcp",
                        "oauth": false,
                        "codemode": false,
                        "protocol": "legacy",
                        "timeout": {
                            "startup": 1500,
                            "catalog": 1500,
                        },
                        "headers": {
                            "Authorization": "Bearer secret-token",
                        },
                    },
                },
            })
        );

        let both = agent_command_with_tools(
            "opencode",
            "test/model",
            "http://127.0.0.1:8080/gateway",
            "secret-token",
            GatewayApi::OpenAiChat,
            None,
            true,
            true,
        )
        .expect("opencode command builds");
        let raw = both
            .env
            .get("OPENCODE_CONFIG_CONTENT")
            .expect("config is set");
        let config: serde_json::Value = serde_json::from_str(raw).expect("config is json");
        assert_eq!(
            config["mcp"],
            serde_json::json!({
                "servers": {
                    "goal": {
                        "type": "remote",
                        "url": "http://127.0.0.1:8080/gateway/goal/mcp",
                        "oauth": false,
                        "codemode": false,
                        "protocol": "legacy",
                        "timeout": {
                            "startup": 10000,
                            "catalog": 10000,
                        },
                        "headers": {
                            "Authorization": "Bearer secret-token",
                        },
                    },
                    "memory": {
                        "type": "remote",
                        "url": "http://127.0.0.1:8080/gateway/memory/mcp",
                        "oauth": false,
                        "codemode": false,
                        "protocol": "legacy",
                        "timeout": {
                            "startup": 1500,
                            "catalog": 1500,
                        },
                        "headers": {
                            "Authorization": "Bearer secret-token",
                        },
                    },
                },
            })
        );

        let without = agent_command(
            "opencode",
            "test/model",
            "http://127.0.0.1:8080/gateway",
            "secret-token",
            GatewayApi::OpenAiChat,
            None,
        )
        .expect("opencode command builds");
        let raw = without
            .env
            .get("OPENCODE_CONFIG_CONTENT")
            .expect("config is set");
        let config: serde_json::Value = serde_json::from_str(raw).expect("config is json");
        assert!(config.get("mcp").is_none());
    }

    #[test]
    fn rewrite_gateway_url_replaces_origin_and_keeps_path() {
        assert_eq!(
            rewrite_gateway_url("https://cp.example.com/gateway", "127.0.0.1:7080")
                .expect("rewrite"),
            "http://127.0.0.1:7080/gateway"
        );
        assert_eq!(
            rewrite_gateway_url("https://cp.example.com", "127.0.0.1:7080").expect("rewrite"),
            "http://127.0.0.1:7080/"
        );
        assert_eq!(
            rewrite_gateway_url("https://cp.example.com:8443/gateway", "127.0.0.1:7080")
                .expect("rewrite"),
            "http://127.0.0.1:7080/gateway"
        );
        assert_eq!(
            rewrite_gateway_url("https://cp.example.com/gateway/", "127.0.0.1:7080")
                .expect("rewrite"),
            "http://127.0.0.1:7080/gateway/"
        );
    }

    #[test]
    fn unknown_agent_is_rejected() {
        let error = agent_command(
            "not-an-agent",
            "m",
            "http://gw",
            "tok",
            GatewayApi::OpenAiChat,
            None,
        )
        .expect_err("unknown agent must fail");
        assert!(matches!(error, LaunchError::UnknownAgent(name) if name == "not-an-agent"));
    }
    #[test]
    fn agent_command_disables_git_terminal_prompt() {
        let command = agent_command(
            "opencode",
            "test/model",
            "http://127.0.0.1:8080/gateway",
            "secret-token",
            GatewayApi::OpenAiChat,
            None,
        )
        .expect("opencode command builds");
        assert_eq!(
            command.env.get("GIT_TERMINAL_PROMPT").map(String::as_str),
            Some("0")
        );
    }

    #[test]
    fn agent_command_disables_opencode_model_catalog_fetch() {
        let command = agent_command(
            "opencode",
            "test/model",
            "http://127.0.0.1:8080/gateway",
            "secret-token",
            GatewayApi::OpenAiChat,
            None,
        )
        .expect("opencode command builds");
        assert_eq!(
            command
                .env
                .get("OPENCODE_DISABLE_MODELS_FETCH")
                .map(String::as_str),
            Some("1")
        );
    }
}
