//! Mise à jour en un clic : on télécharge le .exe de la release GitHub, on vérifie son empreinte
//! SHA-256 (donnée par GitHub), puis on remplace le programme et on le relance.
//!
//! Sous Windows, un .exe en cours d'exécution ne peut pas être écrasé, mais il peut être renommé :
//! l'ancien devient « .old.exe », le nouveau prend sa place. L'ancien est gardé en secours jusqu'à ce que
//! la nouvelle version ait bien démarré (voir « Retour en arrière » plus bas).
//!
//! Si le programme actuel est signé (Authenticode), la mise à jour doit être signée par le même éditeur.
//!
//! VO_UPDATE_FEED=http://… : autre adresse que l'API GitHub (tests, versions de développement seulement).

use crate::state::{App, Update, REPO, VERSION};
use crate::util::{m, M};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

const MAX_SIZE: usize = 60_000_000;

/// Release trouvée, avec le fichier à télécharger.
#[derive(Clone, Debug, PartialEq)]
pub struct Asset {
    pub url: String,
    pub sha256: String,
    pub size: u64,
}

/// Adresse de test (VO_UPDATE_FEED). Ignorée dans le .exe publié : une simple variable
/// d'environnement ne doit pas pouvoir faire installer un programme venu d'ailleurs.
fn test_feed() -> Option<String> {
    #[cfg(debug_assertions)]
    if let Ok(f) = std::env::var("VO_UPDATE_FEED") {
        if !f.is_empty() {
            return Some(f);
        }
    }
    None
}

fn feed() -> (String, String) {
    match test_feed() {
        // Test : le .exe doit venir du même serveur que la liste des releases.
        Some(f) => {
            let origin = f.splitn(4, '/').take(3).collect::<Vec<_>>().join("/") + "/";
            (f, origin)
        }
        None => (
            format!("https://api.github.com/repos/{REPO}/releases/latest"),
            format!("https://github.com/{REPO}/releases/download/"),
        ),
    }
}

/// Peut-on installer une mise à jour soi-même ? (le .exe Windows, ou un test)
pub fn can_install() -> bool {
    cfg!(windows) || test_feed().is_some()
}

pub fn newer(a: &str, b: &str) -> bool {
    let p = |s: &str| -> Vec<u64> { s.split('.').map(|x| x.parse().unwrap_or(0)).collect() };
    let (pa, pb) = (p(a), p(b));
    for i in 0..3 {
        let (x, y) = (pa.get(i).copied().unwrap_or(0), pb.get(i).copied().unwrap_or(0));
        if x != y {
            return x > y;
        }
    }
    false
}

/// Lit la réponse « dernière release » de GitHub. Renvoie la version, la page et le .exe à télécharger.
pub fn parse_release(j: &Value, allowed_prefix: &str) -> Option<(String, String, Option<Asset>)> {
    let latest = j["tag_name"].as_str()?.trim_start_matches('v').to_string();
    let valid = latest.split('.').count() <= 3 && latest.split('.').all(|x| !x.is_empty() && x.bytes().all(|b| b.is_ascii_digit()));
    if !valid {
        return None;
    }
    let page = j["html_url"].as_str().unwrap_or("").to_string();
    // Nom sans version depuis la 1.4.2 ; l'ancien nom reste accepté.
    let versioned = format!("Voice-Overlay-{latest}.exe");
    let asset = j["assets"].as_array().into_iter().flatten().find_map(|a| {
        let url = a["browser_download_url"].as_str()?;
        // Empreinte calculée par GitHub : sans elle, pas d'installation automatique (le lien reste là).
        let sha = a["digest"].as_str()?.strip_prefix("sha256:")?.to_lowercase();
        let name = a["name"].as_str()?;
        let ok = (name == "Voice-Overlay.exe" || name == versioned)
            && url.starts_with(allowed_prefix)
            && sha.len() == 64
            && sha.bytes().all(|b| b.is_ascii_hexdigit());
        ok.then(|| Asset { url: url.to_string(), sha256: sha, size: a["size"].as_u64().unwrap_or(0) })
    });
    Some((latest, page, asset))
}

