//! ACP protocol v2 (draft) — baseline session lifecycle with async prompts.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;

use agent_client_protocol::v2::{ConnectionTo, Responder, schema};
use agent_client_protocol::{Agent, Client, Error, Result, Stdio};
use tokio::sync::Mutex;

use crate::acp::builtins;
use crate::acp::engine::{expand_slash, make_agent, workdir_from_cwd};
use crate::agent::{Agent as LightAgent, ObserveEvent};
use crate::config::AppConfig;

struct Session {
    agent: Arc<Mutex<LightAgent>>,
    workdir: PathBuf,
    cancel_tx: Mutex<Option<tokio::sync::watch::Sender<bool>>>,
    /// Session-local config view — carried `/model` mutates this, not the
    /// global config other sessions see.
    config: Arc<Mutex<AppConfig>>,
}

struct V2State {
    defaults: AppConfig,
    sessions: Mutex<HashMap<schema::SessionId, Session>>,
    next_id: Mutex<u64>,
}

impl V2State {
    fn new(defaults: AppConfig) -> Self {
        Self {
            defaults,
            sessions: Mutex::new(HashMap::new()),
            next_id: Mutex::new(1),
        }
    }

    async fn create(&self, cwd: PathBuf) -> Result<schema::SessionId> {
        let agent = make_agent(&self.defaults, cwd.clone())
            .map_err(|e| Error::internal_error().data(format!("{e:#}")))?;
        let mut n = self.next_id.lock().await;
        *n += 1;
        let id = schema::SessionId::new(format!("lightrs-v2-{n}"));
        self.sessions.lock().await.insert(
            id.clone(),
            Session {
                agent: Arc::new(Mutex::new(agent)),
                workdir: cwd,
                cancel_tx: Mutex::new(None),
                config: Arc::new(Mutex::new(self.defaults.clone())),
            },
        );
        Ok(id)
    }
}

fn send_update(
    connection: &ConnectionTo<Client>,
    session_id: &schema::SessionId,
    update: schema::SessionUpdate,
) -> Result<()> {
    connection.send_notification(schema::UpdateSessionNotification::new(
        session_id.clone(),
        update,
    ))
}

/// ACP `usage_update` is context-window state. Emit the post-turn estimate
/// when the model has a known window; unknown models omit it rather than
/// inventing a size.
async fn send_usage_update(
    connection: &ConnectionTo<Client>,
    session_id: &schema::SessionId,
    agent: &Arc<Mutex<LightAgent>>,
) {
    let mut guard = agent.lock().await;
    guard.refresh_context_estimate();
    let Some(window) = crate::config::model_context_window(guard.context_window_model()) else {
        return;
    };
    let _ = send_update(
        connection,
        session_id,
        schema::SessionUpdate::UsageUpdate(schema::UsageUpdate::new(
            u64::from(guard.estimated_context_tokens),
            u64::from(window),
        )),
    );
}

