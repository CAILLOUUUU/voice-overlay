//! Dossier des données, identifiants Discord et stockage protégé des secrets.

use crate::util::{read_json, read_json_quiet, write_json_atomic};
use serde_json::{json, Value};
use std::fs;
use std::path::{Path, PathBuf};

pub struct Paths {
    pub dir: PathBuf,
    pub config: PathBuf,
    pub token: PathBuf,
    pub settings: PathBuf,
    pub log: PathBuf,
    pub fonts: PathBuf,
}

const DATA_FILES: [&str; 5] = ["config.json", "token.json", "settings.json", "polices", "voice-overlay.log"];

impl Paths {
    /// %APPDATA%\VoiceOverlayCaillou (Windows), ou VO_DATA_DIR si défini.
    pub fn pick() -> Paths {
        let dir = std::env::var_os("VO_DATA_DIR").map(PathBuf::from).unwrap_or_else(|| {
            let base = std::env::var_os("APPDATA").map(PathBuf::from).or_else(config_home).unwrap_or_else(|| PathBuf::from("."));
            base.join("VoiceOverlayCaillou")
        });
        let _ = fs::create_dir_all(&dir);
        // Versions 1.0.0 et avant : les données étaient à côté du .exe. On les déplace une fois.
        if let Some(exe_dir) = std::env::current_exe().ok().and_then(|p| p.parent().map(Path::to_path_buf)) {
            if exe_dir != dir {
                move_old_data(&exe_dir, &dir);
            }
        }
        Paths::in_dir(dir)
    }

    /// Mode test : dossier « dev » à part, pour ne jamais toucher aux vrais liens et réglages.
    /// Il part d'une copie de tes réglages (profils, styles) la première fois.
    pub fn dev() -> Paths {
        let real = std::env::var_os("VO_DATA_DIR").map(PathBuf::from).unwrap_or_else(|| {
            let base = std::env::var_os("APPDATA").map(PathBuf::from).or_else(config_home).unwrap_or_else(|| PathBuf::from("."));
            base.join("VoiceOverlayCaillou")
        });
        let dir = real.join("dev");
        let _ = fs::create_dir_all(&dir);
        if !dir.join("settings.json").exists() {
            let _ = fs::copy(real.join("settings.json"), dir.join("settings.json"));
        }
        Paths::in_dir(dir)
    }

    pub fn in_dir(dir: PathBuf) -> Paths {
        Paths {
            config: dir.join("config.json"),
            token: dir.join("token.json"),
            settings: dir.join("settings.json"),
            log: dir.join("voice-overlay.log"),
            fonts: dir.join("polices"),
            dir,
        }
    }
}

fn config_home() -> Option<PathBuf> {
    let home = PathBuf::from(std::env::var_os("HOME")?);
    Some(if cfg!(target_os = "macos") {
        home.join("Library/Application Support")
    } else {
        std::env::var_os("XDG_CONFIG_HOME").map(PathBuf::from).unwrap_or_else(|| home.join(".config"))
    })
}

fn move_old_data(from: &Path, to: &Path) {
    for name in DATA_FILES {
        let (src, dst) = (from.join(name), to.join(name));
        if !src.exists() || dst.exists() {
            continue;
        }
        // Même disque : on renomme. Autre disque (D:\Téléchargements…) : on copie puis on supprime, comme la 1.2.
        if fs::rename(&src, &dst).is_err() && copy_all(&src, &dst).is_ok() {
            let _ = if src.is_dir() { fs::remove_dir_all(&src) } else { fs::remove_file(&src) };
        }
    }
}

fn copy_all(src: &Path, dst: &Path) -> std::io::Result<()> {
    if src.is_dir() {
        fs::create_dir_all(dst)?;
        for e in fs::read_dir(src)? {
            let e = e?;
            copy_all(&e.path(), &dst.join(e.file_name()))?;
        }
        Ok(())
    } else {
        fs::copy(src, dst).map(|_| ())
    }
}

/// Extension Chrome officielle « DPM Inhouse Widgets » (Chrome Web Store) : toujours autorisée.
pub const OFFICIAL_EXTENSION_ID: &str = "khnimgnoiabllfkfmdmmpfnngdbcbjie";