pub async fn check(app: &App) {
    let (url, prefix) = feed();
    let Ok(r) = reqwest::Client::new()
        .get(url)
        .header("User-Agent", "voice-overlay")
        .header("Accept", "application/vnd.github+json")
        .timeout(Duration::from_secs(8))
        .send()
        .await
    else {
        return;
    };
    if !r.status().is_success() {
        return;
    }
    let Ok(j) = r.json::<Value>().await else { return };
    let Some((latest, page, asset)) = parse_release(&j, &prefix) else { return };
    let page_ok = page.starts_with(&format!("https://github.com/{REPO}/")) || test_feed().is_some();
    if !newer(&latest, VERSION) || !page_ok {
        return;
    }
    let can = can_install() && asset.is_some();
    app.update(|i| {
        if i.update.as_ref().is_some_and(|u| u.version == latest) {
            return;
        }
        log::info!("Nouvelle version disponible : {latest}");
        i.update = Some(Update { version: latest, url: page, can_install: can });
        i.update_asset = asset;
        i.broadcast();
    });
}

pub async fn check_loop(app: Arc<App>) {
    tokio::time::sleep(Duration::from_secs(4)).await;
    loop {
        check(&app).await;
        tokio::time::sleep(Duration::from_secs(6 * 3600)).await;
    }
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

fn set_status(app: &App, status: &'static str, error: Option<M>) {
    app.update(|i| {
        i.update_status = Some((status, error));
        i.broadcast();
    });
}

/// Téléchargement + vérification + remplacement + relance. Appelé par « Installer ».
pub async fn install(app: Arc<App>) {
    // Vérification et passage à « téléchargement » d'un seul coup : deux clics rapprochés
    // ne lancent pas deux installations en parallèle.
    let start = app.update(|i| {
        if matches!(i.update_status, Some(("downloading" | "restarting", _))) {
            return Err(None);
        }
        let Some(asset) = i.update_asset.clone() else {
            return Err(Some(m("Aucune mise à jour à installer.", "No update to install.")));
        };
        i.update_status = Some(("downloading", None));
        i.broadcast();
        Ok(asset)
    });
    let asset = match start {
        Ok(a) => a,
        Err(None) => return,
        Err(Some(e)) => return set_status(&app, "error", Some(e)),
    };
    log::info!("Mise à jour : téléchargement de {}", asset.url);
    let data = match download(&asset).await {
        Ok(d) => d,
        Err(e) => {
            log::error!("Mise à jour : {}", e.fr);
            return set_status(&app, "error", Some(e));
        }
    };
    let exe = match std::env::current_exe() {
        Ok(p) => p,
        Err(e) => return set_status(&app, "error", Some(m(e.to_string(), e.to_string()))),
    };
    let replace_err = |e: std::io::Error| {
        log::error!("Mise à jour : remplacement impossible : {e}");
        set_status(&app, "error", Some(m(format!("remplacement impossible ({e})"), format!("could not replace the program ({e})"))));
    };
    let new = match write_new(&exe, &data) {
        Ok(n) => n,
        Err(e) => return replace_err(e),
    };
    if let Err(e) = check_signature(&exe, &new) {
        let _ = std::fs::remove_file(&new);
        log::error!("Mise à jour : {}", e.fr);
        return set_status(&app, "error", Some(e));
    }
    if let Err(e) = swap(&exe, &new) {
        return replace_err(e);
    }
    // Témoin « à l'essai » : si la nouvelle version ne démarre pas, elle remettra celle-ci.
    if let Err(e) = std::fs::write(marker_path(&exe), "0") {
        log::error!("Mise à jour : témoin de retour en arrière impossible à écrire ({e}).");
    }
    set_status(&app, "restarting", None);
    log::info!("Mise à jour installée : redémarrage.");
    // Le temps que la page reçoive « redémarrage », puis on passe la main au nouveau programme.
    tokio::time::sleep(Duration::from_millis(400)).await;
    app.save_store();
    let mut args: Vec<String> = std::env::args().skip(1).filter(|a| !matches!(a.as_str(), "--open" | "--silent" | "--after-update")).collect();
    // Fenêtre des réglages ouverte : la nouvelle version la rouvre.
    #[cfg(any(windows, target_os = "macos"))]
    let reopen = crate::gui::window_open();
    #[cfg(not(any(windows, target_os = "macos")))]
    let reopen = false;
    args.push(if reopen { "--open" } else { "--silent" }.into());
    args.push("--after-update".into());
    match std::process::Command::new(&exe).args(&args).spawn() {
        Ok(_) => {
            tokio::task::spawn_blocking(crate::platform::exit_app);
        }
        Err(e) => {
            // Le nouveau programme ne démarre pas : on remet l'ancien.
            let _ = restore_old(&exe);
            log::error!("Mise à jour : lancement impossible ({e}), ancienne version remise.");
            set_status(&app, "error", Some(m(format!("lancement impossible ({e})"), format!("could not start the new version ({e})"))));
        }
    }
}

async fn download(asset: &Asset) -> Result<Vec<u8>, M> {
    let r = reqwest::Client::new()
        .get(&asset.url)
        .header("User-Agent", "voice-overlay")
        .timeout(Duration::from_secs(300))
        .send()
        .await
        .map_err(|e| m(format!("téléchargement impossible ({e})"), format!("download failed ({e})")))?;
    if !r.status().is_success() {
        let c = r.status().as_u16();
        return Err(m(format!("téléchargement impossible (HTTP {c})"), format!("download failed (HTTP {c})")));
    }
    let data = r.bytes().await.map_err(|e| m(format!("téléchargement interrompu ({e})"), format!("download interrupted ({e})")))?;
    if data.len() > MAX_SIZE || (asset.size > 0 && data.len() as u64 != asset.size) {
        return Err(m("le fichier téléchargé n'a pas la taille attendue", "the downloaded file has the wrong size"));
    }
    let got = hex(&Sha256::digest(&data));
    if got != asset.sha256 {
        return Err(m(
            "le fichier téléchargé ne correspond pas à l'empreinte de GitHub, installation annulée",
            "the downloaded file doesn't match GitHub's fingerprint, installation cancelled",
        ));
    }
    Ok(data.to_vec())
}

fn old_path(exe: &Path) -> PathBuf {
    exe.with_extension("old.exe")
}

fn broken_path(exe: &Path) -> PathBuf {
    exe.with_extension("broken.exe")
}

fn marker_path(exe: &Path) -> PathBuf {
    exe.with_extension("update-pending")
}

/// Écrit le nouveau programme à côté (« .new.exe »).
fn write_new(exe: &Path, data: &[u8]) -> std::io::Result<PathBuf> {
    let new = exe.with_extension("new.exe");
    std::fs::write(&new, data)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&new, std::fs::Permissions::from_mode(0o755))?;
    }
    Ok(new)
}

