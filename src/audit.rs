//! Append-only, correlated audit events. Logging never changes an approval decision.
use crate::config;
use anyhow::{Context, Result, bail};
use fs2::FileExt;
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, VecDeque},
    fs::{self, File, OpenOptions},
    io::{BufRead, BufReader, Read, Seek, SeekFrom, Write},
    os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
    time::{SystemTime, UNIX_EPOCH},
};

pub fn request_id() -> String {
    static SEQUENCE: AtomicU64 = AtomicU64::new(0);
    format!(
        "{:x}-{:x}-{:x}",
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos(),
        std::process::id(),
        SEQUENCE.fetch_add(1, Ordering::Relaxed)
    )
}
// Evaluation captures audit events in memory instead of writing production logs.
tokio::task_local! { static CAPTURE: std::cell::RefCell<Vec<Value>>; }
pub(crate) async fn capture<F: std::future::Future>(future: F) -> (F::Output, Vec<Value>) {
    CAPTURE
        .scope(std::cell::RefCell::new(Vec::new()), async {
            let output = future.await;
            let events = CAPTURE.with(|events| events.take());
            (output, events)
        })
        .await
}

pub fn record(id: &str, event: &str, data: Value) {
    if CAPTURE
        .try_with(|events| {
            events
                .borrow_mut()
                .push(json!({"id":id,"event":event,"data":data}))
        })
        .is_ok()
    {
        return;
    }
    if let Err(error) = append(id, event, data) {
        eprintln!("any-auto: unable to write approval history: {error}");
    }
}
fn append(id: &str, event: &str, data: Value) -> Result<()> {
    let dir = config::log_dir();
    fs::create_dir_all(&dir)?;
    let now = chrono::Utc::now();
    let mut file = OpenOptions::new()
        .create(true)
        .append(true)
        .mode(0o600)
        .open(daily_path(&dir, now.date_naive()))?;
    file.set_permissions(fs::Permissions::from_mode(0o600))?;
    // One line per event, even when multiple hook processes and the daemon write together.
    file.lock_exclusive()?;
    let settings = config::reviewer_config().ok().map(|c| c.approver);
    let reviewer = if data["reviewer"].is_object() {
        data["reviewer"].clone()
    } else {
        json!({"provider":settings.as_ref().map(|c| c.provider),"model":settings.as_ref().and_then(|c| c.model.as_ref()),"effort_requested":settings.as_ref().and_then(|c| c.effort.as_ref())})
    };
    let entry = json!({"schema_version":3, "build_version":env!("CARGO_PKG_VERSION"),
        "agent":config::mode().agent(), "instance":config::instance(),
        "provider":reviewer["provider"],
        "model":reviewer["model"],
        "effort_requested":reviewer["effort_requested"], "id":id, "timestamp":now.to_rfc3339(),
        "mode":config::mode(), "event":event, "data":data});
    writeln!(file, "{entry}")?;
    Ok(())
}
#[derive(Default)]
pub struct Filter {
    pub limit: usize,
    pub decision: Option<String>,
    pub tool: Option<String>,
    pub conversation: Option<String>,
    pub agent: Option<String>,
    pub provider: Option<String>,
    pub instance: Option<String>,
    pub group_by: Option<Group>,
}
#[derive(Debug, Clone, Copy, clap::ValueEnum)]
pub enum Group {
    Agent,
    Provider,
    Model,
    Effort,
    Session,
    Instance,
}
impl Group {
    pub fn key(self) -> &'static str {
        match self {
            Self::Agent => "agent",
            Self::Provider => "provider",
            Self::Model => "model",
            Self::Effort => "effort_requested",
            Self::Session => "conversation_id",
            Self::Instance => "instance",
        }
    }
}
pub fn safe_text(text: &str) -> String {
    text.chars()
        .flat_map(|c| {
            if c.is_control() {
                c.escape_default().collect::<Vec<_>>()
            } else {
                vec![c]
            }
        })
        .collect()
}
pub fn daily_path(dir: &Path, date: chrono::NaiveDate) -> PathBuf {
    dir.join(format!("approvals-{date}.jsonl"))
}

/// Only the new dated format is supported; legacy and unrelated files are ignored.
pub(crate) fn paths(dir: &Path) -> Result<Vec<(chrono::NaiveDate, PathBuf)>> {
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e.into()),
    };
    let mut paths = Vec::new();
    for entry in entries {
        let entry = entry?;
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        let Some(date) = name
            .strip_prefix("approvals-")
            .and_then(|s| s.strip_suffix(".jsonl"))
        else {
            continue;
        };
        if let Ok(date) = chrono::NaiveDate::parse_from_str(date, "%Y-%m-%d")
            && daily_path(dir, date) == entry.path()
            && entry.file_type()?.is_file()
        {
            paths.push((date, entry.path()));
        }
    }
    paths.sort();
    Ok(paths)
}

