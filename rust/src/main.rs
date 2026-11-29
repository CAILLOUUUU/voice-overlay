//! VOICE OVERLAY - CAILLOU FEAT CLAUDE
//! Suit automatiquement ton salon vocal Discord et affiche qui est dedans dans une source navigateur OBS.
//!
//!   voice-overlay            -> mode normal (Discord desktop doit être ouvert), ouvre les réglages
//!   voice-overlay --silent   -> sans ouvrir les réglages (lancement avec Windows)
//!   voice-overlay --demo     -> faux membres (sans Discord)
//!   voice-overlay --dev      -> panneau de test /dev : vocal, lobby DPM et partie simulés à la main
//!                               (sans Discord ni League ; dossier de données « dev » à part, port 47475)
//!   voice-overlay --port=N   -> autre port que 47474 (ou VO_PORT=N)

// Pas de fenêtre console pour le .exe de production.
#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

mod assets;
mod config;
mod discord;
mod dpm;
#[cfg(any(windows, target_os = "macos"))]
mod gui;
mod league;
mod platform;
mod server;
mod settings;
mod similarity;
mod state;
mod updater;
mod util;

use config::{Config, Paths};
use state::{App, Inner, APP_NAME, VERSION};
use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

struct Args {
    demo: bool,
    dev: bool,
    silent: bool,
    open: bool,
    port: Option<u16>,
    /// Lancé par une mise à jour : l'ancienne version libère le port dans un instant.
    after_update: bool,
}

fn args() -> Args {
    let a: Vec<String> = std::env::args().skip(1).collect();
    let has = |f: &str| a.iter().any(|x| x == f);
    let port = a
        .iter()
        .find_map(|x| x.strip_prefix("--port=").map(String::from))
        .or_else(|| std::env::var("VO_PORT").ok())
        .and_then(|p| p.parse().ok())
        .filter(|p: &u16| *p > 0);
    let dev = has("--dev");
    let port = port.or(dev.then_some(47475));
    Args { demo: has("--demo") || dev, dev, silent: has("--silent"), open: has("--open"), port, after_update: has("--after-update") }
}

fn ui_is_fr(lang: &str) -> bool {
    match lang {
        "fr" => true,
        "en" => false,
        _ => sys_locale::get_locale().unwrap_or_default().to_lowercase().starts_with("fr"),
    }
}

