//! Release-local diagnostics. Neither the session transport nor log files are used.
use laminara_core::{platform, privatefile, update};
use serde::{Deserialize, Serialize};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;
use std::{fs, sync::OnceLock};
use uuid::Uuid;

const ENDPOINT: &str = "https://universe.updspace.com/v1/launcher-results";
const MAX_QUEUED: usize = 32;
const MAX_AGE: Duration = Duration::from_secs(7 * 86400);
pub const OBSERVED: &str = "UNIVERSE_OBSERVED_START";

pub fn enabled() -> bool {
    !cfg!(feature = "demo") && option_env!("UU_DIAGNOSTICS") == Some("1")
}

#[derive(Clone, Copy, Serialize, Deserialize, Debug, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Stage {
    Launch,
    Update,
}

#[derive(Clone, Copy, Serialize, Deserialize, Debug, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Outcome {
    Ok,
    Network,
    Storage,
    Verification,
    InstallError,
    Crash,
    StartupError,
    Timeout,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Event {
    channel: String,
    version: String,
    platform: String,
    installation: String,
    attempt: String,
    stage: Stage,
    outcome: Outcome,
}

fn version(text: &str) -> bool {
    let mut parts = text.split('.');
    parts.clone().count() == 3 && parts.all(|v| v.parse::<u32>().is_ok_and(|n| n.to_string() == v))
}

fn random_id(text: &str) -> bool {
    Uuid::parse_str(text).is_ok_and(|id| {
        id.get_version() == Some(uuid::Version::Random)
            && id.get_variant() == uuid::Variant::RFC4122
            && id.to_string() == text
    })
}

fn installation(dir: &Path, channel: &str, release: &str) -> io::Result<String> {
    if !matches!(channel, "preview" | "stable") || !version(release) {
        return Err(io::ErrorKind::InvalidData.into());
    }
    fs::create_dir_all(dir)?;
    let path = dir.join(format!("installation-{channel}-{release}"));
    match fs::File::create_new(&path) {
        Ok(mut file) => {
            let id = Uuid::new_v4().to_string();
            file.write_all(id.as_bytes())?;
            Ok(id)
        }
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
            let meta = path.symlink_metadata()?;
            if !meta.is_file() || meta.len() != 36 {
                return Err(io::ErrorKind::InvalidData.into());
            }
            let id = fs::read_to_string(path)?;
            if !random_id(&id) {
                return Err(io::ErrorKind::InvalidData.into());
            }
            Ok(id)
        }
        Err(error) => Err(error),
    }
}

// Read only our own queue entries. Never forward the original bytes from disk.
fn queued(dir: &Path) -> io::Result<Vec<(PathBuf, Event)>> {
    let mut items = Vec::new();
    for entry in fs::read_dir(dir)?.flatten() {
        let path = entry.path();
        let name = entry.file_name();
        let Some(id) = name
            .to_str()
            .and_then(|s| s.strip_prefix("attempt-"))
            .filter(|id| random_id(id))
        else {
            continue;
        };
        let Ok(meta) = path.symlink_metadata() else {
            continue;
        };
        if !meta.is_file() {
            continue;
        }
        if meta.len() > 640 || meta.modified()?.elapsed().is_ok_and(|age| age >= MAX_AGE) {
            let _ = fs::remove_file(path);
            continue;
        }
        let Ok(data) = fs::read(&path) else { continue };
        if let Ok(e) = serde_json::from_slice::<Event>(&data)
            && e.attempt == id
            && random_id(&e.installation)
            && e.attempt != e.installation
            && matches!(e.channel.as_str(), "preview" | "stable")
            && e.platform == platform::current_key()
            && version(&e.version)
        {
            items.push((path, e));
        } else {
            let _ = fs::remove_file(path);
        }
    }
    Ok(items)
}