#[derive(Clone)]
pub struct Config {
    pub port: u16,
    pub redirect_uri: String,
    pub client_id: String,
    pub client_secret: String,
    /// Extensions Chrome autorisées en plus de l'officielle (ex. extension décompressée en développement).
    /// L'extension officielle n'est jamais écrite dans config.json.
    pub extension_ids: Vec<String>,
}

impl Config {
    pub fn load(paths: &Paths, port_override: Option<u16>) -> Config {
        let raw = read_json(&paths.config).unwrap_or(json!({}));
        let s = |k: &str| raw.get(k).and_then(Value::as_str).unwrap_or("").to_string();
        let mut c = Config {
            port: raw.get("port").and_then(Value::as_u64).and_then(|p| u16::try_from(p).ok()).filter(|p| *p > 0).unwrap_or(47474),
            redirect_uri: Some(s("redirectUri")).filter(|x| !x.is_empty()).unwrap_or_else(|| "http://localhost".into()),
            client_id: s("clientId"),
            client_secret: s("clientSecret"),
            extension_ids: raw
                .get("extensionIds")
                .and_then(Value::as_array)
                .map(|a| a.iter().filter_map(Value::as_str).map(String::from).collect())
                .unwrap_or_default(),
        };
        if let Some(p) = port_override {
            c.port = p;
        }
        if c.client_id.starts_with("COLLE_") {
            c.client_id.clear();
        }
        if c.client_secret.starts_with("COLLE_") {
            c.client_secret.clear();
        }
        // Le secret est rangé dans le coffre de Windows ; s'il est encore dans config.json, on l'y déplace.
        if c.client_secret.is_empty() {
            c.client_secret = secret_get("client-secret").unwrap_or_default();
        } else if secret_set("client-secret", &c.client_secret) {
            c.save(paths);
        }
        c
    }

    pub fn has_credentials(&self) -> bool {
        !self.client_id.is_empty() && !self.client_secret.is_empty()
    }

    /// Appels au coffre et écriture sur le disque : à lancer hors des tâches async (spawn_blocking).
    pub fn save(&self, paths: &Paths) {
        let in_vault = secret_set("client-secret", &self.client_secret);
        // On repart du fichier existant : les clés qu'on ne gère pas ici (dpmApi…) sont gardées.
        let mut o = match read_json(&paths.config) {
            Some(Value::Object(o)) => o,
            _ => serde_json::Map::new(),
        };
        o.insert("port".into(), json!(self.port));
        o.insert("redirectUri".into(), json!(self.redirect_uri));
        o.insert("clientId".into(), json!(self.client_id));
        o.insert("clientSecret".into(), json!(if in_vault { "" } else { self.client_secret.as_str() }));
        let ids: Vec<&String> = self.extension_ids.iter().filter(|x| *x != OFFICIAL_EXTENSION_ID).collect();
        if ids.is_empty() {
            o.remove("extensionIds");
        } else {
            o.insert("extensionIds".into(), json!(ids));
        }
        let v = Value::Object(o);
        if let Err(e) = write_json_atomic(&paths.config, &v) {
            log::error!("Impossible d'enregistrer config.json : {e}");
        }
    }
}

// ---------- Coffre à secrets (Gestionnaire d'identifiants Windows / Trousseau macOS) ----------
// Repli sur des fichiers si le coffre n'est pas disponible (ou VO_NO_KEYRING=1).

#[cfg(any(windows, target_os = "macos"))]
const SERVICE: &str = "VoiceOverlayCaillou";

fn vault_enabled() -> bool {
    std::env::var_os("VO_NO_KEYRING").is_none() && cfg!(any(windows, target_os = "macos"))
}

#[cfg(any(windows, target_os = "macos"))]
fn entry(name: &str) -> Option<keyring::Entry> {
    keyring::Entry::new(SERVICE, name).ok()
}

pub fn secret_get(name: &str) -> Option<String> {
    if !vault_enabled() {
        return None;
    }
    #[cfg(any(windows, target_os = "macos"))]
    {
        entry(name)?.get_password().ok().filter(|s| !s.is_empty())
    }
    #[cfg(not(any(windows, target_os = "macos")))]
    {
        let _ = name;
        None
    }
}

/// `true` si le secret est bien dans le coffre.
pub fn secret_set(name: &str, value: &str) -> bool {
    if !vault_enabled() {
        return false;
    }
    #[cfg(any(windows, target_os = "macos"))]
    {
        let Some(e) = entry(name) else { return false };
        if value.is_empty() {
            let _ = e.delete_credential();
            return true;
        }
        e.set_password(value).is_ok()
    }
    #[cfg(not(any(windows, target_os = "macos")))]
    {
        let _ = (name, value);
        false
    }
}

