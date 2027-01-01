//! Thin desktop agent WebSocket client.
//!
//! Connects to `<server>/v1/agent/ws` with bearer authentication, announces
//! discovered `cua-driver` MCP tools in `worker.hello`, executes inbound
//! `tool.call` frames through `cua_mcp`, forwards `pill.state` updates to the
//! UI, and sends `task.cancel` immediately when signaled.

use crate::config::AppConfig;
use crate::cua_mcp::{CuaMcpProcess, ToolContent, ToolDescriptor};
use crate::logger;
use anyhow::{Context, Result, bail};
use futures_util::{SinkExt, StreamExt};
use serde::{Deserialize, Serialize};
use serde_json::Value;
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
    VoiceStart,
    VoiceStop,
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
    WorkerHello { tools: Vec<ToolDescriptor> },
    #[serde(rename = "tool.result")]
    ToolResult {
        call_id: String,
        content: Vec<ToolContent>,
        is_error: bool,
    },
    #[serde(rename = "task.cancel")]
    TaskCancel {
        #[serde(skip_serializing_if = "Option::is_none")]
        reason: Option<String>,
    },
    #[serde(rename = "task.run")]
    TaskRun { text: String },
    #[serde(rename = "voice.start")]
    VoiceStart {},
    #[serde(rename = "voice.stop")]
    VoiceStop {},
}