fn enqueue(dir: &Path, release: &str, stage: Stage, outcome: Outcome) -> io::Result<()> {
    let installation = installation(dir, update::CHANNEL, release)?;
    if queued(dir)?.len() >= MAX_QUEUED {
        return Ok(());
    }
    let event = Event {
        channel: update::CHANNEL.to_owned(),
        version: release.to_owned(),
        platform: platform::current_key(),
        installation,
        attempt: Uuid::new_v4().to_string(),
        stage,
        outcome,
    };
    let path = dir.join(format!("attempt-{}", event.attempt));
    privatefile::write(&path, &serde_json::to_vec(&event)?)
}

async fn send(dir: PathBuf, endpoint: &str) {
    static SERIAL: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
    let _guard = SERIAL.lock().await;
    let Ok(Ok(events)) = tokio::task::spawn_blocking(move || queued(&dir)).await else {
        return;
    };
    if events.is_empty() {
        return;
    }
    let Ok(client) = reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(4))
        .build()
    else {
        return;
    };
    for (path, event) in events.into_iter().take(MAX_QUEUED) {
        let Ok(response) = client.post(endpoint).json(&event).send().await else {
            break;
        };
        match response.status().as_u16() {
            204 | 400 | 413 | 422 => {
                let _ = fs::remove_file(path);
            }
            _ => break,
        }
    }
}

fn schedule(dir: PathBuf) {
    // Unit tests drive send() explicitly against a loopback listener.
    if cfg!(test) {
        return;
    }
    crate::runtime::get().spawn(async move {
        // A replaced process may exit first. The next launch drains the same queue.
        tokio::time::sleep(Duration::from_secs(1)).await;
        send(dir, ENDPOINT).await;
    });
}

pub fn result(data: &Path, release: &str, stage: Stage, outcome: Outcome) {
    if !enabled() {
        return;
    }
    let dir = data.join("launcher-diagnostics");
    let _ = enqueue(&dir, release, stage, outcome);
    schedule(dir);
}

// Emit a single result even if the UI reports an error after its first event.
pub fn started(data: &Path, outcome: Outcome) {
    static START: OnceLock<()> = OnceLock::new();
    if !enabled() || START.set(()).is_err() {
        return;
    }
    if std::env::var_os(OBSERVED).is_some() {
        // The parent can report a timeout or crash even if the child never starts.
        schedule(data.join("launcher-diagnostics"));
    } else {
        result(data, crate::preload::VERSION, Stage::Launch, outcome);
    }
}

