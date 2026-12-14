use std::collections::HashSet;
use std::io;
use std::path::Path;
use std::process::{Command, ExitStatus, Output, Stdio};

use serde::de::DeserializeOwned;
use serde::Deserialize;

#[derive(Clone, Debug, Deserialize)]
pub(super) struct Session {
    pub id: String,
    pub title: Option<String>,
}

impl Session {
    pub(super) fn label(&self) -> String {
        let id = &self.id;
        let suffix = id.get(id.len().saturating_sub(8)..).unwrap_or(id);
        let title = self.title.as_deref().unwrap_or("Untitled");
        format!("[{suffix}] {title}")
    }
}

#[derive(Deserialize)]
struct Location {
    project: Project,
}

#[derive(Deserialize)]
struct Project {
    directory: String,
}

#[derive(Deserialize)]
struct SessionPage {
    data: Vec<Session>,
    cursor: Cursor,
}

#[derive(Deserialize)]
struct Cursor {
    next: Option<String>,
}

pub(super) fn list_sessions() -> Result<Vec<Session>, String> {
    let directory = std::env::current_dir()
        .map_err(|error| format!("Could not determine the current directory: {error}"))?;
    list_sessions_at(&directory, |path| {
        api_output(api_command(&directory, "get", path, None).output())
    })
}

pub(super) fn run_tui(session_id: &str) -> io::Result<ExitStatus> {
    let mut command = Command::new("opencode");
    command.args(["--session", session_id]);

    // The interactive client must not write into Lumen's captured review output.
    #[cfg(unix)]
    {
        use std::io::IsTerminal;
        if !io::stdin().is_terminal() {
            command.stdin(std::fs::File::open("/dev/tty")?);
        }
        if !io::stdout().is_terminal() {
            command.stdout(std::fs::OpenOptions::new().write(true).open("/dev/tty")?);
        }
    }
    command.status()
}

pub(super) fn send_annotations(session_id: &str, text: &str) -> Result<(), String> {
    let directory = std::env::current_dir()
        .map_err(|error| format!("Could not determine the current directory: {error}"))?;
    api_output(prompt_command(&directory, session_id, text)?.output()).map(|_| ())
}

fn list_sessions_at(
    directory: &Path,
    mut get: impl FnMut(&str) -> Result<Vec<u8>, String>,
) -> Result<Vec<Session>, String> {
    let directory = directory
        .to_str()
        .ok_or_else(|| "OpenCode requires a UTF-8 working directory".to_string())?;
    let location_path = query_path("/api/location", &[("location[directory]", directory)]);
    let location: Location = parse_response(&get(&location_path)?, "location")?;
    if !Path::new(&location.project.directory).is_absolute() {
        return Err("OpenCode returned an invalid project directory".to_string());
    }

    // Changing Git origin can change the project ID without moving the checkout.
    let mut path = query_path(
        "/api/session",
        &[
            ("directory", &location.project.directory),
            ("parentID", "null"),
            ("archived", "false"),
        ],
    );
    let mut sessions = Vec::new();
    let mut cursors = HashSet::new();
    loop {
        let page: SessionPage = parse_response(&get(&path)?, "session list")?;
        sessions.extend(page.data);
        let Some(cursor) = page.cursor.next else {
            return Ok(sessions);
        };
        if cursor.is_empty() || !cursors.insert(cursor.clone()) {
            return Err("OpenCode returned an empty or repeated pagination cursor".to_string());
        }
        // OpenCode cursors carry the original filters and ordering.
        path = query_path("/api/session", &[("cursor", &cursor)]);
    }
}

fn query_path(path: &str, query: &[(&str, &str)]) -> String {
    let mut url = reqwest::Url::parse("http://localhost").expect("valid constant URL");
    url.query_pairs_mut().extend_pairs(query.iter().copied());
    format!("{path}?{}", url.query().unwrap_or_default())
}

fn prompt_command(directory: &Path, session_id: &str, text: &str) -> Result<Command, String> {
    if session_id.is_empty() || matches!(session_id, "." | "..") {
        return Err("Invalid OpenCode session ID".to_string());
    }
    let mut url = reqwest::Url::parse("http://localhost/api/session").expect("valid constant URL");
    url.path_segments_mut()
        .expect("constant URL supports path segments")
        .push(session_id)
        .push("prompt");
    let payload = serde_json::json!({
        "text": format!("User Review 意见如下：\n\n{text}"),
        "delivery": "queue"
    })
    .to_string();
    Ok(api_command(directory, "post", url.path(), Some(&payload)))
}

