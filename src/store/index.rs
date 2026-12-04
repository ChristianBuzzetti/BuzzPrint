//! A local index of the capture and recording folders. File headers and JSON
//! metadata are read again only when the directory listing shows a change.

use std::collections::HashMap;
use std::fs;
use std::io;
use std::os::windows::fs::MetadataExt;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use super::{compare_items, item_kind, write_atomic, Item, Stamp};

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
pub struct LibraryFolders {
    pub captures: PathBuf,
    pub originals: PathBuf,
    pub recordings: PathBuf,
    pub recording_meta: PathBuf,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
struct FileStamp {
    created: u64,
    modified: u64,
    size: u64,
}

impl From<&fs::Metadata> for FileStamp {
    fn from(meta: &fs::Metadata) -> Self {
        Self { created: meta.creation_time(), modified: meta.last_write_time(), size: meta.file_size() }
    }
}

#[derive(Clone, Debug, PartialEq, Deserialize, Serialize)]
struct IndexedItem {
    file: FileStamp,
    json: Option<FileStamp>,
    image: Option<FileStamp>,
    item: Item,
}

#[derive(Debug, PartialEq, Deserialize, Serialize)]
pub struct LibraryIndex {
    folders: LibraryFolders,
    captures: Vec<IndexedItem>,
    recordings: Vec<IndexedItem>,
}

impl LibraryIndex {
    pub fn load(path: &Path, folders: &LibraryFolders) -> Option<Self> {
        let index: Self = serde_json::from_slice(&fs::read(path).ok()?).ok()?;
        (&index.folders == folders).then_some(index)
    }

    pub fn save(&self, path: &Path) -> io::Result<()> {
        let bytes = serde_json::to_vec(self).map_err(io::Error::other)?;
        write_atomic(path, &bytes)
    }

    pub fn scan(folders: LibraryFolders, previous: Option<&Self>) -> io::Result<(Self, bool)> {
        let previous = previous.filter(|index| index.folders == folders);
        let old_captures = previous.map_or(&[][..], |index| &index.captures);
        let old_recordings = previous.map_or(&[][..], |index| &index.recordings);
        let captures = scan_folder(&folders.captures, &folders.originals, false, old_captures);
        let recordings = scan_folder(&folders.recordings, &folders.recording_meta, true, old_recordings);
        if captures.is_err() && recordings.is_err() {
            return Err(captures.unwrap_err());
        }
        let captures_verified = captures.is_ok();
        Ok((Self {
            folders,
            captures: captures.unwrap_or_else(|_| old_captures.to_vec()),
            recordings: recordings.unwrap_or_else(|_| old_recordings.to_vec()),
        }, captures_verified))
    }

    pub fn captures(&self) -> Vec<Item> {
        self.captures.iter().map(|entry| entry.item.clone()).collect()
    }

    pub fn recordings(&self) -> Vec<Item> {
        self.recordings.iter().map(|entry| entry.item.clone()).collect()
    }

    pub fn capture_files_changed(&self, previous: Option<&Self>) -> bool {
        let Some(previous) = previous.filter(|index| index.folders == self.folders) else {
            return !self.captures.is_empty();
        };
        if previous.captures.len() != self.captures.len() {
            return true;
        }
        // Fijar una captura cambia el orden de la lista sin cambiar el contenido de los PNG.
        let old: HashMap<_, _> = previous.captures.iter().map(|entry| (&entry.item.path, entry.file)).collect();
        self.captures.iter().any(|entry| old.get(&entry.item.path) != Some(&entry.file))
    }
}

fn entries(dir: &Path) -> io::Result<impl Iterator<Item = io::Result<fs::DirEntry>>> {
    match fs::read_dir(dir) {
        Ok(entries) => Ok(Some(entries).into_iter().flatten()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None.into_iter().flatten()),
        Err(error) => Err(error),
    }
}

fn scan_folder(dir: &Path, side: &Path, recordings: bool, previous: &[IndexedItem]) -> io::Result<Vec<IndexedItem>> {
    let mut side_files = HashMap::new();
    for entry in entries(side)? {
        let entry = entry?;
        let path = entry.path();
        if path.extension().is_some_and(|ext| ext.eq_ignore_ascii_case("json") || ext.eq_ignore_ascii_case("png")) {
            side_files.insert(entry.file_name().to_string_lossy().to_lowercase(), FileStamp::from(&entry.metadata()?));
        }
    }
    let previous: HashMap<_, _> = previous.iter().map(|entry| (entry.item.path.as_path(), entry)).collect();
    let mut indexed = Vec::new();
    for entry in entries(dir)? {
        let entry = entry?;
        let path = entry.path();
        let Some(kind) = item_kind(&path, recordings) else { continue };
        let meta = entry.metadata()?;
        if meta.is_dir() {
            continue;
        }
        let file = FileStamp::from(&meta);
        let stem = path.file_stem().unwrap_or_default().to_string_lossy().to_lowercase();
        let json = side_files.get(&format!("{stem}.json")).copied();
        let image = side_files.get(&format!("{stem}.png")).copied();
        if let Some(old) = previous.get(path.as_path()) {
            if (old.file, old.json, old.image) == (file, json, image) {
                indexed.push((*old).clone());
                continue;
            }
        }
        let item = Item::read(path, side, kind, || meta.created().map(Stamp::from_system).unwrap_or_default());
        indexed.push(IndexedItem { file, json, image, item });
    }
    indexed.sort_by(|a, b| compare_items(&a.item, &b.item));
    Ok(indexed)
}
