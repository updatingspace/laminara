//! Shader packs the player adds and the two Iris settings that select one.

use std::fs::File;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};

const FOLDER: &str = "shaderpacks";
const LARGEST: u64 = 512 << 20;
const TAIL: usize = 66 << 10;

/// Packs live outside the game folder until launch, so a reinstall keeps them.
pub fn library(data_dir: &Path) -> PathBuf {
    data_dir.join(FOLDER)
}

pub fn list(folders: &[PathBuf]) -> Vec<String> {
    let mut names: Vec<String> = folders
        .iter()
        .filter_map(|folder| std::fs::read_dir(folder).ok())
        .flatten()
        .flatten()
        .filter(|entry| entry.path().is_file())
        .filter_map(|entry| entry.file_name().into_string().ok())
        .filter(|name| is_plain_zip(name))
        .collect();
    names.sort();
    names.dedup();
    names
}

fn is_plain_zip(name: &str) -> bool {
    name.to_lowercase().ends_with(".zip")
        && !name.starts_with('.')
        && !name.contains(['/', '\\', '\n', '\r'])
}

/// Copies a pack as is. An existing file with this name is never replaced.
pub fn add(source: &Path, library: &Path) -> Result<String, &'static str> {
    const NOT_A_PACK: &str = "Выбери ZIP с шейдер-паком.";
    const NOT_COPIED: &str = "Не удалось добавить файл. Проверь свободное место.";
    let name = source
        .file_name()
        .and_then(|name| name.to_str())
        .filter(|name| is_plain_zip(name))
        .ok_or(NOT_A_PACK)?;
    let size = source.metadata().map_err(|_| NOT_A_PACK)?.len();
    if size > LARGEST || !holds_shaders(source).unwrap_or(false) {
        return Err(NOT_A_PACK);
    }
    let target = library.join(name);
    if target.exists() {
        return if same_bytes(source, &target).unwrap_or(false) {
            Ok(name.into())
        } else {
            Err("Файл с таким именем уже добавлен. Переименуй новый ZIP.")
        };
    }
    std::fs::create_dir_all(library).map_err(|_| NOT_COPIED)?;
    let draft = library.join(format!(".{}.part", std::process::id()));
    std::fs::copy(source, &draft)
        .and_then(|_| std::fs::rename(&draft, &target))
        .map_err(|_| {
            let _ = std::fs::remove_file(&draft);
            NOT_COPIED
        })?;
    Ok(name.into())
}

/// Reads the ZIP directory only: a pack has a `shaders` folder at its root or
/// one folder below.
fn holds_shaders(path: &Path) -> io::Result<bool> {
    use std::io::{Seek, SeekFrom};
    let mut file = File::open(path)?;
    let mut head = [0; 4];
    file.read_exact(&mut head)?;
    if head != *b"PK\x03\x04" {
        return Ok(false);
    }
    let size = file.metadata()?.len();
    let back = (TAIL as u64).min(size);
    file.seek(SeekFrom::End(-(back as i64)))?;
    let mut tail = Vec::new();
    file.read_to_end(&mut tail)?;
    let Some(end) = tail.windows(4).rposition(|bytes| bytes == b"PK\x05\x06") else {
        return Ok(false);
    };
    let word = |at: usize| {
        tail.get(end + at..end + at + 4)
            .map(|bytes| u64::from(u32::from_le_bytes(bytes.try_into().unwrap())))
    };
    let (Some(length), Some(start)) = (word(12), word(16)) else {
        return Ok(false);
    };
    if start + length > size || length > 16 << 20 {
        return Ok(false);
    }
    file.seek(SeekFrom::Start(start))?;
    let mut directory = vec![0; length as usize];
    file.read_exact(&mut directory)?;
    let mut at = 0;
    while let Some(entry) = directory.get(at..at + 46) {
        if entry[..4] != *b"PK\x01\x02" {
            break;
        }
        let half = |at: usize| usize::from(u16::from_le_bytes([entry[at], entry[at + 1]]));
        let (name, extra, comment) = (half(28), half(30), half(32));
        let path = directory.get(at + 46..at + 46 + name).unwrap_or_default();
        let path = String::from_utf8_lossy(path);
        if path.split('/').take(2).any(|part| part == "shaders") && path.contains('/') {
            return Ok(true);
        }
        at += 46 + name + extra + comment;
    }
    Ok(false)
}

fn same_bytes(left: &Path, right: &Path) -> io::Result<bool> {
    if left.metadata()?.len() != right.metadata()?.len() {
        return Ok(false);
    }
    let (mut left, mut right) = (
        io::BufReader::new(File::open(left)?),
        io::BufReader::new(File::open(right)?),
    );
    let (mut a, mut b) = ([0; 8192], [0; 8192]);
    loop {
        let read = left.read(&mut a)?;
        if read == 0 {
            return Ok(true);
        }
        right.read_exact(&mut b[..read])?;
        if a[..read] != b[..read] {
            return Ok(false);
        }
    }
}

