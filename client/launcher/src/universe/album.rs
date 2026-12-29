//! The photo album. It updates apart from the launcher and the game: a new
//! revision replaces the old one only after every file has been checked.

use std::path::{Path, PathBuf};

use laminara_core::album::{AlbumSource, AlbumTrouble};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use super::prefs::write_whole;

const LARGEST_PHOTO: usize = 4 << 20;
const MOST_PHOTOS: usize = 24;
const LONGEST_SIDE: u32 = 4096;

const MANIFEST: &[u8] = include_bytes!("../../album/manifest.json");
const FILES: [(&str, &[u8]); 6] = [
    ("sunset.png", include_bytes!("../../album/sunset.png")),
    ("finik.png", include_bytes!("../../album/finik.png")),
    ("hall.png", include_bytes!("../../album/hall.png")),
    ("ice.png", include_bytes!("../../album/ice.png")),
    ("winter.png", include_bytes!("../../album/winter.png")),
    ("eclipse.png", include_bytes!("../../album/eclipse.png")),
];
/// The ring between the towers: the launcher mark and the sign-in backdrop.
pub const ORIGIN: &str = "eclipse";

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Entry {
    pub file: String,
    pub caption: String,
    #[serde(default)]
    pub saved: Option<String>,
    #[serde(default)]
    pub headline: Vec<String>,
    #[serde(default)]
    pub story: String,
    #[serde(default)]
    pub tone: String,
    #[serde(default)]
    pub icon: String,
    pub sha256: String,
    /// Bytes of the file, when the list tells them.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub size: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Manifest {
    pub revision: u64,
    pub photos: Vec<Entry>,
}

#[derive(Clone)]
pub struct Photo {
    pub entry: Entry,
    pub bytes: std::sync::Arc<[u8]>,
}

#[derive(Clone)]
pub struct Album {
    pub revision: u64,
    pub photos: Vec<Photo>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tone {
    Rose,
    Clay,
    Pine,
    Sky,
    Night,
}

impl Entry {
    pub fn tone(&self) -> Tone {
        match self.tone.as_str() {
            "rose" => Tone::Rose,
            "clay" => Tone::Clay,
            "pine" => Tone::Pine,
            "sky" => Tone::Sky,
            _ => Tone::Night,
        }
    }

    /// Two short lines, or the plain caption when they do not fit the layout.
    pub fn title(&self) -> (String, String) {
        match self.headline.as_slice() {
            [first, second] if first.chars().count() <= 14 && second.chars().count() <= 14 => {
                (first.clone(), second.clone())
            }
            _ => (self.caption.clone(), String::new()),
        }
    }

    pub fn date(&self) -> String {
        const MONTHS: [&str; 12] = [
            "января",
            "февраля",
            "марта",
            "апреля",
            "мая",
            "июня",
            "июля",
            "августа",
            "сентября",
            "октября",
            "ноября",
            "декабря",
        ];
        use chrono::Datelike;
        self.saved
            .as_deref()
            .and_then(|saved| chrono::DateTime::parse_from_rfc3339(saved).ok())
            .map(|saved| saved.to_utc())
            .map(|saved| {
                format!(
                    "{} {} {}",
                    saved.day(),
                    MONTHS[saved.month0() as usize],
                    saved.year()
                )
            })
            .unwrap_or_default()
    }

