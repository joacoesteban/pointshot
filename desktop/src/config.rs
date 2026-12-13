use crate::stage::Density;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::{Mutex, MutexGuard, PoisonError};
use tauri::{AppHandle, Emitter, Manager, State};

pub const ACTIONS: [&str; 5] = ["element", "area", "visible", "page", "popup"];

// Shaped like storage.onChanged's changes: an absent value reaches the page as undefined.
#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct StorageChange {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub old_value: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub new_value: Option<Value>,
}

#[derive(Clone, Default, Serialize, Deserialize)]
struct Data {
    #[serde(default)]
    storage: BTreeMap<String, Value>,
    #[serde(default)]
    shortcuts: BTreeMap<String, String>,
    #[serde(default)]
    show_in_dock: bool,
    #[serde(default)]
    freeze_frame: bool,
}

pub struct Config {
    path: PathBuf,
    data: Mutex<Data>,
}

impl Config {
    // A missing or unreadable file starts from the defaults, and the next write replaces it.
    pub fn load(path: PathBuf) -> Self {
        let data = std::fs::read_to_string(&path)
            .ok()
            .and_then(|raw| serde_json::from_str(&raw).ok())
            .unwrap_or_default();
        Self {
            path,
            data: Mutex::new(data),
        }
    }

    pub fn for_app(app: &AppHandle) -> anyhow::Result<Self> {
        Ok(Self::load(app.path().app_data_dir()?.join("config.json")))
    }

    fn data(&self) -> MutexGuard<'_, Data> {
        self.data.lock().unwrap_or_else(PoisonError::into_inner)
    }

    // Written to a sibling file and renamed over the old one, so a crash mid-write leaves the previous config whole.
    fn write(&self, data: &Data) -> anyhow::Result<()> {
        if let Some(parent) = self.path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let mut temporary = self.path.clone().into_os_string();
        temporary.push(".tmp");
        std::fs::write(&temporary, serde_json::to_vec_pretty(data)?)?;
        std::fs::rename(&temporary, &self.path)?;
        Ok(())
    }

    // The change lands in memory only once it is on disk.
    fn update<T>(&self, change: impl FnOnce(&mut Data) -> T) -> Result<T, String> {
        let mut data = self.data();
        let mut next = data.clone();
        let result = change(&mut next);
        self.write(&next).map_err(|error| error.to_string())?;
        *data = next;
        Ok(result)
    }

    // A recorded empty accelerator is a cleared shortcut, so only a missing one falls back to the default.
    pub fn shortcuts(&self) -> BTreeMap<String, String> {
        let data = self.data();
        ACTIONS
            .iter()
            .map(|&action| {
                let accelerator = match (data.shortcuts.get(action), action) {
                    (Some(accelerator), _) => accelerator.clone(),
                    (None, action) if action == crate::shortcut::DEFAULT.0 => {
                        crate::shortcut::DEFAULT.1.to_string()
                    }
                    (None, _) => String::new(),
                };
                (action.to_string(), accelerator)
            })
            .collect()
    }

    pub fn set_shortcut(
        &self,
        action: &str,
        accelerator: &str,
    ) -> Result<BTreeMap<String, String>, String> {
        self.update(|data| {
            data.shortcuts.insert(action.into(), accelerator.into());
        })?;
        Ok(self.shortcuts())
    }

    pub fn get_storage(&self, keys: &[String]) -> BTreeMap<String, Value> {
        let data = self.data();
        keys.iter()
            .filter_map(|key| {
                data.storage
                    .get(key)
                    .map(|value| (key.clone(), value.clone()))
            })
            .collect()
    }

    pub fn set_storage(
        &self,
        items: BTreeMap<String, Value>,
    ) -> Result<BTreeMap<String, StorageChange>, String> {
        self.update(|data| {
            items
                .into_iter()
                .map(|(key, value)| {
                    let old_value = data.storage.insert(key.clone(), value.clone());
                    let change = StorageChange {
                        old_value,
                        new_value: Some(value),
                    };
                    (key, change)
                })
                .collect()
        })
    }

    // Only tells open surfaces to refresh, so it is not worth a write.
    pub fn bump_shots_revision(&self, app: &AppHandle) {
        let key = "shotsRevision".to_string();
        let next = Value::String(uuid::Uuid::new_v4().to_string());
        let old_value = self.data().storage.insert(key.clone(), next.clone());
        let change = StorageChange {
            old_value,
            new_value: Some(next),
        };
        app.emit("storage-changed", BTreeMap::from([(key, change)]))
            .ok();
    }

    fn setting(&self, name: &str) -> Option<Value> {
        self.data()
            .storage
            .get("settings")
            .and_then(|settings| settings.get(name))
            .cloned()
    }

    pub fn density(&self) -> Density {
        match self.setting("density").as_ref().and_then(Value::as_str) {
            Some("css") => Density::Css,
            _ => Density::Device,
        }
    }

    pub fn shot_limit(&self) -> usize {
        self.setting("limit")
            .as_ref()
            .and_then(Value::as_u64)
            .filter(|limit| (10..=1000).contains(limit))
            .map_or(100, |limit| limit as usize)
    }

    pub fn show_in_dock(&self) -> bool {
        self.data().show_in_dock
    }

    pub fn set_show_in_dock(&self, show: bool) -> Result<(), String> {
        self.update(|data| data.show_in_dock = show)
    }

    pub fn freeze_frame(&self) -> bool {
        self.data().freeze_frame
    }

    pub fn set_freeze_frame(&self, enabled: bool) -> Result<(), String> {
        self.update(|data| data.freeze_frame = enabled)
    }
}

