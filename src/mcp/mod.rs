pub mod handler;

use crate::mcp::handler::{JsonRpcRequest, JsonRpcResponse};
use anyhow::Result;
use serde_json::Value;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

/// Stateless stdio JSON-RPC 2.0 proxy forwarding requests to `POST /mcp` on `dgate serve`.
pub async fn run_stdio_proxy<R, W>(
    hub_url: &str,
    bearer_token: Option<&str>,
    reader: R,
    mut writer: W,
) -> Result<()>
where
    R: tokio::io::AsyncRead + Unpin,
    W: tokio::io::AsyncWrite + Unpin,
{
    let client = reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(5))
        .timeout(Duration::from_secs(315))
        .build()?;
    let endpoint = format!("{}/mcp", hub_url.trim_end_matches('/'));

    let mut lines = BufReader::new(reader).lines();
    while let Some(line) = lines.next_line().await? {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let raw_val: Value = match serde_json::from_str(trimmed) {
            Ok(v) => v,
            Err(e) => {
                let err = JsonRpcResponse::err(None, -32700, format!("parse error: {}", e), None);
                write_line(&mut writer, &err).await?;
                continue;
            }
        };
        if !raw_val.is_object() {
            let err = JsonRpcResponse::err(
                None,
                -32600,
                "invalid request: expected JSON-RPC 2.0 object",
                None,
            );
            write_line(&mut writer, &err).await?;
            continue;
        }
        let maybe_id = raw_val.get("id").cloned();
        let req: JsonRpcRequest = match serde_json::from_value(raw_val) {
            Ok(r) => r,
            Err(e) => {
                let err = JsonRpcResponse::err(
                    maybe_id,
                    -32600,
                    format!("invalid request: {}", e),
                    None,
                );
                write_line(&mut writer, &err).await?;
                continue;
            }
        };

        let is_notification = req.id.is_none();
        if is_notification
            && matches!(
                req.method.as_str(),
                "notifications/initialized" | "notifications/cancelled"
            )
        {
            continue;
        }

        let mut http_req = client.post(&endpoint).json(&req);
        if let Some(tok) = bearer_token {
            http_req = http_req.bearer_auth(tok);
        }
        let resp = match http_req.send().await {
            Ok(r) if r.status().is_success() => r.json::<JsonRpcResponse>().await.unwrap_or_else(|e| {
                JsonRpcResponse::err(req.id.clone(), -32603, format!("bad json from dgate: {}", e), None)
            }),
            Ok(r) => {
                let status = r.status();
                let text = r.text().await.unwrap_or_default();
                JsonRpcResponse::err(
                    req.id.clone(),
                    -32001,
                    format!("dgate returned HTTP {}: {}", status, text),
                    None,
                )
            }
            Err(e) => JsonRpcResponse::err(
                req.id.clone(),
                -32002,
                format!("failed reaching dgate hub: {}", e),
                None,
            ),
        };

        if !is_notification {
            write_line(&mut writer, &resp).await?;
        }
    }
    Ok(())
}

async fn write_line<W: tokio::io::AsyncWrite + Unpin>(
    writer: &mut W,
    resp: &JsonRpcResponse,
) -> Result<()> {
    let mut out = serde_json::to_string(resp)?;
    out.push('\n');
    writer.write_all(out.as_bytes()).await?;
    writer.flush().await?;
    Ok(())
}
