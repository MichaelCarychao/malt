// `malt://open` deep links (0.7.0).
//
//   malt://open?vault=<name>&vault_path=<folder>&note=<file name>
//
// Opens a vault (registering it first, after the user confirms, if it is new)
// and optionally one note in it. Built for VRPO 9's per-world studio vaults:
// each world is its own flat folder under ~/Dropbox/malt-studio/, and the
// studio dashboard links to it. Spec: vrpo9 docs/malt-deep-link.md.
//
// Every link is untrusted input, so all checks happen here in Rust, and they
// are re-run on every command (the frontend only ever hands back the raw URL):
//   - scheme `malt`, action `open`, `vault` and `vault_path` present;
//   - the folder exists (never created), is canonicalized, and lies strictly
//     inside an allowed root (default ~/Dropbox/malt-studio), so a link can
//     never point malt at an arbitrary folder;
//   - `note` is a plain `.md` file name (no separators, no `..`) that resolves
//     to a regular file directly inside that vault.
// Vaults are matched by canonical path, never by name.

use serde::Serialize;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

/// Folders a link may open or register a vault from, relative to $HOME.
pub const ALLOWED_ROOTS: &[&str] = &["Dropbox/malt-studio"];
const MAX_NOTE_NAME: usize = 255;

#[derive(Debug, Clone, PartialEq)]
pub struct DeepLink {
    pub vault: String,
    pub vault_path: String,
    pub note: Option<String>,
}

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct Resolved {
    /// Display name for the vault (from the link).
    pub name: String,
    /// The vault folder, canonicalized.
    pub path: String,
    /// Index in the vault registry, if this folder is already a vault.
    pub vault_index: Option<usize>,
    /// The note to open (absolute path), if one was asked for and exists.
    pub note_path: Option<String>,
    /// The note's file name as asked, if any (even when it does not exist).
    pub note: Option<String>,
}

/// URLs that arrived before the frontend was listening (a link that launched
/// the app). The frontend drains them once on mount.
#[derive(Default)]
pub struct Pending(pub Mutex<Vec<String>>);

pub fn parse(raw: &str) -> Result<DeepLink, String> {
    let url = url::Url::parse(raw.trim()).map_err(|e| format!("not a link: {e}"))?;
    if url.scheme() != "malt" {
        return Err("not a malt:// link".into());
    }
    // malt://open?... parses with "open" as the host; accept malt:open too.
    let action = url.host_str().map(str::to_string).unwrap_or_else(|| url.path().trim_matches('/').to_string());
    if action != "open" {
        return Err(format!("unknown malt:// action {action:?} (only open)"));
    }
    let (mut vault, mut vault_path, mut note) = (None, None, None);
    for (k, v) in url.query_pairs() {
        match k.as_ref() {
            "vault" => vault = Some(v.into_owned()),
            "vault_path" => vault_path = Some(v.into_owned()),
            "note" => note = Some(v.into_owned()),
            _ => {} // unknown parameters are ignored, so the format can grow
        }
    }
    let vault = vault.map(|s| s.trim().to_string()).filter(|s| !s.is_empty())
        .ok_or("the link has no vault name")?;
    if vault.chars().count() > 120 || vault.chars().any(char::is_control) {
        return Err("bad vault name".into());
    }
    let vault_path = vault_path.map(|s| s.trim().to_string()).filter(|s| !s.is_empty())
        .ok_or("the link has no vault_path")?;
    let note = match note.map(|s| s.trim().to_string()).filter(|s| !s.is_empty()) {
        Some(n) => Some(check_note_name(&n)?),
        None => None,
    };
    Ok(DeepLink { vault, vault_path, note })
}

pub fn check_note_name(n: &str) -> Result<String, String> {
    if n.len() > MAX_NOTE_NAME
        || n.contains('/')
        || n.contains('\\')
        || n.contains("..")
        || n.starts_with('.')
        || n.chars().any(char::is_control)
        || !n.to_lowercase().ends_with(".md")
    {
        return Err(format!("bad note name {n:?}: a plain .md file name in the vault"));
    }
    Ok(n.to_string())
}

fn expand_home(p: &str, home: &Path) -> PathBuf {
    if p == "~" {
        home.to_path_buf()
    } else if let Some(rest) = p.strip_prefix("~/").or_else(|| p.strip_prefix("~\\")) {
        home.join(rest)
    } else {
        PathBuf::from(p)
    }
}

/// Check a parsed link against the filesystem and the vault registry.
/// `home` and `registry` are parameters so this is testable.
pub fn resolve(link: &DeepLink, home: &Path, allowed: &[&str], registry: &[(String, String)]) -> Result<Resolved, String> {
    let wanted = expand_home(&link.vault_path, home);
    let folder = wanted.canonicalize().map_err(|_| {
        format!("This studio vault isn't on this machine yet (it syncs from Hermes): {}", wanted.display())
    })?;
    if !folder.is_dir() {
        return Err(format!("{} is not a folder", folder.display()));
    }
    let inside = allowed.iter().any(|r| {
        expand_home(&format!("~/{r}"), home)
            .canonicalize()
            .map(|root| folder.starts_with(&root) && folder != root)
            .unwrap_or(false)
    });
    if !inside {
        return Err(format!(
            "malt:// links may only open vaults inside {}",
            allowed.iter().map(|r| format!("~/{r}")).collect::<Vec<_>>().join(", ")
        ));
    }
    let vault_index = registry.iter().position(|(_, p)| {
        Path::new(&expand_home(p, home)).canonicalize().map(|c| c == folder).unwrap_or(false)
    });
    let note_path = link.note.as_ref().and_then(|n| {
        let p = folder.join(n);
        let real = p.canonicalize().ok()?;
        (real.parent() == Some(folder.as_path()) && real.is_file()).then(|| real.to_string_lossy().to_string())
    });
    Ok(Resolved {
        name: link.vault.clone(),
        path: folder.to_string_lossy().to_string(),
        vault_index,
        note_path,
        note: link.note.clone(),
    })
}