#[tauri::command]
pub fn storage_get(config: State<'_, Config>, keys: Vec<String>) -> BTreeMap<String, Value> {
    config.get_storage(&keys)
}

#[tauri::command]
pub fn storage_set(
    app: AppHandle,
    config: State<'_, Config>,
    items: BTreeMap<String, Value>,
) -> Result<(), String> {
    let changes = config.set_storage(items)?;
    app.emit("storage-changed", &changes).ok();
    Ok(())
}

#[tauri::command]
pub fn get_show_in_dock(config: State<'_, Config>) -> bool {
    config.show_in_dock()
}

#[tauri::command]
pub fn set_show_in_dock(
    app: AppHandle,
    config: State<'_, Config>,
    show: bool,
) -> Result<(), String> {
    config.set_show_in_dock(show)?;
    crate::window::sync_activation_policy(&app);
    Ok(())
}

#[tauri::command]
pub fn get_freeze_frame(config: State<'_, Config>) -> bool {
    config.freeze_frame()
}

#[tauri::command]
pub fn set_freeze_frame(config: State<'_, Config>, enabled: bool) -> Result<(), String> {
    config.set_freeze_frame(enabled)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn scratch(name: &str) -> PathBuf {
        let folder = std::env::temp_dir().join(format!("pointshot-{}", uuid::Uuid::new_v4()));
        folder.join(name)
    }

    #[test]
    fn shortcuts_default_to_the_pick_shortcut_alone() {
        let config = Config::load(scratch("config.json"));
        let shortcuts = config.shortcuts();
        assert_eq!(shortcuts.len(), ACTIONS.len());
        assert_eq!(shortcuts["element"], "Alt+Shift+KeyS");
        assert!(
            ["area", "visible", "page", "popup"]
                .iter()
                .all(|action| shortcuts[*action].is_empty())
        );
    }

    #[test]
    fn a_cleared_pick_shortcut_survives_a_reload() {
        let path = scratch("config.json");
        let config = Config::load(path.clone());
        config.set_shortcut("element", "").unwrap();
        config.set_shortcut("area", "Alt+Shift+KeyA").unwrap();
        let reloaded = Config::load(path).shortcuts();
        assert_eq!(reloaded["element"], "");
        assert_eq!(reloaded["area"], "Alt+Shift+KeyA");
    }

    #[test]
    fn storage_persists_and_reports_changes() {
        let path = scratch("config.json");
        let config = Config::load(path.clone());
        let first = config
            .set_storage(BTreeMap::from([(
                "settings".into(),
                json!({ "limit": 50 }),
            )]))
            .unwrap();
        assert_eq!(
            first["settings"],
            StorageChange {
                old_value: None,
                new_value: Some(json!({ "limit": 50 })),
            }
        );
        let second = config
            .set_storage(BTreeMap::from([(
                "settings".into(),
                json!({ "limit": 60 }),
            )]))
            .unwrap();
        assert_eq!(second["settings"].old_value, Some(json!({ "limit": 50 })));

        let reloaded = Config::load(path);
        let stored = reloaded.get_storage(&["settings".into(), "missing".into()]);
        assert_eq!(stored.len(), 1);
        assert_eq!(stored["settings"], json!({ "limit": 60 }));
    }

    #[test]
    fn an_absent_old_value_is_left_out_of_the_change() {
        let change = StorageChange {
            old_value: None,
            new_value: Some(json!(1)),
        };
        assert_eq!(
            serde_json::to_value(change).unwrap(),
            json!({ "newValue": 1 })
        );
    }

    #[test]
    fn density_reads_the_settings() {
        let config = Config::load(scratch("config.json"));
        assert!(matches!(config.density(), Density::Device));
        config
            .set_storage(BTreeMap::from([(
                "settings".into(),
                json!({ "density": "css" }),
            )]))
            .unwrap();
        assert!(matches!(config.density(), Density::Css));
    }

    #[test]
    fn shot_limit_falls_back_outside_the_allowed_range() {
        let config = Config::load(scratch("config.json"));
        let limit = |value: Value| {
            config
                .set_storage(BTreeMap::from([(
                    "settings".into(),
                    json!({ "limit": value }),
                )]))
                .unwrap();
            config.shot_limit()
        };
        assert_eq!(limit(json!(250)), 250);
        assert_eq!(limit(json!(3)), 100);
        assert_eq!(limit(json!(5000)), 100);
        assert_eq!(limit(json!("many")), 100);
    }

    #[test]
    fn show_in_dock_persists() {
        let path = scratch("config.json");
        let config = Config::load(path.clone());
        assert!(!config.show_in_dock());
        config.set_show_in_dock(true).unwrap();
        assert!(Config::load(path).show_in_dock());
    }

    #[test]
    fn freeze_frame_persists() {
        let path = scratch("config.json");
        let config = Config::load(path.clone());
        assert!(!config.freeze_frame());
        config.set_freeze_frame(true).unwrap();
        assert!(Config::load(path).freeze_frame());
    }

    #[test]
    fn corrupt_json_falls_back_to_the_defaults() {
        let path = scratch("config.json");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, "{ not json").unwrap();
        let config = Config::load(path);
        assert_eq!(config.shortcuts()["element"], "Alt+Shift+KeyS");
        assert!(config.get_storage(&["settings".into()]).is_empty());
    }
}