/// Échange l'ancien et le nouveau programme par renommage (l'ancien devient « .old.exe »).
fn swap(exe: &Path, new: &Path) -> std::io::Result<()> {
    let old = old_path(exe);
    let _ = std::fs::remove_file(&old);
    std::fs::rename(exe, &old)?;
    if let Err(e) = std::fs::rename(new, exe) {
        let _ = std::fs::rename(&old, exe);
        return Err(e);
    }
    Ok(())
}

/// Écrit le nouveau programme à côté, puis échange les deux par renommage.
#[cfg(test)]
fn replace_exe(exe: &Path, data: &[u8]) -> std::io::Result<()> {
    let new = write_new(exe, data)?;
    swap(exe, &new)
}

/// Programme actuel signé (Authenticode) : la mise à jour doit l'être aussi, par le même éditeur.
/// Programme non signé : l'empreinte SHA-256 donnée par GitHub suffit, comme avant.
fn check_signature(exe: &Path, new: &Path) -> Result<(), M> {
    let Some(want) = crate::platform::authenticode_signer(exe) else { return Ok(()) };
    match crate::platform::authenticode_signer(new) {
        Some(got) if got == want => Ok(()),
        Some(got) => {
            log::error!("Mise à jour : signée par « {got} » au lieu de « {want} ».");
            Err(m(
                "la mise à jour n'est pas signée par le même éditeur, installation annulée",
                "the update is not signed by the same publisher, installation cancelled",
            ))
        }
        None => Err(m("la mise à jour n'a pas de signature valide, installation annulée", "the update has no valid signature, installation cancelled")),
    }
}

