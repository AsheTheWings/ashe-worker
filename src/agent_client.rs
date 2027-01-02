//! Thin desktop agent WebSocket client.
//!
//! Connects to `<server>/v1/agent/ws` with bearer authentication, announces
//! discovered `cua-driver` MCP tools in `worker.hello`, executes inbound
//! `tool.call` frames through `cua_mcp`, forwards `pill.state` updates to the
//! UI, and sends `task.cancel` immediately when signaled.

use crate::config::AppConfig;
use crate::cua_mcp::{CuaMcpProcess, ToolContent, ToolDescriptor};
use crate::logger;
use crate::voice_rtc::VoiceSession;
use anyhow::{Context, Result, bail};
use futures_util::{SinkExt, StreamExt};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::future::Future;
use std::pin::Pin;
use std::sync::mpsc::{self, Receiver, Sender};
use std::time::Duration;
use tokio::sync::mpsc as tokio_mpsc;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::http::HeaderValue;

const AGENT_WS_PATH: &str = "/v1/agent/ws";
const INITIAL_BACKOFF: Duration = Duration::from_secs(1);
const MAX_BACKOFF: Duration = Duration::from_secs(30);
#[cfg(windows)]
const DEFAULT_CUA_SOCKET: &str = r"\\.\pipe\cua-driver";

/// Overlay pill states driven by the server.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PillState {
    #[default]
    Idle,
    Listening,
    Thinking,
    Acting,
    Speaking,
    Aborted,
    Error,
}

impl PillState {
    pub fn is_visible(self) -> bool {
        !matches!(self, Self::Idle)
    }

    pub fn is_active(self) -> bool {
        matches!(
            self,
            Self::Listening | Self::Thinking | Self::Acting | Self::Speaking
        )
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Idle => "",
            Self::Listening => "listening",
            Self::Thinking => "thinking",
            Self::Acting => "acting",
            Self::Speaking => "speaking",
            Self::Aborted => "aborted",
            Self::Error => "error",
        }
    }
}

/// Commands sent from the UI to the agent worker thread.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AgentCommand {
    Cancel,
    RunTask { text: String },
    ToggleVoice,
    Shutdown,
}

/// Events delivered from the agent worker thread to the UI.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AgentEvent {
    Connected,
    Disconnected,
    PillChanged(PillState),
}

/// Outbound WebSocket frames from the desktop worker to the server.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type")]
pub enum ClientFrame {
    #[serde(rename = "worker.hello")]
    WorkerHello {
        #[serde(rename = "workerId")]
        worker_id: String,
        tools: Vec<ToolDescriptor>,
    },
    #[serde(rename = "tool.result")]
    ToolResult {
        #[serde(rename = "callId")]
        call_id: String,
        ok: bool,
        content: Vec<ToolContent>,
        #[serde(skip_serializing_if = "Option::is_none")]
        error: Option<String>,
    },
    #[serde(rename = "task.run")]
    TaskRun {
        #[serde(rename = "taskId")]
        task_id: String,
        goal: String,
    },
    #[serde(rename = "task.cancel")]
    TaskCancel {
        #[serde(rename = "taskId", skip_serializing_if = "Option::is_none")]
        task_id: Option<String>,
    },
    #[serde(rename = "voice.start")]
    VoiceStart {
        #[serde(rename = "sdpOffer")]
        sdp_offer: String,
    },
    #[serde(rename = "voice.stop")]
    VoiceStop {
        #[serde(rename = "callId", skip_serializing_if = "Option::is_none")]
        call_id: Option<String>,
    },
}

/// Terminal status reported in `task.done`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TaskDoneStatus {
    Completed,
    Aborted,
    Failed,
}

/// Inbound WebSocket frames from the server to the desktop worker.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type")]
pub enum ServerFrame {
    #[serde(rename = "worker.ack")]
    WorkerAck {
        #[serde(rename = "sessionId")]
        session_id: String,
    },
    #[serde(rename = "pill.state")]
    PillState {
        state: PillState,
        #[serde(default)]
        label: Option<String>,
    },
    #[serde(rename = "tool.call")]
    ToolCall {
        #[serde(rename = "callId")]
        call_id: String,
        name: String,
        #[serde(default)]
        arguments: Value,
    },
    #[serde(rename = "voice.answer")]
    VoiceAnswer {
        #[serde(rename = "callId")]
        call_id: String,
        #[serde(rename = "sdpAnswer")]
        sdp_answer: String,
    },
    #[serde(rename = "task.done")]
    TaskDone {
        #[serde(rename = "taskId")]
        task_id: String,
        status: TaskDoneStatus,
        #[serde(default)]
        summary: Option<String>,
        #[serde(default)]
        error: Option<String>,
    },
    #[serde(rename = "error")]
    Error { code: String, message: String },
}

type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

trait VoiceSessionControl: Send {
    fn sdp_offer(&self) -> &str;
    fn apply_answer<'a>(&'a mut self, sdp_answer: &'a str) -> BoxFuture<'a, Result<()>>;
    fn stop<'a>(&'a mut self) -> BoxFuture<'a, ()>;
}

impl VoiceSessionControl for VoiceSession {
    fn sdp_offer(&self) -> &str {
        VoiceSession::sdp_offer(self)
    }

    fn apply_answer<'a>(&'a mut self, sdp_answer: &'a str) -> BoxFuture<'a, Result<()>> {
        Box::pin(VoiceSession::apply_answer(self, sdp_answer))
    }

    fn stop<'a>(&'a mut self) -> BoxFuture<'a, ()> {
        Box::pin(VoiceSession::stop(self))
    }
}

trait VoiceFactory: Send + Sync {
    fn start(&self) -> BoxFuture<'_, Result<Box<dyn VoiceSessionControl>>>;
}

