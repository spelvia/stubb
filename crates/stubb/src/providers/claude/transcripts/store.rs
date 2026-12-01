//! Reads Claude Code's stored sessions directly from disk.
//!
//! Each session is a JSONL transcript at
//! `<config dir>/projects/<encoded cwd>/<session id>.jsonl`, where the
//! directory name is the working directory with every character other than
//! an ASCII letter or digit replaced by `-`. The format is Claude Code's own
//! and undocumented, so it is parsed tolerantly: unknown entries are skipped.

use std::borrow::Cow;
use std::fs;
use std::io::{self, BufRead, BufReader};
use std::path::{Path, PathBuf};

use serde::Deserialize;
use serde_json::Value;

use crate::core::runtime::files::{modified_secs, subdirectories, timestamp_millis};
use crate::session;

/// Claude Code shortens longer directory names and adds a hash suffix.
const MAX_ENCODED_LEN: usize = 200;

pub(in crate::providers::claude) struct Store {
    projects: PathBuf,
}

pub(in crate::providers::claude) struct SessionFile {
    pub id: String,
    pub path: PathBuf,
    /// Last modification, in seconds since the Unix epoch.
    pub modified: i64,
}

impl Store {
    pub(in crate::providers::claude) fn new(config_dir: &Path) -> Self {
        Self {
            projects: config_dir.join("projects"),
        }
    }

    /// Session files, most recently modified first. `cwd` limits the list to
    /// one working directory.
    pub(in crate::providers::claude) fn list(
        &self,
        cwd: Option<&Path>,
    ) -> io::Result<Vec<SessionFile>> {
        let dirs = match cwd {
            Some(cwd) => self.project_dirs(cwd)?,
            None => subdirectories(&self.projects)?,
        };
        let mut files = Vec::new();
        for dir in dirs {
            let Ok(entries) = fs::read_dir(&dir) else {
                continue;
            };
            for entry in entries.flatten() {
                let path = entry.path();
                if path.extension().and_then(|ext| ext.to_str()) != Some("jsonl") {
                    continue;
                }
                let Some(id) = path.file_stem().and_then(|stem| stem.to_str()) else {
                    continue;
                };
                files.push(SessionFile {
                    id: id.to_owned(),
                    modified: modified_secs(&path),
                    path: path.clone(),
                });
            }
        }
        files.sort_by_key(|file| std::cmp::Reverse(file.modified));
        Ok(files)
    }

    pub(in crate::providers::claude) fn find(&self, id: &str) -> io::Result<Option<SessionFile>> {
        if !safe_id(id) {
            return Ok(None);
        }
        let name = format!("{id}.jsonl");
        for dir in subdirectories(&self.projects)? {
            let path = dir.join(&name);
            if path.is_file()
                && path.canonicalize()?.parent() == Some(dir.canonicalize()?.as_path())
            {
                return Ok(Some(SessionFile {
                    id: id.to_owned(),
                    modified: modified_secs(&path),
                    path,
                }));
            }
        }
        Ok(None)
    }

    fn project_dirs(&self, cwd: &Path) -> io::Result<Vec<PathBuf>> {
        let encoded = encode(cwd);
        if encoded.len() <= MAX_ENCODED_LEN {
            let dir = self.projects.join(&encoded);
            return Ok(if dir.is_dir() { vec![dir] } else { Vec::new() });
        }
        let prefix = &encoded[..MAX_ENCODED_LEN];
        Ok(subdirectories(&self.projects)?
            .into_iter()
            .filter(|dir| {
                dir.file_name()
                    .and_then(|name| name.to_str())
                    .is_some_and(|name| name.starts_with(prefix))
            })
            .collect())
    }
}

pub(in crate::providers::claude) fn summary(
    file: &SessionFile,
    entries: &[Value],
) -> session::Summary {
    let mut summary = Summarizer::default();
    for entry in entries {
        summary.add(Head::of(entry));
    }
    summary.finish(file)
}

