// Vault registry. A vault is just a named notes folder.
//
// malt started life with a single notes_dir (the `notes_dir` field
// on Config); v0.3.1 generalizes that to a list of named vaults, of
// which exactly one is active at a time. Switching vaults reroutes
// every file-reading path (notes::notes_dir → vaults::active_path)
// and triggers a full reindex; the watcher stays pointed at the new
// path because notes::notes_dir is checked on every event.
//
// Storage: ~/.config/malt/vaults.json — independent of the legacy
// config.json so users who downgrade still see their notes via
// notes_dir fallback.
//
// Migration: on first load, if vaults.json doesn't exist, we
// auto-create a single "default" vault pointing at whatever config's
// notes_dir resolves to (or ~/malt). The legacy notes_dir setting is
// left alone for backwards compatibility but is no longer read.

use serde::{Deserialize, Serialize};
use std::path::PathBuf;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Vault {
    pub name: String,
    pub path: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VaultsState {
    pub vaults: Vec<Vault>,
    pub active_index: usize,
}

impl Default for VaultsState {
    fn default() -> Self {
        Self {
            vaults: Vec::new(),
            active_index: 0,
        }
    }
}

fn registry_path() -> PathBuf {
    let mut p = dirs::config_dir().unwrap_or_else(std::env::temp_dir);
    p.push("malt");
    let _ = std::fs::create_dir_all(&p);
    p.push("vaults.json");
    p
}

fn fallback_default_path() -> String {
    // Mirror the resolution logic in notes::default_dir: ~/malt, with
    // a sensible fallback if home_dir() is unavailable. Kept in sync
    // by hand — these two helpers should always agree.
    if let Some(home) = dirs::home_dir() {
        let mut p = home;
        p.push("malt");
        return p.to_string_lossy().to_string();
    }
    "./malt".to_string()
}

/// Seed a fresh single-vault state: the legacy config notes_dir if set
/// (so existing users don't see their notes "disappear" on upgrade),
/// else the OS default.
fn seeded_default() -> VaultsState {
    let legacy = crate::config::load().notes_dir;
    let path = legacy.unwrap_or_else(fallback_default_path);
    VaultsState {
        vaults: vec![Vault {
            name: "Default".to_string(),
            path,
        }],
        active_index: 0,
    }
}

/// Load the vault registry. Failure handling is deliberately asymmetric
/// (see config::JsonRead): a MISSING file is a first run — seed + persist
/// a default vault; a CORRUPT file is quarantined to a .bak first, then
/// seeded (the user's original bytes survive for manual recovery); an
/// UNREADABLE file (AV lock, transient IO error) returns an in-memory
/// default WITHOUT persisting — this used to `save()` unconditionally,
/// which let one transient read failure permanently overwrite the user's
/// entire vault registry with a single "Default" entry.
/// In-memory mirror of the registry. `active_path()` sits under EVERY
/// command and every note-cache access, so it must not cost a disk read
/// of vaults.json per call. The mirror is updated by `save()` (all
/// mutations write through) and only misses a concurrent hand-edit of
/// vaults.json while the app is running — which was never supported.
fn registry_cache() -> &'static std::sync::Mutex<Option<VaultsState>> {
    static CACHE: std::sync::OnceLock<std::sync::Mutex<Option<VaultsState>>> =
        std::sync::OnceLock::new();
    CACHE.get_or_init(|| std::sync::Mutex::new(None))
}

pub fn load() -> VaultsState {
    if let Some(cached) = registry_cache()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone()
    {
        return cached;
    }
    let mut state = match crate::config::read_json::<VaultsState>(&registry_path()) {
        crate::config::JsonRead::Parsed(s) => s,
        crate::config::JsonRead::Missing | crate::config::JsonRead::Quarantined => {
            let seeded = seeded_default();
            let _ = save(&seeded);
            seeded
        }
        // Transient read failure: serve the default for THIS call but do
        // NOT cache it — the next call retries the disk so a recovered
        // file wins (and no mutation can persist the default; see
        // load_for_update).
        crate::config::JsonRead::Unreadable => return seeded_default(),
    };
    if state.vaults.is_empty() {
        // Parsed fine but empty — a legitimate (if odd) on-disk state;
        // re-seed so the app always has somewhere to point.
        state = seeded_default();
        let _ = save(&state);
    }
    // Clamp active_index defensively — if the user hand-edited the
    // JSON and put a bad value, fall back to 0 rather than panicking.
    if state.active_index >= state.vaults.len() {
        state.active_index = 0;
    }
    *registry_cache().lock().unwrap_or_else(|e| e.into_inner()) = Some(state.clone());
    state
}

