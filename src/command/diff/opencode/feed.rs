use std::collections::HashMap;
use std::path::Path;
use std::process::Stdio;
use std::time::Duration;

use serde::de::DeserializeOwned;
use serde::Deserialize;
use serde_json::Value;
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::Command;
use tokio::sync::mpsc;
use tokio::time::{sleep, timeout};

use super::{
    api_command, api_output, parse_response, query_path, queued_prompt, session_path, Cursor,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Role {
    User,
    Queued,
    Assistant,
    Notice,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Message {
    pub id: String,
    pub role: Role,
    pub blocks: Vec<String>,
    pub streaming: Option<usize>,
}

impl Message {
    pub fn new(id: String, role: Role, blocks: Vec<String>) -> Self {
        Self {
            id,
            role,
            blocks,
            streaming: None,
        }
    }

    fn notice(id: String, outcome: &str) -> Option<Self> {
        let reason = match outcome {
            "failed" => "回复失败",
            "interrupted" => "回复已中断",
            _ => return None,
        };
        Some(Self::new(id, Role::Notice, vec![reason.into()]))
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum Phase {
    Thinking,
    Replying,
    Tool { id: String, name: String },
}

#[derive(Debug, PartialEq, Eq)]
pub struct Part {
    pub message: String,
    pub ordinal: usize,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Event {
    Connected,
    Disconnected,
    Active(bool),
    Thinking(bool),
    Tool { id: String, name: String },
    ToolDone(String),
    Started(Part),
    Delta(Part, String),
    Ended(Part, String),
    Enqueued(Message),
    Delivered(String),
    Cancelled(String),
    Notice(Message),
    Renamed(String),
}

#[derive(Default)]
pub struct Page {
    pub messages: Vec<Message>,
    pub next: Option<String>,
    pub phase: Option<Phase>,
}

async fn output(command: std::process::Command) -> Result<Vec<u8>, String> {
    let mut command = Command::from(command);
    let result = timeout(Duration::from_secs(20), command.kill_on_drop(true).output())
        .await
        .map_err(|_| "OpenCode API 请求超时".to_string())?;
    api_output(result)
}

async fn get<T: DeserializeOwned>(path: &str, kind: &str) -> Result<T, String> {
    let bytes = output(api_command(Path::new("."), "get", path, None)).await?;
    parse_response(&bytes, kind)
}

pub async fn send(session_id: &str, id: &str, text: &str) -> Result<(), String> {
    output(queued_prompt(Path::new("."), session_id, text, Some(id))?).await?;
    Ok(())
}

#[derive(Deserialize)]
struct Response<T> {
    data: T,
}

async fn active(session_id: &str) -> Result<bool, String> {
    let response: Response<HashMap<String, Value>> =
        get("/api/session/active", "活跃会话列表").await?;
    Ok(response.data.contains_key(session_id))
}

fn queued(id: &str, item: &Value) -> Option<Message> {
    if item["type"] != "user" {
        return None;
    }
    let text = item["payload"]["text"].as_str()?;
    Some(Message::new(id.into(), Role::Queued, vec![text.into()]))
}

pub async fn inbox(session_id: &str) -> Result<Vec<Message>, String> {
    let response: Response<Vec<Value>> =
        get(&session_path(session_id, "inbox")?, "消息队列").await?;
    Ok(response
        .data
        .iter()
        .filter(|item| item["sessionID"] == session_id)
        .filter_map(|item| queued(item["id"].as_str()?, item))
        .collect())
}

#[derive(Deserialize)]
struct Messages {
    data: Vec<Value>,
    cursor: Cursor,
}

fn message(item: &Value) -> Option<Message> {
    let id = item["id"].as_str()?.to_string();
    match item["type"].as_str()? {
        "user" => Some(Message::new(
            id,
            Role::User,
            vec![item["text"].as_str()?.into()],
        )),
        "assistant" => {
            // V2 ordinals count text blocks, not reasoning or tool parts.
            let blocks: Vec<_> = item["content"]
                .as_array()?
                .iter()
                .filter(|part| part["type"] == "text")
                .filter_map(|part| part["text"].as_str().map(str::to_owned))
                .collect();
            if blocks.iter().all(String::is_empty) {
                return None;
            }
            Some(Message::new(id, Role::Assistant, blocks))
        }
        "idle" => Message::notice(id, item["outcome"].as_str()?),
        _ => None,
    }
}

fn current_phase(item: &Value) -> Option<Phase> {
    if item["type"] != "assistant" || !item["time"]["completed"].is_null() {
        return None;
    }
    let part = item["content"].as_array()?.last()?;
    match part["type"].as_str()? {
        "reasoning" if part["time"]["completed"].is_null() => Some(Phase::Thinking),
        "text" if part["text"] == "" => Some(Phase::Replying),
        "tool"
            if matches!(
                part["state"]["status"].as_str(),
                Some("running" | "streaming")
            ) =>
        {
            Some(Phase::Tool {
                id: part["id"].as_str()?.into(),
                name: part["name"].as_str()?.into(),
            })
        }
        _ => None,
    }
}

pub async fn page(session_id: &str, cursor: Option<&str>) -> Result<Page, String> {
    let path = session_path(session_id, "message")?;
    let path = match cursor {
        Some(cursor) => query_path(&path, &[("cursor", cursor)]),
        None => query_path(&path, &[("order", "desc")]),
    };
    let rows: Messages = get(&path, "聊天记录").await?;
    Ok(Page {
        phase: rows.data.first().and_then(current_phase),
        messages: rows.data.iter().rev().filter_map(message).collect(),
        next: rows
            .cursor
            .next
            .filter(|next| !next.is_empty() && Some(next.as_str()) != cursor),
    })
}

fn decode_event(raw: &Value, session_id: &str) -> Option<Event> {
    let data = &raw["data"];
    if data["sessionID"] != session_id {
        return None;
    }
    let part = || {
        Some(Part {
            message: data["assistantMessageID"].as_str()?.into(),
            ordinal: data["ordinal"].as_u64()?.try_into().ok()?,
        })
    };
    Some(match raw["type"].as_str()? {
        "session.status" => match data["status"]["type"].as_str()? {
            "busy" | "retry" => Event::Active(true),
            "idle" => Event::Active(false),
            _ => return None,
        },
        "session.execution.started" => Event::Active(true),
        "session.idle" => Event::Active(false),
        "session.reasoning.started" => Event::Thinking(true),
        "session.reasoning.ended" => Event::Thinking(false),
        "session.tool.input.started" => Event::Tool {
            id: data["id"].as_str()?.into(),
            name: data["name"].as_str()?.into(),
        },
        "session.tool.success" | "session.tool.failed" => {
            Event::ToolDone(data["id"].as_str()?.into())
        }
        "session.text.started" => Event::Started(part()?),
        "session.text.delta" => Event::Delta(part()?, data["delta"].as_str()?.into()),
        "session.text.ended" => Event::Ended(part()?, data["text"].as_str()?.into()),
        "session.inbox.enqueued" => {
            Event::Enqueued(queued(data["inboxID"].as_str()?, &data["item"])?)
        }
        "session.inbox.delivered" => Event::Delivered(data["inboxID"].as_str()?.into()),
        "session.inbox.cancelled" => Event::Cancelled(data["inboxID"].as_str()?.into()),
        "session.execution.failed" | "session.execution.interrupted" => {
            let id = raw["id"].as_str()?.replacen("evt_", "msg_", 1);
            let outcome = raw["type"].as_str()?.rsplit('.').next()?;
            Event::Notice(Message::notice(id, outcome)?)
        }
        "session.renamed" => Event::Renamed(data["title"].as_str()?.into()),
        _ => return None,
    })
}

// A subscription belongs to the binding, not to the popup. Aborting its task
// also drops (and kills) only the CLI reader, never the shared OpenCode service.
pub struct Events {
    pub receiver: mpsc::Receiver<Event>,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for Events {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl Events {
    pub fn subscribe(session_id: String) -> Self {
        let (sender, receiver) = mpsc::channel(256);
        let task = tokio::spawn(async move {
            loop {
                let _ = listen(&session_id, &sender).await;
                if sender.send(Event::Disconnected).await.is_err() {
                    break;
                }
                sleep(Duration::from_secs(2)).await;
            }
        });
        Self { receiver, task }
    }
}

async fn listen(
    session_id: &str,
    sender: &mpsc::Sender<Event>,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let mut command = api_command(Path::new("."), "get", "/api/event", None);
    command.stderr(Stdio::null());
    let mut child = Command::from(command).kill_on_drop(true).spawn()?;
    let mut lines = BufReader::new(child.stdout.take().expect("piped event output")).lines();
    let mut connected = false;
    let mut data = String::new();
    loop {
        let line = if connected {
            lines.next_line().await
        } else {
            timeout(Duration::from_secs(5), lines.next_line()).await?
        };
        let Some(line) = line? else { return Ok(()) };
        if let Some(chunk) = line.strip_prefix("data:") {
            data.push_str(chunk.trim_start());
            data.push('\n');
            continue;
        }
        if !line.is_empty() || data.is_empty() {
            continue;
        }
        let raw = serde_json::from_str::<Value>(&data);
        data.clear();
        let Ok(raw) = raw else { continue };
        if !connected {
            // Subscribe first. Status events that race the snapshot stay in
            // the pipe and are applied after it, never overwritten by it.
            connected = true;
            sender.send(Event::Connected).await?;
            let busy = active(session_id).await?;
            sender.send(Event::Active(busy)).await?;
        }
        if let Some(event) = decode_event(&raw, session_id) {
            sender.send(event).await?;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn only_user_and_assistant_text_reaches_chat() {
        let assistant = json!({
            "type":"assistant", "id":"msg_a",
            "content":[
                {"type":"reasoning","text":"secret"},
                {"type":"text","text":"one"},
                {"type":"tool","name":"read","state":{"status":"completed","content":"private"}},
                {"type":"text","text":"two"}
            ]
        });
        let result = message(&assistant).unwrap();
        assert_eq!(result.blocks, ["one", "two"]);
        assert_eq!(result.role, Role::Assistant);
        assert!(message(&json!({"type":"synthetic","id":"msg_s","text":"private"})).is_none());
        assert!(message(&json!({"type":"idle","id":"msg_i","outcome":"succeeded"})).is_none());
        assert_eq!(
            message(&json!({"type":"idle","id":"msg_f","outcome":"failed"}))
                .unwrap()
                .role,
            Role::Notice
        );
    }

    #[test]
    fn full_session_id_and_event_type_gate_updates() {
        let mut raw = json!({"type":"session.status","data":{"sessionID":"ses_a12345678","status":{"type":"retry"}}});
        assert_eq!(
            decode_event(&raw, "ses_a12345678"),
            Some(Event::Active(true))
        );
        assert_eq!(decode_event(&raw, "ses_b12345678"), None);
        for kind in [
            "permission.asked",
            "session.reasoning.delta",
            "session.tool.progress",
        ] {
            raw["type"] = kind.into();
            assert_eq!(decode_event(&raw, "ses_a12345678"), None);
        }
    }

    #[test]
    fn snapshot_does_not_publish_an_unfinished_suffix() {
        let item = json!({"type":"assistant","id":"msg_1","content":[{"type":"text","text":""}]});
        assert_eq!(current_phase(&item), Some(Phase::Replying));
        assert!(message(&item).is_none());
        let tool = json!({"type":"assistant","content":[
            {"type":"tool","id":"t","name":"read","state":{"status":"running","input":"private"}}
        ]});
        assert_eq!(
            current_phase(&tool),
            Some(Phase::Tool {
                id: "t".into(),
                name: "read".into()
            })
        );
    }
}