struct RealVoiceFactory;

impl VoiceFactory for RealVoiceFactory {
    fn start(&self) -> BoxFuture<'_, Result<Box<dyn VoiceSessionControl>>> {
        Box::pin(async {
            let session = VoiceSession::start().await?;
            Ok(Box::new(session) as Box<dyn VoiceSessionControl>)
        })
    }
}

enum VoiceState {
    Idle,
    Starting {
        session: Box<dyn VoiceSessionControl>,
    },
    Active {
        call_id: String,
        session: Box<dyn VoiceSessionControl>,
    },
}

impl VoiceState {
    fn is_running(&self) -> bool {
        !matches!(self, Self::Idle)
    }

    async fn stop_and_take_call_id(&mut self) -> Option<String> {
        match std::mem::replace(self, Self::Idle) {
            Self::Idle => None,
            Self::Starting { mut session } => {
                session.stop().await;
                None
            }
            Self::Active {
                call_id,
                mut session,
            } => {
                session.stop().await;
                Some(call_id)
            }
        }
    }
}

/// Derive the WebSocket URL from `ASHE_WORKER_SERVER_URL`.
pub fn websocket_url(server_url: &str) -> Result<String> {
    let trimmed = server_url.trim().trim_end_matches('/');
    let rest = if let Some(rest) = trimmed.strip_prefix("https://") {
        format!("wss://{rest}")
    } else if let Some(rest) = trimmed.strip_prefix("http://") {
        format!("ws://{rest}")
    } else {
        bail!("server URL must use http:// or https://");
    };
    Ok(format!("{rest}{AGENT_WS_PATH}"))
}

fn next_backoff(current: Duration) -> Duration {
    current.saturating_mul(2).min(MAX_BACKOFF)
}

fn default_worker_id() -> String {
    std::env::var("COMPUTERNAME")
        .or_else(|_| std::env::var("HOSTNAME"))
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "ashe-worker".to_string())
}

fn next_task_id() -> String {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    format!("task-{nanos}")
}

fn command_to_frame(command: &AgentCommand) -> Option<ClientFrame> {
    match command {
        AgentCommand::Cancel => Some(ClientFrame::TaskCancel { task_id: None }),
        AgentCommand::RunTask { text } => Some(ClientFrame::TaskRun {
            task_id: next_task_id(),
            goal: text.clone(),
        }),
        AgentCommand::ToggleVoice | AgentCommand::Shutdown => None,
    }
}

/// Handle to the background agent WebSocket client thread.
pub struct AgentHandle {
    commands: Option<tokio_mpsc::UnboundedSender<AgentCommand>>,
    events: Receiver<AgentEvent>,
}

impl AgentHandle {
    pub fn spawn(config: AppConfig) -> Self {
        let (event_tx, events) = mpsc::channel();
        if !config.agent_enabled {
            return Self {
                commands: None,
                events,
            };
        }
        let (command_tx, command_rx) = tokio_mpsc::unbounded_channel();
        std::thread::spawn(move || run(config, command_rx, event_tx));
        Self {
            commands: Some(command_tx),
            events,
        }
    }

    pub fn cancel(&self) {
        self.send_command(AgentCommand::Cancel);
    }

    pub fn send_command(&self, command: AgentCommand) {
        if let Some(tx) = &self.commands {
            let _ = tx.send(command);
        }
    }

    pub fn drain_events(&self) -> Vec<AgentEvent> {
        let mut drained = Vec::new();
        while let Ok(event) = self.events.try_recv() {
            drained.push(event);
        }
        drained
    }
}

impl Drop for AgentHandle {
    fn drop(&mut self) {
        if let Some(tx) = self.commands.take() {
            let _ = tx.send(AgentCommand::Shutdown);
        }
    }
}

fn run(
    config: AppConfig,
    mut command_rx: tokio_mpsc::UnboundedReceiver<AgentCommand>,
    event_tx: Sender<AgentEvent>,
) {
    let runtime = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(_) => {
            logger::info("Agent client failed to build runtime");
            return;
        }
    };
    let ws_url = match websocket_url(&config.server_url) {
        Ok(url) => url,
        Err(_) => {
            logger::info("Agent client failed: invalid server URL");
            return;
        }
    };
    runtime.block_on(async move {
        let mut backoff = INITIAL_BACKOFF;
        loop {
            let connected = run_session(&config, &ws_url, &mut command_rx, &event_tx).await;
            match connected {
                SessionExit::Shutdown => return,
                SessionExit::Disconnected { was_connected } => {
                    if was_connected {
                        let _ = event_tx.send(AgentEvent::Disconnected);
                        let _ = event_tx.send(AgentEvent::PillChanged(PillState::Idle));
                        backoff = INITIAL_BACKOFF;
                    }
                    let sleep = tokio::time::sleep(backoff);
                    tokio::pin!(sleep);
                    loop {
                        tokio::select! {
                            () = &mut sleep => {
                                backoff = next_backoff(backoff);
                                break;
                            }
                            command = command_rx.recv() => {
                                if matches!(command, None | Some(AgentCommand::Shutdown)) {
                                    return;
                                }
                            }
                        }
                    }
                }
            }
        }
    });
}

enum SessionExit {
    Shutdown,
    Disconnected { was_connected: bool },
}

struct ToolRequest {
    call_id: String,
    name: String,
    arguments: serde_json::Value,
}