    pub fn story(&self) -> String {
        self.story.chars().take(150).collect()
    }
}

fn parse(text: &[u8]) -> Option<Manifest> {
    let manifest: Manifest = serde_json::from_slice(text).ok()?;
    let plain = |entry: &Entry| {
        !entry.file.is_empty()
            && !entry.file.starts_with('.')
            && !entry.file.contains(['/', '\\', ':'])
            && entry.sha256.len() == 64
            && entry.sha256.bytes().all(|byte| byte.is_ascii_hexdigit())
    };
    (!manifest.photos.is_empty()
        && manifest.photos.len() <= MOST_PHOTOS
        && manifest.photos.iter().all(plain))
    .then_some(manifest)
}

/// Size, checksum and picture header. The full decode happens on display.
fn sound(entry: &Entry, bytes: &[u8]) -> bool {
    let digest: String = Sha256::digest(bytes)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    bytes.len() <= LARGEST_PHOTO
        && digest.eq_ignore_ascii_case(&entry.sha256)
        && image::ImageReader::new(std::io::Cursor::new(bytes))
            .with_guessed_format()
            .ok()
            .and_then(|reader| reader.into_dimensions().ok())
            .is_some_and(|(width, height)| {
                (1..=LONGEST_SIDE).contains(&width) && (1..=LONGEST_SIDE).contains(&height)
            })
}

impl Album {
    pub fn embedded() -> Self {
        let manifest = parse(MANIFEST).expect("bundled album");
        Album {
            revision: manifest.revision,
            photos: manifest
                .photos
                .into_iter()
                .filter_map(|entry| {
                    let (_, bytes) = FILES.iter().find(|(name, _)| *name == entry.file)?;
                    Some(Photo {
                        entry,
                        bytes: (*bytes).into(),
                    })
                })
                .collect(),
        }
    }

    /// The last checked album on disk, or the bundled one.
    pub fn open(data_dir: &Path) -> Self {
        let bundled = Album::embedded();
        Album::cached(&folder(data_dir))
            .filter(|album| album.revision >= bundled.revision)
            .unwrap_or(bundled)
    }

    fn cached(folder: &Path) -> Option<Self> {
        let manifest = parse(&std::fs::read(folder.join("manifest.json")).ok()?)?;
        let photos = manifest
            .photos
            .into_iter()
            .map(|entry| {
                let bytes = std::fs::read(photo_file(folder, &entry)).ok()?;
                sound(&entry, &bytes).then(|| Photo {
                    entry,
                    bytes: bytes.into(),
                })
            })
            .collect::<Option<Vec<_>>>()?;
        Some(Album {
            revision: manifest.revision,
            photos,
        })
    }

    pub fn origin(&self) -> Option<usize> {
        self.photos
            .iter()
            .position(|photo| photo.entry.icon == ORIGIN)
    }
}

fn folder(data_dir: &Path) -> PathBuf {
    data_dir.join("album")
}

fn photo_file(folder: &Path, entry: &Entry) -> PathBuf {
    folder.join(format!("{}.img", entry.sha256.to_lowercase()))
}

/// What is going on with a new revision.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Progress {
    Loading {
        done: u64,
        /// Known only when the list names the size of every new file.
        total: Option<u64>,
        file: usize,
        files: usize,
    },
    Verifying,
}

/// The album changes on the server while it is being read. More rounds than
/// this mean that something is wrong there.
const ROUNDS: usize = 3;

/// Fetches a newer revision. Photos already known by checksum are not
/// downloaded again. Any fault leaves the current album in place.
pub async fn refresh(
    source: &AlbumSource,
    data_dir: &Path,
    current: &Album,
    report: impl Fn(Progress),
) -> Result<Option<Album>, AlbumTrouble> {
    let mut text = source.manifest().await?;
    for _ in 0..ROUNDS {
        let manifest =
            parse(&text).ok_or_else(|| AlbumTrouble::Untrusted("malformed list".into()))?;
        if manifest.revision <= current.revision {
            return Ok(None);
        }
        let found = collect(source, data_dir, current, &manifest, &report).await;
        // The list was replaced meanwhile: start over with the new set.
        let again = source.manifest().await?;
        if again != text {
            text = again;
            continue;
        }
        let photos = found?;
        report(Progress::Verifying);
        store(&folder(data_dir), &text, &photos)
            .map_err(|error| AlbumTrouble::Storage(error.to_string()))?;
        return Ok(Some(Album {
            revision: manifest.revision,
            photos,
        }));
    }
    Err(AlbumTrouble::ServerFailed(
        "the list changes all the time".into(),
    ))
}