// ---------- Retour en arrière si la nouvelle version ne démarre pas ----------
//
// 1. L'ancienne version installe la nouvelle (elle-même devient « .old.exe »), écrit le témoin
//    « .update-pending » (nombre de démarrages de la nouvelle version, 0 au départ) puis la lance.
// 2. Au démarrage, témoin + .old.exe présents : la nouvelle version est « à l'essai » et ajoute 1
//    au compteur. Déjà lancée MAX_TRIES fois sans jamais être confirmée (plantage, blocage…) :
//    elle remet tout de suite l'ancienne version et la relance.
// 3. À l'essai, un échec net du démarrage (port impossible à ouvrir, plantage du fil principal)
//    remet aussi l'ancienne version, immédiatement (`rollback`).
// 4. En bonne santé (serveur ouvert, interface lancée, HEALTHY_AFTER sans plantage), elle supprime
//    le témoin puis .old.exe : la mise à jour est confirmée (`confirm`).
// Sans témoin, un .old.exe restant vient d'une mise à jour déjà confirmée (ou d'une ancienne version
// sans témoin) : on le supprime, comme avant.
// Deux essais plutôt qu'un : quitter l'appli juste après la mise à jour ne la fait pas annuler.

const MAX_TRIES: u32 = 2;
const HEALTHY_AFTER: Duration = Duration::from_secs(20);

/// Nouvelle version à l'essai (l'ancienne est gardée en secours).
static TRIAL: AtomicBool = AtomicBool::new(false);

#[derive(Debug, PartialEq)]
enum Boot {
    Normal,
    Trial(u32),
    Failed,
}

/// Lit (et fait avancer) le compteur de démarrages à l'essai.
fn boot_step(exe: &Path) -> Boot {
    let marker = marker_path(exe);
    let Ok(s) = std::fs::read_to_string(&marker) else { return Boot::Normal };
    if !old_path(exe).exists() {
        let _ = std::fs::remove_file(&marker);
        return Boot::Normal;
    }
    let n: u32 = s.trim().parse().unwrap_or(MAX_TRIES);
    if n >= MAX_TRIES {
        return Boot::Failed;
    }
    let _ = std::fs::write(&marker, (n + 1).to_string());
    Boot::Trial(n + 1)
}

/// Remet l'ancienne version à sa place (la nouvelle devient « .broken.exe »).
fn restore_old(exe: &Path) -> std::io::Result<()> {
    let old = old_path(exe);
    if !old.exists() {
        return Err(std::io::Error::new(std::io::ErrorKind::NotFound, "pas d'ancienne version"));
    }
    let broken = broken_path(exe);
    let _ = std::fs::remove_file(&broken);
    std::fs::rename(exe, &broken)?;
    if let Err(e) = std::fs::rename(&old, exe) {
        let _ = std::fs::rename(&broken, exe);
        return Err(e);
    }
    let _ = std::fs::remove_file(marker_path(exe));
    Ok(())
}

/// Supprime un fichier qu'un programme en train de se fermer tient peut-être encore.
fn remove_with_retry(p: &Path) {
    if p.exists() {
        for _ in 0..20 {
            if std::fs::remove_file(p).is_ok() {
                break;
            }
            std::thread::sleep(Duration::from_millis(250));
        }
    }
}