async fn run_session(
    config: &AppConfig,
    ws_url: &str,
    command_rx: &mut tokio_mpsc::UnboundedReceiver<AgentCommand>,
    event_tx: &Sender<AgentEvent>,
) -> SessionExit {
    let mut request = match ws_url.into_client_request() {
        Ok(request) => request,
        Err(_) => {
            logger::info("Agent client failed to build WebSocket request");
            return SessionExit::Disconnected {
                was_connected: false,
            };
        }
    };
    let auth_value = match HeaderValue::from_str(&format!("Bearer {}", config.server_token)) {
        Ok(value) => value,
        Err(_) => {
            logger::info("Agent client failed: invalid server token header");
            return SessionExit::Shutdown;
        }
    };
    request.headers_mut().insert("authorization", auth_value);

    let socket = match tokio_tungstenite::connect_async(request).await {
        Ok((stream, _)) => stream,
        Err(_) => {
            logger::info("Agent client connection failed");
            return SessionExit::Disconnected {
                was_connected: false,
            };
        }
    };
    let (mut writer, mut reader) = socket.split();
    let _ = event_tx.send(AgentEvent::Connected);
    logger::info("Agent client connected");

    #[cfg(windows)]
    let socket_hint = Some(DEFAULT_CUA_SOCKET);
    #[cfg(not(windows))]
    let socket_hint = None;

    let mut mcp = match CuaMcpProcess::spawn(&config.cua_driver_cmd, socket_hint).await {
        Ok(process) => Some(process),
        Err(_) => {
            logger::info("CUA MCP bridge unavailable; connecting without tools");
            None
        }
    };
    let tools = if let Some(process) = mcp.as_mut() {
        process.list_tools().await.unwrap_or_default()
    } else {
        Vec::new()
    };
    let worker_id = default_worker_id();
    if send_frame(&mut writer, &ClientFrame::WorkerHello { worker_id, tools })
        .await
        .is_err()
    {
        return SessionExit::Disconnected {
            was_connected: true,
        };
    }

    let (tool_tx, mut tool_rx) = tokio_mpsc::unbounded_channel::<ToolRequest>();
    let (result_tx, mut result_rx) = tokio_mpsc::unbounded_channel::<ClientFrame>();
    let mcp_worker = tokio::spawn(async move {
        while let Some(request) = tool_rx.recv().await {
            let result = execute_tool_call(&mut mcp, request).await;
            if result_tx.send(result).is_err() {
                break;
            }
        }
    });

    let exit = run_session_loop(
        &mut reader,
        &mut writer,
        command_rx,
        &tool_tx,
        &mut result_rx,
        event_tx,
        &RealVoiceFactory,
    )
    .await;
    drop(tool_tx);
    mcp_worker.abort();
    exit
}

async fn run_session_loop<R, W>(
    reader: &mut R,
    writer: &mut W,
    command_rx: &mut tokio_mpsc::UnboundedReceiver<AgentCommand>,
    tool_tx: &tokio_mpsc::UnboundedSender<ToolRequest>,
    result_rx: &mut tokio_mpsc::UnboundedReceiver<ClientFrame>,
    event_tx: &Sender<AgentEvent>,
    voice_factory: &dyn VoiceFactory,
) -> SessionExit
where
    R: StreamExt<Item = Result<Message, tokio_tungstenite::tungstenite::Error>> + Unpin,
    W: SinkExt<Message> + Unpin,
    W::Error: std::error::Error + Send + Sync + 'static,
{
    let mut voice_state = VoiceState::Idle;
    let exit = loop {
        tokio::select! {
            command = command_rx.recv() => {
                let Some(command) = command else {
                    break SessionExit::Shutdown;
                };
                match command {
                    AgentCommand::Shutdown => {
                        let _ = voice_state.stop_and_take_call_id().await;
                        let _ = writer.close().await;
                        break SessionExit::Shutdown;
                    }
                    AgentCommand::ToggleVoice => {
                        if voice_state.is_running() {
                            let call_id = voice_state.stop_and_take_call_id().await;
                            if send_frame(writer, &ClientFrame::VoiceStop { call_id })
                                .await
                                .is_err()
                            {
                                break SessionExit::Disconnected { was_connected: true };
                            }
                        } else if !start_voice(writer, voice_factory, event_tx, &mut voice_state).await {
                            break SessionExit::Disconnected { was_connected: true };
                        }
                    }
                    AgentCommand::Cancel => {
                        if voice_state.is_running() {
                            let call_id = voice_state.stop_and_take_call_id().await;
                            if send_frame(writer, &ClientFrame::VoiceStop { call_id })
                                .await
                                .is_err()
                            {
                                break SessionExit::Disconnected { was_connected: true };
                            }
                        }
                        if let Some(frame) = command_to_frame(&command)
                            && send_frame(writer, &frame).await.is_err()
                        {
                            break SessionExit::Disconnected { was_connected: true };
                        }
                    }
                    other => {
                        if let Some(frame) = command_to_frame(&other)
                            && send_frame(writer, &frame).await.is_err()
                        {
                            break SessionExit::Disconnected { was_connected: true };
                        }
                    }
                }
            }
            tool_result = result_rx.recv() => {
                if let Some(frame) = tool_result
                    && send_frame(writer, &frame).await.is_err()
                {
                    break SessionExit::Disconnected { was_connected: true };
                }
            }
            incoming = reader.next() => {
                let Some(Ok(message)) = incoming else {
                    break SessionExit::Disconnected { was_connected: true };
                };
                match message {
                    Message::Text(text) => {
                        let frame = match serde_json::from_str::<ServerFrame>(&text) {
                            Ok(frame) => frame,
                            Err(_) => {
                                logger::info("Agent client ignored malformed server frame");
                                continue;
                            }
                        };
                        if !handle_server_frame(
                            frame,
                            writer,
                            tool_tx,
                            event_tx,
                            &mut voice_state,
                        )
                        .await
                        {
                            break SessionExit::Disconnected { was_connected: true };
                        }
                    }
                    Message::Close(_) => {
                        break SessionExit::Disconnected { was_connected: true };
                    }
                    _ => {}
                }
            }
        }
    };
    let _ = voice_state.stop_and_take_call_id().await;
    exit
}