async fn collect(
    source: &AlbumSource,
    data_dir: &Path,
    current: &Album,
    manifest: &Manifest,
    report: &impl Fn(Progress),
) -> Result<Vec<Photo>, AlbumTrouble> {
    let folder = folder(data_dir);
    let mut known: Vec<Option<std::sync::Arc<[u8]>>> = manifest
        .photos
        .iter()
        .map(|entry| {
            current
                .photos
                .iter()
                .find(|photo| photo.entry.sha256.eq_ignore_ascii_case(&entry.sha256))
                .map(|photo| photo.bytes.clone())
                // Left by an attempt that was cut.
                .or_else(|| {
                    let bytes = std::fs::read(photo_file(&folder, entry)).ok()?;
                    sound(entry, &bytes).then(|| bytes.into())
                })
        })
        .collect();
    let missing: Vec<usize> = (0..known.len()).filter(|&i| known[i].is_none()).collect();
    let total: Option<u64> = missing.iter().map(|&i| manifest.photos[i].size).sum();
    let mut before = 0u64;
    for (number, &index) in missing.iter().enumerate() {
        let entry = &manifest.photos[index];
        let tell = |got: u64| {
            report(Progress::Loading {
                done: before + got,
                total,
                file: number + 1,
                files: missing.len(),
            });
        };
        tell(0);
        let bytes = source.photo(&entry.file, LARGEST_PHOTO, tell).await?;
        if entry.size.is_some_and(|size| size != bytes.len() as u64) || !sound(entry, &bytes) {
            return Err(AlbumTrouble::Damaged(entry.file.clone()));
        }
        before += bytes.len() as u64;
        write_whole(&photo_file(&folder, entry), &bytes)
            .map_err(|error| AlbumTrouble::Storage(error.to_string()))?;
        known[index] = Some(bytes.into());
    }
    manifest
        .photos
        .iter()
        .zip(known)
        .map(|(entry, bytes)| {
            let bytes = bytes.ok_or_else(|| AlbumTrouble::Damaged(entry.file.clone()))?;
            sound(entry, &bytes)
                .then(|| Photo {
                    entry: entry.clone(),
                    bytes,
                })
                .ok_or_else(|| AlbumTrouble::Damaged(entry.file.clone()))
        })
        .collect()
}

