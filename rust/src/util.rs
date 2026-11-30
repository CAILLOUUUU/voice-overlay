//! Petits outils : texte bilingue, fichiers, journal.

use serde::Serialize;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

/// Texte en deux langues : l'interface choisit, le journal utilise le français.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct M {
    pub fr: String,
    pub en: String,
}

pub fn m(fr: impl Into<String>, en: impl Into<String>) -> M {
    M { fr: fr.into(), en: en.into() }
}

pub fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

/// Contenu d'un fichier JSON : `Ok(None)` s'il n'existe pas (ou est vide), `Err` s'il est illisible.
fn parse_json_file(p: &Path) -> Result<Option<serde_json::Value>, String> {
    let s = match fs::read_to_string(p) {
        Ok(s) => s,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        // Pas de l'UTF-8 : le fichier est abîmé.
        Err(e) if e.kind() == std::io::ErrorKind::InvalidData => return Err(e.to_string()),
        Err(e) => {
            log::error!("Impossible de lire {} : {e}", p.display());
            return Ok(None);
        }
    };
    if s.trim().is_empty() {
        return Ok(None);
    }
    serde_json::from_str(&s).map(Some).map_err(|e| e.to_string())
}

/// Lit un fichier JSON de l'appli (réglages, config, jeton).
/// Fichier présent mais illisible : il est mis de côté (`nom.bad-AAAAMMJJ-HHMMSS.json`) avant que
/// les valeurs par défaut ne soient réenregistrées par-dessus, pour ne rien perdre en silence.
pub fn read_json(p: &Path) -> Option<serde_json::Value> {
    match parse_json_file(p) {
        Ok(v) => v,
        Err(e) => {
            quarantine(p, &e);
            None
        }
    }
}

/// Comme `read_json`, mais sans déplacer le fichier (lecture ponctuelle pendant que l'appli tourne).
pub fn read_json_quiet(p: &Path) -> Option<serde_json::Value> {
    parse_json_file(p).ok().flatten()
}

fn quarantine(p: &Path, why: &str) {
    let stem = p.file_stem().and_then(|s| s.to_str()).unwrap_or("fichier");
    let ext = p.extension().and_then(|s| s.to_str()).unwrap_or("json");
    let bad = p.with_file_name(format!("{stem}.bad-{}.{ext}", chrono::Local::now().format("%Y%m%d-%H%M%S")));
    match fs::rename(p, &bad) {
        Ok(()) => log::error!("{} est illisible ({why}) : mis de côté sous {}, valeurs par défaut utilisées.", p.display(), bad.display()),
        Err(e) => log::error!("{} est illisible ({why}) et n'a pas pu être mis de côté : {e}", p.display()),
    }
}

/// Écriture sûre : on écrit à côté puis on remplace d'un coup.
/// Un plantage pendant l'écriture ne peut pas laisser un fichier à moitié écrit.
/// Le fichier temporaire porte un numéro unique : deux écritures simultanées ne se marchent pas dessus.
pub fn write_atomic(p: &Path, data: &[u8]) -> std::io::Result<()> {
    static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let n = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let tmp = p.with_extension(format!("{}-{n}.tmp", std::process::id()));
    let r = (|| {
        let mut f = fs::File::create(&tmp)?;
        f.write_all(data)?;
        f.sync_all()?;
        drop(f);
        fs::rename(&tmp, p)
    })();
    if r.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    r
}

pub fn write_json_atomic(p: &Path, v: &impl Serialize) -> std::io::Result<()> {
    let s = serde_json::to_vec_pretty(v).map_err(std::io::Error::other)?;
    write_atomic(p, &s)
}

/// Garde au plus `n` caractères (pas des octets : les accents ne sont pas coupés en deux).
pub fn truncate(s: &str, n: usize) -> String {
    s.chars().take(n).collect()
}

pub fn is_discord_id(s: &str) -> bool {
    (5..=25).contains(&s.len()) && s.bytes().all(|b| b.is_ascii_digit())
}

// ---------- Journal ----------
// Le .exe n'a pas de fenêtre : on écrit dans voice-overlay.log, avec rotation (un fichier .old).

const LOG_MAX: u64 = 1_000_000;
const RECENT_MAX: usize = 150;