async fn start_voice<W>(
    writer: &mut W,
    voice_factory: &dyn VoiceFactory,
    event_tx: &Sender<AgentEvent>,
    voice_state: &mut VoiceState,
) -> bool
where
    W: SinkExt<Message> + Unpin,
    W::Error: std::error::Error + Send + Sync + 'static,
{
    let session = match voice_factory.start().await {
        Ok(session) => session,
        Err(_) => {
            logger::info("Agent client failed to start voice session");
            let _ = event_tx.send(AgentEvent::PillChanged(PillState::Error));
            return true;
        }
    };
    let sdp_offer = session.sdp_offer().to_string();
    *voice_state = VoiceState::Starting { session };
    if send_frame(writer, &ClientFrame::VoiceStart { sdp_offer })
        .await
        .is_err()
    {
        let _ = voice_state.stop_and_take_call_id().await;
        return false;
    }
    true
}

fn should_stop_voice_on_error(code: &str, voice_state: &VoiceState) -> bool {
    match code {
        "voice_bootstrap_failed" | "voice_sideband_error" => voice_state.is_running(),
        "voice_not_configured" | "invalid_frame" => {
            matches!(voice_state, VoiceState::Starting { .. })
        }
        _ => false,
    }
}

async fn handle_server_frame<W>(
    frame: ServerFrame,
    writer: &mut W,
    tool_tx: &tokio_mpsc::UnboundedSender<ToolRequest>,
    event_tx: &Sender<AgentEvent>,
    voice_state: &mut VoiceState,
) -> bool
where
    W: SinkExt<Message> + Unpin,
    W::Error: std::error::Error + Send + Sync + 'static,
{
    match frame {
        ServerFrame::WorkerAck { .. } => {
            logger::info("Agent client worker acknowledged");
        }
        ServerFrame::PillState { state, .. } => {
            let _ = event_tx.send(AgentEvent::PillChanged(state));
        }
        ServerFrame::VoiceAnswer {
            call_id,
            sdp_answer,
        } => {
            let previous = std::mem::replace(voice_state, VoiceState::Idle);
            match previous {
                VoiceState::Starting { mut session } => {
                    match session.apply_answer(&sdp_answer).await {
                        Ok(()) => {
                            *voice_state = VoiceState::Active { call_id, session };
                        }
                        Err(_) => {
                            logger::info("Agent client failed to apply voice answer");
                            session.stop().await;
                            let _ = event_tx.send(AgentEvent::PillChanged(PillState::Error));
                        }
                    }
                }
                other => {
                    logger::info("Agent voice answer ignored; session not starting");
                    *voice_state = other;
                }
            }
        }
        ServerFrame::TaskDone { status, .. } => match status {
            TaskDoneStatus::Completed => logger::info("Agent client task completed"),
            TaskDoneStatus::Aborted => logger::info("Agent client task aborted"),
            TaskDoneStatus::Failed => {
                logger::info("Agent client task failed");
                let _ = event_tx.send(AgentEvent::PillChanged(PillState::Error));
            }
        },
        ServerFrame::Error { code, .. } => {
            logger::info("Agent client received server error");
            if should_stop_voice_on_error(&code, voice_state) {
                let call_id = voice_state.stop_and_take_call_id().await;
                if let Some(call_id) = call_id
                    && send_frame(
                        writer,
                        &ClientFrame::VoiceStop {
                            call_id: Some(call_id),
                        },
                    )
                    .await
                    .is_err()
                {
                    return false;
                }
                let _ = event_tx.send(AgentEvent::PillChanged(PillState::Error));
            } else if matches!(
                code.as_str(),
                "voice_bootstrap_failed"
                    | "voice_sideband_error"
                    | "voice_not_configured"
                    | "invalid_frame"
                    | "invalid_json"
            ) {
                let _ = event_tx.send(AgentEvent::PillChanged(PillState::Error));
            }
        }
        ServerFrame::ToolCall {
            call_id,
            name,
            arguments,
        } => {
            let _ = tool_tx.send(ToolRequest {
                call_id,
                name,
                arguments,
            });
        }
    }
    true
}

async fn execute_tool_call(mcp: &mut Option<CuaMcpProcess>, request: ToolRequest) -> ClientFrame {
    let (content, is_error) = match mcp.as_mut() {
        Some(process) => match process.call_tool(&request.name, request.arguments).await {
            Ok(output) => (output.content, output.is_error),
            Err(err) => (
                vec![ToolContent::Text {
                    text: format!("tool execution failed: {err}"),
                }],
                true,
            ),
        },
        None => (
            vec![ToolContent::Text {
                text: "cua-driver MCP bridge is unavailable".to_string(),
            }],
            true,
        ),
    };
    let error = if is_error {
        content.iter().find_map(|part| match part {
            ToolContent::Text { text } => Some(text.clone()),
            ToolContent::Image { .. } => None,
        })
    } else {
        None
    };
    ClientFrame::ToolResult {
        call_id: request.call_id,
        ok: !is_error,
        content,
        error,
    }
}

async fn send_frame<S>(writer: &mut S, frame: &ClientFrame) -> Result<()>
where
    S: SinkExt<Message> + Unpin,
    S::Error: std::error::Error + Send + Sync + 'static,
{
    let json = serde_json::to_string(frame).context("failed to serialize agent frame")?;
    writer
        .send(Message::Text(json.into()))
        .await
        .map_err(|err| anyhow::anyhow!("failed to send agent frame: {err}"))
}

