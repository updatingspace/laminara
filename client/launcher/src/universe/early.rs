//! The game's own loading window drawn in the launcher's style. The build
//! delivers the drawing as a jar, the launcher switches FML to it.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use laminara_core::launch::LAUNCH_PROFILE_NAME;
use serde::{Deserialize, Serialize};

/// The jar reaches into private fields of FML, so each one fits exactly one FML.
const KNOWN: &[(&str, &str)] = &[("universe-dusk-0.1.0.jar", "4.0.45")];
const JAR_PREFIX: &str = "universe-dusk-";
const OURS: &str = "\"universe_dusk\"";
const STOCK: &str = "\"fmlearlywindow\"";
const PROVIDER: &str = "earlyWindowProvider";
const CONTROL: &str = "earlyWindowControl";
const STILL: &str = "-Duniverse.still=true";

/// Values FML had before the switch, exactly as they were written.
#[derive(Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
struct Before {
    provider: Option<String>,
    control: Option<String>,
}

/// The isolated player directory is never a source of executable files.
pub fn prepare_isolated(game_dir: &Path, profile: &Path, selected: bool) -> io::Result<bool> {
    if selected {
        if fml_version(profile).as_deref() != Some(KNOWN[0].1) {
            return Err(io::Error::other("incompatible FML provider"));
        }
        switch_on(game_dir)?;
    } else {
        switch_off(game_dir)?;
    }
    Ok(selected)
}

/// Leaves the game with either a matching jar and its provider or with neither.
/// Runs after the files are verified. Returns whether the jar will draw.
pub fn prepare(game_dir: &Path) -> io::Result<bool> {
    let fml = fml_version(game_dir);
    let jars = jars(&game_dir.join("mods"))?;
    let fitting = KNOWN
        .iter()
        .filter(|(_, version)| fml.as_deref() == Some(*version))
        .filter_map(|(name, _)| jars.iter().find(|jar| jar.ends_with(name)))
        .next_back();
    // The switch back comes first: a provider without its jar is still a stock window.
    let switched = match fitting {
        Some(_) => switch_on(game_dir),
        None => switch_off(game_dir),
    };
    let keep = fitting.filter(|_| switched.is_ok());
    for jar in jars.iter().filter(|jar| Some(*jar) != keep) {
        tracing::warn!(jar = %jar.display(), ?fml, "экран загрузки не подходит к сборке, убираю");
        remove(jar)?;
    }
    switched.map(|()| fitting.is_some())
}

pub fn jvm_args(drawn: bool, still: bool) -> Vec<String> {
    (drawn && still)
        .then(|| STILL.to_string())
        .into_iter()
        .collect()
}

fn fml_version(game_dir: &Path) -> Option<String> {
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Profile {
        #[serde(default)]
        game_args: Vec<String>,
    }
    let text = fs::read(game_dir.join(LAUNCH_PROFILE_NAME)).ok()?;
    let profile: Profile = serde_json::from_slice(&text).ok()?;
    let mut args = profile.game_args.into_iter();
    args.find(|arg| arg == "--fml.fmlVersion")?;
    args.next()
}

fn jars(mods: &Path) -> io::Result<Vec<PathBuf>> {
    let entries = match fs::read_dir(mods) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(vec![]),
        Err(error) => return Err(error),
    };
    let mut found = vec![];
    for entry in entries {
        let entry = entry?;
        let name = entry.file_name().to_string_lossy().to_lowercase();
        if name.starts_with(JAR_PREFIX) && name.ends_with(".jar") {
            found.push(entry.path());
        }
    }
    Ok(found)
}

/// Build files are read-only, and Windows refuses to delete those.
fn remove(file: &Path) -> io::Result<()> {
    #[cfg(windows)]
    {
        let mut permissions = fs::metadata(file)?.permissions();
        permissions.set_readonly(false);
        fs::set_permissions(file, permissions)?;
    }
    fs::remove_file(file)
}

fn config(game_dir: &Path) -> PathBuf {
    game_dir.join("config").join("fml.toml")
}

fn memo(game_dir: &Path) -> PathBuf {
    game_dir.join("config").join("universe-dusk.json")
}

fn read_config(file: &Path) -> io::Result<String> {
    match fs::read_to_string(file) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(String::new()),
        other => other,
    }
}