/// Jeton de widget DPM : coffre si possible, sinon `dpm-token.txt` dans le dossier des données.
pub fn dpm_token_load(paths: &Paths) -> String {
    if let Some(t) = secret_get("dpm-token") {
        return t;
    }
    std::fs::read_to_string(paths.dir.join("dpm-token.txt")).map(|s| s.trim().to_string()).unwrap_or_default()
}

pub fn dpm_token_save(paths: &Paths, token: &str) {
    let file = paths.dir.join("dpm-token.txt");
    if secret_set("dpm-token", token) || token.is_empty() {
        let _ = std::fs::remove_file(file);
    } else if let Err(e) = std::fs::write(&file, token) {
        log::error!("Impossible d'enregistrer le jeton DPM : {e}");
    }
}

/// Adresse du serveur de l'extension DPM.
/// Réglable par `dpmApi` dans config.json ou la variable VO_DPM_API.
pub fn dpm_api(paths: &Paths) -> String {
    let from_cfg = read_json_quiet(&paths.config).and_then(|v| v.get("dpmApi").and_then(Value::as_str).map(String::from));
    std::env::var("VO_DPM_API")
        .ok()
        .or(from_cfg)
        .filter(|s| s.starts_with("https://") || s.starts_with("http://127.0.0.1"))
        .unwrap_or_else(|| "https://dpmihw.marsub.dev".into())
        .trim_end_matches('/')
        .to_string()
}

/// Jeton Discord : coffre si possible, sinon token.json.
pub fn token_load(paths: &Paths) -> Option<Value> {
    if let Some(v) = secret_get("discord-token").and_then(|s| serde_json::from_str(&s).ok()) {
        return Some(v);
    }
    let v = read_json(&paths.token)?;
    // Ancien token.json en clair : on le range dans le coffre puis on supprime le fichier.
    if secret_set("discord-token", &v.to_string()) {
        let _ = fs::remove_file(&paths.token);
    }
    Some(v)
}

pub fn token_save(paths: &Paths, v: &Value) {
    if secret_set("discord-token", &v.to_string()) {
        let _ = fs::remove_file(&paths.token);
    } else if let Err(e) = write_json_atomic(&paths.token, v) {
        log::error!("Impossible d'enregistrer token.json : {e}");
    }
}

pub fn token_clear(paths: &Paths) {
    secret_set("discord-token", "");
    let _ = fs::remove_file(&paths.token);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn save_keeps_unknown_keys() {
        // Sous Linux le coffre est toujours désactivé : le secret reste dans le fichier.
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::in_dir(dir.path().to_path_buf());
        std::fs::write(&paths.config, r#"{"dpmApi":"https://exemple.test","futur":{"a":1},"clientId":"old","extensionIds":["x"]}"#).unwrap();
        let c = Config {
            port: 1234,
            redirect_uri: "http://localhost".into(),
            client_id: "123456789012345678".into(),
            client_secret: if vault_enabled() { String::new() } else { "secret-secret".into() },
            extension_ids: vec![OFFICIAL_EXTENSION_ID.into()],
        };
        c.save(&paths);
        let v = read_json(&paths.config).unwrap();
        assert_eq!(v["dpmApi"], "https://exemple.test");
        assert_eq!(v["futur"]["a"], 1);
        assert_eq!(v["clientId"], "123456789012345678");
        assert_eq!(v["port"], 1234);
        assert!(v.get("extensionIds").is_none(), "l'extension officielle n'est pas écrite");
    }

    #[test]
    fn copies_old_data_including_fonts() {
        let (a, b) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        std::fs::write(a.path().join("settings.json"), "{}").unwrap();
        std::fs::create_dir(a.path().join("polices")).unwrap();
        std::fs::write(a.path().join("polices/x.ttf"), "f").unwrap();
        super::copy_all(&a.path().join("polices"), &b.path().join("polices")).unwrap();
        super::move_old_data(a.path(), b.path());
        assert!(b.path().join("settings.json").exists() && b.path().join("polices/x.ttf").exists());
        assert!(!a.path().join("settings.json").exists());
    }
}