#[cfg(test)]
mod unit {
    use super::{
        AgentCommand, ClientFrame, MAX_BACKOFF, PillState, ServerFrame, TaskDoneStatus,
        command_to_frame, next_backoff, websocket_url,
    };
    use crate::cua_mcp::{ToolContent, ToolDescriptor};
    use serde_json::json;
    use std::time::Duration;

    #[test]
    fn derives_websocket_url_from_http_and_https_origins() {
        assert_eq!(
            websocket_url("http://127.0.0.1:8087").unwrap(),
            "ws://127.0.0.1:8087/v1/agent/ws"
        );
        assert_eq!(
            websocket_url("https://agent.example/").unwrap(),
            "wss://agent.example/v1/agent/ws"
        );
        assert!(websocket_url("ftp://agent.example").is_err());
    }

    #[test]
    fn backoff_doubles_and_caps_at_thirty_seconds() {
        assert_eq!(next_backoff(Duration::from_secs(1)), Duration::from_secs(2));
        assert_eq!(next_backoff(Duration::from_secs(20)), MAX_BACKOFF);
        assert_eq!(next_backoff(MAX_BACKOFF), MAX_BACKOFF);
    }

    #[test]
    fn protocol_frames_round_trip_with_expected_type_tags() {
        let hello = ClientFrame::WorkerHello {
            worker_id: "desktop-1".to_string(),
            tools: vec![ToolDescriptor {
                name: "click".to_string(),
                description: "Click element".to_string(),
                input_schema: json!({"type": "object"}),
            }],
        };
        let hello_json = serde_json::to_value(&hello).unwrap();
        assert_eq!(hello_json["type"], "worker.hello");
        assert_eq!(hello_json["workerId"], "desktop-1");
        assert!(hello_json.get("worker_id").is_none());

        let result = ClientFrame::ToolResult {
            call_id: "c1".to_string(),
            ok: true,
            content: vec![
                ToolContent::Text {
                    text: "ok".to_string(),
                },
                ToolContent::Image {
                    mime_type: "image/png".to_string(),
                    data: "AAAA".to_string(),
                },
            ],
            error: None,
        };
        let result_json = serde_json::to_value(&result).unwrap();
        assert_eq!(result_json["type"], "tool.result");
        assert_eq!(result_json["callId"], "c1");
        assert_eq!(result_json["ok"], true);
        assert!(result_json.get("call_id").is_none());
        assert!(result_json.get("is_error").is_none());
        assert!(result_json.get("error").is_none());
        assert_eq!(result_json["content"][1]["mimeType"], "image/png");

        let ack: ServerFrame = serde_json::from_value(json!({
            "type": "worker.ack",
            "sessionId": "sess-1"
        }))
        .unwrap();
        assert_eq!(
            ack,
            ServerFrame::WorkerAck {
                session_id: "sess-1".to_string(),
            }
        );

        let call: ServerFrame = serde_json::from_value(json!({
            "type": "tool.call",
            "callId": "c1",
            "name": "list_windows",
            "arguments": {}
        }))
        .unwrap();
        assert!(matches!(call, ServerFrame::ToolCall { .. }));

        let pill: ServerFrame = serde_json::from_value(json!({
            "type": "pill.state",
            "state": "acting",
            "label": "clicking"
        }))
        .unwrap();
        assert_eq!(
            pill,
            ServerFrame::PillState {
                state: PillState::Acting,
                label: Some("clicking".to_string()),
            }
        );

        let voice_start = ClientFrame::VoiceStart {
            sdp_offer: "v=0\r\nm=audio 9 UDP/TLS/RTP/SAVPF 111\r\n".to_string(),
        };
        let voice_start_json = serde_json::to_value(&voice_start).unwrap();
        assert_eq!(voice_start_json["type"], "voice.start");
        assert!(voice_start_json["sdpOffer"].is_string());
        assert!(voice_start_json.get("sdp_offer").is_none());

        let voice_stop = ClientFrame::VoiceStop {
            call_id: Some("call-42".to_string()),
        };
        let voice_stop_json = serde_json::to_value(&voice_stop).unwrap();
        assert_eq!(voice_stop_json["type"], "voice.stop");
        assert_eq!(voice_stop_json["callId"], "call-42");
        assert!(voice_stop_json.get("call_id").is_none());

        let voice_answer: ServerFrame = serde_json::from_value(json!({
            "type": "voice.answer",
            "callId": "call-42",
            "sdpAnswer": "v=0\r\n"
        }))
        .unwrap();
        assert_eq!(
            voice_answer,
            ServerFrame::VoiceAnswer {
                call_id: "call-42".to_string(),
                sdp_answer: "v=0\r\n".to_string(),
            }
        );

        let task_done: ServerFrame = serde_json::from_value(json!({
            "type": "task.done",
            "taskId": "task-1",
            "status": "completed",
            "summary": "done"
        }))
        .unwrap();
        assert_eq!(
            task_done,
            ServerFrame::TaskDone {
                task_id: "task-1".to_string(),
                status: TaskDoneStatus::Completed,
                summary: Some("done".to_string()),
                error: None,
            }
        );

        let error: ServerFrame = serde_json::from_value(json!({
            "type": "error",
            "code": "invalid_frame",
            "message": "bad schema"
        }))
        .unwrap();
        assert_eq!(
            error,
            ServerFrame::Error {
                code: "invalid_frame".to_string(),
                message: "bad schema".to_string(),
            }
        );
    }

    #[test]
    fn cancel_command_maps_to_task_cancel_frame() {
        assert_eq!(
            command_to_frame(&AgentCommand::Cancel),
            Some(ClientFrame::TaskCancel { task_id: None })
        );
        assert_eq!(command_to_frame(&AgentCommand::ToggleVoice), None);
        assert_eq!(command_to_frame(&AgentCommand::Shutdown), None);
        let Some(ClientFrame::TaskRun { task_id, goal }) =
            command_to_frame(&AgentCommand::RunTask {
                text: "open notepad".to_string(),
            })
        else {
            panic!("expected task.run");
        };
        assert!(!task_id.is_empty());
        assert_eq!(goal, "open notepad");
    }

