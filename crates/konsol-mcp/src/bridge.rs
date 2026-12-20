//! Stdio ↔ HTTP bridge for MCP clients that only speak newline-delimited
//! JSON-RPC over stdin/stdout.

use anyhow::{Context, Result, anyhow};
use serde_json::Value;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};

use crate::protocol::raw_error;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Endpoint {
    pub host: String,
    pub port: u16,
    pub path: String,
}

/// Parse an `http://host:port/path` URL (the bridge only talks to the local
/// Konsol endpoint).
pub fn parse_http_url(url: &str) -> Result<Endpoint> {
    let rest = url
        .trim()
        .strip_prefix("http://")
        .ok_or_else(|| anyhow!("bridge only supports http:// endpoints, got '{url}'"))?;
    let (authority, path) = match rest.find('/') {
        Some(i) => (&rest[..i], &rest[i..]),
        None => (rest, "/mcp"),
    };
    let (host, port) = match authority.rsplit_once(':') {
        Some((h, p)) if !h.ends_with(']') || h.starts_with('[') => {
            let port = p
                .parse::<u16>()
                .with_context(|| format!("invalid port in '{url}'"))?;
            (h.to_string(), port)
        }
        _ => (authority.to_string(), 80),
    };
    if host.is_empty() {
        return Err(anyhow!("missing host in '{url}'"));
    }
    Ok(Endpoint {
        host,
        port,
        path: path.to_string(),
    })
}

fn decode_chunked(mut data: &[u8]) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    loop {
        let Some(pos) = data.windows(2).position(|w| w == b"\r\n") else {
            return Err(anyhow!("malformed chunked body"));
        };
        let size_line = String::from_utf8_lossy(&data[..pos]);
        let size_hex = size_line.split(';').next().unwrap_or("").trim();
        let size = usize::from_str_radix(size_hex, 16).context("invalid chunk size")?;
        data = &data[pos + 2..];
        if size == 0 {
            break;
        }
        if data.len() < size {
            return Err(anyhow!("truncated chunk"));
        }
        out.extend_from_slice(&data[..size]);
        data = &data[size..];
        if data.starts_with(b"\r\n") {
            data = &data[2..];
        }
    }
    Ok(out)
}

/// Parse a raw HTTP/1.1 response into (status, body).
pub fn parse_http_response(raw: &[u8]) -> Result<(u16, Vec<u8>)> {
    let header_end = raw
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .ok_or_else(|| anyhow!("malformed HTTP response (no header terminator)"))?;
    let head = String::from_utf8_lossy(&raw[..header_end]);
    let mut lines = head.split("\r\n");
    let status_line = lines.next().unwrap_or("");
    let status: u16 = status_line
        .split_whitespace()
        .nth(1)
        .ok_or_else(|| anyhow!("malformed status line '{status_line}'"))?
        .parse()
        .context("invalid HTTP status code")?;
    let mut content_length: Option<usize> = None;
    let mut chunked = false;
    for line in lines {
        if let Some((key, value)) = line.split_once(':') {
            let key = key.trim().to_ascii_lowercase();
            let value = value.trim();
            if key == "content-length" {
                content_length = value.parse().ok();
            } else if key == "transfer-encoding" && value.to_ascii_lowercase().contains("chunked") {
                chunked = true;
            }
        }
    }
    let body = &raw[header_end + 4..];
    let bytes = if chunked {
        decode_chunked(body)?
    } else if let Some(len) = content_length {
        body[..len.min(body.len())].to_vec()
    } else {
        body.to_vec()
    };
    Ok((status, bytes))
}

async fn post_json(endpoint: &Endpoint, body: &str) -> Result<(u16, Vec<u8>)> {
    let mut stream = tokio::net::TcpStream::connect((endpoint.host.as_str(), endpoint.port))
        .await
        .with_context(|| format!("cannot connect to {}:{}", endpoint.host, endpoint.port))?;
    let request = format!(
        "POST {} HTTP/1.1\r\nHost: {}:{}\r\nContent-Type: application/json\r\nAccept: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        endpoint.path,
        endpoint.host,
        endpoint.port,
        body.len()
    );
    stream.write_all(request.as_bytes()).await?;
    stream.write_all(body.as_bytes()).await?;
    stream.flush().await?;
    let mut raw = Vec::new();
    stream.read_to_end(&mut raw).await?;
    parse_http_response(&raw)
}