/// The summary of a session file, read line by line. Most lines are only
/// scanned for the few fields a summary needs rather than parsed into a
/// [`Value`], which makes listing large transcripts several times faster.
pub(in crate::providers::claude) fn read_summary(
    file: &SessionFile,
) -> io::Result<session::Summary> {
    let reader = BufReader::new(fs::File::open(&file.path)?);
    let mut summary = Summarizer::default();
    for line in reader.lines().map_while(Result::ok) {
        match serde_json::from_str::<Head<'_>>(&line) {
            // The preview needs the message content, which the fast form
            // skips; it is found within the first few lines.
            Ok(head) if !(summary.preview.is_none() && head.is_main_user()) => summary.add(head),
            // Fields of an unexpected type, or the first user message.
            _ => {
                if let Ok(entry) = serde_json::from_str::<Value>(&line) {
                    summary.add(Head::of(&entry));
                }
            }
        }
    }
    Ok(summary.finish(file))
}

/// The fields of one transcript entry a summary reads.
#[derive(Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Head<'a> {
    #[serde(rename = "type", borrow)]
    kind: Option<Cow<'a, str>>,
    #[serde(borrow)]
    timestamp: Option<Cow<'a, str>>,
    #[serde(borrow)]
    cwd: Option<Cow<'a, str>>,
    is_sidechain: Option<bool>,
    is_meta: Option<bool>,
    #[serde(borrow)]
    custom_title: Option<Cow<'a, str>>,
    #[serde(borrow)]
    ai_title: Option<Cow<'a, str>>,
    #[serde(borrow)]
    message: Option<MessageHead<'a>>,
    /// The first text of a user message, read only from a parsed entry.
    #[serde(skip)]
    text: Option<String>,
}

#[derive(Default, Deserialize)]
struct MessageHead<'a> {
    #[serde(borrow)]
    model: Option<Cow<'a, str>>,
}

impl<'a> Head<'a> {
    /// Reads the fields from a parsed entry, ignoring any of the wrong type.
    fn of(entry: &'a Value) -> Self {
        let text = |key: &str| entry.get(key).and_then(Value::as_str).map(Cow::Borrowed);
        let flag = |key: &str| entry.get(key).and_then(Value::as_bool);
        let message = entry.get("message");
        let kind = text("type");
        Self {
            text: (kind.as_deref() == Some("user"))
                .then(|| {
                    message
                        .and_then(|message| message.get("content"))
                        .and_then(first_text)
                })
                .flatten(),
            kind,
            timestamp: text("timestamp"),
            cwd: text("cwd"),
            is_sidechain: flag("isSidechain"),
            is_meta: flag("isMeta"),
            custom_title: text("customTitle"),
            ai_title: text("aiTitle"),
            message: message.map(|message| MessageHead {
                model: message
                    .get("model")
                    .and_then(Value::as_str)
                    .map(Cow::Borrowed),
            }),
        }
    }

    /// See [`is_main`].
    fn is_main(&self) -> bool {
        self.is_sidechain != Some(true) && self.is_meta != Some(true)
    }

    fn is_main_user(&self) -> bool {
        self.kind.as_deref() == Some("user") && self.is_main()
    }
}

/// Collects a summary from a transcript's entries, in order.
#[derive(Default)]
struct Summarizer {
    preview: Option<String>,
    custom_title: Option<String>,
    ai_title: Option<String>,
    cwd: Option<PathBuf>,
    model: Option<String>,
    created: Option<i64>,
}

impl Summarizer {
    fn add(&mut self, head: Head<'_>) {
        if self.created.is_none() {
            self.created = head.timestamp.as_deref().and_then(timestamp_millis);
        }
        if self.cwd.is_none() {
            self.cwd = head.cwd.as_deref().map(PathBuf::from);
        }
        match head.kind.as_deref() {
            Some("custom-title") => self.custom_title = head.custom_title.map(Cow::into_owned),
            Some("ai-title") => self.ai_title = head.ai_title.map(Cow::into_owned),
            Some("user") if self.preview.is_none() && head.is_main() => self.preview = head.text,
            Some("assistant") if head.is_main() => {
                let name = head.message.and_then(|message| message.model);
                if let Some(name) = name.filter(|name| !name.starts_with('<')) {
                    self.model = Some(name.into_owned());
                }
            }
            _ => {}
        }
    }

    fn finish(self, file: &SessionFile) -> session::Summary {
        session::Summary {
            id: file.id.clone(),
            provider: crate::providers::claude::PROVIDER_ID.to_owned(),
            title: self.custom_title.or(self.ai_title),
            preview: self.preview.unwrap_or_default(),
            cwd: self.cwd.unwrap_or_default(),
            model: self.model,
            effort: None,
            status: session::Status::NotLoaded,
            created_at: self.created.map_or(file.modified, |ms| ms / 1000),
            updated_at: file.modified,
            source: None,
        }
    }
}