    #[test]
    fn pill_states_report_visibility_and_labels() {
        assert!(!PillState::Idle.is_visible());
        assert!(!PillState::Idle.is_active());
        assert!(PillState::Listening.is_active());
        assert!(PillState::Thinking.is_active());
        assert!(PillState::Acting.is_active());
        assert!(PillState::Speaking.is_active());
        assert!(PillState::Aborted.is_visible());
        assert!(!PillState::Aborted.is_active());
        assert_eq!(PillState::Acting.label(), "acting");
        assert_eq!(PillState::Error.label(), "error");
    }
}

#[cfg(test)]
mod component {
    use super::{
        AgentCommand, AgentEvent, BoxFuture, ClientFrame, PillState, SessionExit, ToolRequest,
        VoiceFactory, VoiceSessionControl, run_session_loop,
    };
    use crate::cua_mcp::ToolContent;
    use anyhow::Result;
    use futures_util::{Sink, Stream};
    use serde_json::json;
    use std::pin::Pin;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::mpsc;
    use std::task::{Context, Poll};
    use std::time::Duration;
    use tokio::sync::{Notify, mpsc as tokio_mpsc};
    use tokio_tungstenite::tungstenite::Message;

    struct FakeVoiceStats {
        started: AtomicUsize,
        answered: AtomicUsize,
        stopped: AtomicUsize,
    }

    impl FakeVoiceStats {
        fn new() -> Arc<Self> {
            Arc::new(Self {
                started: AtomicUsize::new(0),
                answered: AtomicUsize::new(0),
                stopped: AtomicUsize::new(0),
            })
        }
    }

    struct FakeVoiceSession {
        offer: String,
        stats: Arc<FakeVoiceStats>,
    }

    impl VoiceSessionControl for FakeVoiceSession {
        fn sdp_offer(&self) -> &str {
            &self.offer
        }

        fn apply_answer<'a>(&'a mut self, _sdp_answer: &'a str) -> BoxFuture<'a, Result<()>> {
            self.stats.answered.fetch_add(1, Ordering::SeqCst);
            Box::pin(async { Ok(()) })
        }