/// Inbound WebSocket frames from the server to the desktop worker.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type")]
pub enum ServerFrame {
    #[serde(rename = "tool.call")]
    ToolCall {
        call_id: String,
        name: String,
        #[serde(default)]
        arguments: Value,
    },
    #[serde(rename = "pill.state")]
    PillState {
        state: PillState,
        #[serde(default)]
        detail: Option<String>,
    },
    #[serde(rename = "task.error")]
    TaskError { message: String },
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

fn command_to_frame(command: &AgentCommand) -> Option<ClientFrame> {
    match command {
        AgentCommand::Cancel => Some(ClientFrame::TaskCancel {
            reason: Some("escape".to_string()),
        }),
        AgentCommand::RunTask { text } => Some(ClientFrame::TaskRun { text: text.clone() }),
        AgentCommand::VoiceStart => Some(ClientFrame::VoiceStart {}),
        AgentCommand::VoiceStop => Some(ClientFrame::VoiceStop {}),
        AgentCommand::Shutdown => None,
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
    if send_frame(&mut writer, &ClientFrame::WorkerHello { tools })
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
) -> SessionExit
where
    R: StreamExt<Item = Result<Message, tokio_tungstenite::tungstenite::Error>> + Unpin,
    W: SinkExt<Message> + Unpin,
    W::Error: std::error::Error + Send + Sync + 'static,
{
    loop {
        tokio::select! {
            command = command_rx.recv() => {
                let Some(command) = command else {
                    return SessionExit::Shutdown;
                };
                if matches!(command, AgentCommand::Shutdown) {
                    let _ = writer.close().await;
                    return SessionExit::Shutdown;
                }
                if let Some(frame) = command_to_frame(&command)
                    && send_frame(writer, &frame).await.is_err()
                {
                    return SessionExit::Disconnected { was_connected: true };
                }
            }
            tool_result = result_rx.recv() => {
                if let Some(frame) = tool_result
                    && send_frame(writer, &frame).await.is_err()
                {
                    return SessionExit::Disconnected { was_connected: true };
                }
            }
            incoming = reader.next() => {
                let Some(Ok(message)) = incoming else {
                    return SessionExit::Disconnected { was_connected: true };
                };
                match message {
                    Message::Text(text) => {
                        let Ok(frame) = serde_json::from_str::<ServerFrame>(&text) else {
                            logger::info("Agent client ignored malformed server frame");
                            continue;
                        };
                        handle_server_frame(frame, tool_tx, event_tx);
                    }
                    Message::Close(_) => {
                        return SessionExit::Disconnected { was_connected: true };
                    }
                    _ => {}
                }
            }
        }
    }
}

fn handle_server_frame(
    frame: ServerFrame,
    tool_tx: &tokio_mpsc::UnboundedSender<ToolRequest>,
    event_tx: &Sender<AgentEvent>,
) {
    match frame {
        ServerFrame::PillState { state, .. } => {
            let _ = event_tx.send(AgentEvent::PillChanged(state));
        }
        ServerFrame::TaskError { .. } => {
            logger::info("Agent task reported error");
            let _ = event_tx.send(AgentEvent::PillChanged(PillState::Error));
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
    ClientFrame::ToolResult {
        call_id: request.call_id,
        content,
        is_error,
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
        AgentCommand, ClientFrame, MAX_BACKOFF, PillState, ServerFrame, command_to_frame,
        next_backoff, websocket_url,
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
            tools: vec![ToolDescriptor {
                name: "click".to_string(),
                description: "Click element".to_string(),
                input_schema: json!({"type": "object"}),
            }],
        };
        let hello_json = serde_json::to_value(&hello).unwrap();
        assert_eq!(hello_json["type"], "worker.hello");

        let result = ClientFrame::ToolResult {
            call_id: "c1".to_string(),
            content: vec![
                ToolContent::Text {
                    text: "ok".to_string(),
                },
                ToolContent::Image {
                    mime_type: "image/png".to_string(),
                    data: "AAAA".to_string(),
                },
            ],
            is_error: false,
        };
        let result_json = serde_json::to_value(&result).unwrap();
        assert_eq!(result_json["type"], "tool.result");
        assert_eq!(result_json["content"][1]["mimeType"], "image/png");

        let call: ServerFrame = serde_json::from_value(json!({
            "type": "tool.call",
            "call_id": "c1",
            "name": "list_windows",
            "arguments": {}
        }))
        .unwrap();
        assert!(matches!(call, ServerFrame::ToolCall { .. }));

        let pill: ServerFrame = serde_json::from_value(json!({
            "type": "pill.state",
            "state": "acting"
        }))
        .unwrap();
        assert_eq!(
            pill,
            ServerFrame::PillState {
                state: PillState::Acting,
                detail: None
            }
        );
    }

    #[test]
    fn cancel_command_maps_to_task_cancel_frame() {
        assert_eq!(
            command_to_frame(&AgentCommand::Cancel),
            Some(ClientFrame::TaskCancel {
                reason: Some("escape".to_string())
            })
        );
        assert_eq!(
            command_to_frame(&AgentCommand::VoiceStart),
            Some(ClientFrame::VoiceStart {})
        );
        assert_eq!(
            command_to_frame(&AgentCommand::VoiceStop),
            Some(ClientFrame::VoiceStop {})
        );
        assert_eq!(command_to_frame(&AgentCommand::Shutdown), None);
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
    use super::{AgentCommand, ClientFrame, SessionExit, ToolRequest, run_session_loop};
    use crate::cua_mcp::ToolContent;
    use futures_util::{Sink, Stream};
    use serde_json::json;
    use std::pin::Pin;
    use std::sync::Arc;
    use std::sync::mpsc;
    use std::task::{Context, Poll};
    use std::time::Duration;
    use tokio::sync::{Notify, mpsc as tokio_mpsc};
    use tokio_tungstenite::tungstenite::Message;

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
                    content: vec![ToolContent::Text {
                        text: "done".to_string(),
                    }],
                    is_error: false,
                });
            });

            let loop_handle = tokio::spawn(async move {
                run_session_loop(
                    &mut server_stream,
                    &mut client_sink,
                    &mut command_rx,
                    &tool_tx,
                    &mut result_rx,
                    &event_tx,
                )
                .await
            });

            let call_json = serde_json::to_string(&json!({
                "type": "tool.call",
                "call_id": "call-1",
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
            assert_eq!(second_val["call_id"], "call-1");

            command_tx.send(AgentCommand::Shutdown).unwrap();
            let exit = tokio::time::timeout(Duration::from_secs(2), loop_handle)
                .await
                .unwrap()
                .unwrap();
            assert!(matches!(exit, SessionExit::Shutdown));
            worker.await.unwrap();
        });
    }
}