fn switch_on(game_dir: &Path) -> io::Result<()> {
    let file = config(game_dir);
    let text = read_config(&file)?;
    let provider = value(&text, PROVIDER);
    if provider.as_deref() != Some(OURS) {
        let before = Before {
            provider,
            control: value(&text, CONTROL),
        };
        let json = serde_json::to_vec_pretty(&before)?;
        super::prefs::write_whole(&memo(game_dir), &json)?;
    }
    let after = with_value(&text, CONTROL, "true");
    let after = with_value(&after, PROVIDER, OURS);
    write_changed(&file, &text, &after)
}

fn switch_off(game_dir: &Path) -> io::Result<()> {
    let (file, memo) = (config(game_dir), memo(game_dir));
    let text = read_config(&file)?;
    // Another provider is the player's own choice, made after the switch.
    if value(&text, PROVIDER).as_deref() == Some(OURS) {
        let before: Before = fs::read(&memo)
            .ok()
            .and_then(|json| serde_json::from_slice(&json).ok())
            .unwrap_or_default();
        let mut after = with_value(&text, PROVIDER, before.provider.as_deref().unwrap_or(STOCK));
        if let Some(control) = before.control {
            after = with_value(&after, CONTROL, &control);
        }
        write_changed(&file, &text, &after)?;
    }
    match fs::remove_file(memo) {
        Err(error) if error.kind() != io::ErrorKind::NotFound => Err(error),
        _ => Ok(()),
    }
}

fn write_changed(file: &Path, before: &str, after: &str) -> io::Result<()> {
    if before == after {
        return Ok(());
    }
    super::prefs::write_whole(file, after.as_bytes())
}

/// The key and value of one top-level line. FML writes single-line values here.
fn entry(line: &str) -> Option<(&str, &str)> {
    let (key, value) = line.split_once('=')?;
    let value = match value.trim_start().strip_prefix('"') {
        Some(rest) => &value.trim_start()[..rest.find('"')? + 2],
        None => value.split('#').next()?.trim(),
    };
    Some((key.trim(), value))
}

fn is_table(line: &str) -> bool {
    line.trim_start().starts_with('[')
}

fn value(text: &str, key: &str) -> Option<String> {
    text.lines()
        .take_while(|line| !is_table(line))
        .filter_map(entry)
        .find(|(name, _)| *name == key)
        .map(|(_, value)| value.to_string())
}