fn api_command(directory: &Path, method: &str, path: &str, payload: Option<&str>) -> Command {
    let mut command = Command::new("opencode");
    command
        .current_dir(directory)
        .args(["api", method, path])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if let Some(payload) = payload {
        // OpenCode 2.4.2 treats --data literally; neither "-" nor "@file" reads input.
        command.arg("--data").arg(payload);
    }
    command
}

fn api_output(output: io::Result<Output>) -> Result<Vec<u8>, String> {
    let output = output.map_err(|error| {
        if error.kind() == io::ErrorKind::NotFound {
            "OpenCode v2 CLI not found; ensure opencode is on PATH".to_string()
        } else {
            format!("Could not run opencode api: {error}")
        }
    })?;
    if output.status.success() {
        return Ok(output.stdout);
    }

    // API errors and CLI exceptions can echo prompts; expose only status metadata.
    let stderr = String::from_utf8_lossy(&output.stderr);
    let http_status = stderr.lines().rev().find_map(|line| {
        let status = line
            .strip_prefix("HTTP ")?
            .split_ascii_whitespace()
            .next()?;
        let status = status.parse::<u16>().ok()?;
        (100..=599).contains(&status).then_some(status)
    });
    let http_status = http_status
        .map(|status| format!("; HTTP {status}"))
        .unwrap_or_default();
    Err(format!(
        "OpenCode API request failed ({}{http_status})",
        output.status
    ))
}

fn parse_response<T: DeserializeOwned>(bytes: &[u8], kind: &str) -> Result<T, String> {
    serde_json::from_slice(bytes).map_err(|error| {
        format!(
            "OpenCode returned an invalid {kind} response (line {}, column {})",
            error.line(),
            error.column()
        )
    })
}

#[cfg(test)]
mod tests {
    use std::ffi::OsStr;

    use super::*;

    #[test]
    fn lists_sessions_by_exact_project_directory_across_remote_changes() {
        let directory = Path::new("/work/项目 & review/src");
        let mut responses = [
            (
                "/api/location?location%5Bdirectory%5D=%2Fwork%2F%E9%A1%B9%E7%9B%AE+%26+review%2Fsrc",
                r#"{"directory":"/work/项目 & review/src","project":{"id":"fork","directory":"/work/项目 & review","canonical":"/other/clone"}}"#,
            ),
            (
                "/api/session?directory=%2Fwork%2F%E9%A1%B9%E7%9B%AE+%26+review&parentID=null&archived=false",
                r#"{"data":[{"id":"ses_1","projectID":"upstream","title":"Review"},{"id":"ses_2","projectID":"fork"}],"cursor":{"next":"opaque+/=&?"}}"#,
            ),
            (
                "/api/session?cursor=opaque%2B%2F%3D%26%3F",
                r#"{"data":[{"id":"ses_3","title":null}],"cursor":{}}"#,
            ),
        ]
        .into_iter();
        let sessions = list_sessions_at(directory, |path| {
            let (expected, response) = responses.next().expect("unexpected request");
            assert_eq!(path, expected);
            Ok(response.as_bytes().to_vec())
        })
        .unwrap();

        assert!(responses.next().is_none());
        assert_eq!(
            sessions
                .iter()
                .map(|session| session.id.as_str())
                .collect::<Vec<_>>(),
            ["ses_1", "ses_2", "ses_3"]
        );
        assert_eq!(sessions[0].title.as_deref(), Some("Review"));
        assert!(sessions[1].title.is_none());
        assert!(sessions[2].title.is_none());
    }

    #[test]
    fn empty_session_page_is_valid() {
        let mut responses = [
            r#"{"project":{"directory":"/work"}}"#,
            r#"{"data":[],"cursor":{"next":null}}"#,
        ]
        .into_iter();
        let sessions = list_sessions_at(Path::new("/work"), |_| {
            Ok(responses.next().unwrap().as_bytes().to_vec())
        })
        .unwrap();
        assert!(sessions.is_empty());
    }