/// Dernières lignes du journal, gardées en mémoire pour « Copier le diagnostic ».
static RECENT: Mutex<std::collections::VecDeque<String>> = Mutex::new(std::collections::VecDeque::new());

pub fn recent_log() -> Vec<String> {
    RECENT.lock().map(|r| r.iter().cloned().collect()).unwrap_or_default()
}

struct FileLogger {
    path: Option<PathBuf>,
    lock: Mutex<()>,
}

impl log::Log for FileLogger {
    fn enabled(&self, _: &log::Metadata) -> bool {
        true
    }
    fn log(&self, record: &log::Record) {
        if !self.enabled(record.metadata()) {
            return;
        }
        let tag = match record.level() {
            log::Level::Error => "ERREUR ",
            log::Level::Warn => "",
            _ => "",
        };
        let line = format!("[{}] {}{}\n", chrono::Local::now().format("%H:%M:%S"), tag, record.args());
        if let Ok(mut r) = RECENT.lock() {
            if r.len() >= RECENT_MAX {
                r.pop_front();
            }
            r.push_back(line.trim_end().to_string());
        }
        let _g = self.lock.lock();
        match &self.path {
            None => eprint!("{line}"),
            Some(p) => {
                if fs::metadata(p).map(|m| m.len() > LOG_MAX).unwrap_or(false) {
                    let _ = fs::rename(p, p.with_extension("log.old"));
                }
                if let Ok(mut f) = fs::OpenOptions::new().create(true).append(true).open(p) {
                    let _ = f.write_all(line.as_bytes());
                }
            }
        }
    }
    fn flush(&self) {}
}

/// `path = None` : journal dans la console (développement).
pub fn init_log(path: Option<PathBuf>) {
    let logger = Box::leak(Box::new(FileLogger { path: path.clone(), lock: Mutex::new(()) }));
    let _ = log::set_logger(logger);
    log::set_max_level(if std::env::var_os("VO_DEBUG").is_some() { log::LevelFilter::Debug } else { log::LevelFilter::Info });
    if path.is_some() {
        // Plantage : message + pile d'appels dans le journal (le .exe n'a pas de console).
        std::panic::set_hook(Box::new(|info| {
            let bt = std::backtrace::Backtrace::force_capture();
            log::error!("{info}\n{bt}");
        }));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn atomic_write_replaces_file() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("settings.json");
        write_atomic(&p, b"one").unwrap();
        write_atomic(&p, b"two").unwrap();
        assert_eq!(fs::read_to_string(&p).unwrap(), "two");
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1, "pas de fichier temporaire oublié");
    }

    #[test]
    fn atomic_writes_in_parallel_do_not_collide() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("settings.json");
        let handles: Vec<_> = (0..8)
            .map(|t| {
                let p = p.clone();
                std::thread::spawn(move || {
                    for k in 0..20 {
                        write_atomic(&p, format!("{{\"t\":{t},\"k\":{k}}}").as_bytes()).unwrap();
                    }
                })
            })
            .collect();
        for h in handles {
            h.join().unwrap();
        }
        assert!(read_json(&p).is_some(), "fichier entier, jamais mélangé");
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1, "pas de fichier temporaire oublié");
    }

    #[test]
    fn invalid_json_is_set_aside() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("settings.json");
        assert_eq!(read_json(&p), None, "absent : rien à faire");
        fs::write(&p, "{ \"lang\": \"fr\", ").unwrap();
        assert_eq!(read_json_quiet(&p), None);
        assert!(p.exists(), "la lecture discrète ne déplace rien");
        assert_eq!(read_json(&p), None);
        assert!(!p.exists());
        let bad: Vec<String> = fs::read_dir(dir.path()).unwrap().map(|e| e.unwrap().file_name().into_string().unwrap()).collect();
        assert_eq!(bad.len(), 1);
        assert!(bad[0].starts_with("settings.bad-") && bad[0].ends_with(".json"), "{bad:?}");
        assert_eq!(fs::read_to_string(dir.path().join(&bad[0])).unwrap(), "{ \"lang\": \"fr\", ");
        fs::write(&p, "{\"lang\":\"en\"}").unwrap();
        assert_eq!(read_json(&p).unwrap()["lang"], "en");
    }

    #[test]
    fn truncate_counts_chars() {
        assert_eq!(truncate("éàü", 2), "éà");
    }
}
