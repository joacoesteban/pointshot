use crate::config::{ACTIONS, Config};
use crate::platform;
use std::collections::{BTreeMap, HashMap};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, MutexGuard, PoisonError};
use tauri::{AppHandle, Emitter, State};
use tauri_plugin_global_shortcut::{Code, GlobalShortcutExt, Shortcut};

// The extension's pick shortcut, keyed by its action, for a config that has never recorded one.
pub const DEFAULT: (&str, &str) = ("element", "Alt+Shift+KeyS");

#[derive(Clone, Copy, PartialEq, Eq)]
struct Binding {
    logical: Shortcut,
    physical: Shortcut,
}

#[derive(Default)]
pub struct Hotkey {
    shortcuts: Mutex<HashMap<String, Binding>>,
    paused: AtomicBool,
}

fn physical_shortcut(app: &AppHandle, logical: Shortcut) -> Shortcut {
    Shortcut::new(
        Some(logical.mods),
        platform::physical_code(app, logical.key),
    )
}

fn replace_key(accelerator: &str, code: Code) -> String {
    match accelerator.rsplit_once('+') {
        Some((mods, _)) => format!("{mods}+{code}"),
        None => code.to_string(),
    }
}

impl Hotkey {
    fn shortcuts(&self) -> MutexGuard<'_, HashMap<String, Binding>> {
        self.shortcuts
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    // An overlay mode to start the capture in, or "popup".
    pub fn action(&self, fired: &Shortcut) -> Option<String> {
        self.shortcuts()
            .iter()
            .find(|(_, binding)| binding.physical == *fired)
            .map(|(action, _)| action.clone())
    }

    // An empty accelerator clears the action's shortcut. The new one is registered before the old one goes, so one another app holds leaves the old in place.
    pub fn set(&self, app: &AppHandle, action: &str, accelerator: &str) -> Result<(), String> {
        let next = match accelerator {
            "" => None,
            accelerator => {
                let logical = accelerator
                    .parse::<Shortcut>()
                    .map_err(|error| format!("{error}"))?;
                let physical = physical_shortcut(app, logical);
                Some(Binding { logical, physical })
            }
        };
        let mut shortcuts = self.shortcuts();
        let current = shortcuts.get(action).copied();
        if current == next {
            return Ok(());
        }
        if let Some(next) = next {
            if shortcuts.iter().any(|(name, binding)| {
                name != action
                    && (binding.logical == next.logical || binding.physical == next.physical)
            }) {
                return Err(format!("{accelerator} is already taken by another command"));
            }
            if current.map(|binding| binding.physical) != Some(next.physical) {
                app.global_shortcut()
                    .register(next.physical)
                    .map_err(|error| error.to_string())?;
                // While recording, registering only checks that no other app holds it; resuming registers it for good.
                if self.paused.load(Ordering::SeqCst) {
                    app.global_shortcut().unregister(next.physical).ok();
                }
            }
        }
        if let Some(previous) = current
            && next.map(|binding| binding.physical) != Some(previous.physical)
        {
            app.global_shortcut().unregister(previous.physical).ok();
        }
        match next {
            Some(next) => shortcuts.insert(action.into(), next),
            None => shortcuts.remove(action),
        };
        Ok(())
    }

    // A shortcut another app holds is skipped, leaving the rest registered.
    pub fn restore(&self, app: &AppHandle, saved: &BTreeMap<String, String>) {
        saved
            .iter()
            .filter(|(_, accelerator)| !accelerator.is_empty())
            .for_each(|(action, accelerator)| {
                self.set(app, action, accelerator).ok();
            });
    }

    // Re-maps registered physical shortcuts after a macOS keyboard layout switch.
    #[cfg(target_os = "macos")]
    pub fn rebind(&self, app: &AppHandle) {
        let snapshot: Vec<(String, Shortcut)> = self
            .shortcuts()
            .iter()
            .map(|(action, binding)| (action.clone(), binding.logical))
            .collect();
        if snapshot.is_empty() {
            return;
        }
        let resolved: Vec<(String, Shortcut, Shortcut)> = snapshot
            .into_iter()
            .map(|(action, logical)| (action, logical, physical_shortcut(app, logical)))
            .collect();
        let mut bindings = self.shortcuts();
        let unchanged = resolved.iter().all(|(action, logical, physical)| {
            bindings
                .get(action)
                .is_none_or(|binding| binding.logical != *logical || binding.physical == *physical)
        });
        if unchanged {
            return;
        }
        let shortcuts = app.global_shortcut();
        let paused = self.paused.load(Ordering::SeqCst);
        if !paused {
            for binding in bindings.values() {
                if shortcuts.is_registered(binding.physical) {
                    shortcuts.unregister(binding.physical).ok();
                }
            }
        }
        for (action, logical, physical) in resolved {
            if let Some(binding) = bindings.get_mut(&action)
                && binding.logical == logical
            {
                binding.physical = physical;
            }
        }
        if !paused {
            for binding in bindings.values() {
                shortcuts.register(binding.physical).ok();
            }
        }
    }

    // A registered shortcut reaches the app before the window, so recording new ones releases them all.
    fn pause(&self, app: &AppHandle, paused: bool) -> Result<(), String> {
        self.paused.store(paused, Ordering::SeqCst);
        let shortcuts = app.global_shortcut();
        self.shortcuts()
            .values()
            .try_for_each(
                |&binding| match (paused, shortcuts.is_registered(binding.physical)) {
                    (true, true) => shortcuts.unregister(binding.physical),
                    (false, false) => shortcuts.register(binding.physical),
                    _ => Ok(()),
                },
            )
            .map_err(|error| error.to_string())
    }
}

#[tauri::command]
pub fn get_shortcuts(config: State<'_, Config>) -> BTreeMap<String, String> {
    config.shortcuts()
}

#[tauri::command]
pub fn set_shortcut(
    app: AppHandle,
    hotkey: State<'_, Hotkey>,
    config: State<'_, Config>,
    action: String,
    accelerator: String,
) -> Result<BTreeMap<String, String>, String> {
    if !ACTIONS.contains(&action.as_str()) {
        return Err(format!("unknown shortcut action: {action}"));
    }
    let previous = config.shortcuts().remove(&action).unwrap_or_default();
    hotkey.set(&app, &action, &accelerator)?;
    let updated = match config.set_shortcut(&action, &accelerator) {
        Ok(updated) => updated,
        Err(error) => {
            hotkey.set(&app, &action, &previous).ok();
            return Err(error);
        }
    };
    crate::tray::refresh(&app).ok();
    app.emit("shortcuts-changed", &updated).ok();
    Ok(updated)
}

#[tauri::command]
pub fn resolve_shortcut(app: AppHandle, accelerator: String) -> String {
    match accelerator.parse::<Shortcut>() {
        Ok(shortcut) => replace_key(&accelerator, platform::logical_code(&app, shortcut.key)),
        Err(_) => accelerator,
    }
}

#[tauri::command]
pub fn pause_shortcut(
    app: AppHandle,
    hotkey: State<'_, Hotkey>,
    paused: bool,
) -> Result<(), String> {
    hotkey.pause(&app, paused)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn replace_key_preserves_modifier_prefix() {
        assert_eq!(replace_key("Alt+Shift+KeyD", Code::KeyS), "Alt+Shift+KeyS");
        assert_eq!(replace_key("KeyD", Code::KeyS), "KeyS");
    }
}