#[cfg(all(test, unix))]
pub(crate) fn assert_launch(data: &Path, release: &str, expected: Outcome) {
    let dir = data.join("launcher-diagnostics");
    if enabled() {
        let events = queued(&dir).unwrap();
        assert_eq!(events.len(), 1);
        let event = &events[0].1;
        assert_eq!(event.version, release);
        assert_eq!(event.channel, update::CHANNEL);
        assert_eq!(event.stage, Stage::Launch);
        assert_eq!(event.outcome, expected);
    } else {
        assert!(!dir.exists());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;
    use std::io::{BufRead, BufReader, Read};

    #[test]
    fn installations_are_random_per_release_and_channel() {
        let home = tempfile::tempdir().unwrap();
        let other = tempfile::tempdir().unwrap();
        let id = installation(home.path(), "stable", "2.7.5").unwrap();
        assert_eq!(id, installation(home.path(), "stable", "2.7.5").unwrap());
        assert_ne!(id, installation(home.path(), "preview", "2.7.5").unwrap());
        assert_ne!(id, installation(home.path(), "stable", "2.7.6").unwrap());
        assert_ne!(id, installation(other.path(), "stable", "2.7.5").unwrap());
        assert!(installation(home.path(), "preview", "../abc").is_err());
        assert!(installation(home.path(), "stable", "2.7.05").is_err());
    }

    #[test]
    fn repeated_failures_are_distinct_attempts_on_a_single_installation() {
        let dir = tempfile::tempdir().unwrap();
        for _ in 0..10 {
            enqueue(dir.path(), "2.7.5", Stage::Launch, Outcome::Crash).unwrap();
        }
        let items = queued(dir.path()).unwrap();
        assert_eq!(items.len(), 10);
        assert_eq!(
            items
                .iter()
                .map(|(_, e)| &e.installation)
                .collect::<HashSet<_>>()
                .len(),
            1
        );
        assert_eq!(
            items
                .iter()
                .map(|(_, e)| &e.attempt)
                .collect::<HashSet<_>>()
                .len(),
            10
        );
        for _ in 0..MAX_QUEUED {
            enqueue(dir.path(), "2.7.5", Stage::Update, Outcome::Storage).unwrap();
        }
        assert_eq!(queued(dir.path()).unwrap().len(), MAX_QUEUED);
    }

    #[test]
    fn stale_or_modified_reports_do_not_leave_the_queue_as_payloads() {
        let dir = tempfile::tempdir().unwrap();
        enqueue(dir.path(), "2.7.5", Stage::Update, Outcome::Storage).unwrap();
        let (file, item) = queued(dir.path()).unwrap().pop().unwrap();
        let mut tampered = serde_json::to_value(item).unwrap();
        tampered["log"] = serde_json::json!("must not leave the machine");
        fs::write(&file, tampered.to_string()).unwrap();
        assert!(queued(dir.path()).unwrap().is_empty());
        enqueue(dir.path(), "2.7.5", Stage::Update, Outcome::Storage).unwrap();
        let (file, _) = queued(dir.path()).unwrap().pop().unwrap();
        fs::File::options()
            .write(true)
            .open(file)
            .unwrap()
            .set_modified(std::time::SystemTime::now() - MAX_AGE - Duration::from_secs(5))
            .unwrap();
        assert!(queued(dir.path()).unwrap().is_empty());
    }

    #[tokio::test]
    async fn anonymous_delivery_reuses_the_attempt_without_cookies_or_log_data() {
        let dir = tempfile::tempdir().unwrap();
        enqueue(dir.path(), "2.7.5", Stage::Launch, Outcome::Timeout).unwrap();
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let endpoint = format!(
            "http://{}/v1/launcher-results",
            listener.local_addr().unwrap()
        );
        let server = std::thread::spawn(move || {
            let mut first = None;
            for n in 0..2 {
                let (stream, _) = listener.accept().unwrap();
                stream
                    .set_read_timeout(Some(Duration::from_secs(5)))
                    .unwrap();
                let mut reader = BufReader::new(stream);
                let mut len = None;
                loop {
                    let mut line = String::new();
                    assert_ne!(reader.read_line(&mut line).unwrap(), 0);
                    if line == "\r\n" {
                        break;
                    }
                    let line = line.to_ascii_lowercase();
                    assert!(!line.contains("authorization") && !line.contains("cookie"));
                    if let Some(size) = line.strip_prefix("content-length:") {
                        len = Some(size.trim().parse::<usize>().unwrap());
                    }
                }
                let mut bytes = vec![0; len.unwrap()];
                reader.read_exact(&mut bytes).unwrap();
                let event: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
                assert_eq!(event.as_object().unwrap().len(), 7);
                assert_eq!(event["stage"], "launch");
                assert_eq!(event["outcome"], "timeout");
                assert!(random_id(event["installation"].as_str().unwrap()));
                assert!(random_id(event["attempt"].as_str().unwrap()));
                if n == 0 {
                    first = Some(bytes);
                    continue;
                }
                assert_eq!(Some(bytes), first);
                reader
                    .get_mut()
                    .write_all(b"HTTP/1.1 204 No Content\r\nConnection: close\r\n\r\n")
                    .unwrap();
            }
        });
        send(dir.path().into(), &endpoint).await;
        assert_eq!(queued(dir.path()).unwrap().len(), 1);
        send(dir.path().into(), &endpoint).await;
        assert!(queued(dir.path()).unwrap().is_empty());
        server.join().unwrap();
    }
}