/// Load for a read-modify-write cycle (add/switch/rename/remove). Errors
/// when the registry exists but can't be read right now — mutating a
/// default state and saving it would wipe the user's real vault list.
fn load_for_update() -> Result<VaultsState, String> {
    match crate::config::read_json::<VaultsState>(&registry_path()) {
        crate::config::JsonRead::Unreadable => Err(
            "vaults.json exists but can't be read right now — change not saved \
             (retry in a moment)"
                .to_string(),
        ),
        _ => Ok(load()),
    }
}

fn save(state: &VaultsState) -> std::io::Result<()> {
    // Never let a serialization failure truncate the vault registry:
    // propagate the error rather than writing an empty string over the
    // existing list of vaults. (load()'s self-seed write swallows this
    // via `let _ = save(..)`, so a failed seed is skipped, not panicked.)
    let json = serde_json::to_string_pretty(state)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
    // Atomic temp-file + rename so a crash mid-write can't leave a
    // half-written / empty vaults.json behind.
    crate::notes::write_atomic(registry_path(), &json)?;
    // Write-through to the in-memory mirror so reads stay disk-free.
    *registry_cache().lock().unwrap_or_else(|e| e.into_inner()) = Some(state.clone());
    Ok(())
}

/// Path of the currently-active vault. notes::notes_dir() calls this.
pub fn active_path() -> PathBuf {
    let state = load();
    // Defense-in-depth: load() already clamps active_index, but this is
    // the hottest path (every command + every watcher event), so degrade
    // to the OS default rather than panicking on a malformed registry.
    match state.vaults.get(state.active_index) {
        Some(v) => PathBuf::from(&v.path),
        None => PathBuf::from(fallback_default_path()),
    }
}

/// Name of the active vault — surfaced in the sidebar header next to
/// the note count.
pub fn active_name() -> String {
    let state = load();
    // Same defense-in-depth as active_path(): fall back to the basename
    // of the default path (and a "notes" literal) instead of panicking.
    match state.vaults.get(state.active_index) {
        Some(v) => v.name.clone(),
        None => PathBuf::from(fallback_default_path())
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("notes")
            .to_string(),
    }
}

/// Index of the vault already registered at `path`, if any. A folder is
/// one vault: two entries on the same folder share an index, an
/// embeddings DB and every note, and the UI used to key its vault lists
/// by path, so a repeat blanked them. Compares the resolved folders when
/// both exist, so a symlinked alias (~/Dropbox/x and
/// ~/Library/CloudStorage/Dropbox/x) counts as the same folder; an entry
/// whose folder is gone is matched on the literal string only.
fn position_of_path(vaults: &[Vault], path: &str) -> Option<usize> {
    let real = std::fs::canonicalize(path).ok();
    vaults.iter().position(|v| {
        v.path == path
            || match (&real, std::fs::canonicalize(&v.path).ok()) {
                (Some(a), Some(b)) => *a == b,
                _ => false,
            }
    })
}

fn already_a_vault(v: &Vault) -> String {
    format!("that folder is already the vault \"{}\"", v.name)
}

/// Add a new vault. Returns the new VaultsState (with active_index
/// updated to point at the new vault, since users almost always want
/// to jump into a vault they just added). Errors if `path` doesn't
/// exist or isn't readable, or is already registered as a vault.
pub fn add(name: String, path: String) -> Result<VaultsState, String> {
    let p = PathBuf::from(&path);
    if !p.exists() {
        // Try to create it — picking a fresh folder for a fresh vault
        // is a reasonable flow ("New vault from empty dir").
        std::fs::create_dir_all(&p).map_err(|e| format!("create vault dir: {e}"))?;
    }
    if !p.is_dir() {
        return Err(format!("not a directory: {path}"));
    }
    let mut state = load_for_update()?;
    if let Some(i) = position_of_path(&state.vaults, &path) {
        return Err(already_a_vault(&state.vaults[i]));
    }
    state.vaults.push(Vault {
        name: if name.trim().is_empty() {
            p.file_name()
                .and_then(|s| s.to_str())
                .unwrap_or("Untitled vault")
                .to_string()
        } else {
            name
        },
        path,
    });
    state.active_index = state.vaults.len() - 1;
    save(&state).map_err(|e| e.to_string())?;
    Ok(state)
}

/// Switch the active vault. Returns the new state.
pub fn switch(index: usize) -> Result<VaultsState, String> {
    let mut state = load_for_update()?;
    if index >= state.vaults.len() {
        return Err(format!("vault index {index} out of range"));
    }
    state.active_index = index;
    save(&state).map_err(|e| e.to_string())?;
    Ok(state)
}