/// Au démarrage, avant d'ouvrir le port. `false` : cette version a déjà échoué, l'ancienne a été
/// remise et relancée, il faut quitter tout de suite.
pub fn startup() -> bool {
    let Ok(exe) = std::env::current_exe() else { return true };
    let _ = std::fs::remove_file(exe.with_extension("new.exe"));
    match boot_step(&exe) {
        Boot::Normal => {
            remove_with_retry(&old_path(&exe));
            let _ = std::fs::remove_file(broken_path(&exe));
            true
        }
        Boot::Trial(n) => {
            log::info!("Nouvelle version à l'essai (démarrage {n}/{MAX_TRIES}) : l'ancienne est gardée en secours.");
            TRIAL.store(true, Ordering::SeqCst);
            rollback_on_panic();
            true
        }
        Boot::Failed => {
            TRIAL.store(true, Ordering::SeqCst);
            !rollback("la nouvelle version n'a jamais démarré correctement")
        }
    }
}

/// À l'essai : un plantage du fil principal remet l'ancienne version.
fn rollback_on_panic() {
    let prev = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        prev(info);
        if std::thread::current().name() == Some("main") {
            rollback("plantage au démarrage");
        }
    }));
}

/// À l'essai seulement : remet l'ancienne version et la relance. `true` si c'est fait
/// (le processus actuel doit alors quitter) ; `false` si on n'était pas à l'essai ou si c'est impossible.
pub fn rollback(reason: &str) -> bool {
    if !TRIAL.swap(false, Ordering::SeqCst) {
        return false;
    }
    let Ok(exe) = std::env::current_exe() else { return false };
    log::error!("Mise à jour : {reason}. Retour à la version précédente.");
    if let Err(e) = restore_old(&exe) {
        log::error!("Mise à jour : retour impossible ({e}).");
        return false;
    }
    // « --after-update » : l'ancienne version attend que ce processus libère le port.
    let mut args: Vec<String> = std::env::args().skip(1).filter(|a| a != "--after-update").collect();
    args.push("--after-update".into());
    match std::process::Command::new(&exe).args(&args).spawn() {
        Ok(_) => log::info!("Version précédente remise et relancée."),
        // Elle est quand même remise : elle démarrera au prochain lancement.
        Err(e) => log::error!("Version précédente remise, mais relance impossible ({e})."),
    }
    true
}

/// À l'essai : confirme la mise à jour une fois la nouvelle version en bonne santé
/// (`ready` : l'interface est lancée), au bout de HEALTHY_AFTER sans plantage.
pub fn confirm_when_healthy(ready: fn() -> bool) {
    if !TRIAL.load(Ordering::SeqCst) {
        return;
    }
    std::thread::spawn(move || {
        std::thread::sleep(HEALTHY_AFTER);
        // Interface jamais lancée : on reste à l'essai (le prochain démarrage comptera).
        for _ in 0..120 {
            if ready() {
                return confirm();
            }
            std::thread::sleep(Duration::from_secs(1));
        }
        log::error!("Mise à jour : l'interface ne s'est pas lancée, ancienne version gardée en secours.");
    });
}

