//! Serveur HTTP local : pages, polices, API des réglages et flux temps réel (SSE).

use crate::config::OFFICIAL_EXTENSION_ID;
use crate::discord::credentials_changed;
use crate::platform;
use crate::settings::{self, clean_name, clean_settings, Profile, FORGET_CHOICES};
use crate::state::{App, Push, APP_NAME, VERSION};
use crate::util::{m, now_ms, truncate, M};
use axum::body::{to_bytes, Body};
use axum::extract::{Request, State};
use axum::http::{header, HeaderMap, HeaderValue, Method, StatusCode};
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::response::{IntoResponse, Response};
use axum::Router;
use futures_util::stream::{self, Stream, StreamExt};
use serde_json::{json, Value};
use std::convert::Infallible;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;
use tokio_stream::wrappers::BroadcastStream;

// ---------- Polices fournies + fichiers ajoutés par l'utilisateur ----------
/// Polices libres (licence OFL) embarquées dans l'appli : [nom, graisses disponibles]
pub const BUILTIN_FONTS: [(&str, &[u16]); 12] = [
    ("Inter", &[500, 700]),
    ("Poppins", &[500, 700]),
    ("Montserrat", &[500, 700]),
    ("Rubik", &[500, 700]),
    ("Fredoka", &[500, 700]),
    ("Oswald", &[500, 700]),
    ("Barlow Condensed", &[500, 700]),
    ("Rajdhani", &[500, 700]),
    ("Orbitron", &[500, 700]),
    ("Bebas Neue", &[400]),
    ("Russo One", &[400]),
    ("Bangers", &[400]),
];
const FONT_EXT: [&str; 4] = [".ttf", ".otf", ".woff", ".woff2"];
const FONT_MAX: usize = 10_000_000;

fn ext_of(name: &str) -> String {
    match name.rfind('.') {
        Some(i) if i > 0 => name[i..].to_lowercase(),
        _ => String::new(),
    }
}

/// Nom de fichier sûr (pas de sous-dossier, extension autorisée), sinon None.
pub fn safe_font_name(raw: &str) -> Option<String> {
    let raw = raw.replace('\\', "/");
    let base = raw.rsplit('/').next().unwrap_or("");
    let cleaned: String = base
        .chars()
        .map(|c| if c.is_alphanumeric() && c.is_ascii() || matches!(c, '_' | ' ' | '.' | '(' | ')' | '-') { c } else { '_' })
        .take(80)
        .collect();
    let ext = ext_of(&cleaned);
    let stem = &cleaned[..cleaned.len() - ext.len()];
    (FONT_EXT.contains(&ext.as_str()) && !stem.trim().is_empty() && !stem.starts_with('.')).then_some(cleaned)
}

fn font_family(file: &str) -> String {
    let ext = ext_of(file);
    file[..file.len() - ext.len()].to_string()
}

fn list_fonts(dir: &Path) -> Vec<String> {
    let mut v: Vec<String> = std::fs::read_dir(dir)
        .map(|rd| rd.filter_map(|e| e.ok()?.file_name().into_string().ok()).filter(|f| FONT_EXT.contains(&ext_of(f).as_str())).collect())
        .unwrap_or_default();
    v.sort();
    v
}

fn slug(n: &str) -> String {
    n.to_lowercase().replace(' ', "-")
}

