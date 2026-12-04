use super::*;

struct Fixture(PathBuf);

impl Fixture {
    fn new() -> Self {
        let root = std::env::temp_dir().join(format!("buzzprint-index-{}", new_id()));
        fs::create_dir(&root).unwrap();
        for path in ["captures/.orig", "recordings/.meta"] {
            fs::create_dir_all(root.join(path)).unwrap();
        }
        Self(root)
    }

    fn store(&self) -> Store {
        Store {
            settings: Settings::default(),
            raw_settings: Map::new(),
            capture_dir: self.0.join("captures"),
            orig_dir: self.0.join("captures/.orig"),
            record_dir: self.0.join("recordings"),
            record_meta_dir: self.0.join("recordings/.meta"),
            cache: None,
            rec_cache: None,
            library_index: None,
            revision: 1,
        }
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

// El índice solo lee los primeros 24 bytes del PNG.
fn png_header(width: u32, height: u32) -> Vec<u8> {
    let mut header = b"\x89PNG\r\n\x1a\n\x00\x00\x00\x0dIHDR".to_vec();
    header.extend_from_slice(&width.to_be_bytes());
    header.extend_from_slice(&height.to_be_bytes());
    header
}

#[test]
fn local_mutations_keep_unrelated_captures_in_memory() {
    let fixture = Fixture::new();
    let mut store = fixture.store();
    let original = store.add_png(&png_header(640, 480), "Pantalla").unwrap();
    let unrelated = store.add_png(&png_header(160, 90), "Región").unwrap();
    assert_eq!(store.all().len(), 2);
    // A full rescan on save, edit or delete would discover this unrelated change immediately.
    fs::remove_file(&unrelated.path).unwrap();

    let new = store.add_png(&png_header(320, 240), "Región").unwrap();
    assert_eq!((new.width, new.height), (320, 240));
    assert_eq!(store.all().len(), 3);
    store.update_meta(&original, "pinned", Value::Bool(true)).unwrap();
    assert_eq!(store.all()[0].path, original.path);
    assert!(store.all()[0].pinned);
    fs::write(&new.orig_path, png_header(320, 240)).unwrap();
    assert!(store.reload_item(&new).unwrap().edited);
    fs::remove_file(&new.path).unwrap();
    assert!(store.reload_item(&new).is_none());
    assert!(store.find(&new.id).is_none());
    assert!(store.find(&unrelated.id).is_some());
}

#[test]
fn saved_index_reconciles_external_add_rename_edit_and_delete() {
    let fixture = Fixture::new();
    let mut store = fixture.store();
    let first = store.add_png(&png_header(640, 480), "Pantalla").unwrap();
    let removed = store.add_png(&png_header(160, 90), "Región").unwrap();
    let recording = store.record_dir.join("20261201_110000_001.mp4");
    fs::write(&recording, b"recording").unwrap();
    let video = store.add_recording("20261201_110000_001").unwrap();
    store.update_meta(&video, "duration", Value::String("12.5".into())).unwrap();

    let folders = store.library_folders();
    let index_path = fixture.0.join("library-index.json");
    let (initial, verified) = LibraryIndex::scan(folders.clone(), None).unwrap();
    assert!(verified);
    initial.save(&index_path).unwrap();
    let initial = LibraryIndex::load(&index_path, &folders).unwrap();
    assert_eq!(initial.recordings()[0].duration, 12.5);
    let mut mismatched = folders.clone();
    mismatched.captures = fixture.0.join("other-folder");
    assert!(LibraryIndex::load(&index_path, &mismatched).is_none());

    store.update_meta(&first, "title", Value::String("Edited from Explorer".into())).unwrap();
    let (metadata_only, _) = LibraryIndex::scan(folders.clone(), Some(&initial)).unwrap();
    assert!(!metadata_only.capture_files_changed(Some(&initial)));
    assert!(metadata_only.captures().iter().any(|it| it.path == first.path && it.title == "Edited from Explorer"));

    fs::remove_file(&removed.path).unwrap();
    let external = store.capture_dir.join("20261201_110000_002.PNG");
    fs::write(&external, png_header(1920, 1080)).unwrap();
    let renamed = recording.with_file_name("20261201_110000_003.mp4");
    fs::rename(&recording, &renamed).unwrap();
    let mut edited = png_header(800, 600);
    edited.push(0);
    fs::write(&first.path, edited).unwrap();
    let (updated, verified) = LibraryIndex::scan(folders.clone(), Some(&metadata_only)).unwrap();
    assert!(verified);
    assert!(updated.capture_files_changed(Some(&metadata_only)));
    let captures = updated.captures();
    assert_eq!(captures.len(), 2);
    assert!(captures.iter().any(|it| it.path == external));
    assert!(captures.iter().any(|it| it.path == first.path && it.width == 800));
    assert_eq!(updated.recordings()[0].path, renamed);
    assert_eq!(LibraryIndex::scan(folders, Some(&updated)).unwrap().0, updated);
}

#[test]
#[ignore = "medición local con archivos temporales"]
fn measure_library_with_160_captures() {
    use std::hint::black_box;
    use std::time::Instant;

    fn median_ms(mut measure: impl FnMut()) -> f64 {
        let mut samples = Vec::new();
        for _ in 0..35 {
            let start = Instant::now();
            measure();
            samples.push(start.elapsed().as_secs_f64() * 1_000.0);
        }
        samples.sort_by(f64::total_cmp);
        samples[samples.len() / 2]
    }

    let fixture = Fixture::new();
    let mut store = fixture.store();
    let png = png_header(1920, 1080);
    for n in 0..160 {
        let id = format!("20261201_100000_{n:03}");
        fs::write(store.capture_dir.join(format!("{id}.png")), &png).unwrap();
        fs::write(store.orig_dir.join(format!("{id}.json")), br#"{"title":"Captura de prueba","source":"Pantalla","section":"Pruebas","note":"Metadatos simulados","pinned":false}"#).unwrap();
    }
    let folders = store.library_folders();
    let (index, verified) = LibraryIndex::scan(folders.clone(), None).unwrap();
    assert!(verified);
    store.start_index(Some(index));
    assert_eq!(store.all().len(), 160);
    let memory = median_ms(|| { black_box(store.all().len()); });
    let full = median_ms(|| { black_box(read_folder(&folders.captures, &folders.originals, false)); });
    let verify = median_ms(|| {
        black_box(LibraryIndex::scan(folders.clone(), store.library_index.as_deref()).unwrap());
    });
    assert_eq!(store.all().len(), 160);
    println!("160 capturas, mediana de 35 muestras, ms: memoria={memory:.6} relectura={full:.3} verificacion_en_segundo_plano={verify:.3}");
}
