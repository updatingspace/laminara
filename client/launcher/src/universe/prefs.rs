//! Choices the Laminara config has no place for. Kept beside it on this device.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

const FILE: &str = "universe.json";

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct ProjectPrefs {
    /// `None` follows the chosen effects.
    pub memory_gib: Option<u32>,
    /// File name inside `shaderpacks`. `None` is the pack from the build.
    pub shader: Option<String>,
    /// Remember the last manual combination when a ready-made set is active.
    pub custom_bits: Option<u8>,
    /// A manual combination may be identical to one of the ready-made sets.
    pub custom_active: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
struct Saved {
    projects: BTreeMap<String, ProjectPrefs>,
    /// Account uuid to project id.
    selected: BTreeMap<String, String>,
}

pub struct Prefs {
    file: PathBuf,
    saved: Saved,
}

impl Prefs {
    pub fn open(data_dir: &Path) -> Self {
        let file = data_dir.join(FILE);
        let saved = match std::fs::read(&file) {
            Ok(text) => serde_json::from_slice(&text).unwrap_or_else(|error| {
                tracing::warn!(%error, "настройки проектов не прочитались, беру исходные");
                let _ = std::fs::rename(&file, file.with_extension("json.broken"));
                Saved::default()
            }),
            Err(_) => Saved::default(),
        };
        Prefs { file, saved }
    }

    pub fn project(&self, id: &str) -> ProjectPrefs {
        self.saved.projects.get(id).cloned().unwrap_or_default()
    }

    pub fn has_project(&self, id: &str) -> bool {
        self.saved.projects.contains_key(id)
    }

    pub fn save_project(&mut self, id: &str, prefs: ProjectPrefs) -> std::io::Result<()> {
        let mut next = self.saved.clone();
        next.projects.insert(id.into(), prefs);
        self.commit(next)
    }

    pub fn selected(&self, account: &str) -> Option<&str> {
        self.saved.selected.get(account).map(String::as_str)
    }

    pub fn select(&mut self, account: &str, project: &str) -> std::io::Result<()> {
        if self.selected(account) == Some(project) {
            return Ok(());
        }
        let mut next = self.saved.clone();
        next.selected.insert(account.into(), project.into());
        self.commit(next)
    }

    fn commit(&mut self, next: Saved) -> std::io::Result<()> {
        let text = serde_json::to_vec_pretty(&next).map_err(std::io::Error::other)?;
        write_whole(&self.file, &text)?;
        self.saved = next;
        Ok(())
    }
}

/// Replaces a file in one step so a crash leaves the previous version.
pub fn write_whole(file: &Path, bytes: &[u8]) -> std::io::Result<()> {
    if let Some(parent) = file.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let draft = file.with_extension(format!("{}.tmp", std::process::id()));
    std::fs::write(&draft, bytes)?;
    std::fs::rename(&draft, file)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn projects_and_accounts_are_remembered_apart() {
        let dir = tempfile::tempdir().unwrap();
        let mut prefs = Prefs::open(dir.path());
        let manual = ProjectPrefs {
            memory_gib: Some(9),
            shader: Some("Мой.zip".into()),
            custom_bits: Some(0b1011010),
            custom_active: true,
        };
        prefs.save_project("aef", manual.clone()).unwrap();
        prefs.select("rowan", "vanilla").unwrap();

        let again = Prefs::open(dir.path());
        assert!(again.has_project("aef"));
        assert!(!again.has_project("vanilla"));
        assert_eq!(again.project("aef"), manual);
        assert_eq!(again.project("vanilla"), ProjectPrefs::default());
        assert_eq!(again.selected("rowan"), Some("vanilla"));
        assert_eq!(again.selected("lumi"), None);
    }

    #[test]
    fn a_damaged_file_is_set_aside() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join(FILE), "{oops").unwrap();
        assert_eq!(
            Prefs::open(dir.path()).project("aef"),
            ProjectPrefs::default()
        );
        assert!(dir.path().join("universe.json.broken").exists());
    }
}