/// Puts the chosen pack where the game looks and points Iris at it.
pub fn prepare(
    game_dir: &Path,
    library: &Path,
    chosen: Option<&str>,
    enabled: bool,
) -> io::Result<()> {
    let folder = game_dir.join(FOLDER);
    if let Some(name) = chosen.filter(|_| enabled) {
        let (source, target) = (library.join(name), folder.join(name));
        if !target.exists() && source.is_file() {
            std::fs::create_dir_all(&folder)?;
            std::fs::copy(source, target)?;
        }
    }
    let pack = chosen
        .map(str::to_string)
        .filter(|name| folder.join(name).is_file())
        .or_else(|| bundled(&folder));
    let file = game_dir.join("config").join("iris.properties");
    if !enabled && !file.exists() {
        return Ok(());
    }
    let before = std::fs::read_to_string(&file).unwrap_or_default();
    let after = point_iris(&before, pack.as_deref(), enabled);
    if after != before {
        super::prefs::write_whole(&file, after.as_bytes())?;
    }
    Ok(())
}

fn bundled(folder: &Path) -> Option<String> {
    list(&[folder.to_path_buf()])
        .into_iter()
        .find(|name| name.to_lowercase().starts_with("complementary"))
}

/// Java properties: other keys, comments and their order stay untouched.
fn point_iris(before: &str, pack: Option<&str>, enabled: bool) -> String {
    let mut wanted = vec![("enableShaders", Some(enabled.to_string()))];
    if enabled {
        wanted.push(("shaderPack", pack.map(escape)));
    }
    let mut lines: Vec<String> = before.lines().map(str::to_string).collect();
    for (key, value) in wanted {
        let Some(value) = value else { continue };
        let line = format!("{key}={value}");
        let found = lines
            .iter_mut()
            .find(|line| line.split(['=', ':']).next().map(str::trim) == Some(key));
        match found {
            Some(old) => *old = line,
            None => lines.push(line),
        }
    }
    let mut out = Vec::new();
    for line in lines {
        let _ = writeln!(out, "{line}");
    }
    String::from_utf8(out).unwrap_or_default()
}

fn escape(value: &str) -> String {
    let mut out = String::new();
    for unit in value.encode_utf16() {
        match u8::try_from(unit) {
            Ok(b'\\') => out.push_str("\\\\"),
            Ok(byte) if (0x20..0x7f).contains(&byte) => out.push(byte as char),
            _ => out.push_str(&format!("\\u{unit:04X}")),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A stored (uncompressed) ZIP with one empty entry.
    fn zip(entry: &str) -> Vec<u8> {
        let name = entry.as_bytes();
        let length = (name.len() as u16).to_le_bytes();
        let mut out = b"PK\x03\x04".to_vec();
        out.extend([0; 22]);
        out.extend(length);
        out.extend([0; 2]);
        out.extend(name);
        let start = out.len() as u32;
        out.extend(b"PK\x01\x02");
        out.extend([0; 24]);
        out.extend(length);
        out.extend([0; 16]);
        out.extend(name);
        let size = out.len() as u32 - start;
        out.extend(b"PK\x05\x06");
        out.extend([0, 0, 0, 0, 1, 0, 1, 0]);
        out.extend(size.to_le_bytes());
        out.extend(start.to_le_bytes());
        out.extend([0; 2]);
        out
    }

    #[test]
    fn only_real_packs_are_added_and_nothing_is_overwritten() {
        let dir = tempfile::tempdir().unwrap();
        let library = dir.path().join("library");
        let pack = dir.path().join("Свой пак.zip");
        std::fs::write(&pack, zip("shaders/final.fsh")).unwrap();
        assert_eq!(add(&pack, &library).unwrap(), "Свой пак.zip");
        assert_eq!(add(&pack, &library).unwrap(), "Свой пак.zip");

        std::fs::write(&pack, zip("Pack/shaders/other.fsh")).unwrap();
        assert!(add(&pack, &library).unwrap_err().contains("уже добавлен"));
        assert_eq!(
            std::fs::read(library.join("Свой пак.zip")).unwrap(),
            zip("shaders/final.fsh")
        );

        for (name, bytes) in [
            ("mod.zip", zip("META-INF/mods.toml")),
            ("text.zip", b"hello".to_vec()),
            ("pack.rar", zip("shaders/final.fsh")),
        ] {
            let path = dir.path().join(name);
            std::fs::write(&path, bytes).unwrap();
            assert!(add(&path, &library).is_err(), "{name}");
        }
        assert_eq!(list(&[library]), ["Свой пак.zip"]);
    }

    #[test]
    fn iris_gets_the_pack_and_keeps_other_settings() {
        let dir = tempfile::tempdir().unwrap();
        let (game, library) = (dir.path().join("game"), dir.path().join("library"));
        std::fs::create_dir_all(game.join("config")).unwrap();
        std::fs::create_dir_all(&library).unwrap();
        std::fs::write(library.join("Свой.zip"), b"pack").unwrap();
        let file = game.join("config/iris.properties");
        std::fs::write(&file, "#note\nmaxShadowRenderDistance=20\nshaderPack=old\n").unwrap();

        prepare(&game, &library, Some("Свой.zip"), true).unwrap();
        assert_eq!(
            std::fs::read_to_string(&file).unwrap(),
            "#note\nmaxShadowRenderDistance=20\nshaderPack=\\u0421\\u0432\\u043E\\u0439.zip\nenableShaders=true\n"
        );
        assert!(game.join("shaderpacks/Свой.zip").is_file());

        prepare(&game, &library, None, false).unwrap();
        let off = std::fs::read_to_string(&file).unwrap();
        assert!(off.contains("enableShaders=false") && off.contains("shaderPack="));
    }

    #[test]
    fn a_game_without_shaders_gets_no_new_file() {
        let dir = tempfile::tempdir().unwrap();
        prepare(dir.path(), &dir.path().join("library"), None, false).unwrap();
        assert!(!dir.path().join("config").exists());
    }
}
