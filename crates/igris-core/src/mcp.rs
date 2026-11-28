//! Minimal Model Context Protocol client (stdio JSON-RPC 2.0).
//!
//! Spawns the MCP server binaries provisioned in `assets/mcp/`, discovers
//! their tools via `tools/list`, and exposes each as a normal IGRIS tool.
//! No async runtime: requests are synchronous line-delimited JSON over the
//! child's stdin/stdout, which is all the stdio transport requires.

use serde_json::{Value, json};
use std::collections::HashMap;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::{Mutex, OnceLock};

#[derive(Clone, Debug)]
pub struct McpTool {
    pub name: String,
    pub description: String,
    pub schema: Value,
}

struct Conn {
    child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
    next_id: u64,
}

impl Conn {
    fn request(&mut self, method: &str, params: Value) -> Result<Value, String> {
        self.next_id += 1;
        let id = self.next_id;
        let line = json!({"jsonrpc":"2.0","id":id,"method":method,"params":params}).to_string();
        self.stdin
            .write_all(line.as_bytes())
            .and_then(|_| self.stdin.write_all(b"\n"))
            .and_then(|_| self.stdin.flush())
            .map_err(|e| format!("mcp write: {e}"))?;
        loop {
            let mut line = String::new();
            let n = self
                .stdout
                .read_line(&mut line)
                .map_err(|e| format!("mcp read: {e}"))?;
            if n == 0 {
                return Err("mcp server closed stdout".into());
            }
            let v: Value = match serde_json::from_str(line.trim()) {
                Ok(v) => v,
                Err(_) => continue, // skip log lines
            };
            if v["id"].as_u64() == Some(id) {
                if let Some(err) = v.get("error") {
                    return Err(format!("mcp error: {}", err["message"].as_str().unwrap_or("?")));
                }
                return Ok(v["result"].clone());
            }
        }
    }

    fn notify(&mut self, method: &str, params: Value) -> Result<(), String> {
        let line = json!({"jsonrpc":"2.0","method":method,"params":params}).to_string();
        self.stdin
            .write_all(line.as_bytes())
            .and_then(|_| self.stdin.write_all(b"\n"))
            .and_then(|_| self.stdin.flush())
            .map_err(|e| format!("mcp notify: {e}"))
    }

    fn start(exe: &Path) -> Result<(Self, Vec<McpTool>), String> {
        let mut cmd = Command::new(exe);
        cmd.stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .env("MCP_ALLOWED_DIRS", crate::paths::asset_root().parent().unwrap_or(Path::new(".")));
        /* browser-rs passes AB_CHROME_FLAGS straight to the Chrome it
         * launches. Without this, Chrome opens an about:blank startup tab
         * that has to be closed later (~2 s of visible delay). With it,
         * the first tab is the page we navigate to — no blank tab exists. */
        if exe.file_name().and_then(|s| s.to_str()) == Some("browser-rs.exe") {
            cmd.env("AB_CHROME_FLAGS", "--no-startup-window");
        }
        let mut child = cmd
            .spawn()
            .map_err(|e| format!("mcp spawn {}: {e}", exe.display()))?;
        let stdin = child.stdin.take().ok_or("mcp stdin")?;
        let stdout = BufReader::new(child.stdout.take().ok_or("mcp stdout")?);
        let mut conn = Conn { child, stdin, stdout, next_id: 0 };
        conn.request(
            "initialize",
            json!({
                "protocolVersion":"2026-07-28",
                "capabilities":{},
                "clientInfo":{"name":"igris","version":"1"}
            }),
        )?;
        conn.notify("notifications/initialized", json!({}))?;
        let listed = conn.request("tools/list", json!({}))?;
        let tools = listed["tools"]
            .as_array()
            .map(|a| {
                a.iter()
                    .map(|t| McpTool {
                        name: t["name"].as_str().unwrap_or("").to_string(),
                        description: t["description"].as_str().unwrap_or("").to_string(),
                        schema: t["inputSchema"].clone(),
                    })
                    .filter(|t| !t.name.is_empty())
                    .collect()
            })
            .unwrap_or_default();
        let _ = &mut conn.child; // keep the child alive
        Ok((conn, tools))
    }

    fn call(&mut self, name: &str, args: Value) -> Result<String, String> {
        let r = self.request(
            "tools/call",
            json!({"name":name,"arguments":args}),
        )?;
        if r["isError"].as_bool() == Some(true) {
            let msg = r["content"][0]["text"].as_str().unwrap_or("mcp tool error");
            return Err(msg.to_string());
        }
        let texts: Vec<String> = r["content"]
            .as_array()
            .map(|a| {
                a.iter()
                    .filter_map(|c| c["text"].as_str().map(str::to_string))
                    .collect()
            })
            .unwrap_or_default();
        if texts.is_empty() {
            Ok("tool completed (no text returned)".into())
        } else {
            Ok(texts.join("\n"))
        }
    }
}

impl Drop for Conn {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

static CONNS: OnceLock<Mutex<HashMap<String, Conn>>> = OnceLock::new();

fn conns() -> &'static Mutex<HashMap<String, Conn>> {
    CONNS.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Connect a named server from `assets/mcp/` and return its tools.
pub fn connect_server(name: &str) -> Result<Vec<McpTool>, String> {
    let mut map = conns().lock().map_err(|e| e.to_string())?;
    if let Some(conn) = map.get(name) {
        // Re-list tools from the live connection would need a method on Conn;
        // callers cache tools from the first connect instead.
        let _ = conn;
        return Ok(Vec::new());
    }
    let exe: PathBuf = crate::paths::asset(&format!("mcp\\{name}.exe"));
    let (conn, tools) = Conn::start(&exe)?;
    map.insert(name.to_string(), conn);
    Ok(tools)
}

/// Invoke a tool on a connected server.
pub fn call_tool(server: &str, tool: &str, args: Value) -> Result<String, String> {
    let mut map = conns().lock().map_err(|e| e.to_string())?;
    let conn = map
        .get_mut(server)
        .ok_or_else(|| format!("MCP server '{server}' is not connected"))?;
    conn.call(tool, args)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_server_reports_error() {
        let r = connect_server("definitely-not-an-mcp-server");
        assert!(r.is_err());
    }
}
