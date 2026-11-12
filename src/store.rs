//! Filesystem storage: config, session metadata, append-only event logs and
//! the rpi message transcript used to resume an agent's context.

use std::fs::{self, File, OpenOptions};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use rpi_agent::AgentMessage;

use crate::protocol::{AppConfig, SessionMeta, WireEvent};

#[derive(Clone, Debug)]
pub struct Store {
    sessions_dir: PathBuf,
    config_path: PathBuf,
}

impl Store {
    pub fn new(workspace: &Path) -> Result<Self> {
        let root = workspace.join(".rcode");
        let sessions_dir = root.join("sessions");
        fs::create_dir_all(&sessions_dir)
            .with_context(|| format!("create {}", sessions_dir.display()))?;
        Ok(Self {
            config_path: root.join("config.json"),
            sessions_dir,
        })
    }

    // ---- config ----

    pub fn load_config(&self, workspace: &Path, env_key: &str) -> AppConfig {
        let mut cfg: AppConfig = fs::read_to_string(&self.config_path)
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default();
        if cfg.workspace.is_empty() {
            cfg.workspace = workspace.to_string_lossy().to_string();
        }
        if cfg.api_key.is_empty() && !env_key.is_empty() {
            cfg.api_key = env_key.to_string();
        }
        cfg
    }

    pub fn save_config(&self, cfg: &AppConfig) -> Result<()> {
        fs::write(
            &self.config_path,
            serde_json::to_string_pretty(cfg).unwrap_or_default(),
        )
        .with_context(|| format!("write {}", self.config_path.display()))
    }

    // ---- session metadata ----

    pub fn list_sessions(&self) -> Vec<SessionMeta> {
        let mut out = Vec::new();
        let Ok(entries) = fs::read_dir(&self.sessions_dir) else {
            return out;
        };
        for entry in entries.flatten() {
            let meta_path = entry.path().join("meta.json");
            if let Ok(text) = fs::read_to_string(&meta_path) {
                if let Ok(meta) = serde_json::from_str::<SessionMeta>(&text) {
                    out.push(meta);
                }
            }
        }
        out.sort_by(|a, b| b.created_at.cmp(&a.created_at));
        out
    }

    pub fn save_meta(&self, meta: &SessionMeta) -> Result<()> {
        let dir = self.session_dir(&meta.id);
        fs::create_dir_all(&dir)?;
        fs::write(dir.join("meta.json"), serde_json::to_string_pretty(meta)?)
            .with_context(|| format!("write meta for {}", meta.id))
    }

    pub fn session_dir(&self, id: &str) -> PathBuf {
        self.sessions_dir.join(id)
    }

    /// Remove a whole session directory. Ids are generated as `s-<uuid>`;
    /// reject anything else so a crafted id cannot escape `sessions_dir`.
    pub fn delete_session(&self, id: &str) -> Result<()> {
        if id.is_empty()
            || id.len() > 128
            || !id
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
        {
            anyhow::bail!("invalid session id");
        }
        let dir = self.session_dir(id);
        match fs::remove_dir_all(&dir) {
            Ok(()) => Ok(()),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(err) => Err(err).with_context(|| format!("remove {}", dir.display())),
        }
    }

    pub fn events_path(&self, id: &str) -> PathBuf {
        self.session_dir(id).join("events.jsonl")
    }

    fn messages_path(&self, id: &str) -> PathBuf {
        self.session_dir(id).join("messages.json")
    }

    // ---- append-only event log ----

    pub fn append_event(&self, id: &str, event: &WireEvent) -> Result<()> {
        let mut file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(self.events_path(id))?;
        writeln!(file, "{}", serde_json::to_string(event)?)?;
        Ok(())
    }

    pub fn read_events(&self, id: &str, since: u64) -> Vec<WireEvent> {
        let Ok(file) = File::open(self.events_path(id)) else {
            return Vec::new();
        };
        BufReader::new(file)
            .lines()
            .map_while(Result::ok)
            .filter_map(|line| serde_json::from_str::<WireEvent>(&line).ok())
            .filter(|e| e.seq > since)
            .collect()
    }

    pub fn last_seq(&self, id: &str) -> u64 {
        self.read_events(id, 0).last().map(|e| e.seq).unwrap_or(0)
    }

    // ---- rpi message transcript (context resume) ----

    pub fn read_messages(&self, id: &str) -> Vec<AgentMessage> {
        fs::read_to_string(self.messages_path(id))
            .ok()
            .and_then(|s| serde_json::from_str::<Vec<AgentMessage>>(&s).ok())
            .unwrap_or_default()
    }

    pub fn save_messages(&self, id: &str, messages: &[AgentMessage]) -> Result<()> {
        fs::write(
            self.messages_path(id),
            serde_json::to_string_pretty(messages)?,
        )
        .with_context(|| format!("write messages for {}", id))
    }
}