fn confirm() {
    if !TRIAL.swap(false, Ordering::SeqCst) {
        return;
    }
    let Ok(exe) = std::env::current_exe() else { return };
    let _ = std::fs::remove_file(marker_path(&exe));
    remove_with_retry(&old_path(&exe));
    let _ = std::fs::remove_file(broken_path(&exe));
    log::info!("Mise à jour confirmée : ancienne version supprimée.");
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const PREFIX: &str = "https://github.com/CAILLOUUUU/voice-overlay/releases/download/";

    fn release(name: &str, url: &str, digest: Option<&str>) -> Value {
        json!({ "tag_name": "v2.0.0", "html_url": "https://github.com/CAILLOUUUU/voice-overlay/releases/tag/v2.0.0",
                "assets": [{ "name": name, "browser_download_url": url, "size": 3, "digest": digest }] })
    }

    #[test]
    fn finds_exe_with_digest() {
        let sha = "a".repeat(64);
        let j = release("Voice-Overlay-2.0.0.exe", &format!("{PREFIX}v2.0.0/Voice-Overlay-2.0.0.exe"), Some(&format!("sha256:{sha}")));
        let (v, _, a) = parse_release(&j, PREFIX).unwrap();
        assert_eq!(v, "2.0.0");
        assert_eq!(a.unwrap().sha256, sha);
    }

    #[test]
    fn refuses_unsafe_assets() {
        let sha = format!("sha256:{}", "a".repeat(64));
        let other_host = release("Voice-Overlay-2.0.0.exe", "https://evil.com/Voice-Overlay-2.0.0.exe", Some(&sha));
        assert!(parse_release(&other_host, PREFIX).unwrap().2.is_none());
        let no_digest = release("Voice-Overlay-2.0.0.exe", &format!("{PREFIX}x.exe"), None);
        assert!(parse_release(&no_digest, PREFIX).unwrap().2.is_none());
        let plain = release("Voice-Overlay.exe", &format!("{PREFIX}v2.0.0/Voice-Overlay.exe"), Some(&sha));
        assert!(parse_release(&plain, PREFIX).unwrap().2.is_some());
        let wrong_name = release("installer.exe", &format!("{PREFIX}x.exe"), Some(&sha));
        assert!(parse_release(&wrong_name, PREFIX).unwrap().2.is_none());
    }

    #[test]
    fn replace_swaps_files() {
        let d = tempfile::tempdir().unwrap();
        let exe = d.path().join("Voice-Overlay.exe");
        std::fs::write(&exe, b"old").unwrap();
        replace_exe(&exe, b"new").unwrap();
        assert_eq!(std::fs::read(&exe).unwrap(), b"new");
        assert_eq!(std::fs::read(old_path(&exe)).unwrap(), b"old");
    }

    #[test]
    fn failed_update_rolls_back() {
        let d = tempfile::tempdir().unwrap();
        let exe = d.path().join("Voice-Overlay.exe");
        std::fs::write(&exe, b"old").unwrap();
        assert_eq!(boot_step(&exe), Boot::Normal, "sans témoin : démarrage normal");
        replace_exe(&exe, b"new").unwrap();
        std::fs::write(marker_path(&exe), "0").unwrap();
        // Deux démarrages à l'essai, puis échec : l'ancienne version revient.
        assert_eq!(boot_step(&exe), Boot::Trial(1));
        assert_eq!(boot_step(&exe), Boot::Trial(2));
        assert_eq!(boot_step(&exe), Boot::Failed);
        restore_old(&exe).unwrap();
        assert_eq!(std::fs::read(&exe).unwrap(), b"old");
        assert_eq!(std::fs::read(broken_path(&exe)).unwrap(), b"new");
        assert!(!old_path(&exe).exists() && !marker_path(&exe).exists());
        assert_eq!(boot_step(&exe), Boot::Normal);
    }

    #[test]
    fn marker_without_old_exe_is_ignored() {
        let d = tempfile::tempdir().unwrap();
        let exe = d.path().join("Voice-Overlay.exe");
        std::fs::write(&exe, b"new").unwrap();
        std::fs::write(marker_path(&exe), "5").unwrap();
        assert_eq!(boot_step(&exe), Boot::Normal);
        assert!(!marker_path(&exe).exists());
        assert!(restore_old(&exe).is_err(), "rien à remettre");
        assert_eq!(std::fs::read(&exe).unwrap(), b"new");
    }

    #[test]
    fn version_compare() {
        assert!(newer("1.10.0", "1.9.9"));
        assert!(!newer("1.2.0", "1.2.0"));
        assert!(newer("2", "1.9"));
    }
}