fn encode_uri_component(s: &str) -> String {
    let mut out = String::new();
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || b"-_.!~*'()".contains(&b) {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

fn decode_uri_component(s: &str) -> Option<String> {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' {
            let h = std::str::from_utf8(b.get(i + 1..i + 3)?).ok()?;
            out.push(u8::from_str_radix(h, 16).ok()?);
            i += 3;
        } else {
            out.push(b[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

pub fn fonts_css(dir: &Path) -> String {
    let mut css = String::new();
    for (name, weights) in BUILTIN_FONTS {
        for w in weights {
            let range = if weights.len() == 1 { "100 900".to_string() } else { w.to_string() };
            css += &format!("@font-face{{font-family:\"{name}\";font-weight:{range};font-display:swap;src:url(\"/webfonts/{}-{w}.woff2\") format(\"woff2\")}}\n", slug(name));
        }
    }
    for f in list_fonts(dir) {
        css += &format!("@font-face{{font-family:{};font-weight:100 900;font-display:swap;src:url(\"/polices/{}\")}}\n", json!(font_family(&f)), encode_uri_component(&f));
    }
    css
}

// ---------- Réponses ----------

fn json_resp(code: u16, v: Value) -> Response {
    (StatusCode::from_u16(code).unwrap(), [(header::CONTENT_TYPE, "application/json; charset=utf-8"), (header::CACHE_CONTROL, "no-cache")], v.to_string()).into_response()
}
fn err(code: u16, msg: M) -> Response {
    json_resp(code, json!({ "error": msg }))
}
fn plain(code: u16, text: &str) -> Response {
    json_resp(code, json!({ "error": text }))
}
fn empty(code: u16) -> Response {
    StatusCode::from_u16(code).unwrap().into_response()
}
fn ok() -> Response {
    json_resp(200, json!({ "ok": true }))
}

fn asset(name: &str, ctype: &'static str) -> Response {
    match crate::assets::get(name) {
        Some(b) => ([(header::CONTENT_TYPE, ctype), (header::CACHE_CONTROL, "no-cache")], b.into_owned()).into_response(),
        None => empty(404),
    }
}

/// Page qu'aucun site ne doit pouvoir afficher dans un cadre (protection contre le « clickjacking »).
/// Pas pour l'overlay `/` : OBS le charge et la page de réglages l'affiche en aperçu dans un cadre.
fn page_no_frame(name: &str) -> Response {
    let mut r = asset(name, "text/html; charset=utf-8");
    let h = r.headers_mut();
    h.insert(header::X_FRAME_OPTIONS, HeaderValue::from_static("DENY"));
    h.insert(header::CONTENT_SECURITY_POLICY, HeaderValue::from_static("frame-ancestors 'none'"));
    r
}

// ---------- Contrôles d'accès ----------

fn host_ok(h: &HeaderMap, port: u16) -> bool {
    let host = h.get(header::HOST).and_then(|v| v.to_str().ok()).unwrap_or("");
    host == format!("localhost:{port}") || host == format!("127.0.0.1:{port}")
}

/// Seules les pages servies par ce serveur ont le droit de modifier les réglages.
fn is_local(h: &HeaderMap, port: u16) -> bool {
    if !host_ok(h, port) {
        return false;
    }
    match h.get(header::ORIGIN).and_then(|v| v.to_str().ok()) {
        None => true,
        Some(o) => o == format!("http://localhost:{port}") || o == format!("http://127.0.0.1:{port}"),
    }
}

/// L'extension Chrome (pont DPM) n'a le droit d'appeler que /api/dpm.
/// Autorisées : l'extension officielle, plus celles listées dans `extensionIds` (config.json).
fn is_extension(h: &HeaderMap, port: u16, allowed: &[String]) -> bool {
    let origin = h.get(header::ORIGIN).and_then(|v| v.to_str().ok()).unwrap_or("");
    let Some(id) = origin.strip_prefix("chrome-extension://") else { return false };
    host_ok(h, port)
        && id.len() == 32
        && id.bytes().all(|b| (b'a'..=b'p').contains(&b))
        && (id == OFFICIAL_EXTENSION_ID || allowed.iter().any(|a| a == id))
}

// ---------- Flux temps réel ----------

fn events(app: Arc<App>) -> Sse<impl Stream<Item = Result<Event, Infallible>>> {
    let first = Event::default().data(app.snapshot_string());
    let rx = BroadcastStream::new(app.tx.subscribe());
    let rest = rx.map(move |m| {
        Ok(match m {
            Ok(Push::Full(s)) => Event::default().data(s.as_str()),
            Ok(Push::Speaking(s)) => Event::default().event("speaking").data(s.as_str()),
            // Page trop lente : on lui renvoie tout l'état d'un coup.
            Err(_) => Event::default().data(app.snapshot_string()),
        })
    });
    Sse::new(stream::once(async move { Ok(first) }).chain(rest)).keep_alive(KeepAlive::new().interval(Duration::from_secs(20)).text("ping"))
}

// ---------- Routage ----------

pub fn router(app: Arc<App>) -> Router {
    Router::new().fallback(handle).with_state(app)
}

async fn handle(State(app): State<Arc<App>>, req: Request) -> Response {
    let port = app.config.lock().unwrap().port;
    let headers = req.headers().clone();
    // Protection contre le « DNS rebinding » : un site web ne doit pas pouvoir lire l'overlay.
    if !host_ok(&headers, port) {
        return empty(403);
    }
    let path = req.uri().path().to_string();
    let method = req.method().clone();
    match path.as_str() {
        "/events" => return events(app).into_response(),
        "/" => return asset("overlay.html", "text/html; charset=utf-8"),
        "/settings" => return page_no_frame("settings.html"),
        "/dev" if app.read(|i| i.dev) => return page_no_frame("dev.html"),
        "/icon.png" | "/favicon.ico" => return asset("icon.png", "image/png"),
        "/licences" => return asset("LICENCES-TIERS.txt", "text/plain; charset=utf-8"),
        "/fonts.css" => {
            let dir = app.paths.fonts.clone();
            let css = tokio::task::spawn_blocking(move || fonts_css(&dir)).await.unwrap_or_default();
            return ([(header::CONTENT_TYPE, "text/css; charset=utf-8"), (header::CACHE_CONTROL, "no-cache")], css).into_response();
        }
        "/api/dpm" | "/api/dpm/ping" => return dpm_route(&app, req, port).await,
        _ => {}
    }
    // Icône d'un champion, demandée au client League de ce PC (puis gardée en mémoire).
    if let Some(id) = path.strip_prefix("/champ/").and_then(|f| f.strip_suffix(".png")).and_then(|n| n.parse::<i64>().ok()) {
        return champ_icon(&app, id).await;
    }
    if let Some(f) = path.strip_prefix("/webfonts/") {
        if f.ends_with(".woff2") && f[..f.len() - 6].bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_') && f.len() > 6 {
            return asset(&format!("webfonts/{f}"), "font/woff2");
        }
        return empty(404);
    }
    if let Some(f) = path.strip_prefix("/polices/") {
        let Some(name) = decode_uri_component(f).and_then(|n| safe_font_name(&n)) else { return empty(404) };
        return match tokio::fs::read(app.paths.fonts.join(&name)).await {
            Ok(data) => {
                let ct = match ext_of(&name).as_str() {
                    ".ttf" => "font/ttf",
                    ".otf" => "font/otf",
                    ".woff" => "font/woff",
                    _ => "font/woff2",
                };
                ([(header::CONTENT_TYPE, ct), (header::CACHE_CONTROL, "no-cache")], data).into_response()
            }
            Err(_) => empty(404),
        };
    }
    if path.starts_with("/api/") {
        if !is_local(&headers, port) {
            return plain(403, "interdit");
        }
        return api(&app, &path, method, req).await;
    }
    empty(404)
}

async fn champ_icon(app: &Arc<App>, id: i64) -> Response {
    if !(1..100_000).contains(&id) {
        return empty(404);
    }
    let png = |data: Vec<u8>| ([(header::CONTENT_TYPE, "image/png"), (header::CACHE_CONTROL, "max-age=86400")], data).into_response();
    let (cached, lcu) = app.read(|i| (i.league.icons.get(&id).cloned(), i.league.lcu.clone()));
    if let Some(d) = cached {
        return png(d);
    }
    let dev = app.read(|i| i.dev);
    let r = match lcu {
        Some((port, pw)) => {
            let Ok(http) = reqwest::Client::builder().danger_accept_invalid_certs(true).no_proxy().timeout(Duration::from_secs(4)).build() else { return empty(404) };
            http.get(format!("https://127.0.0.1:{port}/lol-game-data/assets/v1/champion-icons/{id}.png")).basic_auth("riot", Some(pw)).send().await
        }
        // Mode test sans client League : mêmes icônes, depuis CommunityDragon (copie publique des fichiers du jeu).
        None if dev => {
            let Ok(http) = reqwest::Client::builder().timeout(Duration::from_secs(6)).build() else { return empty(404) };
            http.get(format!("https://raw.communitydragon.org/latest/plugins/rcp-be-lol-game-data/global/default/v1/champion-icons/{id}.png")).send().await
        }
        None => return empty(404),
    };
    let Ok(r) = r.map_err(|_| ()).and_then(|r| if r.status() == 200 { Ok(r) } else { Err(()) }) else { return empty(404) };
    match r.bytes().await {
        Ok(b) if b.len() < 500_000 && b.starts_with(b"\x89PNG") => {
            let d = b.to_vec();
            app.update(|i| {
                if i.league.icons.len() < 300 {
                    i.league.icons.insert(id, d.clone());
                }
            });
            png(d)
        }
        _ => empty(404),
    }
}

async fn dpm_route(app: &Arc<App>, req: Request, port: u16) -> Response {
    let allowed = app.config.lock().unwrap().extension_ids.clone();
    let h = req.headers().clone();
    // Une extension Chrome peut appeler ces deux adresses sans permission spéciale :
    // l'appli autorise les origines chrome-extension:// (CORS), et seulement elles.
    let ext = is_extension(&h, port, &allowed);
    let mut r = if req.method() == Method::OPTIONS {
        empty(if ext { 204 } else { 403 })
    } else if !ext && !is_local(&h, port) {
        plain(403, "interdit")
    } else if req.uri().path() == "/api/dpm/ping" {
        // « L'appli est-elle lancée ? » : pour que l'extension affiche un état ou un lien de téléchargement.
        // Venant de l'extension, c'est aussi son signal de vie (voyant « Pont DPM connecté »).
        if ext {
            app.update(|i| i.dpm_ping());
        }
        json_resp(200, json!({ "app": "voice-overlay", "version": VERSION }))
    } else if req.method() != Method::POST {
        plain(405, "POST attendu")
    } else {
        match to_bytes(req.into_body(), 200_000).await.ok().and_then(|b| serde_json::from_slice::<Value>(&b).ok()) {
            Some(b) => {
                app.update(|i| i.dpm_update(&b));
                ok()
            }
            None => plain(400, "JSON invalide"),
        }
    };
    if ext {
        let hd = r.headers_mut();
        if let Some(o) = h.get(header::ORIGIN) {
            hd.insert(header::ACCESS_CONTROL_ALLOW_ORIGIN, o.clone());
        }
        hd.insert(header::ACCESS_CONTROL_ALLOW_METHODS, HeaderValue::from_static("GET, POST, OPTIONS"));
        hd.insert(header::ACCESS_CONTROL_ALLOW_HEADERS, HeaderValue::from_static("Content-Type"));
        hd.insert("Access-Control-Allow-Private-Network", HeaderValue::from_static("true"));
        hd.insert(header::VARY, HeaderValue::from_static("Origin"));
    }
    r
}

fn query(req: &Request, key: &str) -> Option<String> {
    req.uri().query()?.split('&').find_map(|kv| {
        let (k, v) = kv.split_once('=').unwrap_or((kv, ""));
        (k == key).then(|| decode_uri_component(&v.replace('+', " ")).unwrap_or_default())
    })
}

fn s(b: &Value, k: &str) -> String {
    match b.get(k) {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Null) | None => String::new(),
        Some(v) => v.to_string(),
    }
}

async fn api(app: &Arc<App>, path: &str, method: Method, req: Request) -> Response {
    let post = method == Method::POST;
    if !post {
        return match path {
            "/api/state" => {
                let (lang, profiles, forget, ingame) = app.read(|i| (i.lang.clone(), i.profiles.clone(), i.forget_after, i.ingame.clone()));
                let (client_id, has, port) = {
                    let c = app.config.lock().unwrap();
                    (c.client_id.clone(), c.has_credentials(), c.port)
                };
                let autostart = platform::CAN_AUTOSTART && tokio::task::spawn_blocking(platform::autostart).await.unwrap_or(false);
                json_resp(200, json!({
                    "app": APP_NAME, "version": VERSION, "lang": lang, "profiles": profiles, "forgetAfter": forget,
                    "defaults": settings::defaults(), "clientId": client_id, "hasConfig": has, "port": port,
                    "canAutostart": platform::CAN_AUTOSTART, "autostart": autostart, "isExe": true,
                    "dataDir": app.paths.dir.display().to_string(),
                    "ingame": { "enabled": ingame.enabled, "hotkey": ingame.hotkey, "settings": ingame.settings, "defaults": settings::ingame_defaults() },
                    // Ce que cette version sait faire (la page cache le reste).
                    "features": ["diagnostics", "update-install", "ingame"],
                }))
            }
            "/api/diagnostics" => {
                let text = diagnostics(app).await;
                ([(header::CONTENT_TYPE, "text/plain; charset=utf-8"), (header::CACHE_CONTROL, "no-cache")], text).into_response()
            }
            "/api/files" => {
                let dir = app.paths.fonts.clone();
                let fonts = tokio::task::spawn_blocking(move || list_fonts(&dir)).await.unwrap_or_default();
                json_resp(200, json!({
                    "builtinFonts": BUILTIN_FONTS.iter().map(|f| f.0).collect::<Vec<_>>(),
                    "fonts": fonts.iter().map(|f| json!({ "file": f, "family": font_family(f) })).collect::<Vec<_>>(),
                }))
            }
            _ => plain(404, "inconnu"),
        };
    }

    // Import d'une police : le fichier est envoyé tel quel.
    if path == "/api/upload" {
        if query(&req, "kind").as_deref() != Some("font") {
            return err(400, m("Type inconnu.", "Unknown type."));
        }
        let Some(name) = query(&req, "name").and_then(|n| safe_font_name(&n)) else {
            let list = FONT_EXT.join(", ");
            return err(400, m(format!("Format non accepté. Formats possibles : {list}"), format!("Unsupported format. Accepted: {list}")));
        };
        let Ok(data) = to_bytes(req.into_body(), FONT_MAX).await else {
            return err(400, m("Fichier trop gros.", "File too large."));
        };
        if data.is_empty() {
            return err(400, m("Fichier vide.", "Empty file."));
        }
        let _ = tokio::fs::create_dir_all(&app.paths.fonts).await;
        if let Err(e) = tokio::fs::write(app.paths.fonts.join(&name), &data).await {
            return plain(400, &e.to_string());
        }
        app.update(|i| {
            i.assets_version = now_ms();
            i.broadcast();
        });
        return json_resp(200, json!({ "ok": true, "file": name, "family": font_family(&name) }));
    }

    let body: Body = req.into_body();
    let b: Value = match to_bytes(body, 200_000).await {
        Ok(bytes) if bytes.is_empty() => json!({}),
        Ok(bytes) => match serde_json::from_slice(&bytes) {
            Ok(v) => v,
            Err(e) => return plain(400, &e.to_string()),
        },
        Err(_) => return plain(400, "trop gros"),
    };

    match path {
        "/api/settings" => {
            let id = s(&b, "profile");
            let found = app.update(|i| {
                if id == settings::INGAME {
                    i.ingame.settings = clean_settings(b.get("settings"), &i.ingame.settings);
                    i.broadcast();
                    return true;
                }
                let Some(p) = i.profiles.iter_mut().find(|p| p.id == id) else { return false };
                p.settings = clean_settings(b.get("settings"), &p.settings);
                i.broadcast();
                true
            });
            if !found {
                return err(404, m("Profil introuvable.", "Profile not found."));
            }
            app.save_store();
            ok()
        }
        // --- Panneau de test (--dev seulement) : vocal, lobby DPM et partie simulés ---
        "/api/dev" => {
            if !app.read(|i| i.dev) {
                return err(404, m("Panneau de test inactif (lance l'appli avec --dev).", "Test panel off (start the app with --dev)."));
            }
            app.update(|i| dev_action(i, &b));
            ok()
        }
        // --- Pont DPM : jeton de widget de l'extension DPM (vide = retirer) ---
        "/api/dpm-token" => {
            let raw = s(&b, "token");
            let token = if raw.trim().is_empty() {
                String::new()
            } else {
                match crate::dpm::clean_dpm_token(&raw) {
                    Some(t) => t,
                    None => return err(400, m("Ce n'est pas un jeton de widget : colle l'adresse d'un widget de l'extension DPM (elle contient /w/…), ou juste le jeton (43 caractères).", "That's not a widget token: paste the address of a DPM extension widget (it contains /w/…), or just the token (43 characters).")),
                }
            };
            crate::config::dpm_token_save(&app.paths, &token);
            app.update(|i| {
                i.dpm.server_token = token;
                i.dpm.server_status.clear();
                i.broadcast();
            });
            ok()
        }
        // --- Overlay en jeu : activer, raccourci, placer, remettre à sa place de départ ---
        "/api/ingame" => {
            let hotkey = match b.get("hotkey").and_then(Value::as_str) {
                Some(h) => match settings::clean_hotkey(h) {
                    Some(h) => Some(h),
                    None => return err(400, m("Raccourci non accepté : il faut Ctrl ou Alt avec une lettre ou un chiffre (ou une touche F1 à F12).", "Shortcut not accepted: use Ctrl or Alt with a letter or digit (or a key from F1 to F12).")),
                },
                None => None,
            };
            app.update(|i| {
                if let Some(on) = b.get("enabled").and_then(Value::as_bool) {
                    i.ingame.enabled = on;
                    if !on {
                        i.placing = false;
                    }
                }
                if let Some(h) = hotkey {
                    i.ingame.hotkey = h;
                }
                if let Some(p) = b.get("placing").and_then(Value::as_bool) {
                    i.placing = p && i.ingame.enabled;
                }
                if b.get("resetPosition").and_then(Value::as_bool) == Some(true) {
                    i.ingame.rect = None;
                    i.placing = false;
                }
                i.broadcast();
            });
            app.save_store();
            ok()
        }
        "/api/people-forget" => {
            let n = b.get("minutes").and_then(Value::as_f64).map(|f| f as i64).filter(|n| FORGET_CHOICES.contains(n)).unwrap_or(10);
            app.update(|i| {
                i.forget_after = n;
                i.prune_people();
                i.broadcast();
            });
            app.save_store();
            ok()
        }
        "/api/lang" => {
            let l = s(&b, "lang");
            app.update(|i| {
                i.lang = if l == "fr" || l == "en" { l } else { "auto".into() };
                i.broadcast();
            });
            app.save_store();
            ok()
        }
        // --- Profils : créer (copie d'un profil), renommer, supprimer ---
        "/api/profiles" => {
            let id = s(&b, "id");
            let action = s(&b, "action");
            let r = app.update(|i| -> Result<Value, (u16, M)> {
                if action == "create" {
                    if i.profiles.len() >= 20 {
                        return Err((400, m("20 profils maximum.", "20 profiles maximum.")));
                    }
                    let mut name = clean_name(&s(&b, "name"));
                    if name.is_empty() {
                        name = format!("Profil {}", i.profiles.len() + 1);
                    }
                    let base = i.profile(&id).map(|p| p.settings.clone()).unwrap_or_else(settings::defaults);
                    let np = Profile { id: i.new_profile_id(&name), name, settings: clean_settings(Some(&Value::Object(base)), &settings::defaults()) };
                    i.profiles.push(np.clone());
                    i.broadcast();
                    return Ok(json!({ "ok": true, "profile": np, "profiles": i.profiles }));
                }
                let Some(pos) = i.profiles.iter().position(|p| p.id == id) else { return Err((404, m("Profil introuvable.", "Profile not found."))) };
                match action.as_str() {
                    "rename" => {
                        let n = clean_name(&s(&b, "name"));
                        if !n.is_empty() {
                            i.profiles[pos].name = n;
                        }
                    }
                    "delete" => {
                        if i.profiles.len() == 1 {
                            return Err((400, m("Il faut garder au moins un profil.", "You need to keep at least one profile.")));
                        }
                        i.profiles.remove(pos);
                    }
                    _ => return Err((400, m("Action inconnue.", "Unknown action."))),
                }
                i.broadcast();
                Ok(json!({ "ok": true, "profiles": i.profiles }))
            });
            match r {
                Ok(v) => {
                    app.save_store();
                    json_resp(200, v)
                }
                Err((c, msg)) => err(c, msg),
            }
        }
        "/api/config" => {
            let id = s(&b, "clientId").trim().to_string();
            let mut secret = s(&b, "clientSecret").trim().to_string();
            {
                let c = app.config.lock().unwrap();
                if secret.is_empty() && id == c.client_id {
                    secret = c.client_secret.clone();
                }
            }
            if !((15..=22).contains(&id.len()) && id.bytes().all(|b| b.is_ascii_digit())) {
                return err(400, m("Le Client ID doit être une suite de chiffres.", "The Client ID must be digits only."));
            }
            if secret.chars().count() < 10 {
                return err(400, m("Le Client Secret a l'air incomplet.", "The Client Secret looks incomplete."));
            }
            // Copie de la config, verrou relâché, puis enregistrement (coffre + disque) hors des tâches async.
            let cfg = {
                let mut c = app.config.lock().unwrap();
                c.client_id = id;
                c.client_secret = secret;
                c.clone()
            };
            let a = app.clone();
            let _ = tokio::task::spawn_blocking(move || cfg.save(&a.paths)).await;
            credentials_changed(app);
            ok()
        }
        // --- Réglages par personne ---
        "/api/person" => {
            let id = s(&b, "id");
            let r = app.update(|i| {
                if !i.has_member(&id) {
                    return false;
                }
                let mut c = i.custom.get(&id).cloned().unwrap_or_default();
                if b.get("name").is_some() {
                    c.name = truncate(s(&b, "name").trim(), 40);
                }
                if let Some(h) = b.get("hidden") {
                    c.hidden = h.as_bool().unwrap_or(!h.is_null());
                }
                if b.get("role").is_some() {
                    c.role = settings::role_or_empty(b.get("role"));
                }
                if c.is_empty() {
                    i.custom.remove(&id);
                } else {
                    i.custom.insert(id.clone(), c);
                }
                i.last_seen.insert(id.clone(), now_ms());
                i.save_people_soon();
                i.broadcast();
                true
            });
            if r { ok() } else { err(404, m("Cette personne n'est plus dans le vocal.", "This person is no longer in the voice channel.")) }
        }
        "/api/order" => {
            let list: Vec<String> = b.get("order").and_then(Value::as_array).map(|a| a.iter().map(|v| s(&json!({ "x": v }), "x")).collect()).unwrap_or_default();
            app.update(|i| {
                // Les personnes absentes gardent leur place, derrière celles qui sont là.
                let present: Vec<String> = list.into_iter().filter(|id| i.has_member(id)).collect();
                let rest: Vec<String> = i.order.iter().filter(|id| !present.contains(id) && !i.has_member(id)).cloned().collect();
                i.order = present.into_iter().chain(rest).collect();
                i.save_people_soon();
                i.broadcast();
            });
            ok()
        }
        "/api/dpm-forget" => {
            let id = s(&b, "id");
            app.update(|i| i.dpm_forget(if id.is_empty() { None } else { Some(&id) }));
            ok()
        }
        "/api/people-reset" => {
            app.update(|i| {
                i.custom.clear();
                i.order.clear();
                i.last_seen.clear();
                i.save_people_soon();
                i.broadcast();
            });
            ok()
        }
        "/api/delete-file" => {
            let Some(name) = (s(&b, "kind") == "font").then(|| safe_font_name(&s(&b, "file"))).flatten() else {
                return err(400, m("Fichier inconnu.", "Unknown file."));
            };
            let _ = tokio::fs::remove_file(app.paths.fonts.join(name)).await;
            app.update(|i| {
                i.assets_version = now_ms();
                i.broadcast();
            });
            ok()
        }
        "/api/autostart" => {
            if !platform::CAN_AUTOSTART {
                return err(400, m("Disponible uniquement avec le .exe sous Windows.", "Only available with the Windows .exe."));
            }
            let on = b.get("enabled").and_then(Value::as_bool).unwrap_or(false);
            let now = tokio::task::spawn_blocking(move || {
                platform::set_autostart(on);
                platform::autostart()
            })
            .await
            .unwrap_or(false);
            json_resp(200, json!({ "ok": true, "autostart": now }))
        }
        "/api/update-install" => {
            if !app.read(|i| i.update.as_ref().is_some_and(|u| u.can_install)) {
                return err(400, m("Aucune mise à jour à installer.", "No update to install."));
            }
            tokio::spawn(crate::updater::install(app.clone()));
            ok()
        }
        "/api/show-settings" => {
            let port = app.config.lock().unwrap().port;
            platform::show_settings(&format!("http://localhost:{port}/settings"));
            ok()
        }
        "/api/retry" => {
            app.request_restart();
            ok()
        }
        "/api/open-data" => {
            platform::open_folder(&app.paths.dir);
            ok()
        }
        "/api/quit" => {
            log::info!("Fermeture demandée depuis la page de réglages.");
            let a = app.clone();
            tokio::spawn(async move {
                tokio::time::sleep(Duration::from_millis(300)).await;
                a.save_store();
                tokio::task::spawn_blocking(platform::exit_app);
            });
            ok()
        }
        _ => plain(404, "inconnu"),
    }
}

/// Rapport à copier pour signaler un souci : versions, états, détection League/DPM, fin du journal.
/// Pas de mot de passe, pas de jeton, pas de Client Secret.
async fn diagnostics(app: &Arc<App>) -> String {
    let (port, has_cfg, ext) = {
        let c = app.config.lock().unwrap();
        (c.port, c.has_credentials(), c.extension_ids.len())
    };
    let autostart = platform::CAN_AUTOSTART && tokio::task::spawn_blocking(platform::autostart).await.unwrap_or(false);
    let snap = app.read(|i| i.snapshot());
    let league_note = app.read(|i| i.league.note.clone());
    let mut sys = sysinfo::System::new();
    let pid = sysinfo::get_current_pid().ok();
    if let Some(pid) = pid {
        sys.refresh_processes(sysinfo::ProcessesToUpdate::Some(&[pid]), true);
    }
    let mem = pid.and_then(|p| sys.process(p)).map(|p| p.memory() / 1_048_576).unwrap_or(0);
    let home = std::env::var("USERPROFILE").or_else(|_| std::env::var("HOME")).unwrap_or_default();
    let hide_home = |s: String| if home.is_empty() { s } else { s.replace(&home, "~") };
    let msg_en = snap["statusMsg"]["en"].as_str().unwrap_or("").to_string();
    let mut out = vec![
        format!("Voice Overlay {VERSION} (Rust) - diagnostic du {}", chrono::Local::now().format("%Y-%m-%d %H:%M")),
        format!("Système : {} {}", sysinfo::System::long_os_version().unwrap_or_else(|| std::env::consts::OS.into()), std::env::consts::ARCH),
        format!("Langue : {} (système : {})", snap["lang"], sys_locale::get_locale().unwrap_or_default()),
        format!("Port : {port}   identifiants Discord : {}   lancement avec Windows : {autostart}", if has_cfg { "oui" } else { "non" }),
        format!("Dossier des données : {}", hide_home(app.paths.dir.display().to_string())),
        format!("Mémoire utilisée : {mem} Mo   pages ouvertes (overlay + réglages) : {}", app.tx.receiver_count()),
        String::new(),
        format!("Discord : {}  {msg_en}", snap["status"].as_str().unwrap_or("")),
        format!("Salon vocal : {}  ({} personne(s))", if snap["channel"].is_null() { "aucun" } else { "oui" }, snap["members"].as_array().map_or(0, Vec::len)),
        format!("League : {}  {league_note}", snap["league"]["status"].as_str().unwrap_or("")),
        format!("DPM : {}   extensions autorisées : officielle + {ext}", snap["dpm"]),
        format!("Serveur DPM : {}", crate::config::dpm_api(&app.paths)),
        format!("Profils : {}   mise à jour : {}", snap["profiles"].as_object().map_or(0, |o| o.len()), snap["update"]),
        String::new(),
        "--- Fin du journal ---".into(),
    ];
    out.extend(crate::util::recent_log().into_iter().map(hide_home));
    out.join("\n") + "\n"
}

/// Une personne simulée : identifiant stable tiré de son pseudo.
fn dev_id(name: &str) -> String {
    let h = name.bytes().fold(1_469_598_103_934_665_603u64, |h, b| (h ^ b as u64).wrapping_mul(1_099_511_628_211));
    (100_000_000_000_000_000u64 + h % 800_000_000_000_000_000).to_string()
}

/// Commandes du panneau de test. Le panneau garde le lobby et la partie de son côté et renvoie tout à chaque changement.
fn dev_action(i: &mut crate::state::Inner, b: &Value) {
    use crate::state::{Channel, Member};
    let st = |k: &str| b.get(k).and_then(Value::as_str).unwrap_or("").to_string();
    match st("action").as_str() {
        // Le salon vocal (vide = tu n'es dans aucun vocal)
        "channel" => {
            let name = st("name");
            if name.is_empty() {
                i.channel = None;
                for id in i.members.iter().map(|m| m.id.clone()).collect::<Vec<_>>() {
                    i.remove_member(&id);
                }
            } else {
                i.channel = Some(Channel { id: "dev".into(), name, guild_id: Some("dev".into()) });
            }
        }
        // Une personne : rejoint, quitte, parle, micro, son, devient « toi »
        "member" => {
            let name = st("name");
            if name.is_empty() {
                return;
            }
            let id = dev_id(&name);
            match st("op").as_str() {
                "join" => {
                    let n = id.bytes().map(|x| x as usize).sum::<usize>() % 6;
                    let is_new = !i.has_member(&id);
                    i.upsert_member(Member { id: id.clone(), name, avatar: format!("https://cdn.discordapp.com/embed/avatars/{n}.png"), deco: None, mute: false, deaf: false });
                    if is_new {
                        i.dpm_join(&id);
                        i.dpm_correlate();
                    }
                }
                "leave" => {
                    i.remove_member(&id);
                    i.speaking.remove(&id);
                }
                "speak" => {
                    if !i.speaking.remove(&id) {
                        i.speaking.insert(id);
                    }
                    i.broadcast_speaking();
                    return;
                }
                op @ ("mute" | "deaf") => {
                    if let Some(m) = i.members.iter_mut().find(|m| m.id == id) {
                        if op == "mute" {
                            m.mute = !m.mute;
                        } else {
                            m.deaf = !m.deaf;
                        }
                    }
                }
                "self" => i.self_id = Some(id),
                _ => return,
            }
        }
        // Le lobby DPM, comme l'envoie l'extension
        "lobby" => {
            if let Some(l) = b.get("lobby") {
                i.dpm_update(l);
            }
        }
        // La partie : état du client et joueurs de ton équipe (Riot ID, rôle, champion, mort jusqu'à)
        "league" => {
            i.league.status = match st("status").as_str() {
                "game" => "game",
                "on" => "on",
                _ => "off",
            };
            let mut roles = std::collections::HashMap::new();
            let mut champs = std::collections::HashMap::new();
            let mut riot_champs = std::collections::HashMap::new();
            for p in b.get("players").and_then(Value::as_array).into_iter().flatten() {
                let key = crate::dpm::riot_key(p["name"].as_str().unwrap_or(""), p["tag"].as_str().unwrap_or(""));
                let role = p["role"].as_str().unwrap_or("").to_string();
                let champ = p["champ"].as_i64().unwrap_or(0);
                let dead = p["deadUntil"].as_i64().unwrap_or(0);
                if !role.is_empty() {
                    roles.insert(key.clone(), role.clone());
                }
                if champ > 0 {
                    if !role.is_empty() {
                        champs.insert(role, (champ, dead));
                    }
                    riot_champs.insert(key, (champ, dead));
                }
            }
            i.league.riot_roles = roles;
            i.league.champs = champs;
            i.league.riot_champs = riot_champs;
        }
        // Repartir de zéro : vocal vide, plus de lobby ni de partie, liens oubliés
        "reset" => {
            for id in i.members.iter().map(|m| m.id.clone()).collect::<Vec<_>>() {
                i.remove_member(&id);
            }
            i.speaking.clear();
            i.dpm = Default::default();
            i.league.status = "off";
            i.league.riot_roles.clear();
            i.league.champs.clear();
            i.league.riot_champs.clear();
            i.custom.clear();
        }
        _ => return,
    }
    i.broadcast();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn font_names() {
        assert_eq!(safe_font_name("../../evil/My Font.TTF").as_deref(), Some("My Font.TTF"));
        assert_eq!(safe_font_name("C:\\x\\a.woff2").as_deref(), Some("a.woff2"));
        assert_eq!(safe_font_name("a.exe"), None);
        assert_eq!(safe_font_name(".ttf"), None);
        assert_eq!(safe_font_name("ça va.otf").as_deref(), Some("_a va.otf"));
    }

    #[test]
    fn uri_round_trip() {
        let n = "My Font (1).ttf";
        assert_eq!(decode_uri_component(&encode_uri_component(n)).unwrap(), n);
    }

    #[test]
    fn access_checks() {
        let mut h = HeaderMap::new();
        h.insert(header::HOST, "localhost:47474".parse().unwrap());
        assert!(is_local(&h, 47474));
        h.insert(header::ORIGIN, "http://evil.com".parse().unwrap());
        assert!(!is_local(&h, 47474));
        h.insert(header::ORIGIN, "chrome-extension://abcdefghijklmnopabcdefghijklmnop".parse().unwrap());
        assert!(!is_extension(&h, 47474, &[]), "liste vide : seule l'extension officielle passe");
        assert!(!is_extension(&h, 47474, &["pppppppppppppppppppppppppppppppp".into()]));
        assert!(is_extension(&h, 47474, &["abcdefghijklmnopabcdefghijklmnop".into()]), "extension ajoutée dans config.json");
        h.insert(header::ORIGIN, format!("chrome-extension://{OFFICIAL_EXTENSION_ID}").parse().unwrap());
        assert!(is_extension(&h, 47474, &[]), "extension officielle autorisée par défaut");
        assert!(is_extension(&h, 47474, &["pppppppppppppppppppppppppppppppp".into()]), "les ajouts ne la retirent pas");
        h.insert(header::HOST, "evil.com:47474".parse().unwrap());
        assert!(!host_ok(&h, 47474));
    }

    #[test]
    fn settings_page_cannot_be_framed() {
        let r = page_no_frame("settings.html");
        assert_eq!(r.headers()[header::X_FRAME_OPTIONS], "DENY");
        assert_eq!(r.headers()[header::CONTENT_SECURITY_POLICY], "frame-ancestors 'none'");
        let o = asset("overlay.html", "text/html; charset=utf-8");
        assert!(o.headers().get(header::X_FRAME_OPTIONS).is_none(), "OBS et l'aperçu affichent l'overlay dans un cadre");
    }

    #[test]
    fn css_lists_builtin_fonts() {
        let css = fonts_css(Path::new("/nonexistent"));
        assert!(css.contains("/webfonts/barlow-condensed-700.woff2"));
        assert!(css.contains("font-family:\"Bangers\";font-weight:100 900"));
    }
}