/// The list is written last, so the switch happens at once.
fn store(folder: &Path, text: &[u8], photos: &[Photo]) -> std::io::Result<()> {
    for photo in photos {
        let file = photo_file(folder, &photo.entry);
        if !file.exists() {
            write_whole(&file, &photo.bytes)?;
        }
    }
    write_whole(&folder.join("manifest.json"), text)?;
    // Removed photos must not stay on the disk.
    for old in std::fs::read_dir(folder)?.flatten() {
        let path = old.path();
        if path.extension().is_some_and(|kind| kind == "img")
            && !photos
                .iter()
                .any(|photo| photo_file(folder, &photo.entry) == path)
        {
            let _ = std::fs::remove_file(path);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::universe::mock::Files;

    fn picture(shade: u8) -> Vec<u8> {
        let mut out = std::io::Cursor::new(Vec::new());
        image::RgbImage::from_pixel(4, 4, image::Rgb([shade; 3]))
            .write_to(&mut out, image::ImageFormat::Png)
            .unwrap();
        out.into_inner()
    }

    fn listing(revision: u64, photos: &[(&str, &[u8])]) -> Vec<u8> {
        let photos = photos
            .iter()
            .map(|(name, bytes)| Entry {
                file: name.to_string(),
                caption: "Кадр".into(),
                saved: None,
                headline: vec![],
                story: String::new(),
                tone: String::new(),
                icon: String::new(),
                sha256: Sha256::digest(bytes)
                    .iter()
                    .map(|byte| format!("{byte:02x}"))
                    .collect(),
                size: Some(bytes.len() as u64),
            })
            .collect();
        serde_json::to_vec(&Manifest { revision, photos }).unwrap()
    }

    #[test]
    fn the_bundled_album_is_whole() {
        let album = Album::embedded();
        assert_eq!(album.photos.len(), 6);
        assert!(album.photos.iter().all(|p| sound(&p.entry, &p.bytes)));
        assert_eq!(album.photos[0].entry.date(), "27 апреля 2025");
        assert_eq!(
            album.photos[0].entry.title(),
            ("Крылья".into(), "на закате".into())
        );
        assert_eq!(album.origin(), Some(5));
    }

    #[tokio::test]
    async fn a_new_revision_arrives_and_a_bad_one_does_not() {
        let dir = tempfile::tempdir().unwrap();
        let start = Album::open(dir.path());
        let photo = picture(9);
        let files = Files::start(vec![
            ("/manifest.json".into(), listing(5, &[("new.png", &photo)])),
            ("/new.png".into(), photo.clone()),
        ]);
        let source = AlbumSource::new(&files.address, "").unwrap();
        let fresh = refresh(&source, dir.path(), &start, |_| {})
            .await
            .unwrap()
            .unwrap();
        assert_eq!((fresh.revision, fresh.photos.len()), (5, 1));
        assert_eq!(Album::open(dir.path()).revision, 5, "kept after a restart");
        assert!(
            refresh(&source, dir.path(), &fresh, |_| {})
                .await
                .unwrap()
                .is_none()
        );

        files.replace(vec![
            (
                "/manifest.json".into(),
                listing(6, &[("bad.png", b"other")]),
            ),
            ("/bad.png".into(), photo),
        ]);
        assert!(refresh(&source, dir.path(), &fresh, |_| {}).await.is_err());
        assert_eq!(Album::open(dir.path()).revision, 5, "the last good album");
    }

    #[tokio::test]
    async fn no_connection_keeps_the_album() {
        let dir = tempfile::tempdir().unwrap();
        let source = AlbumSource::new("http://127.0.0.1:9/", "").unwrap();
        assert!(
            refresh(&source, dir.path(), &Album::embedded(), |_| {})
                .await
                .is_err()
        );
        assert_eq!(Album::open(dir.path()).photos.len(), 6);
    }

    #[tokio::test]
    async fn a_cut_download_goes_on_and_counts_real_bytes() {
        let dir = tempfile::tempdir().unwrap();
        let start = Album::open(dir.path());
        let (one, two) = (picture(1), picture(2));
        let kept = start.photos[0].clone();
        let mut set: Manifest =
            serde_json::from_slice(&listing(5, &[("1.png", &one), ("2.png", &two)])).unwrap();
        set.photos.push(kept.entry.clone());
        let text = serde_json::to_vec(&set).unwrap();
        // The second photo is not on the server yet.
        let files = Files::start(vec![
            ("/manifest.json".into(), text.clone()),
            ("/1.png".into(), one.clone()),
        ]);
        let source = AlbumSource::new(&files.address, "").unwrap();
        let seen = std::cell::RefCell::new(Vec::new());
        let tell = |step| seen.borrow_mut().push(step);
        assert!(matches!(
            refresh(&source, dir.path(), &start, tell).await,
            Err(AlbumTrouble::ServerFailed(_))
        ));
        assert_eq!(Album::open(dir.path()).revision, start.revision);
        // The bundled photo is known, so two files are new.
        assert!(seen.borrow().contains(&Progress::Loading {
            done: one.len() as u64,
            total: Some((one.len() + two.len()) as u64),
            file: 1,
            files: 2
        }));

        // Next time only the missing photo is asked for.
        seen.borrow_mut().clear();
        files.replace(vec![
            ("/manifest.json".into(), text),
            ("/2.png".into(), two.clone()),
        ]);
        let fresh = refresh(&source, dir.path(), &start, tell)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(fresh.photos.len(), 3);
        let whole = Progress::Loading {
            done: two.len() as u64,
            total: Some(two.len() as u64),
            file: 1,
            files: 1,
        };
        assert!(seen.borrow().contains(&whole), "{seen:?}");
        assert_eq!(seen.borrow().last(), Some(&Progress::Verifying));
    }

    #[test]
    fn a_file_name_cannot_leave_the_folder() {
        let mut manifest: Manifest = serde_json::from_slice(MANIFEST).unwrap();
        manifest.photos[0].file = "../evil.png".into();
        assert!(parse(&serde_json::to_vec(&manifest).unwrap()).is_none());
    }
}
