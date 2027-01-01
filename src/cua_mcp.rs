//! JSON-RPC 2.0 stdio bridge for `cua-driver mcp`.
//!
//! Spawns the configured `cua-driver` executable in MCP mode, negotiates the
//! session handshake, discovers available tools, and converts `tools/call`
//! results into the agent WebSocket `tool.result` content blocks.

use anyhow::{Context, Result, anyhow, bail};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::process::Stdio;
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};

const MCP_PROTOCOL_VERSION: &str = "2024-11-05";

/// Tool metadata sent to the server during `worker.hello`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ToolDescriptor {
    pub name: String,
    #[serde(default)]
    pub description: String,
    #[serde(rename = "inputSchema", default = "empty_object")]
    pub input_schema: Value,
}

/// Normalized content block returned in `tool.result`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ToolContent {
    Text {
        text: String,
    },
    Image {
        #[serde(rename = "mimeType")]
        mime_type: String,
        data: String,
    },
}

/// Result of invoking one MCP tool.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolCallOutput {
    pub content: Vec<ToolContent>,
    pub is_error: bool,
}

fn empty_object() -> Value {
    json!({})
}

/// Generic newline-delimited JSON-RPC 2.0 MCP client over async streams.
pub struct McpClient<R, W> {
    reader: R,
    writer: W,
    next_id: u64,
}

impl<R, W> McpClient<R, W>
where
    R: AsyncBufRead + Unpin,
    W: AsyncWrite + Unpin,
{
    pub fn new(reader: R, writer: W) -> Self {
        Self {
            reader,
            writer,
            next_id: 1,
        }
    }

    /// Perform the MCP `initialize` request and `notifications/initialized`.
    pub async fn initialize(&mut self) -> Result<()> {
        let _ = self
            .request(
                "initialize",
                json!({
                    "protocolVersion": MCP_PROTOCOL_VERSION,
                    "capabilities": {},
                    "clientInfo": {
                        "name": "ashe-worker",
                        "version": env!("CARGO_PKG_VERSION"),
                    },
                }),
            )
            .await?;
        self.notify("notifications/initialized", json!({})).await
    }

    /// Discover all tools advertised by the MCP server.
    pub async fn list_tools(&mut self) -> Result<Vec<ToolDescriptor>> {
        let result = self.request("tools/list", json!({})).await?;
        let tools_value = result
            .get("tools")
            .cloned()
            .ok_or_else(|| anyhow!("MCP tools/list response missing 'tools' array"))?;
        serde_json::from_value(tools_value).context("malformed MCP tool descriptor")
    }

    /// Invoke a tool and convert its content blocks for `tool.result`.
    pub async fn call_tool(&mut self, name: &str, arguments: Value) -> Result<ToolCallOutput> {
        let result = self
            .request(
                "tools/call",
                json!({
                    "name": name,
                    "arguments": arguments,
                }),
            )
            .await?;
        Ok(convert_tool_result(&result))
    }

    async fn request(&mut self, method: &str, params: Value) -> Result<Value> {
        let id = self.next_id;
        self.next_id += 1;
        let payload = json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        });
        self.write_json(&payload).await?;
        loop {
            let mut line = String::new();
            let bytes = self
                .reader
                .read_line(&mut line)
                .await
                .context("failed reading MCP response")?;
            if bytes == 0 {
                bail!("MCP stream closed while waiting for response to {method}");
            }
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            let message: Value =
                serde_json::from_str(trimmed).context("MCP response is not valid JSON")?;
            let matches_id = message.get("id").and_then(Value::as_u64) == Some(id);
            if !matches_id {
                // Ignore notifications and unrelated frames.
                continue;
            }
            if let Some(error) = message.get("error") {
                let text = error
                    .get("message")
                    .and_then(Value::as_str)
                    .unwrap_or("unknown MCP error");
                bail!("MCP {method} failed: {text}");
            }
            return Ok(message.get("result").cloned().unwrap_or(Value::Null));
        }
    }

    async fn notify(&mut self, method: &str, params: Value) -> Result<()> {
        let payload = json!({
            "jsonrpc": "2.0",
            "method": method,
            "params": params,
        });
        self.write_json(&payload).await
    }

    async fn write_json(&mut self, value: &Value) -> Result<()> {
        let mut line = serde_json::to_vec(value)?;
        line.push(b'\n');
        self.writer
            .write_all(&line)
            .await
            .context("failed writing MCP request")?;
        self.writer
            .flush()
            .await
            .context("failed flushing MCP request")
    }
}

/// Convert an MCP `tools/call` result JSON object into `ToolCallOutput`.
pub fn convert_tool_result(result: &Value) -> ToolCallOutput {
    let is_error = result
        .get("isError")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let mut content = Vec::new();
    if let Some(items) = result.get("content").and_then(Value::as_array) {
        for item in items {
            match item.get("type").and_then(Value::as_str) {
                Some("text") => {
                    let text = item
                        .get("text")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_string();
                    content.push(ToolContent::Text { text });
                }
                Some("image") => {
                    let mime_type = item
                        .get("mimeType")
                        .and_then(Value::as_str)
                        .unwrap_or("image/png")
                        .to_string();
                    let data = item
                        .get("data")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_string();
                    content.push(ToolContent::Image { mime_type, data });
                }
                _ => {}
            }
        }
    }
    ToolCallOutput { content, is_error }
}