pub async fn serve(cfg: AppConfig) -> Result<()> {
    let state = Arc::new(V2State::new(cfg));

    Agent
        .v2()
        .name("lightrs")
        .on_receive_request(
            async |request: schema::InitializeRequest, responder, _cx| {
                responder.respond(
                    schema::InitializeResponse::new(
                        request.protocol_version,
                        schema::Implementation::new("lightrs", env!("CARGO_PKG_VERSION")),
                    )
                    .capabilities(
                        schema::AgentCapabilities::new()
                            .session(schema::SessionCapabilities::new()),
                    ),
                )
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            {
                let state = Arc::clone(&state);
                async move |request: schema::NewSessionRequest,
                            responder: Responder<schema::NewSessionResponse>,
                            connection: ConnectionTo<Client>| {
                    let cwd = workdir_from_cwd(&request.cwd);
                    let session_id = match state.create(cwd.clone()).await {
                        Ok(id) => id,
                        Err(e) => return responder.respond_with_error(e),
                    };
                    responder.respond(schema::NewSessionResponse::new(session_id.clone()))?;
                    // Project/user-global commands plus carried built-ins —
                    // same surface as v1 (see acp/builtins.rs). Built-ins
                    // shadow same-name project files, matching the TUI.
                    let builtin_names: std::collections::HashSet<&str> =
                        builtins::BUILTINS.iter().map(|b| b.name).collect();
                    let mut commands: Vec<_> = crate::commands::load(&cwd)
                        .into_iter()
                        .filter(|d| !builtin_names.contains(d.name.as_str()))
                        .map(|d| {
                            let desc = if d.description.is_empty() {
                                d.name.clone()
                            } else {
                                d.description
                            };
                            schema::AvailableCommand::Command(schema::Command::new(d.name, desc))
                        })
                        .collect();
                    commands.extend(builtins::BUILTINS.iter().map(|b| {
                        schema::AvailableCommand::Command(schema::Command::new(
                            b.name,
                            b.description,
                        ))
                    }));
                    if !commands.is_empty() {
                        let _ = send_update(
                            &connection,
                            &session_id,
                            schema::SessionUpdate::AvailableCommandsUpdate(
                                schema::AvailableCommandsUpdate::new(commands),
                            ),
                        );
                    }
                    let agent = {
                        let sessions = state.sessions.lock().await;
                        sessions.get(&session_id).map(|s| Arc::clone(&s.agent))
                    };
                    if let Some(agent) = agent {
                        send_usage_update(&connection, &session_id, &agent).await;
                    }
                    send_update(
                        &connection,
                        &session_id,
                        schema::SessionUpdate::StateUpdate(schema::StateUpdate::Idle(
                            schema::IdleStateUpdate::new(),
                        )),
                    )
                }
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            {
                let state = Arc::clone(&state);
                async move |request: schema::PromptRequest,
                            responder: Responder<schema::PromptResponse>,
                            connection: ConnectionTo<Client>| {
                    let prompt: String = request
                        .prompt
                        .iter()
                        .filter_map(|b| match b {
                            schema::ContentBlock::Text(t) => Some(t.text.as_str()),
                            _ => None,
                        })
                        .collect::<Vec<_>>()
                        .join("\n");
                    if prompt.is_empty() {
                        return responder.respond_with_error(Error::invalid_params().data(
                            "prompt must include text content",
                        ));
                    }

                    let session_id = request.session_id.clone();
                    let user_message_id = schema::MessageId::new("user-1");
                    responder.respond(schema::PromptResponse::new(user_message_id))?;

                    let task_conn = connection.clone();
                    connection.spawn({
                        let state = Arc::clone(&state);
                        async move {
                            let _ = send_update(
                                &task_conn,
                                &session_id,
                                schema::SessionUpdate::StateUpdate(schema::StateUpdate::Running(
                                    schema::RunningStateUpdate::new(),
                                )),
                            );

                            let session = {
                                let sessions = state.sessions.lock().await;
                                sessions.get(&session_id).map(|s| {
                                    (
                                        Arc::clone(&s.agent),
                                        s.workdir.clone(),
                                        Arc::clone(&s.config),
                                    )
                                })
                            };
                            let Some((agent, workdir, config)) = session else {
                                return Ok(());
                            };
                            let message_id = schema::MessageId::new("agent-1");

                            // Carried built-ins run against agent state only —
                            // no model turn: reply as one chunk and end the
                            // round early (the tail below stays turn-only).
                            if let Some((cmd, args)) = builtins::dispatch(&prompt) {
                                match builtins::run(
                                    cmd,
                                    &args,
                                    builtins::Ctx {
                                        agent: &agent,
                                        workdir: &workdir,
                                        cfg: &config,
                                    },
                                )
                                .await
                                {
                                    Ok(text) => {
                                        let _ = send_update(
                                            &task_conn,
                                            &session_id,
                                            schema::SessionUpdate::AgentMessageChunk(
                                                schema::ContentChunk::new(
                                                    text.into(),
                                                    message_id.clone(),
                                                ),
                                            ),
                                        );
                                        let guard = agent.lock().await;
                                        let _ = crate::session::save(&guard, &workdir);
                                        drop(guard);
                                        send_usage_update(&task_conn, &session_id, &agent).await;
                                        let _ = send_update(
                                            &task_conn,
                                            &session_id,
                                            schema::SessionUpdate::StateUpdate(
                                                schema::StateUpdate::Idle(
                                                    schema::IdleStateUpdate::new()
                                                        .stop_reason(schema::StopReason::EndTurn),
                                                ),
                                            ),
                                        );
                                    }
                                    Err(error) => {
                                        // v1-tail parity: error chunk + Idle(Error).
                                        let msg = format!("{error:#}");
                                        let _ = send_update(
                                            &task_conn,
                                            &session_id,
                                            schema::SessionUpdate::AgentMessageChunk(
                                                schema::ContentChunk::new(
                                                    format!("error: {msg}").into(),
                                                    message_id.clone(),
                                                ),
                                            ),
                                        );
                                        let _ = send_update(
                                            &task_conn,
                                            &session_id,
                                            schema::SessionUpdate::StateUpdate(
                                                schema::StateUpdate::Idle(
                                                    schema::IdleStateUpdate::new().stop_reason(
                                                        schema::StopReason::Error(
                                                            schema::ErrorStopReason::new().error(
                                                                schema::Error::internal_error()
                                                                    .data(serde_json::json!(msg)),
                                                            ),
                                                        ),
                                                    ),
                                                ),
                                            ),
                                        );
                                    }
                                }
                                return Ok(());
                            }
                            let prompt = expand_slash(&prompt, &workdir);
                            let (cancel_tx, cancel_rx) =
                                tokio::sync::watch::channel(false);
                            {
                                let sessions = state.sessions.lock().await;
                                if let Some(s) = sessions.get(&session_id) {
                                    *s.cancel_tx.lock().await = Some(cancel_tx);
                                }
                            }

                            let think_id = schema::MessageId::new("think-1");
                            let mut tool_index = 0u64;
                            let tool_update =
                                |u: schema::SessionUpdate| -> agent_client_protocol::Result<()> {
                                    send_update(&task_conn, &session_id, u)
                                };
                            let usage_agent = Arc::clone(&agent);
                            let result = LightAgent::run_user_turn_shared(
                                agent,
                                prompt,
                                |ev| {
                                    let update = match ev {
                                        ObserveEvent::ModelWait => return,
                                        ObserveEvent::AssistantDelta { text } => {
                                            schema::SessionUpdate::AgentMessageChunk(
                                                schema::ContentChunk::new(
                                                    text.to_string().into(),
                                                    message_id.clone(),
                                                ),
                                            )
                                        }
                                        ObserveEvent::ThinkingDelta { text } => {
                                            schema::SessionUpdate::AgentThoughtChunk(
                                                schema::ContentChunk::new(
                                                    text.to_string().into(),
                                                    think_id.clone(),
                                                ),
                                            )
                                        }
                                        ObserveEvent::ToolStart { name, arguments } => {
                                            tool_index += 1;
                                            let title = format!(
                                                "{name} {}",
                                                crate::acp::engine::truncate(arguments, 96)
                                            );
                                            schema::SessionUpdate::ToolCallUpdate(
                                                schema::ToolCallUpdate::new(format!(
                                                    "lightrs-tool-{tool_index}"
                                                ))
                                                .name(name)
                                                .title(title)
                                                .status(schema::ToolCallStatus::InProgress),
                                            )
                                        }
                                        ObserveEvent::ToolEnd { body } => {
                                            let status =
                                                if body.starts_with("error") {
                                                    schema::ToolCallStatus::Failed
                                                } else {
                                                    schema::ToolCallStatus::Completed
                                                };
                                            schema::SessionUpdate::ToolCallUpdate(
                                                schema::ToolCallUpdate::new(format!(
                                                    "lightrs-tool-{tool_index}"
                                                ))
                                                .status(status)
                                                .title(format!(
                                                    "tool result: {}",
                                                    crate::acp::engine::truncate(body, 2000)
                                                )),
                                            )
                                        }
                                    };
                                    let _ = tool_update(update);
                                    // Same as v1: a `todo_write` call IS the
                                    // plan — emit a native plan update after
                                    // the tool call so the list panel tracks.
                                    if let ObserveEvent::ToolStart {
                                        name: "todo_write",
                                        arguments,
                                    } = ev
                                        && let Some(items) =
                                            crate::acp::engine::todo_items(arguments)
                                    {
                                        let entries = items
                                            .iter()
                                            .map(|it| {
                                                schema::PlanEntry::new(
                                                    it.content.clone(),
                                                    schema::PlanEntryPriority::Medium,
                                                    match it.status.as_str() {
                                                        "in_progress" => {
                                                            schema::PlanEntryStatus::InProgress
                                                        }
                                                        "completed" => {
                                                            schema::PlanEntryStatus::Completed
                                                        }
                                                        _ => schema::PlanEntryStatus::Pending,
                                                    },
                                                )
                                            })
                                            .collect();
                                        let _ = tool_update(schema::SessionUpdate::PlanUpdate(
                                            schema::PlanUpdate::new(
                                                schema::PlanUpdateContent::items(
                                                    "lightrs-todo",
                                                    entries,
                                                ),
                                            ),
                                        ));
                                    }
                                },
                                cancel_rx,
                                None,
                                None,
                            )
                            .await;

                            {
                                let sessions = state.sessions.lock().await;
                                if let Some(s) = sessions.get(&session_id) {
                                    *s.cancel_tx.lock().await = None;
                                }
                            }
                            send_usage_update(&task_conn, &session_id, &usage_agent).await;
                            // Deltas (live or the post-hoc emit on the
                            // non-stream path) already delivered the reply —
                            // the tail only reports how the turn ended.
                            let stop = match result {
                                Ok(_) => schema::StopReason::EndTurn,
                                Err(e) if crate::provider::is_interrupted(&e) => {
                                    schema::StopReason::Cancelled
                                }
                                Err(e) => {
                                    let msg = format!("{e:#}");
                                    let _ = send_update(
                                        &task_conn,
                                        &session_id,
                                        schema::SessionUpdate::AgentMessageChunk(
                                            schema::ContentChunk::new(
                                                format!("error: {msg}").into(),
                                                message_id.clone(),
                                            ),
                                        ),
                                    );
                                    schema::StopReason::Error(
                                        schema::ErrorStopReason::new().error(
                                            schema::Error::internal_error()
                                                .data(serde_json::json!(msg)),
                                        ),
                                    )
                                }
                            };
                            let _ = send_update(
                                &task_conn,
                                &session_id,
                                schema::SessionUpdate::StateUpdate(schema::StateUpdate::Idle(
                                    schema::IdleStateUpdate::new().stop_reason(stop),
                                )),
                            );
                            Ok(())
                        }
                    })?;
                    Ok(())
                }
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_notification(
            {
                let state = Arc::clone(&state);
                async move |notification: schema::CancelSessionNotification, _cx| {
                    let sessions = state.sessions.lock().await;
                    if let Some(s) = sessions.get(&notification.session_id)
                        && let Some(tx) = s.cancel_tx.lock().await.as_ref() {
                            let _ = tx.send(true);
                        }
                    Ok(())
                }
            },
            agent_client_protocol::on_receive_notification!(),
        )
        .connect_to(Stdio::new())
        .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{AppConfig, Provider};

    fn cfg() -> AppConfig {
        AppConfig {
            provider: Provider::Glm,
            model: "m".into(),
            base_url: "http://127.0.0.1:9".into(),
            api_key: "k".into(),
            workdir: std::env::temp_dir(),
            ..AppConfig::test()
        }
    }

    #[tokio::test]
    async fn create_allocates_distinct_sessions() {
        let state = V2State::new(cfg());
        let dir = std::env::temp_dir();

        let id1 = state.create(dir.clone()).await.unwrap();
        let id2 = state.create(dir).await.unwrap();
        assert_ne!(id1, id2);
        assert_eq!(state.sessions.lock().await.len(), 2);
    }
}