async fn write_line(stdout: &mut tokio::io::Stdout, text: &str) -> Result<()> {
    stdout.write_all(text.as_bytes()).await?;
    stdout.write_all(b"\n").await?;
    stdout.flush().await?;
    Ok(())
}

/// Read newline-delimited JSON-RPC messages from stdin, forward them to the
/// Konsol MCP endpoint, and write responses to stdout.
pub async fn run_stdio_bridge(url: String) -> Result<()> {
    run_stdio_bridge_with_operator_token(url, None).await
}

/// Same as [`run_stdio_bridge`], but authenticates unscoped operator requests
/// with the running Konsol instance's operator token when the URL is not
/// already a per-task/per-tab URL (which carries its own task token).
pub async fn run_stdio_bridge_with_operator_token(
    url: String,
    operator_token: Option<String>,
) -> Result<()> {
    let mut endpoint = parse_http_url(&url)?;
    if let Some(token) = operator_token
        .as_deref()
        .map(str::trim)
        .filter(|t| !t.is_empty())
        && !endpoint.path.contains("task=")
        && !endpoint.path.contains("token=")
    {
        let sep = if endpoint.path.contains('?') {
            '&'
        } else {
            '?'
        };
        endpoint.path = format!("{}{sep}token={token}", endpoint.path);
    }
    run_stdio_bridge_endpoint(endpoint).await
}

async fn run_stdio_bridge_endpoint(endpoint: Endpoint) -> Result<()> {
    let stdin = tokio::io::stdin();
    let mut lines = BufReader::new(stdin).lines();
    let mut stdout = tokio::io::stdout();

    while let Some(line) = lines.next_line().await? {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let parsed: Value = match serde_json::from_str(trimmed) {
            Ok(v) => v,
            Err(err) => {
                let response = raw_error(Value::Null, -32700, format!("parse error: {err}"));
                write_line(&mut stdout, &response.to_string()).await?;
                continue;
            }
        };
        let id = parsed.get("id").cloned();
        match post_json(&endpoint, trimmed).await {
            Ok((status, body)) => {
                if body.is_empty() {
                    if let Some(id) = id {
                        let response = raw_error(
                            id,
                            -32603,
                            format!("konsol MCP endpoint returned HTTP {status} without a body"),
                        );
                        write_line(&mut stdout, &response.to_string()).await?;
                    }
                    continue;
                }
                let text = String::from_utf8_lossy(&body).to_string();
                write_line(&mut stdout, text.trim()).await?;
            }
            Err(err) => {
                if let Some(id) = id {
                    let response = raw_error(id, -32001, format!("bridge error: {err}"));
                    write_line(&mut stdout, &response.to_string()).await?;
                } else {
                    eprintln!("konsol mcp-bridge: {err}");
                }
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_urls() {
        assert_eq!(
            parse_http_url("http://127.0.0.1:7777/mcp").unwrap(),
            Endpoint {
                host: "127.0.0.1".into(),
                port: 7777,
                path: "/mcp".into()
            }
        );
        assert_eq!(
            parse_http_url("http://localhost").unwrap(),
            Endpoint {
                host: "localhost".into(),
                port: 80,
                path: "/mcp".into()
            }
        );
        assert!(parse_http_url("https://example.com/mcp").is_err());
    }

    #[test]
    fn parses_content_length_and_chunked_responses() {
        let raw = b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 11\r\n\r\n{\"ok\":true}";
        let (status, body) = parse_http_response(raw).unwrap();
        assert_eq!(status, 200);
        assert_eq!(body, b"{\"ok\":true}");

        let raw =
            b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n7\r\n{\"a\":1}\r\n0\r\n\r\n";
        let (status, body) = parse_http_response(raw).unwrap();
        assert_eq!(status, 200);
        assert_eq!(body, b"{\"a\":1}");
    }

    #[test]
    fn handles_202_empty_body() {
        let raw = b"HTTP/1.1 202 Accepted\r\ncontent-length: 0\r\n\r\n";
        let (status, body) = parse_http_response(raw).unwrap();
        assert_eq!(status, 202);
        assert!(body.is_empty());
    }
}