/// A user or assistant entry of the main conversation, not a sub-agent's
/// side chain or an injected meta message.
pub(in crate::providers::claude) fn is_main(entry: &Value) -> bool {
    let flag = |key: &str| entry.get(key).and_then(Value::as_bool) == Some(true);
    !flag("isSidechain") && !flag("isMeta")
}

pub(in crate::providers::claude) fn safe_id(id: &str) -> bool {
    !id.is_empty()
        && id != "."
        && id != ".."
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
}

fn first_text(content: &Value) -> Option<String> {
    match content {
        Value::String(text) => Some(text.clone()),
        Value::Array(blocks) => blocks
            .iter()
            .find(|block| block.get("type").and_then(Value::as_str) == Some("text"))
            .and_then(|block| block.get("text").and_then(Value::as_str))
            .map(str::to_owned),
        _ => None,
    }
}

fn encode(cwd: &Path) -> String {
    cwd.to_string_lossy()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect()
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn encodes_working_directories_like_claude_code() {
        assert_eq!(
            encode(Path::new("/work/projects/stubb")),
            "-work-projects-stubb"
        );
        assert_eq!(
            encode(Path::new("/tmp/stubb_test.ws")),
            "-tmp-stubb-test-ws"
        );
    }

    #[test]
    fn summarizes_a_transcript() {
        let file = SessionFile {
            id: "s1".into(),
            path: PathBuf::new(),
            modified: 99,
        };
        let entries = vec![
            json!({ "type": "queue-operation", "timestamp": "1970-01-01T00:00:10.000Z" }),
            json!({ "type": "user", "cwd": "/repo", "message": { "content": "fix the bug" } }),
            json!({ "type": "assistant", "message": { "model": "claude-sonnet-4-6", "content": [] } }),
            json!({ "type": "ai-title", "aiTitle": "Bug fix" }),
        ];
        let summary = summary(&file, &entries);
        assert_eq!(summary.title.as_deref(), Some("Bug fix"));
        assert_eq!(summary.preview, "fix the bug");
        assert_eq!(summary.cwd, PathBuf::from("/repo"));
        assert_eq!(summary.model.as_deref(), Some("claude-sonnet-4-6"));
        assert_eq!((summary.created_at, summary.updated_at), (10, 99));
    }

    #[test]
    fn reads_the_same_summary_line_by_line() {
        let dir = std::env::temp_dir().join(format!("stubb-summary-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&dir).unwrap();
        let entries = vec![
            json!({ "type": "queue-operation", "timestamp": "1970-01-01T00:00:10.000Z" }),
            // A tool result before the first text, and a meta message.
            json!({ "type": "user", "cwd": "/repo", "message": { "content": [{ "type": "tool_result" }] } }),
            json!({ "type": "user", "isMeta": true, "message": { "content": "injected" } }),
            json!({ "type": "user", "message": { "content": [{ "type": "text", "text": "fix the \"bug\"" }] } }),
            json!({ "type": "assistant", "message": { "model": "claude-sonnet-4-6", "content": [] } }),
            // A side chain's model and a synthetic one are not the session's.
            json!({ "type": "assistant", "isSidechain": true, "message": { "model": "claude-haiku-4-5" } }),
            json!({ "type": "assistant", "message": { "model": "<synthetic>" } }),
            // Fields of an unexpected type are ignored, not the whole line.
            json!({ "type": "ai-title", "aiTitle": "Bug fix", "cwd": 7, "message": "text" }),
            json!({ "type": "custom-title", "customTitle": "Renamed" }),
        ];
        let path = dir.join("s1.jsonl");
        let mut text: String = entries.iter().map(|entry| format!("{entry}\n")).collect();
        text.push_str("{\"type\": \"user\", partly written");
        fs::write(&path, text).unwrap();
        let file = SessionFile {
            id: "s1".into(),
            path,
            modified: 99,
        };

        let read = read_summary(&file).unwrap();
        let parsed = summary(&file, &entries);
        fs::remove_dir_all(&dir).unwrap();
        assert_eq!(read, parsed);
        assert_eq!(read.title.as_deref(), Some("Renamed"));
        assert_eq!(read.preview, "fix the \"bug\"");
        assert_eq!(read.cwd, PathBuf::from("/repo"));
        assert_eq!(read.model.as_deref(), Some("claude-sonnet-4-6"));
        assert_eq!(read.created_at, 10);
    }
}