/// Repoint the ACTIVE vault at a different folder (Settings → notes
/// folder). The vault keeps its name and slot; only the path changes.
/// `path` of None resets to the OS default (~/malt).
pub fn set_active_path(path: Option<String>) -> Result<VaultsState, String> {
    let target = match path {
        Some(p) if !p.trim().is_empty() => p.trim().to_string(),
        _ => fallback_default_path(),
    };
    let p = PathBuf::from(&target);
    if !p.exists() {
        std::fs::create_dir_all(&p).map_err(|e| format!("create notes dir: {e}"))?;
    }
    if !p.is_dir() {
        return Err(format!("not a directory: {target}"));
    }
    let mut state = load_for_update()?;
    let idx = state.active_index.min(state.vaults.len().saturating_sub(1));
    // Repointing onto ANOTHER vault's folder would register it twice.
    // (Re-picking the active vault's own folder stays a harmless no-op.)
    let own_folder = state
        .vaults
        .get(idx)
        .is_some_and(|v| position_of_path(std::slice::from_ref(v), &target).is_some());
    if !own_folder {
        if let Some(i) = position_of_path(&state.vaults, &target) {
            return Err(already_a_vault(&state.vaults[i]));
        }
    }
    if let Some(v) = state.vaults.get_mut(idx) {
        v.path = target;
    }
    save(&state).map_err(|e| e.to_string())?;
    Ok(state)
}

/// Rename a vault in place.
pub fn rename(index: usize, name: String) -> Result<VaultsState, String> {
    let mut state = load_for_update()?;
    if index >= state.vaults.len() {
        return Err(format!("vault index {index} out of range"));
    }
    if name.trim().is_empty() {
        return Err("vault name can't be empty".to_string());
    }
    state.vaults[index].name = name;
    save(&state).map_err(|e| e.to_string())?;
    Ok(state)
}

/// Remove a vault from the registry. The actual notes folder on disk
/// is left alone — removing a vault from malt's awareness is purely
/// a registry operation. If the removed vault was active, active
/// shifts to index 0; if the last vault is removed, a fresh "Default"
/// is seeded.
pub fn remove(index: usize) -> Result<VaultsState, String> {
    let mut state = load_for_update()?;
    if index >= state.vaults.len() {
        return Err(format!("vault index {index} out of range"));
    }
    state.vaults.remove(index);
    if state.active_index >= state.vaults.len() && !state.vaults.is_empty() {
        state.active_index = state.vaults.len() - 1;
    } else if state.vaults.is_empty() {
        // Re-seed with a default so the app always has somewhere to
        // point at — this matches the load() invariant.
        state.vaults.push(Vault {
            name: "Default".to_string(),
            path: fallback_default_path(),
        });
        state.active_index = 0;
    } else if index < state.active_index {
        state.active_index -= 1;
    }
    save(&state).map_err(|e| e.to_string())?;
    Ok(state)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn vault(name: &str, path: &std::path::Path) -> Vault {
        Vault {
            name: name.to_string(),
            path: path.to_string_lossy().to_string(),
        }
    }

    #[test]
    fn finds_a_folder_that_is_already_a_vault() {
        let t = tempfile::tempdir().unwrap();
        let (a, b) = (t.path().join("a"), t.path().join("b"));
        std::fs::create_dir_all(&a).unwrap();
        std::fs::create_dir_all(&b).unwrap();
        let reg = vec![vault("A", &a), vault("B", &b)];

        assert_eq!(position_of_path(&reg, &b.to_string_lossy()), Some(1));
        // Same folder, spelled differently.
        assert_eq!(position_of_path(&reg, &format!("{}/", b.display())), Some(1));
        assert_eq!(position_of_path(&reg, &format!("{}/../b", a.display())), Some(1));
        // A folder nobody registered — including a registered folder's
        // parent and child, which are different vaults.
        let child = b.join("child");
        std::fs::create_dir_all(&child).unwrap();
        assert_eq!(position_of_path(&reg, &child.to_string_lossy()), None);
        assert_eq!(position_of_path(&reg, &t.path().to_string_lossy()), None);
    }

    #[cfg(unix)]
    #[test]
    fn a_symlinked_alias_is_the_same_vault() {
        let t = tempfile::tempdir().unwrap();
        let real = t.path().join("CloudStorage");
        let alias = t.path().join("Dropbox");
        std::fs::create_dir_all(&real).unwrap();
        std::os::unix::fs::symlink(&real, &alias).unwrap();
        let reg = vec![vault("Notes", &real)];
        assert_eq!(position_of_path(&reg, &alias.to_string_lossy()), Some(0));
    }

    #[test]
    fn a_vault_whose_folder_is_gone_still_matches_by_name() {
        let gone = "/no/such/malt-test-folder";
        let reg = vec![Vault {
            name: "Unplugged".to_string(),
            path: gone.to_string(),
        }];
        assert_eq!(position_of_path(&reg, gone), Some(0));
        assert_eq!(position_of_path(&reg, "/no/such/other-folder"), None);
    }
}