/// Changes one top-level key. Every other byte stays as it was.
fn with_value(text: &str, key: &str, value: &str) -> String {
    let newline = if text.contains("\r\n") { "\r\n" } else { "\n" };
    let fresh = format!("{key} = {value}");
    let (mut out, mut placed, mut tables) = (String::new(), false, false);
    for line in text.split_inclusive('\n') {
        if is_table(line) && !tables {
            tables = true;
            if !placed {
                out.push_str(&fresh);
                out.push_str(newline);
                placed = true;
            }
        }
        match entry(line) {
            Some((name, old)) if !tables && !placed && name == key => {
                placed = true;
                if old == value {
                    out.push_str(line);
                } else {
                    let end = &line[line.trim_end_matches(['\r', '\n']).len()..];
                    out.push_str(&fresh);
                    out.push_str(end);
                }
            }
            _ => out.push_str(line),
        }
    }
    if !placed {
        if !out.is_empty() && !out.ends_with('\n') {
            out.push_str(newline);
        }
        out.push_str(&fresh);
        out.push_str(newline);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    const TOML: &str = "#Should we control the window\nearlyWindowControl = false\nmaxThreads = -1\n#Early window provider\nearlyWindowProvider = \"fmlearlywindow\"\nearlyWindowWidth = 1000\n[dependencyOverrides]\nearlyWindowProvider = \"nested\"\n";
    const JAR: &str = "mods/universe-dusk-0.1.0.jar";

    fn game(fml: &str, toml: Option<&str>) -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir_all(dir.path().join("mods")).unwrap();
        fs::create_dir_all(dir.path().join("config")).unwrap();
        set_fml(dir.path(), fml);
        fs::write(dir.path().join(JAR), b"jar").unwrap();
        fs::write(dir.path().join("mods/sodium.jar"), b"other").unwrap();
        if let Some(toml) = toml {
            fs::write(config(dir.path()), toml).unwrap();
        }
        dir
    }

    fn set_fml(game: &Path, fml: &str) {
        let json = format!(r#"{{"gameArgs":["--fml.fmlVersion","{fml}","--launchTarget","x"]}}"#);
        fs::write(game.join(LAUNCH_PROFILE_NAME), json).unwrap();
    }

    fn toml(game: &Path) -> String {
        fs::read_to_string(config(game)).unwrap()
    }

    #[test]
    fn isolated_start_never_removes_or_loads_a_dusk_jar_from_the_public_folder() {
        let game = game("4.0.45", Some("earlyWindowControl=true\n"));
        let stray = game.path().join("mods/universe-dusk-personal.jar");
        fs::write(&stray, b"personal").unwrap();
        assert!(!prepare_isolated(game.path(), game.path(), false).unwrap());
        assert_eq!(fs::read(&stray).unwrap(), b"personal");
        assert!(game.path().join(JAR).exists());
        assert!(!toml(game.path()).contains(OURS));
    }

    #[test]
    fn a_matching_jar_changes_two_keys_and_nothing_else() {
        let game = game("4.0.45", Some(TOML));
        for _ in 0..2 {
            assert!(prepare(game.path()).unwrap());
            assert_eq!(
                toml(game.path()),
                TOML.replacen("= false", "= true", 1).replacen(
                    "fmlearlywindow",
                    "universe_dusk",
                    1
                )
            );
        }
        assert!(game.path().join(JAR).exists());
    }

    #[test]
    fn another_fml_removes_the_jar_and_returns_the_old_values() {
        let game = game("4.0.45", Some(TOML));
        prepare(game.path()).unwrap();
        prepare(game.path()).unwrap();
        set_fml(game.path(), "4.0.46");
        assert!(!prepare(game.path()).unwrap());
        assert_eq!(toml(game.path()), TOML);
        assert!(!game.path().join(JAR).exists());
        assert!(!memo(game.path()).exists());
        assert!(game.path().join("mods/sodium.jar").exists());
    }

    #[test]
    fn a_build_without_the_jar_gets_the_stock_window_back() {
        let game = game(
            "4.0.45",
            Some("earlyWindowProvider = \"universe_dusk\"\r\nx = 1\r\n"),
        );
        fs::remove_file(game.path().join(JAR)).unwrap();
        assert!(!prepare(game.path()).unwrap());
        assert_eq!(
            toml(game.path()),
            "earlyWindowProvider = \"fmlearlywindow\"\r\nx = 1\r\n"
        );
    }

    #[test]
    fn a_provider_chosen_later_is_kept() {
        let game = game("4.0.45", Some(TOML));
        prepare(game.path()).unwrap();
        let own = TOML.replacen("fmlearlywindow", "dummyprovider", 1);
        fs::write(config(game.path()), &own).unwrap();
        fs::remove_file(game.path().join(JAR)).unwrap();
        prepare(game.path()).unwrap();
        assert_eq!(toml(game.path()), own);
    }

    #[test]
    fn other_versions_of_the_jar_never_reach_the_game() {
        let game = game("4.0.45", Some(TOML));
        let old = game.path().join("mods/Universe-Dusk-0.0.9.jar");
        fs::write(&old, b"old").unwrap();
        let mut locked = fs::metadata(&old).unwrap().permissions();
        locked.set_readonly(true);
        fs::set_permissions(&old, locked).unwrap();
        assert!(prepare(game.path()).unwrap());
        assert!(!old.exists() && game.path().join(JAR).exists());
    }

    #[test]
    fn an_unwritable_config_takes_the_jar_out() {
        let game = game("4.0.45", None);
        fs::create_dir(config(game.path())).unwrap();
        assert!(prepare(game.path()).is_err());
        assert!(!game.path().join(JAR).exists());
    }

    #[test]
    fn a_missing_config_is_started_and_a_game_without_the_jar_is_left_alone() {
        let fresh = game("4.0.45", None);
        assert!(prepare(fresh.path()).unwrap());
        assert_eq!(
            toml(fresh.path()),
            "earlyWindowControl = true\nearlyWindowProvider = \"universe_dusk\"\n"
        );
        let empty = tempfile::tempdir().unwrap();
        assert!(!prepare(empty.path()).unwrap());
        assert_eq!(fs::read_dir(empty.path()).unwrap().count(), 0);
    }

    #[test]
    fn stillness_is_passed_only_to_the_drawing_jar() {
        assert_eq!(jvm_args(true, true), [STILL]);
        assert!(jvm_args(true, false).is_empty() && jvm_args(false, true).is_empty());
    }
}