/// Child-process-backed `cua-driver mcp` session.
pub struct CuaMcpProcess {
    _child: Child,
    client: McpClient<BufReader<ChildStdout>, ChildStdin>,
}

impl CuaMcpProcess {
    /// Spawn `<command> mcp` (optionally with `--socket <pipe>`), initialize
    /// the MCP session, and return a ready client.
    pub async fn spawn(command: &str, socket: Option<&str>) -> Result<Self> {
        let mut cmd = Command::new(command);
        cmd.arg("mcp");
        if let Some(socket) = socket {
            cmd.arg("--socket").arg(socket);
        }
        cmd.stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true);
        let mut child = cmd
            .spawn()
            .with_context(|| format!("failed to spawn {command} mcp"))?;
        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| anyhow!("MCP child stdin unavailable"))?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| anyhow!("MCP child stdout unavailable"))?;
        let mut client = McpClient::new(BufReader::new(stdout), stdin);
        client.initialize().await?;
        Ok(Self {
            _child: child,
            client,
        })
    }

    pub async fn list_tools(&mut self) -> Result<Vec<ToolDescriptor>> {
        self.client.list_tools().await
    }

    pub async fn call_tool(&mut self, name: &str, arguments: Value) -> Result<ToolCallOutput> {
        self.client.call_tool(name, arguments).await
    }
}

#[cfg(test)]
mod unit {
    use super::{ToolContent, convert_tool_result};
    use serde_json::json;

    #[test]
    fn converts_text_and_image_content_blocks() {
        let output = convert_tool_result(&json!({
            "isError": false,
            "content": [
                { "type": "text", "text": "ok" },
                { "type": "image", "mimeType": "image/png", "data": "iVBORw0KGgo=" },
                { "type": "resource", "uri": "ignored://item" }
            ]
        }));
        assert!(!output.is_error);
        assert_eq!(
            output.content,
            vec![
                ToolContent::Text {
                    text: "ok".to_string()
                },
                ToolContent::Image {
                    mime_type: "image/png".to_string(),
                    data: "iVBORw0KGgo=".to_string(),
                },
            ]
        );
    }

    #[test]
    fn preserves_error_flag_on_tool_failure() {
        let output = convert_tool_result(&json!({
            "isError": true,
            "content": [{ "type": "text", "text": "window not found" }]
        }));
        assert!(output.is_error);
        assert_eq!(output.content.len(), 1);
    }
}

#[cfg(test)]
mod component {
    use super::{McpClient, ToolContent};
    use serde_json::{Value, json};
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

    #[tokio::test]
    async fn handshake_list_tools_and_call_tool_over_stdio_stream() {
        let (client_end, server_end) = tokio::io::duplex(4096);
        let (client_read, client_write) = tokio::io::split(client_end);
        let (server_read, mut server_write) = tokio::io::split(server_end);

        let mock = tokio::spawn(async move {
            let mut reader = BufReader::new(server_read);
            let mut saw_initialized = false;
            loop {
                let mut line = String::new();
                if reader.read_line(&mut line).await.unwrap() == 0 {
                    break;
                }
                let request: Value = serde_json::from_str(&line).unwrap();
                match request["method"].as_str() {
                    Some("initialize") => {
                        let reply = json!({
                            "jsonrpc": "2.0",
                            "id": request["id"],
                            "result": { "protocolVersion": "2024-11-05", "capabilities": {} }
                        });
                        server_write
                            .write_all(format!("{reply}\n").as_bytes())
                            .await
                            .unwrap();
                    }
                    Some("notifications/initialized") => {
                        saw_initialized = true;
                    }
                    Some("tools/list") => {
                        let reply = json!({
                            "jsonrpc": "2.0",
                            "id": request["id"],
                            "result": {
                                "tools": [{
                                    "name": "list_windows",
                                    "description": "List top-level windows",
                                    "inputSchema": { "type": "object" }
                                }]
                            }
                        });
                        server_write
                            .write_all(format!("{reply}\n").as_bytes())
                            .await
                            .unwrap();
                    }
                    Some("tools/call") => {
                        let reply = json!({
                            "jsonrpc": "2.0",
                            "id": request["id"],
                            "result": {
                                "isError": false,
                                "content": [
                                    { "type": "text", "text": "captured" },
                                    { "type": "image", "mimeType": "image/webp", "data": "UklGRg==" }
                                ]
                            }
                        });
                        server_write
                            .write_all(format!("{reply}\n").as_bytes())
                            .await
                            .unwrap();
                    }
                    _ => {}
                }
            }
            saw_initialized
        });

        let mut client = McpClient::new(BufReader::new(client_read), client_write);
        client.initialize().await.unwrap();
        let tools = client.list_tools().await.unwrap();
        assert_eq!(tools.len(), 1);
        assert_eq!(tools[0].name, "list_windows");

        let output = client.call_tool("list_windows", json!({})).await.unwrap();
        assert!(!output.is_error);
        assert_eq!(
            output.content,
            vec![
                ToolContent::Text {
                    text: "captured".to_string()
                },
                ToolContent::Image {
                    mime_type: "image/webp".to_string(),
                    data: "UklGRg==".to_string(),
                },
            ]
        );
        drop(client);
        assert!(mock.await.unwrap());
    }
}