/// Parse + resolve against the live registry and $HOME.
pub fn resolve_url(raw: &str) -> Result<Resolved, String> {
    let link = parse(raw)?;
    let home = dirs::home_dir().ok_or("no home directory")?;
    let reg: Vec<(String, String)> = crate::vaults::load().vaults.into_iter().map(|v| (v.name, v.path)).collect();
    resolve(&link, &home, ALLOWED_ROOTS, &reg)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn setup() -> (tempfile::TempDir, PathBuf, PathBuf) {
        let t = tempfile::tempdir().unwrap();
        let home = t.path().join("home");
        let vault = home.join("Dropbox/malt-studio/trashkins");
        fs::create_dir_all(&vault).unwrap();
        fs::write(vault.join("World.md"), "# Trashkins\n").unwrap();
        (t, home, vault)
    }

    const URL: &str = "malt://open?vault=Studio%3A%20Trashkins&vault_path=~%2FDropbox%2Fmalt-studio%2Ftrashkins&note=World.md";

    #[test]
    fn parses_the_vrpo9_link() {
        let l = parse(URL).unwrap();
        assert_eq!(l.vault, "Studio: Trashkins");
        assert_eq!(l.vault_path, "~/Dropbox/malt-studio/trashkins");
        assert_eq!(l.note.as_deref(), Some("World.md"));
        assert!(parse("malt://open?vault=x&vault_path=y&extra=1").is_ok()); // unknown params ignored
    }

    #[test]
    fn rejects_bad_links() {
        assert!(parse("https://open?vault=x&vault_path=y").is_err());
        assert!(parse("malt://delete?vault=x&vault_path=y").is_err());
        assert!(parse("malt://open?vault_path=y").is_err());
        assert!(parse("malt://open?vault=x").is_err());
        for bad in ["../x.md", "a/b.md", "a\\b.md", ".hidden.md", "notes.txt", "x..md"] {
            let u = format!("malt://open?vault=x&vault_path=y&note={}", urlencode(bad));
            assert!(parse(&u).is_err(), "{bad} should be refused");
        }
    }

    fn urlencode(s: &str) -> String {
        url::form_urlencoded::byte_serialize(s.as_bytes()).collect()
    }

    #[test]
    fn resolves_inside_the_studio_root() {
        let (_t, home, vault) = setup();
        let r = resolve(&parse(URL).unwrap(), &home, ALLOWED_ROOTS, &[]).unwrap();
        assert_eq!(r.path, vault.canonicalize().unwrap().to_string_lossy());
        assert_eq!(r.vault_index, None);
        assert!(r.note_path.unwrap().ends_with("World.md"));
    }

    #[test]
    fn finds_a_registered_vault_by_path_not_name() {
        let (_t, home, vault) = setup();
        let reg = vec![("Default".into(), "/elsewhere".into()), ("Some other name".into(), vault.to_string_lossy().to_string())];
        let r = resolve(&parse(URL).unwrap(), &home, ALLOWED_ROOTS, &reg).unwrap();
        assert_eq!(r.vault_index, Some(1));
    }

    #[test]
    fn refuses_folders_outside_the_root_and_the_root_itself() {
        let (_t, home, _vault) = setup();
        let other = home.join("Dropbox/malt");
        fs::create_dir_all(&other).unwrap();
        for p in ["~/Dropbox/malt", "~/Dropbox/malt-studio", "~/Dropbox/malt-studio/../malt", "/"] {
            let l = DeepLink { vault: "x".into(), vault_path: p.into(), note: None };
            assert!(resolve(&l, &home, ALLOWED_ROOTS, &[]).is_err(), "{p} should be refused");
        }
    }

    #[test]
    fn missing_folder_is_never_created() {
        let (_t, home, _vault) = setup();
        let l = DeepLink { vault: "x".into(), vault_path: "~/Dropbox/malt-studio/new-world".into(), note: None };
        assert!(resolve(&l, &home, ALLOWED_ROOTS, &[]).unwrap_err().contains("isn't on this machine yet"));
        assert!(!home.join("Dropbox/malt-studio/new-world").exists());
    }

    #[test]
    fn a_missing_or_escaping_note_is_not_opened() {
        let (_t, home, vault) = setup();
        let l = DeepLink { vault: "x".into(), vault_path: "~/Dropbox/malt-studio/trashkins".into(), note: Some("Nope.md".into()) };
        assert_eq!(resolve(&l, &home, ALLOWED_ROOTS, &[]).unwrap().note_path, None);
        #[cfg(unix)]
        {
            let secret = home.join("secret.md");
            fs::write(&secret, "x").unwrap();
            std::os::unix::fs::symlink(&secret, vault.join("Link.md")).unwrap();
            let l = DeepLink { vault: "x".into(), vault_path: "~/Dropbox/malt-studio/trashkins".into(), note: Some("Link.md".into()) };
            assert_eq!(resolve(&l, &home, ALLOWED_ROOTS, &[]).unwrap().note_path, None);
        }
    }
}