        fn stop<'a>(&'a mut self) -> BoxFuture<'a, ()> {
            self.stats.stopped.fetch_add(1, Ordering::SeqCst);
            Box::pin(async {})
        }
    }

    struct FakeVoiceFactory {
        stats: Arc<FakeVoiceStats>,
    }

    impl VoiceFactory for FakeVoiceFactory {
        fn start(&self) -> BoxFuture<'_, Result<Box<dyn VoiceSessionControl>>> {
            self.stats.started.fetch_add(1, Ordering::SeqCst);
            let stats = self.stats.clone();
            Box::pin(async move {
                Ok(Box::new(FakeVoiceSession {
                    offer: "v=0\r\nm=audio 9 UDP/TLS/RTP/SAVPF 111\r\n".to_string(),
                    stats,
                }) as Box<dyn VoiceSessionControl>)
            })
        }
    }

    struct ChannelStream(
        tokio_mpsc::UnboundedReceiver<Result<Message, tokio_tungstenite::tungstenite::Error>>,
    );

    impl Stream for ChannelStream {
        type Item = Result<Message, tokio_tungstenite::tungstenite::Error>;

        fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
            self.0.poll_recv(cx)
        }
    }

    struct ChannelSink(tokio_mpsc::UnboundedSender<Message>);

    impl Sink<Message> for ChannelSink {
        type Error = tokio_tungstenite::tungstenite::Error;

        fn poll_ready(
            self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
        ) -> Poll<Result<(), Self::Error>> {
            Poll::Ready(Ok(()))
        }

        fn start_send(self: Pin<&mut Self>, item: Message) -> Result<(), Self::Error> {
            self.0
                .send(item)
                .map_err(|_| tokio_tungstenite::tungstenite::Error::ConnectionClosed)
        }

        fn poll_flush(
            self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
        ) -> Poll<Result<(), Self::Error>> {
            Poll::Ready(Ok(()))
        }

        fn poll_close(
            self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
        ) -> Poll<Result<(), Self::Error>> {
            Poll::Ready(Ok(()))
        }
    }

    #[test]
    fn cancel_sends_immediately_while_tool_call_is_blocked() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async {
            let (server_tx, server_rx) = tokio_mpsc::unbounded_channel();
            let (client_tx, mut client_rx) = tokio_mpsc::unbounded_channel::<Message>();
            let mut server_stream = ChannelStream(server_rx);
            let mut client_sink = ChannelSink(client_tx);
            let (command_tx, mut command_rx) = tokio_mpsc::unbounded_channel();
            let (tool_tx, mut tool_rx) = tokio_mpsc::unbounded_channel::<ToolRequest>();
            let (result_tx, mut result_rx) = tokio_mpsc::unbounded_channel::<ClientFrame>();
            let (event_tx, _event_rx) = mpsc::channel();

            let tool_started = Arc::new(Notify::new());
            let tool_release = Arc::new(Notify::new());
            let started_clone = tool_started.clone();
            let release_clone = tool_release.clone();
            let worker = tokio::spawn(async move {
                let req = tool_rx.recv().await.unwrap();
                started_clone.notify_one();
                release_clone.notified().await;
                let _ = result_tx.send(ClientFrame::ToolResult {
                    call_id: req.call_id,
                    ok: true,
                    content: vec![ToolContent::Text {
                        text: "done".to_string(),
                    }],
                    error: None,
                });
            });

            let loop_handle = tokio::spawn(async move {
                let stats = FakeVoiceStats::new();
                let factory = FakeVoiceFactory { stats };
                run_session_loop(
                    &mut server_stream,
                    &mut client_sink,
                    &mut command_rx,
                    &tool_tx,
                    &mut result_rx,
                    &event_tx,
                    &factory,
                )
                .await
            });

            let call_json = serde_json::to_string(&json!({
                "type": "tool.call",
                "callId": "call-1",
                "name": "slow_tool",
                "arguments": {}
            }))
            .unwrap();
            server_tx.send(Ok(Message::Text(call_json.into()))).unwrap();
            tokio::time::timeout(Duration::from_secs(2), tool_started.notified())
                .await
                .unwrap();

            command_tx.send(AgentCommand::Cancel).unwrap();
            let first = tokio::time::timeout(Duration::from_secs(2), client_rx.recv())
                .await
                .unwrap()
                .unwrap();
            let Message::Text(first_text) = first else {
                panic!("expected text frame for task.cancel");
            };
            let first_val: serde_json::Value = serde_json::from_str(&first_text).unwrap();
            assert_eq!(first_val["type"], "task.cancel");

            tool_release.notify_one();
            let second = tokio::time::timeout(Duration::from_secs(2), client_rx.recv())
                .await
                .unwrap()
                .unwrap();
            let Message::Text(second_text) = second else {
                panic!("expected text frame for tool.result");
            };
            let second_val: serde_json::Value = serde_json::from_str(&second_text).unwrap();
            assert_eq!(second_val["type"], "tool.result");
            assert_eq!(second_val["callId"], "call-1");
            assert_eq!(second_val["ok"], true);

            command_tx.send(AgentCommand::Shutdown).unwrap();
            let exit = tokio::time::timeout(Duration::from_secs(2), loop_handle)
                .await
                .unwrap()
                .unwrap();
            assert!(matches!(exit, SessionExit::Shutdown));
            worker.await.unwrap();
        });
    }

    #[test]
    fn voice_toggle_handles_start_answer_stop_and_disconnect_cleanup() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async {
            let stats = FakeVoiceStats::new();
            let factory = FakeVoiceFactory {
                stats: stats.clone(),
            };
            let (server_tx, server_rx) = tokio_mpsc::unbounded_channel();
            let (client_tx, mut client_rx) = tokio_mpsc::unbounded_channel::<Message>();
            let mut server_stream = ChannelStream(server_rx);
            let mut client_sink = ChannelSink(client_tx);
            let (command_tx, mut command_rx) = tokio_mpsc::unbounded_channel();
            let (tool_tx, _tool_rx) = tokio_mpsc::unbounded_channel::<ToolRequest>();
            let (_result_tx, mut result_rx) = tokio_mpsc::unbounded_channel::<ClientFrame>();
            let (event_tx, _event_rx) = mpsc::channel();

            let loop_handle = tokio::spawn(async move {
                run_session_loop(
                    &mut server_stream,
                    &mut client_sink,
                    &mut command_rx,
                    &tool_tx,
                    &mut result_rx,
                    &event_tx,
                    &factory,
                )
                .await
            });

            command_tx.send(AgentCommand::ToggleVoice).unwrap();
            let start_msg = tokio::time::timeout(Duration::from_secs(2), client_rx.recv())
                .await
                .unwrap()
                .unwrap();
            let Message::Text(start_text) = start_msg else {
                panic!("expected text frame for voice.start");
            };
            let start_val: serde_json::Value = serde_json::from_str(&start_text).unwrap();
            assert_eq!(start_val["type"], "voice.start");
            assert!(start_val["sdpOffer"].as_str().unwrap().contains("m=audio"));

            let answer_json = serde_json::to_string(&json!({
                "type": "voice.answer",
                "callId": "voice-1",
                "sdpAnswer": "v=0\r\nm=audio 9 UDP/TLS/RTP/SAVPF 111\r\n"
            }))
            .unwrap();
            server_tx
                .send(Ok(Message::Text(answer_json.into())))
                .unwrap();
            tokio::time::sleep(Duration::from_millis(50)).await;
            assert_eq!(stats.started.load(Ordering::SeqCst), 1);
            assert_eq!(stats.answered.load(Ordering::SeqCst), 1);

            command_tx.send(AgentCommand::ToggleVoice).unwrap();
            let stop_msg = tokio::time::timeout(Duration::from_secs(2), client_rx.recv())
                .await
                .unwrap()
                .unwrap();
            let Message::Text(stop_text) = stop_msg else {
                panic!("expected text frame for voice.stop");
            };
            let stop_val: serde_json::Value = serde_json::from_str(&stop_text).unwrap();
            assert_eq!(stop_val["type"], "voice.stop");
            assert_eq!(stop_val["callId"], "voice-1");
            assert_eq!(stats.stopped.load(Ordering::SeqCst), 1);

            // Start a second session and verify disconnect tears it down.
            command_tx.send(AgentCommand::ToggleVoice).unwrap();
            let _ = tokio::time::timeout(Duration::from_secs(2), client_rx.recv())
                .await
                .unwrap()
                .unwrap();
            drop(server_tx);
            let exit = tokio::time::timeout(Duration::from_secs(2), loop_handle)
                .await
                .unwrap()
                .unwrap();
            assert!(matches!(exit, SessionExit::Disconnected { .. }));
            assert_eq!(stats.stopped.load(Ordering::SeqCst), 2);
        });
    }

    #[test]
    fn cancel_and_server_error_tear_down_active_voice_session() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async {
            let stats = FakeVoiceStats::new();
            let factory = FakeVoiceFactory {
                stats: stats.clone(),
            };
            let (server_tx, server_rx) = tokio_mpsc::unbounded_channel();
            let (client_tx, mut client_rx) = tokio_mpsc::unbounded_channel::<Message>();
            let mut server_stream = ChannelStream(server_rx);
            let mut client_sink = ChannelSink(client_tx);
            let (command_tx, mut command_rx) = tokio_mpsc::unbounded_channel();
            let (tool_tx, _tool_rx) = tokio_mpsc::unbounded_channel::<ToolRequest>();
            let (_result_tx, mut result_rx) = tokio_mpsc::unbounded_channel::<ClientFrame>();
            let (event_tx, event_rx) = mpsc::channel();

            let loop_handle = tokio::spawn(async move {
                run_session_loop(
                    &mut server_stream,
                    &mut client_sink,
                    &mut command_rx,
                    &tool_tx,
                    &mut result_rx,
                    &event_tx,
                    &factory,
                )
                .await
            });

            command_tx.send(AgentCommand::ToggleVoice).unwrap();
            let _ = tokio::time::timeout(Duration::from_secs(2), client_rx.recv())
                .await
                .unwrap()
                .unwrap();
            let answer_json = serde_json::to_string(&json!({
                "type": "voice.answer",
                "callId": "voice-2",
                "sdpAnswer": "v=0\r\nm=audio 9 UDP/TLS/RTP/SAVPF 111\r\n"
            }))
            .unwrap();
            server_tx
                .send(Ok(Message::Text(answer_json.into())))
                .unwrap();
            tokio::time::sleep(Duration::from_millis(50)).await;

            command_tx.send(AgentCommand::Cancel).unwrap();
            let first = tokio::time::timeout(Duration::from_secs(2), client_rx.recv())
                .await
                .unwrap()
                .unwrap();
            let Message::Text(first_text) = first else {
                panic!("expected text frame for voice.stop");
            };
            let first_val: serde_json::Value = serde_json::from_str(&first_text).unwrap();
            assert_eq!(first_val["type"], "voice.stop");
            assert_eq!(first_val["callId"], "voice-2");

            let second = tokio::time::timeout(Duration::from_secs(2), client_rx.recv())
                .await
                .unwrap()
                .unwrap();
            let Message::Text(second_text) = second else {
                panic!("expected text frame for task.cancel");
            };
            let second_val: serde_json::Value = serde_json::from_str(&second_text).unwrap();
            assert_eq!(second_val["type"], "task.cancel");
            assert_eq!(stats.stopped.load(Ordering::SeqCst), 1);

            // Verify starting voice session is torn down on voice_bootstrap_failed.
            command_tx.send(AgentCommand::ToggleVoice).unwrap();
            let _ = tokio::time::timeout(Duration::from_secs(2), client_rx.recv())
                .await
                .unwrap()
                .unwrap();
            let error_json = serde_json::to_string(&json!({
                "type": "error",
                "code": "voice_bootstrap_failed",
                "message": "voice bootstrap failed"
            }))
            .unwrap();
            server_tx
                .send(Ok(Message::Text(error_json.into())))
                .unwrap();
            tokio::time::sleep(Duration::from_millis(50)).await;
            assert_eq!(stats.stopped.load(Ordering::SeqCst), 2);
            assert_eq!(
                event_rx.try_recv().unwrap(),
                AgentEvent::PillChanged(PillState::Error)
            );

            // Verify non-voice error leaves active voice session running, while
            // voice_sideband_error tears it down and sends voice.stop.
            command_tx.send(AgentCommand::ToggleVoice).unwrap();
            let _ = tokio::time::timeout(Duration::from_secs(2), client_rx.recv())
                .await
                .unwrap()
                .unwrap();
            let answer_json = serde_json::to_string(&json!({
                "type": "voice.answer",
                "callId": "voice-3",
                "sdpAnswer": "v=0\r\nm=audio 9 UDP/TLS/RTP/SAVPF 111\r\n"
            }))
            .unwrap();
            server_tx
                .send(Ok(Message::Text(answer_json.into())))
                .unwrap();
            tokio::time::sleep(Duration::from_millis(50)).await;

            let task_err_json = serde_json::to_string(&json!({
                "type": "error",
                "code": "task_in_progress",
                "message": "task already running"
            }))
            .unwrap();
            server_tx
                .send(Ok(Message::Text(task_err_json.into())))
                .unwrap();
            tokio::time::sleep(Duration::from_millis(50)).await;
            assert_eq!(stats.stopped.load(Ordering::SeqCst), 2);
            assert!(event_rx.try_recv().is_err());

            let sideband_err_json = serde_json::to_string(&json!({
                "type": "error",
                "code": "voice_sideband_error",
                "message": "sideband disconnected"
            }))
            .unwrap();
            server_tx
                .send(Ok(Message::Text(sideband_err_json.into())))
                .unwrap();
            let stop_msg = tokio::time::timeout(Duration::from_secs(2), client_rx.recv())
                .await
                .unwrap()
                .unwrap();
            let Message::Text(stop_text) = stop_msg else {
                panic!("expected text frame for voice.stop");
            };
            let stop_val: serde_json::Value = serde_json::from_str(&stop_text).unwrap();
            assert_eq!(stop_val["type"], "voice.stop");
            assert_eq!(stop_val["callId"], "voice-3");
            assert_eq!(stats.stopped.load(Ordering::SeqCst), 3);
            assert_eq!(
                event_rx.try_recv().unwrap(),
                AgentEvent::PillChanged(PillState::Error)
            );

            command_tx.send(AgentCommand::Shutdown).unwrap();
            let exit = tokio::time::timeout(Duration::from_secs(2), loop_handle)
                .await
                .unwrap()
                .unwrap();
            assert!(matches!(exit, SessionExit::Shutdown));
        });
    }
}