/// Tâche de fond qui doit durer toute la vie de l'appli. Si elle plante, on le note bien visiblement
/// dans le journal (le message et la pile d'appels y sont déjà, via le crochet de plantage) et on la
/// relance après une pause qui s'allonge (5 s, 10 s… 1 min). Si elle s'arrête d'elle-même, c'est voulu.
fn supervise<F, Fut>(rt: &tokio::runtime::Runtime, name: &'static str, make: F)
where
    F: Fn() -> Fut + Send + 'static,
    Fut: Future<Output = ()> + Send + 'static,
{
    rt.spawn(async move {
        let mut pause = 5;
        loop {
            match tokio::spawn(make()).await {
                Ok(()) => {
                    log::info!("Tâche « {name} » terminée.");
                    return;
                }
                Err(e) if e.is_panic() => log::error!("!!! Tâche « {name} » plantée : relance dans {pause} s."),
                Err(e) => {
                    log::error!("!!! Tâche « {name} » annulée ({e}).");
                    return;
                }
            }
            tokio::time::sleep(Duration::from_secs(pause)).await;
            pause = (pause * 2).min(60);
        }
    });
}

// ---------- Mode démo ----------
async fn run_demo(app: Arc<App>) {
    let names = ["CAILLOU", "Zed main", "Jungle Diff", "mid or feed", "Support Gap", "ADC Enjoyer", "Toplaner"];
    let add = |i: &mut Inner, n: usize| {
        let id = (100_000_000_000_000_000u64 + n as u64 * 4_194_304 * 7).to_string();
        i.upsert_member(state::Member {
            id: id.clone(),
            name: names[n % names.len()].into(),
            avatar: format!("https://cdn.discordapp.com/embed/avatars/{}.png", n % 6),
            deco: None,
            mute: false,
            deaf: false,
        });
        id
    };
    app.update(|i| {
        i.channel = Some(state::Channel { id: "1".into(), name: "Inhouse #12 — Équipe Bleue".into(), guild_id: Some("1".into()) });
        let ids: Vec<String> = (0..5).map(|n| add(i, n)).collect();
        i.self_id = Some(ids[0].clone());
        i.broadcast();
    });
    log::info!("Mode démo : faux membres actifs.");
    // Petit générateur pseudo-aléatoire : pas besoin d'une bibliothèque pour une démo.
    let mut seed = util::now_ms() as u64 | 1;
    let mut rnd = move || {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        (seed % 10_000) as f64 / 10_000.0
    };
    let mut next = 5;
    let mut tick = 0u32;
    loop {
        tokio::time::sleep(Duration::from_millis(500)).await;
        tick += 1;
        let rolls: Vec<f64> = (0..10).map(|_| rnd()).collect();
        let r = rnd();
        let pick = rnd();
        app.update(|i| {
            let ids: Vec<String> = i.members.iter().map(|m| m.id.clone()).collect();
            for (k, id) in ids.iter().enumerate() {
                if rolls[k % rolls.len()] < 0.25 && !i.speaking.remove(id) {
                    i.speaking.insert(id.clone());
                }
            }
            i.broadcast_speaking();
            if !tick.is_multiple_of(8) {
                return;
            }
            if r < 0.35 && ids.len() > 3 {
                let id = &ids[1 + (pick * (ids.len() - 1) as f64) as usize];
                i.remove_member(id);
                i.prune_people();
            } else if r < 0.7 && ids.len() < 7 {
                add(i, next);
                next += 1;
            } else if let Some(m) = i.members.get_mut((pick * ids.len() as f64) as usize) {
                m.mute = !m.mute;
            }
            i.broadcast();
        });
    }
}

fn main() {
    let args = args();
    let paths = if args.dev { Paths::dev() } else { Paths::pick() };
    // Développement (cargo run) : journal dans la console ; .exe de production : dans un fichier.
    util::init_log(if cfg!(debug_assertions) { None } else { Some(paths.log.clone()) });
    let config = Config::load(&paths, args.port);
    let port = config.port;
    let loaded = settings::load(util::read_json(&paths.settings));
    let mut inner = Inner::new(loaded, args.demo);
    inner.dev = args.dev;
    let lang = inner.lang.clone();
    let app = App::new(inner, config, paths);
    if !args.dev {
        platform::refresh_autostart();
    }
    let base = format!("http://localhost:{port}");

    let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build().expect("tokio");
    // Mise à jour à l'essai déjà ratée : l'ancienne version a été remise et relancée.
    if !updater::startup() {
        return;
    }
    // Une seule instance : on demande à l'appli déjà lancée d'ouvrir sa fenêtre ; sinon, navigateur.
    let show_existing = || {
        if args.silent {
            return;
        }
        let shown = rt.block_on(async {
            reqwest::Client::new()
                .post(format!("http://127.0.0.1:{port}/api/show-settings"))
                .header("Host", format!("localhost:{port}"))
                .timeout(Duration::from_secs(3))
                .send()
                .await
                .is_ok_and(|r| r.status().is_success())
        });
        if !shown {
            platform::open_url(&format!("{base}/settings"));
        }
    };
    // Windows : un mutex nommé dit si l'overlay tourne déjà, sans dépendre du port.
    // Juste après une mise à jour, l'ancienne version le tient encore un instant : on ne le regarde pas.
    let other = if args.after_update { None } else { platform::other_instance_running() };
    if other == Some(true) {
        log::info!("L'overlay tourne déjà : ouverture de ses réglages.");
        show_existing();
        return;
    }
    let listener = match rt.block_on(async {
        // Après une mise à jour, l'ancienne version se ferme : on attend qu'elle libère le port.
        let tries = if args.after_update { 40 } else { 1 };
        let mut last = None;
        for _ in 0..tries {
            match tokio::net::TcpListener::bind(("127.0.0.1", port)).await {
                Ok(l) => return Ok(l),
                Err(e) => last = Some(e),
            }
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
        Err(last.unwrap())
    }) {
        Ok(l) => l,
        Err(e) => {
            // Nouvelle version à l'essai qui ne peut pas ouvrir son port : on remet l'ancienne.
            if updater::rollback(&format!("port {port} impossible à ouvrir ({e})")) {
                return;
            }
            let in_use = e.kind() == std::io::ErrorKind::AddrInUse;
            if in_use && other.is_none() {
                // Sans mutex pour trancher (autres systèmes, ou juste après une mise à jour) :
                // le port pris veut sûrement dire que l'overlay tourne déjà.
                log::error!("Le port {port} est déjà utilisé : l'overlay tourne déjà.");
                show_existing();
                return;
            }
            // Port pris par un autre programme, ou autre erreur : on le dit, même au lancement avec
            // Windows (une seule fois, l'appli s'arrête ensuite).
            let (fr, en) = if in_use {
                (
                    format!("Le port {port} est déjà utilisé par un autre programme : Voice Overlay ne peut pas démarrer.\n\nFerme ce programme, ou choisis un autre port (--port=N)."),
                    format!("Port {port} is already used by another program: Voice Overlay can't start.\n\nClose that program, or pick another port (--port=N)."),
                )
            } else {
                (
                    format!("Voice Overlay ne peut pas démarrer : port {port} impossible à ouvrir ({e})."),
                    format!("Voice Overlay can't start: could not open port {port} ({e})."),
                )
            };
            log::error!("{fr}");
            platform::error_box(ui_is_fr(&lang), &fr, &en);
            std::process::exit(1);
        }
    };
    log::info!("=== {APP_NAME} {VERSION} ===");
    log::info!("Réglages : {base}/settings");
    log::info!("Overlay  : {base}/   (à mettre dans une source navigateur OBS)");

    let a = app.clone();
    rt.spawn(async move {
        // Le serveur ne peut pas être relancé (le port est pris par lui) : son arrêt est grave.
        if let Err(e) = axum::serve(listener, server::router(a)).await {
            log::error!("!!! Serveur arrêté : {e}");
        }
    });
    // Tâches de fond : relancées si elles plantent.
    macro_rules! keep {
        ($name:literal, $f:expr) => {{
            let a = app.clone();
            supervise(&rt, $name, move || $f(a.clone()));
        }};
    }
    keep!("envoi de l'état", App::broadcaster);
    keep!("enregistrement", App::people_saver);
    keep!("nettoyage", App::pruner);
    // Mode test : ni mise à jour, ni serveur DPM (tout est simulé depuis /dev).
    if !args.dev {
        keep!("mises à jour", updater::check_loop);
        let dpm_token = config::dpm_token_load(&app.paths);
        app.update(|i| i.dpm.server_token = dpm_token);
        keep!("serveur DPM", dpm::server_loop);
    }
    if args.after_update {
        log::info!("Mise à jour terminée : version {VERSION}.");
    }
    if args.dev {
        log::info!("Mode test : panneau sur {base}/dev");
    } else if args.demo {
        keep!("démo", run_demo);
    } else {
        keep!("Discord", discord::run);
        if cfg!(windows) || std::env::var_os("VO_LEAGUE").is_some() {
            keep!("League", league::run);
        }
    }
    let show = args.open || (!args.silent && !cfg!(debug_assertions));
    // Mode test : la fenêtre de l'appli ouvre directement le panneau de test.
    let settings_url = if args.dev { format!("{base}/dev") } else { format!("{base}/settings") };

    // Windows et macOS : fenêtre des réglages + icône près de l'horloge (sur le fil principal).
    #[cfg(any(windows, target_os = "macos"))]
    {
        let with_tray = cfg!(windows) || std::env::var_os("VO_TRAY").is_some();
        let _rt = rt; // le moteur asynchrone reste en vie pendant toute l'interface
        // Mise à jour à l'essai : confirmée une fois l'interface lancée et quelques secondes sans plantage.
        updater::confirm_when_healthy(gui::started);
        gui::run(app, settings_url, port, ui_is_fr(&lang), show, with_tray);
    }
    #[cfg(not(any(windows, target_os = "macos")))]
    {
        updater::confirm_when_healthy(|| true);
        if show {
            platform::open_url(&settings_url);
        }
        let a = app.clone();
        rt.block_on(async move {
            let _ = tokio::signal::ctrl_c().await;
            a.save_store();
            std::process::exit(0);
        });
    }
}