/// Snapshot all lengths before reading, releasing locks before the potentially long scan.
pub(crate) fn scan(
    paths: impl IntoIterator<Item = PathBuf>,
    mut visit: impl FnMut(Value),
) -> Result<()> {
    let mut snapshots = Vec::new();
    for path in paths {
        let file = File::open(&path).with_context(|| format!("Cannot read {}", path.display()))?;
        FileExt::lock_shared(&file)?;
        let metadata = file.metadata()?;
        FileExt::unlock(&file)?;
        snapshots.push((path, metadata.len(), (metadata.dev(), metadata.ino())));
    }
    for (path, length, identity) in snapshots {
        let file = File::open(&path)?;
        let metadata = file.metadata()?;
        anyhow::ensure!(
            (metadata.dev(), metadata.ino()) == identity && metadata.len() >= length,
            "Log changed during scan; retry the command: {}",
            path.display()
        );
        let mut reader = BufReader::with_capacity(64 * 1024, file.take(length));
        let mut line = Vec::new();
        loop {
            line.clear();
            if reader.read_until(b'\n', &mut line)? == 0 {
                break;
            }
            // An interrupted writer may have left an incomplete final record.
            if line.last() == Some(&b'\n')
                && let Ok(value) = serde_json::from_slice::<Value>(&line)
            {
                visit(value);
            }
        }
    }
    Ok(())
}
fn events(visit: impl FnMut(Value)) -> Result<()> {
    scan(
        paths(&config::log_dir())?.into_iter().map(|(_, p)| p),
        visit,
    )
}
pub fn list(filter: &Filter) -> Result<Vec<Value>> {
    let mut groups: BTreeMap<String, VecDeque<Value>> = BTreeMap::new();
    events(|entry| {
        if let Some(record) = summary(&entry, filter) {
            let key = if matches!(filter.group_by, Some(Group::Agent)) {
                record["agent"].as_str().unwrap_or("unknown").to_owned()
            } else {
                String::new()
            };
            let records = groups.entry(key).or_default();
            records.push_back(record);
            if records.len() > filter.limit {
                records.pop_front();
            }
        }
    })?;
    let mut records: Vec<Value> = groups
        .into_values()
        .flat_map(|records| records.into_iter().rev())
        .collect();
    records.sort_by(|a, b| b["timestamp"].as_str().cmp(&a["timestamp"].as_str()));
    Ok(records)
}
fn summary(entry: &Value, filter: &Filter) -> Option<Value> {
    if entry["event"] != "hook_result" {
        return None;
    }
    let d = &entry["data"];
    if filter.agent.as_deref().is_some_and(|v| entry["agent"] != v)
        || filter
            .provider
            .as_deref()
            .is_some_and(|v| entry["provider"] != v)
        || filter
            .instance
            .as_deref()
            .is_some_and(|v| entry["instance"] != v)
    {
        return None;
    }
    if filter.decision.as_deref().is_some_and(|s| {
        let actual = d["output"]["decision"].as_str().unwrap_or("");
        if s == "allow" {
            !matches!(actual, "allow" | "auto_approve")
        } else {
            actual != s
        }
    }) || filter.tool.as_deref().is_some_and(|s| d["tool"] != s)
        || filter
            .conversation
            .as_deref()
            .is_some_and(|s| d["conversation_id"] != s)
    {
        return None;
    }
    Some(json!({"id":entry["id"], "timestamp":entry["timestamp"],
            "agent":entry["agent"], "provider":entry["provider"], "model":entry["model"], "effort_requested":entry["effort_requested"], "instance":entry["instance"],
            "mode":entry["mode"], "tool":d["tool"], "conversation_id":d["conversation_id"], "decision":d["output"]["decision"],
            "command":d["command"], "cwd":d["cwd"],
            "reason":d["output"]["reason"], "stage":d["stage"], "duration_ms":d["duration_ms"]}))
}
pub fn show(id: &str) -> Result<Value> {
    let mut records = Vec::new();
    events(|entry| {
        if entry["id"] == id {
            records.push(entry);
        }
    })?;
    if records.is_empty() {
        bail!("No approval logs found for ID {id}");
    }
    Ok(json!({"id":id,"events":records}))
}
pub fn print_list(filter: &Filter, json_output: bool) -> Result<()> {
    let records = list(filter)?;
    if let Some(group) = filter.group_by {
        let mut groups: BTreeMap<String, Vec<Value>> = BTreeMap::new();
        for record in records {
            groups
                .entry(
                    record[group.key()]
                        .as_str()
                        .unwrap_or("default/unknown")
                        .into(),
                )
                .or_default()
                .push(record);
        }
        if json_output {
            println!("{}", serde_json::to_string_pretty(&groups)?);
        } else {
            for (label, records) in groups {
                println!("{}: {}", group.key(), safe_text(&label));
                for record in records {
                    print_record(&record, false);
                }
            }
        }
    } else if json_output {
        println!("{}", serde_json::to_string_pretty(&records)?);
    } else if records.is_empty() {
        println!("No approval logs found.");
    } else {
        for record in records {
            print_record(&record, false);
        }
    }
    Ok(())
}
fn print_record(record: &Value, json_output: bool) {
    if json_output {
        println!("{record}");
    } else {
        // Escape control characters supplied by tool names/reasons before terminal display.
        let text = |key: &str| -> String {
            record[key]
                .as_str()
                .unwrap_or("")
                .chars()
                .flat_map(|c| {
                    if c.is_control() {
                        c.escape_default().collect::<Vec<_>>()
                    } else {
                        vec![c]
                    }
                })
                .collect()
        };
        println!(
            "{}  {}  {:9}  {}  stage={} agent={} provider={}\n  {}",
            text("timestamp"),
            text("id"),
            text("decision"),
            text("tool"),
            text("stage"),
            text("agent"),
            text("provider"),
            text("reason")
        );
        for key in ["command", "cwd"] {
            if record[key].as_str().is_some_and(|s| !s.is_empty()) {
                println!("  {key}: {}", text(key));
            }
        }
    }
}

