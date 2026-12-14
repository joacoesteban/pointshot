use anyhow::Context as _;
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use image::imageops::FilterType;
use image::{ImageFormat, RgbaImage};
use serde::{Deserialize, Serialize};
use std::cmp::Reverse;
use std::io::{Cursor, ErrorKind};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard, PoisonError};
use tauri::http::{Method, Request, Response, StatusCode, header};
use tauri::{AppHandle, Manager, State};

// Bounding box of a thumbnail, in pixels, as in lib/image.ts.
const THUMBNAIL_SIZE: u32 = 480;
pub const SCHEME: &str = "shot";
const INDEX: &str = "index.json";

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ShotRecord {
    pub id: String,
    pub created_at: i64,
    pub url: String,
    pub title: String,
    pub width: u32,
    pub height: u32,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ShotDto {
    pub id: String,
    pub created_at: i64,
    pub url: String,
    pub title: String,
    pub width: u32,
    pub height: u32,
    pub thumbnail: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SavedShot {
    pub shot: ShotDto,
    pub evicted: Vec<String>,
}

#[derive(Clone, Debug)]
pub struct NewShotMeta {
    pub created_at: i64,
    pub url: String,
    pub title: String,
    pub width: u32,
    pub height: u32,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SaveShotInput {
    pub created_at: i64,
    pub url: String,
    pub title: String,
    pub width: u32,
    pub height: u32,
    pub image: String,
}

// IDs become file names, so anything that could name another path is refused.
pub fn is_valid_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 128
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

// Windows' WebView2 serves custom schemes as http://<scheme>.localhost.
#[cfg(target_os = "windows")]
pub fn protocol_url(kind: &str, id: &str) -> String {
    format!("http://{SCHEME}.localhost/{kind}/{id}")
}

#[cfg(not(target_os = "windows"))]
pub fn protocol_url(kind: &str, id: &str) -> String {
    format!("{SCHEME}://localhost/{kind}/{id}")
}

fn asset_of(path: &str) -> Option<(&str, &str)> {
    let path = path.split(['?', '#']).next().unwrap_or_default();
    let (kind, id) = path.trim_start_matches('/').split_once('/')?;
    let id = id.trim_end_matches('/');
    (matches!(kind, "full" | "thumb") && is_valid_id(id)).then_some((kind, id))
}

pub fn parse_protocol_url(url: &str) -> Option<(&str, &str)> {
    [
        "shot://localhost/",
        "http://shot.localhost/",
        "https://shot.localhost/",
    ]
    .into_iter()
    .find_map(|prefix| url.strip_prefix(prefix))
    .and_then(asset_of)
}

fn removed_quietly(path: &Path) -> std::io::Result<()> {
    match std::fs::remove_file(path) {
        Err(error) if error.kind() != ErrorKind::NotFound => Err(error),
        _ => Ok(()),
    }
}

fn thumbnail(image: &RgbaImage) -> anyhow::Result<Vec<u8>> {
    let (width, height) = image.dimensions();
    let scale = (THUMBNAIL_SIZE as f64 / width.max(height).max(1) as f64).min(1.0);
    let resized = match scale < 1.0 {
        true => image::imageops::resize(
            image,
            ((width as f64 * scale).round() as u32).max(1),
            ((height as f64 * scale).round() as u32).max(1),
            FilterType::Triangle,
        ),
        false => image.clone(),
    };
    let mut bytes = Vec::new();
    resized.write_to(&mut Cursor::new(&mut bytes), ImageFormat::WebP)?;
    Ok(bytes)
}

pub struct ShotStore {
    dir: PathBuf,
    records: Mutex<Vec<ShotRecord>>,
}

impl ShotStore {
    // A missing or unreadable index starts an empty library rather than failing the launch.
    pub fn open(dir: PathBuf) -> anyhow::Result<Self> {
        std::fs::create_dir_all(&dir)?;
        let mut records: Vec<ShotRecord> = std::fs::read(dir.join(INDEX))
            .ok()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .unwrap_or_default();
        records.sort_by_key(|record| Reverse(record.created_at));
        Ok(Self {
            dir,
            records: Mutex::new(records),
        })
    }

    pub fn for_app(app: &AppHandle) -> anyhow::Result<Self> {
        Self::open(app.path().app_data_dir()?.join("shots"))
    }

    fn records(&self) -> MutexGuard<'_, Vec<ShotRecord>> {
        self.records.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn file(&self, id: &str, extension: &str) -> PathBuf {
        self.dir.join(format!("{id}.{extension}"))
    }

    fn dto(record: &ShotRecord) -> ShotDto {
        let ShotRecord {
            id,
            created_at,
            url,
            title,
            width,
            height,
        } = record.clone();
        ShotDto {
            thumbnail: protocol_url("thumb", &id),
            id,
            created_at,
            url,
            title,
            width,
            height,
        }
    }

    // The rename replaces the index whole, so a crash mid-write leaves the previous one.
    fn persist(&self, records: &[ShotRecord]) -> anyhow::Result<()> {
        let temporary = self.dir.join(format!("{INDEX}.tmp"));
        std::fs::write(&temporary, serde_json::to_vec(records)?)?;
        std::fs::rename(&temporary, self.dir.join(INDEX))?;
        Ok(())
    }

    fn delete_files(&self, ids: &[String]) {
        ids.iter().filter(|id| is_valid_id(id)).for_each(|id| {
            removed_quietly(&self.file(id, "png")).ok();
            removed_quietly(&self.file(id, "webp")).ok();
        });
    }

    pub fn list(&self) -> Vec<ShotDto> {
        self.records().iter().map(Self::dto).collect()
    }

    pub fn get(&self, id: &str) -> Option<ShotDto> {
        self.records()
            .iter()
            .find(|record| record.id == id)
            .map(Self::dto)
    }

    pub fn save_rgba(
        &self,
        image: &RgbaImage,
        png_bytes: &[u8],
        meta: NewShotMeta,
        limit: usize,
    ) -> anyhow::Result<SavedShot> {
        let NewShotMeta {
            created_at,
            url,
            title,
            width,
            height,
        } = meta;
        let record = ShotRecord {
            id: uuid::Uuid::new_v4().to_string(),
            created_at,
            url,
            title,
            width,
            height,
        };
        let written = || -> anyhow::Result<()> {
            std::fs::write(self.file(&record.id, "png"), png_bytes)?;
            std::fs::write(self.file(&record.id, "webp"), thumbnail(image)?)?;
            Ok(())
        };
        let evicted = written().and_then(|()| {
            let mut records = self.records();
            // The sort is stable, so the new shot stays ahead of any taken at the same millisecond.
            let mut next = std::iter::once(record.clone())
                .chain(records.iter().cloned())
                .collect::<Vec<_>>();
            next.sort_by_key(|record| Reverse(record.created_at));
            let evicted = next
                .split_off(limit.max(1).min(next.len()))
                .into_iter()
                .map(|record| record.id)
                .collect::<Vec<_>>();
            self.persist(&next)?;
            *records = next;
            Ok(evicted)
        });
        match evicted {
            Ok(evicted) => {
                self.delete_files(&evicted);
                Ok(SavedShot {
                    shot: Self::dto(&record),
                    evicted,
                })
            }
            Err(error) => {
                self.delete_files(std::slice::from_ref(&record.id));
                Err(error)
            }
        }
    }

    pub fn save_png_bytes(
        &self,
        png_bytes: &[u8],
        meta: NewShotMeta,
        limit: usize,
    ) -> anyhow::Result<SavedShot> {
        let rgba = image::load_from_memory_with_format(png_bytes, ImageFormat::Png)?.to_rgba8();
        self.save_rgba(&rgba, png_bytes, meta, limit)
    }

    pub fn remove(&self, ids: &[String]) -> anyhow::Result<Vec<String>> {
        let removed = {
            let mut records = self.records();
            let (removed, kept): (Vec<_>, Vec<_>) = records
                .iter()
                .cloned()
                .partition(|record| ids.contains(&record.id));
            self.persist(&kept)?;
            *records = kept;
            removed
                .into_iter()
                .map(|record| record.id)
                .collect::<Vec<_>>()
        };
        self.delete_files(&removed);
        Ok(removed)
    }

    pub fn full_path(&self, id: &str) -> Option<PathBuf> {
        let path = self.file(id, "png");
        (is_valid_id(id) && path.is_file()).then_some(path)
    }

    // Shots saved without a thumbnail fall back to their full image.
    pub fn read_asset(&self, kind: &str, id: &str) -> Option<(Vec<u8>, &'static str)> {
        let read = |extension: &str, content_type: &'static str| {
            std::fs::read(self.file(id, extension))
                .ok()
                .map(|bytes| (bytes, content_type))
        };
        match (kind, is_valid_id(id)) {
            ("full", true) => read("png", "image/png"),
            ("thumb", true) => read("webp", "image/webp").or_else(|| read("png", "image/png")),
            _ => None,
        }
    }

    // Pages load these from the app's own origin, which differs from the scheme's, so every reply allows any origin.
    pub fn protocol_response(&self, request: &Request<Vec<u8>>) -> Response<Vec<u8>> {
        let response = Response::builder().header(header::ACCESS_CONTROL_ALLOW_ORIGIN, "*");
        let built = match *request.method() {
            Method::OPTIONS => response
                .status(StatusCode::NO_CONTENT)
                .header(header::ACCESS_CONTROL_ALLOW_METHODS, "GET, OPTIONS")
                .header(header::ACCESS_CONTROL_ALLOW_HEADERS, "*")
                .body(Vec::new()),
            _ => match asset_of(request.uri().path())
                .and_then(|(kind, id)| self.read_asset(kind, id))
            {
                Some((bytes, content_type)) => response
                    .status(StatusCode::OK)
                    .header(header::CONTENT_TYPE, content_type)
                    // An ID names one image for good, since shots are never edited in place.
                    .header(header::CACHE_CONTROL, "public, max-age=31536000, immutable")
                    .body(bytes),
                None => response.status(StatusCode::NOT_FOUND).body(Vec::new()),
            },
        };
        built.unwrap_or_else(|_| {
            let mut fallback = Response::new(Vec::new());
            *fallback.status_mut() = StatusCode::INTERNAL_SERVER_ERROR;
            fallback
        })
    }
}

#[tauri::command]
pub fn list_shots(store: State<'_, ShotStore>) -> Vec<ShotDto> {
    store.list()
}

#[tauri::command]
pub fn get_shot(store: State<'_, ShotStore>, id: String) -> Option<ShotDto> {
    store.get(&id)
}

#[tauri::command]
pub async fn save_shot(
    app: AppHandle,
    store: State<'_, ShotStore>,
    config: State<'_, crate::config::Config>,
    shot: SaveShotInput,
) -> Result<SavedShot, String> {
    let SaveShotInput {
        created_at,
        url,
        title,
        width,
        height,
        image,
    } = shot;
    let saved = || -> anyhow::Result<SavedShot> {
        let (_, data) = image
            .split_once(',')
            .context("the screenshot is not a data URL")?;
        let png_bytes = STANDARD.decode(data)?;
        store.save_png_bytes(
            &png_bytes,
            NewShotMeta {
                created_at,
                url,
                title,
                width,
                height,
            },
            config.shot_limit(),
        )
    };
    let saved = saved().map_err(|error| format!("{error:#}"))?;
    config.bump_shots_revision(&app);
    Ok(saved)
}

#[tauri::command]
pub async fn remove_shots(
    app: AppHandle,
    store: State<'_, ShotStore>,
    config: State<'_, crate::config::Config>,
    ids: Vec<String>,
) -> Result<Vec<String>, String> {
    let removed = store.remove(&ids).map_err(|error| format!("{error:#}"))?;
    config.bump_shots_revision(&app);
    Ok(removed)
}

#[tauri::command]
pub fn shot_image_url(store: State<'_, ShotStore>, id: String) -> Result<String, String> {
    store
        .get(&id)
        .ok_or_else(|| format!("shot {id} not found"))?;
    Ok(protocol_url("full", &id))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct Folder(PathBuf);

    impl Drop for Folder {
        fn drop(&mut self) {
            std::fs::remove_dir_all(&self.0).ok();
        }
    }

    fn folder() -> Folder {
        static COUNT: AtomicUsize = AtomicUsize::new(0);
        Folder(std::env::temp_dir().join(format!(
            "pointshot-store-{}-{}",
            std::process::id(),
            COUNT.fetch_add(1, Ordering::Relaxed)
        )))
    }

    fn png(width: u32, height: u32) -> (RgbaImage, Vec<u8>) {
        let image = RgbaImage::from_pixel(width, height, image::Rgba([200, 40, 90, 255]));
        let mut bytes = Vec::new();
        image
            .write_to(&mut Cursor::new(&mut bytes), ImageFormat::Png)
            .unwrap();
        (image, bytes)
    }

    fn meta(created_at: i64) -> NewShotMeta {
        NewShotMeta {
            created_at,
            url: "app:Finder".into(),
            title: "Finder".into(),
            width: 4,
            height: 2,
        }
    }

    fn saved(store: &ShotStore, created_at: i64, limit: usize) -> SavedShot {
        let (_, bytes) = png(4, 2);
        store
            .save_png_bytes(&bytes, meta(created_at), limit)
            .unwrap()
    }

    #[test]
    fn lists_newest_first_and_survives_reopening() {
        let Folder(dir) = &folder();
        let store = ShotStore::open(dir.clone()).unwrap();
        let older = saved(&store, 1, 10).shot;
        let newer = saved(&store, 2, 10).shot;
        let middle = saved(&store, 1, 10).shot;
        assert_eq!(
            store.list(),
            vec![newer.clone(), middle.clone(), older.clone()]
        );
        assert_eq!(newer.thumbnail, protocol_url("thumb", &newer.id));
        assert_eq!(store.get(&older.id), Some(older.clone()));
        assert_eq!(
            ShotStore::open(dir.clone()).unwrap().list(),
            vec![newer, middle, older]
        );
    }

    #[test]
    fn opens_empty_on_a_corrupt_index() {
        let Folder(dir) = &folder();
        std::fs::create_dir_all(dir).unwrap();
        std::fs::write(dir.join(INDEX), b"{not json").unwrap();
        assert_eq!(ShotStore::open(dir.clone()).unwrap().list(), vec![]);
    }

    #[test]
    fn writes_a_webp_thumbnail_within_the_bounding_box() {
        let Folder(dir) = &folder();
        let store = ShotStore::open(dir.clone()).unwrap();
        let (image, bytes) = png(1200, 300);
        let SavedShot { shot, .. } = store.save_rgba(&image, &bytes, meta(1), 10).unwrap();
        let (thumb, content_type) = store.read_asset("thumb", &shot.id).unwrap();
        assert_eq!(content_type, "image/webp");
        assert_eq!(&thumb[..4], b"RIFF");
        assert_eq!(&thumb[8..12], b"WEBP");
        let decoded = image::load_from_memory_with_format(&thumb, ImageFormat::WebP).unwrap();
        assert_eq!((decoded.width(), decoded.height()), (480, 120));
        assert_eq!(
            store.read_asset("full", &shot.id),
            Some((bytes, "image/png"))
        );
    }

    #[test]
    fn keeps_small_images_at_their_size() {
        let (image, _) = png(40, 20);
        let decoded =
            image::load_from_memory_with_format(&thumbnail(&image).unwrap(), ImageFormat::WebP)
                .unwrap();
        assert_eq!((decoded.width(), decoded.height()), (40, 20));
    }

    #[test]
    fn evicts_the_oldest_beyond_the_limit() {
        let Folder(dir) = &folder();
        let store = ShotStore::open(dir.clone()).unwrap();
        let oldest = saved(&store, 1, 2).shot;
        let middle = saved(&store, 2, 2).shot;
        let SavedShot { shot, evicted } = saved(&store, 3, 2);
        assert_eq!(evicted, vec![oldest.id.clone()]);
        assert_eq!(store.list(), vec![shot, middle]);
        assert!(!dir.join(format!("{}.png", oldest.id)).exists());
        assert!(!dir.join(format!("{}.webp", oldest.id)).exists());
    }

    #[test]
    fn removes_records_and_files() {
        let Folder(dir) = &folder();
        let store = ShotStore::open(dir.clone()).unwrap();
        let kept = saved(&store, 1, 10).shot;
        let gone = saved(&store, 2, 10).shot;
        let removed = store
            .remove(&[gone.id.clone(), "missing".into(), "../index".into()])
            .unwrap();
        assert_eq!(removed, vec![gone.id.clone()]);
        assert_eq!(store.list(), vec![kept.clone()]);
        assert!(!dir.join(format!("{}.png", gone.id)).exists());
        assert!(!dir.join(format!("{}.webp", gone.id)).exists());
        assert!(dir.join(format!("{}.png", kept.id)).exists());
        assert_eq!(ShotStore::open(dir.clone()).unwrap().list(), vec![kept]);
    }

    #[test]
    fn refuses_ids_that_leave_the_folder() {
        let Folder(dir) = &folder();
        let store = ShotStore::open(dir.clone()).unwrap();
        std::fs::write(dir.join("secret.png"), b"x").unwrap();
        [
            "",
            "../secret",
            "a/b",
            "a\\b",
            ".",
            "..",
            "a".repeat(129).as_str(),
        ]
        .iter()
        .for_each(|id| {
            assert!(!is_valid_id(id), "{id}");
            assert_eq!(store.read_asset("full", id), None);
        });
        assert_eq!(store.read_asset("index", "secret"), None);
        assert!(store.read_asset("full", "secret").is_some());
    }

    #[test]
    fn falls_back_to_the_full_image_for_a_thumbnail() {
        let Folder(dir) = &folder();
        let store = ShotStore::open(dir.clone()).unwrap();
        std::fs::write(dir.join("legacy.png"), b"png").unwrap();
        assert_eq!(
            store.read_asset("thumb", "legacy"),
            Some((b"png".to_vec(), "image/png"))
        );
    }

    #[test]
    fn parses_protocol_urls() {
        assert_eq!(
            parse_protocol_url("shot://localhost/full/abc-1"),
            Some(("full", "abc-1"))
        );
        assert_eq!(
            parse_protocol_url("http://shot.localhost/thumb/abc_2?v=1"),
            Some(("thumb", "abc_2"))
        );
        assert_eq!(
            parse_protocol_url("https://shot.localhost/full/abc/"),
            Some(("full", "abc"))
        );
        assert_eq!(parse_protocol_url("shot://localhost/full/../x"), None);
        assert_eq!(parse_protocol_url("shot://localhost/other/abc"), None);
        assert_eq!(parse_protocol_url("shot://localhost/full/"), None);
        assert_eq!(parse_protocol_url("http://example.com/full/abc"), None);
        assert_eq!(parse_protocol_url("data:image/png;base64,AAAA"), None);
        assert_eq!(
            parse_protocol_url(&protocol_url("full", "abc")),
            Some(("full", "abc"))
        );
    }

    fn request(method: Method, uri: &str) -> Request<Vec<u8>> {
        Request::builder()
            .method(method)
            .uri(uri)
            .body(Vec::new())
            .unwrap()
    }

    #[test]
    fn answers_protocol_requests() {
        let Folder(dir) = &folder();
        let store = ShotStore::open(dir.clone()).unwrap();
        let SavedShot { shot, .. } = saved(&store, 1, 10);

        let found = store.protocol_response(&request(
            Method::GET,
            &format!("shot://localhost/thumb/{}", shot.id),
        ));
        assert_eq!(found.status(), StatusCode::OK);
        assert_eq!(found.headers()[header::CONTENT_TYPE], "image/webp");
        assert_eq!(found.headers()[header::ACCESS_CONTROL_ALLOW_ORIGIN], "*");
        assert_eq!(&found.body()[..4], b"RIFF");

        let missing =
            store.protocol_response(&request(Method::GET, "http://shot.localhost/full/nope"));
        assert_eq!(missing.status(), StatusCode::NOT_FOUND);
        assert!(missing.body().is_empty());

        let preflight =
            store.protocol_response(&request(Method::OPTIONS, "shot://localhost/full/nope"));
        assert_eq!(preflight.status(), StatusCode::NO_CONTENT);
        assert_eq!(
            preflight.headers()[header::ACCESS_CONTROL_ALLOW_METHODS],
            "GET, OPTIONS"
        );
        assert_eq!(
            preflight.headers()[header::ACCESS_CONTROL_ALLOW_HEADERS],
            "*"
        );
    }
}