    #[test]
    fn rejects_empty_or_repeated_cursors() {
        for cursor in ["", "repeat"] {
            let mut calls = 0;
            let error = list_sessions_at(Path::new("/work"), |_| {
                calls += 1;
                if calls == 1 {
                    return Ok(br#"{"project":{"directory":"/work"}}"#.to_vec());
                }
                assert!(calls <= 3);
                Ok(serde_json::json!({"data": [], "cursor": {"next": cursor}})
                    .to_string()
                    .into_bytes())
            })
            .unwrap_err();
            assert!(error.contains("pagination cursor"));
        }
    }

    #[test]
    fn rejects_invalid_location_without_listing_other_projects() {
        for response in [
            r#"{}"#,
            r#"{"project":{"id":"project_1"}}"#,
            r#"{"project":{"directory":""}}"#,
            r#"{"project":{"directory":"relative"}}"#,
            r#"{"project":"private text"}"#,
        ] {
            let mut calls = 0;
            let error = list_sessions_at(Path::new("/work"), |_| {
                calls += 1;
                assert_eq!(calls, 1);
                Ok(response.as_bytes().to_vec())
            })
            .unwrap_err();
            assert!(!error.contains("private text"));
        }
    }

    #[test]
    fn rejects_malformed_session_responses() {
        for response in [
            r#"[]"#,
            r#"{"data":[{"title":"Missing ID"}],"cursor":{}}"#,
            r#"{"data":[]}"#,
            "not json",
        ] {
            let mut responses = [r#"{"project":{"directory":"/work"}}"#, response].into_iter();
            let error = list_sessions_at(Path::new("/work"), |_| {
                Ok(responses.next().unwrap().as_bytes().to_vec())
            })
            .unwrap_err();
            assert!(error.contains("invalid session list response"));
        }
    }

    #[test]
    fn page_failure_does_not_return_partial_results() {
        let mut calls = 0;
        let error = list_sessions_at(Path::new("/work"), |_| {
            calls += 1;
            match calls {
                1 => Ok(br#"{"project":{"directory":"/work"}}"#.to_vec()),
                2 => Ok(br#"{"data":[{"id":"ses_1"}],"cursor":{"next":"next"}}"#.to_vec()),
                3 => Err("transport failure".to_string()),
                _ => panic!("unexpected request"),
            }
        })
        .unwrap_err();
        assert_eq!(error, "transport failure");
    }

    #[test]
    fn prompt_uses_exact_queued_json_without_shell_interpolation() {
        let directory = Path::new("/work");
        let text = "Review 项目 🦀\n\"quoted\"\\path\n$(do not execute)\u{0}";
        let command = prompt_command(directory, "ses/a?b#%", text).unwrap();
        assert_eq!(command.get_program(), OsStr::new("opencode"));
        assert_eq!(command.get_current_dir(), Some(directory));
        let args = command
            .get_args()
            .map(|arg| arg.to_str().unwrap())
            .collect::<Vec<_>>();
        assert_eq!(
            &args[..4],
            [
                "api",
                "post",
                "/api/session/ses%2Fa%3Fb%23%25/prompt",
                "--data"
            ]
        );
        assert_eq!(args.len(), 5);
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(args[4]).unwrap(),
            serde_json::json!({"text": format!("User Review 意见如下：\n\n{text}"), "delivery": "queue"})
        );
        assert!(!args[4].contains('\0'));
    }

    #[test]
    fn rejects_invalid_session_ids() {
        for id in ["", ".", ".."] {
            assert!(prompt_command(Path::new("/work"), id, "annotation").is_err());
        }
    }

    #[test]
    fn reports_spawn_errors() {
        let missing = api_output(Err(io::Error::from(io::ErrorKind::NotFound))).unwrap_err();
        assert!(missing.contains("opencode is on PATH"));
        let denied = api_output(Err(io::Error::from(io::ErrorKind::PermissionDenied))).unwrap_err();
        assert!(denied.contains("Could not run opencode api"));
    }

    #[cfg(unix)]
    #[test]
    fn captures_failures_without_exposing_stdout_stderr_or_annotations() {
        use std::os::unix::process::ExitStatusExt;
        use std::process::ExitStatus;

        let error = api_output(Ok(Output {
            status: ExitStatus::from_raw(1 << 8),
            stdout: br#"{"text":"private annotation"}"#.to_vec(),
            stderr: b"exception: private annotation\nHTTP 401 private annotation\n".to_vec(),
        }))
        .unwrap_err();
        assert!(error.contains("HTTP 401"));
        assert!(!error.contains("private"));
        assert!(!error.contains("annotation"));

        let error = api_output(Ok(Output {
            status: ExitStatus::from_raw(9),
            stdout: b"private annotation".to_vec(),
            stderr: b"exception: private annotation".to_vec(),
        }))
        .unwrap_err();
        assert!(error.contains("OpenCode API request failed"));
        assert!(!error.contains("private"));
    }

    #[cfg(unix)]
    #[test]
    fn accepts_success_without_parsing_or_displaying_prompt_response() {
        use std::os::unix::process::ExitStatusExt;
        use std::process::ExitStatus;

        let bytes = b"response containing private annotation".to_vec();
        let result = api_output(Ok(Output {
            status: ExitStatus::from_raw(0),
            stdout: bytes.clone(),
            stderr: b"private diagnostic".to_vec(),
        }))
        .unwrap();
        assert_eq!(result, bytes);
    }
}