/// Incremental reader retaining incomplete lines and reopening replaced/truncated files.
#[derive(Default)]
struct Tail {
    identity: Option<(u64, u64)>,
    offset: u64,
    pending: Vec<u8>,
}
impl Tail {
    fn poll(&mut self, path: &Path, mut visit: impl FnMut(Value)) -> Result<()> {
        let mut file = match File::open(path) {
            Ok(file) => file,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(e.into()),
        };
        FileExt::lock_shared(&file)?;
        let metadata = file.metadata()?;
        FileExt::unlock(&file)?;
        let identity = (metadata.dev(), metadata.ino());
        if self.identity != Some(identity) || metadata.len() < self.offset {
            self.identity = Some(identity);
            self.offset = 0;
            self.pending.clear();
        }
        file.seek(SeekFrom::Start(self.offset))?;
        let mut reader = BufReader::new(file.take(metadata.len() - self.offset));
        loop {
            let n = reader.read_until(b'\n', &mut self.pending)?;
            self.offset += n as u64;
            if n == 0 {
                break;
            }
            if self.pending.last() == Some(&b'\n') {
                if let Ok(entry) = serde_json::from_slice(&self.pending) {
                    visit(entry);
                }
                self.pending.clear();
            }
        }
        Ok(())
    }
}
#[derive(Default)]
struct DailyTail(BTreeMap<PathBuf, Tail>);
impl DailyTail {
    fn poll(&mut self, dir: &Path, mut visit: impl FnMut(Value)) -> Result<()> {
        for (_, path) in paths(dir)? {
            self.0
                .entry(path.clone())
                .or_default()
                .poll(&path, &mut visit)?;
        }
        Ok(())
    }
}

pub async fn follow(filter: &Filter, json_output: bool) -> Result<()> {
    let mut tail = DailyTail::default();
    let mut recent = VecDeque::new();
    tail.poll(&config::log_dir(), |entry| {
        if let Some(record) = summary(&entry, filter) {
            recent.push_back(record);
            if recent.len() > filter.limit {
                recent.pop_front();
            }
        }
    })?;
    // Follow mode prints oldest first, including the initial snapshot.
    for record in recent {
        print_record(&record, json_output);
    }
    std::io::stdout().flush()?;
    let mut interval = tokio::time::interval(std::time::Duration::from_millis(200));
    loop {
        tokio::select! {
            signal = tokio::signal::ctrl_c() => { signal?; return Ok(()); }
            _ = interval.tick() => {
                tail.poll(&config::log_dir(), |entry| {
                    if let Some(record) = summary(&entry, filter) { print_record(&record, json_output); }
                })?;
                std::io::stdout().flush()?;
            }
        }
    }
}

/// Do not persist user conversation text collected for authorization.
pub(crate) fn without_authorization(mut value: Value) -> Value {
    if let Some(object) = value.as_object_mut()
        && let Some(auth) = object.get_mut("authorization")
    {
        *auth = json!({"availability":auth["availability"],"content":"[not logged]"});
    }
    value
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn daily_tail_discovers_new_day_and_drains_previous_file() {
        let dir = tempfile::tempdir().unwrap();
        let first = daily_path(dir.path(), "2026-09-17".parse().unwrap());
        let second = daily_path(dir.path(), "2026-09-18".parse().unwrap());
        fs::write(&first, "{\"id\":1}\n{\"id\":").unwrap();
        let mut tail = DailyTail::default();
        let mut ids = Vec::new();
        tail.poll(dir.path(), |v| ids.push(v["id"].as_u64().unwrap()))
            .unwrap();
        assert_eq!(ids, vec![1]);
        fs::write(&second, "{\"id\":3}\n").unwrap();
        writeln!(OpenOptions::new().append(true).open(first).unwrap(), "2}}").unwrap();
        tail.poll(dir.path(), |v| ids.push(v["id"].as_u64().unwrap()))
            .unwrap();
        assert_eq!(ids, vec![1, 2, 3]);
        tail.poll(dir.path(), |v| ids.push(v["id"].as_u64().unwrap()))
            .unwrap();
        assert_eq!(ids, vec![1, 2, 3]);
    }
}
