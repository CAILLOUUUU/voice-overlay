//! Rôles League of Legends (lecture du client League ouvert sur ce PC).
//!
//! L'overlay lit, en local et sans rien envoyer à Riot, le salon de la partie et la sélection
//! des champions, puis relie chaque Riot ID à la personne du vocal Discord dont le pseudo ressemble.
//! API locale non officielle du client : si Riot la change, le choix manuel du rôle reste possible.

use crate::settings::RiotLink;
use crate::similarity::similarity;
use crate::state::{App, Inner};
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

#[derive(Clone, Debug, PartialEq)]
pub struct Player {
    pub puuid: String,
    pub name: String,
    pub tag: String,
    pub role: String,
}

/// Champion d'un joueur de ton équipe.
#[derive(Clone, Debug, PartialEq)]
pub struct Pick {
    pub puuid: String,
    pub name: String,
    pub tag: String,
    /// Poste donné par le jeu (vide en partie personnalisée)
    pub role: String,
    pub champ: i64,
    /// En partie : secondes avant la réapparition si le joueur est mort, sinon 0.
    pub respawn: f64,
}

/// « game_character_displayname_MonkeyKing » -> « monkeyking »
fn champ_alias(raw: &str) -> String {
    raw.rsplit('_').next().unwrap_or("").to_lowercase()
}

fn unknown_champ(raw: &str, name: &str) {
    static SEEN: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());
    let mut seen = SEEN.lock().unwrap_or_else(|e| e.into_inner());
    if !seen.iter().any(|x| x == raw) {
        log::info!("Partie : champion non reconnu « {name} » ({raw}), affiché sans image.");
        seen.push(raw.to_string());
    }
}

/// Ton équipe en partie, d'après l'API du jeu.
pub fn game_picks(list: &Value, me: &str, ids: &HashMap<String, i64>) -> Vec<Pick> {
    let Some(a) = list.as_array() else { return vec![] };
    let riot = |p: &Value| -> (String, String) {
        let full = first(p, &["riotId", "summonerName"]);
        match full.split_once('#') {
            Some((n, t)) => (n.to_string(), t.to_string()),
            None => (first(p, &["riotIdGameName", "summonerName"]).to_string(), s(p, "riotIdTagLine").to_string()),
        }
    };
    let me_l = me.to_lowercase();
    let my_team = a.iter().find(|p| {
        let (n, t) = riot(p);
        !me_l.is_empty() && (format!("{n}#{t}").to_lowercase() == me_l || n.to_lowercase() == me_l)
    });
    let Some(team) = my_team.map(|p| s(p, "team").to_string()) else { return vec![] };
    a.iter()
        .filter(|p| s(p, "team") == team)
        .filter_map(|p| {
            let (name, tag) = riot(p);
            if name.is_empty() {
                return None;
            }
            // Champion inconnu de la liste du client : on garde quand même le joueur (pour sa mort),
            // sans image, et on le note une fois dans le journal.
            let raw = s(p, "rawChampionName");
            let champ = match ids.get(&champ_alias(raw)) {
                Some(c) => *c,
                None => {
                    unknown_champ(raw, s(p, "championName"));
                    0
                }
            };
            let dead = p.get("isDead").and_then(Value::as_bool).unwrap_or(false);
            let respawn = if dead { p.get("respawnTimer").and_then(Value::as_f64).unwrap_or(0.0).clamp(0.0, 600.0) } else { 0.0 };
            Some(Pick { puuid: String::new(), name, tag, role: to_role(s(p, "position")).into(), champ, respawn })
        })
        .collect()
}

/// Ton équipe pendant la sélection des champions (champion verrouillé, sinon survolé).
pub fn select_picks(session: &Value) -> Vec<Pick> {
    let Some(a) = session.get("myTeam").and_then(Value::as_array) else { return vec![] };
    a.iter()
        .filter_map(|p| {
            let id = |k: &str| p.get(k).and_then(Value::as_i64).filter(|x| *x > 0);
            let champ = id("championId").or_else(|| id("championPickIntent"))?;
            Some(Pick {
                puuid: s(p, "puuid").into(),
                name: s(p, "gameName").into(),
                tag: s(p, "tagLine").into(),
                role: to_role(s(p, "assignedPosition")).into(),
                champ,
                respawn: 0.0,
            })
        })
        .collect()
}

pub fn to_role(v: &str) -> &'static str {
    let k: String = v.to_lowercase().chars().filter(char::is_ascii_lowercase).collect();
    match k.as_str() {
        "top" | "toplane" => "top",
        "jungle" | "jungler" | "jgl" | "jg" => "jungle",
        "mid" | "middle" | "midlane" => "mid",
        "adc" | "bottom" | "bot" | "carry" | "marksman" => "adc",
        "support" | "utility" | "supp" | "sup" => "support",
        _ => "",
    }
}

fn s<'a>(v: &'a Value, k: &str) -> &'a str {
    v.get(k).and_then(Value::as_str).unwrap_or("")
}
fn first<'a>(v: &'a Value, keys: &[&str]) -> &'a str {
    keys.iter().map(|k| s(v, k)).find(|x| !x.is_empty()).unwrap_or("")
}

/// Parcourt une réponse du client et récupère les joueurs qui ont un rôle, quel que soit le format exact.
pub fn collect_players(node: &Value, out: &mut Vec<Player>, depth: usize) {
    if depth > 8 {
        return;
    }
    match node {
        Value::Array(a) => a.iter().for_each(|x| collect_players(x, out, depth + 1)),
        Value::Object(o) => {
            let role = to_role(first(node, &["assignedPosition", "position", "selectedPosition", "firstPositionPreference", "teamPosition"]));
            let riot = first(node, &["riotId", "riotIdGameName", "gameName", "summonerName"]).trim();
            let puuid = s(node, "puuid");
            if (!puuid.is_empty() || !riot.is_empty()) && !role.is_empty() {
                let (name, tag) = match riot.split_once('#') {
                    Some((n, t)) => (n.to_string(), t.split('#').next().unwrap_or("").to_string()),
                    None => (riot.to_string(), first(node, &["riotIdTagLine", "tagLine"]).to_string()),
                };
                out.push(Player { puuid: puuid.into(), name, tag, role: role.into() });
            }
            for v in o.values() {
                if v.is_object() || v.is_array() {
                    collect_players(v, out, depth + 1);
                }
            }
        }
        _ => {}
    }
}

/// Meilleures ressemblances d'abord ; une personne et un joueur ne servent qu'une fois.
pub fn match_roles(i: &Inner, players: &[Player]) -> HashMap<String, String> {
    let mut pairs: Vec<(String, usize, f64)> = vec![];
    for m in &i.members {
        let mut names = vec![m.name.clone()];
        if let Some(c) = i.custom.get(&m.id) {
            if !c.name.is_empty() {
                names.push(c.name.clone());
            }
        }
        for (pi, p) in players.iter().enumerate() {
            let score = names.iter().map(|n| similarity(n, &p.name)).fold(0.0, f64::max);
            if score >= 0.75 {
                pairs.push((m.id.clone(), pi, score));
            }
        }
    }
    pairs.sort_by(|a, b| b.2.total_cmp(&a.2));
    let mut found = HashMap::new();
    let mut used = HashSet::new();
    for (id, pi, _) in pairs {
        if found.contains_key(&id) || used.contains(&pi) {
            continue;
        }
        found.insert(id, players[pi].role.clone());
        used.insert(pi);
    }
    found
}

struct Lock {
    port: u16,
    password: String,
}

/// Où chercher le « lockfile » du client League.
/// Tout son travail est bloquant (fichiers, liste des processus) : il tourne dans `spawn_blocking`.
#[derive(Default)]
struct Finder {
    from_process: Option<PathBuf>,
    /// Port et mot de passe lus directement dans la ligne de commande du client.
    from_args: Option<(u16, String)>,
    checked_at: Option<Instant>,
    sys: sysinfo::System,
    /// Dernier diagnostic écrit dans le journal (pour ne l'écrire qu'une fois par changement).
    last_note: String,
    recent_notes: Vec<String>,
}

impl Finder {
    fn dirs(&mut self) -> Vec<PathBuf> {
        let mut dirs = vec![];
        if let Some(d) = &self.from_process {
            dirs.push(d.clone());
        }
        if let Ok(yaml) = std::fs::read_to_string(r"C:\ProgramData\Riot Games\Metadata\league_of_legends.live\league_of_legends.live.product_settings.yaml") {
            for line in yaml.lines() {
                if let Some(rest) = line.trim().strip_prefix("product_install_full_path:") {
                    dirs.push(PathBuf::from(rest.trim().trim_matches('"')));
                }
            }
        }
        for d in "CDEFG".chars() {
            dirs.push(PathBuf::from(format!(r"{d}:\Riot Games\League of Legends")));
        }
        dirs
    }

    /// Dossier trouvé à partir du client League lancé (marche même s'il est installé ailleurs).
    fn refresh_from_process(&mut self) {
        if self.checked_at.is_some_and(|t| t.elapsed() < Duration::from_secs(30)) {
            return;
        }
        self.checked_at = Some(Instant::now());
        self.sys.refresh_processes_specifics(
            sysinfo::ProcessesToUpdate::All,
            true,
            sysinfo::ProcessRefreshKind::nothing().with_exe(sysinfo::UpdateKind::Always).with_cmd(sysinfo::UpdateKind::Always),
        );
        let proc = self.sys.processes().values().find(|p| p.name().to_string_lossy().eq_ignore_ascii_case("LeagueClientUx.exe"));
        self.from_process = proc.and_then(|p| p.exe()).and_then(|e| e.parent()).map(PathBuf::from);
        self.from_args = proc.and_then(|p| {
            let args: Vec<String> = p.cmd().iter().map(|a| a.to_string_lossy().into_owned()).collect();
            parse_client_args(&args)
        });
        let note = match proc {
            None => "Client League : processus LeagueClientUx introuvable.".to_string(),
            Some(_) => format!(
                "Client League : processus trouvé (dossier {}, ligne de commande {}).",
                self.from_process.as_ref().map(|d| d.display().to_string()).unwrap_or_else(|| "illisible".into()),
                if self.from_args.is_some() { "lue" } else { "illisible" }
            ),
        };
        self.note(note);
    }

    /// Note dans le journal, sans répéter les messages récents : un client qui démarre fait alterner
    /// « lockfile trouvé » et « ne répond pas » toutes les 5 s pendant des minutes.
    fn note(&mut self, n: String) {
        if n != self.last_note {
            if !self.recent_notes.contains(&n) {
                log::info!("{n}");
            }
            self.recent_notes.push(n.clone());
            if self.recent_notes.len() > 4 {
                self.recent_notes.remove(0);
            }
            self.last_note = n;
        }
    }

    fn lockfile(&mut self) -> Option<Lock> {
        for pass in 0..2 {
            for dir in self.dirs() {
                let Ok(txt) = std::fs::read_to_string(dir.join("lockfile")) else { continue };
                let parts: Vec<&str> = txt.trim().split(':').collect();
                if parts.len() >= 4 {
                    if let Ok(port) = parts[2].parse() {
                        self.note(format!("Client League : lockfile trouvé dans {}.", dir.display()));
                        return Some(Lock { port, password: parts[3].to_string() });
                    }
                }
            }
            if pass == 0 {
                self.refresh_from_process();
            }
        }
        // Pas de lockfile lisible : le port et le mot de passe sont aussi dans la ligne de commande du client.
        if let Some((port, password)) = self.from_args.clone() {
            self.note("Client League : connexion via la ligne de commande du client.".into());
            return Some(Lock { port, password });
        }
        None
    }
}

/// `--app-port=1234` et `--remoting-auth-token=xxx` dans la ligne de commande de LeagueClientUx.
fn parse_client_args(args: &[String]) -> Option<(u16, String)> {
    let get = |k: &str| args.iter().find_map(|a| a.trim_matches('"').strip_prefix(k).map(String::from));
    let port = get("--app-port=")?.parse().ok()?;
    let token = get("--remoting-auth-token=")?;
    (!token.is_empty()).then_some((port, token))
}

/// Requête locale vers le client League (certificat auto-signé de Riot, uniquement sur 127.0.0.1).
async fn local_get(http: &reqwest::Client, port: u16, path: &str, auth: Option<&str>) -> Option<Value> {
    let mut req = http.get(format!("https://127.0.0.1:{port}{path}")).header("Accept", "application/json");
    if let Some(pw) = auth {
        req = req.basic_auth("riot", Some(pw));
    }
    let r = req.send().await.ok()?;
    if r.status() != 200 {
        return None;
    }
    let body = crate::dpm::read_capped(r, 2_000_000).await?;
    serde_json::from_slice(&body).ok()
}

struct Reader {
    http: reqwest::Client,
    finder: Finder,
    names: HashMap<String, (String, String)>, // puuid -> (nom, tag)
    /// Champions : nom interne en minuscules (« monkeyking ») -> id, lu une fois dans le client.
    ids: HashMap<String, i64>,
}

/// Ce qu'une lecture du client et du jeu a trouvé.
struct Read {
    status: &'static str,
    me: Option<RiotLink>,
    players: Vec<Player>,
    picks: Vec<Pick>,
    lcu: Option<(u16, String)>,
}

impl Reader {
    /// Cherche le lockfile hors de la boucle async : lectures de fichiers et liste des processus bloquent.
    async fn lockfile(&mut self) -> Option<Lock> {
        let mut finder = std::mem::take(&mut self.finder);
        match tokio::task::spawn_blocking(move || {
            let lock = finder.lockfile();
            (finder, lock)
        })
        .await
        {
            Ok((finder, lock)) => {
                self.finder = finder;
                lock
            }
            // Tâche interrompue : on repart d'un Finder neuf (il se reconstruit tout seul).
            Err(e) => {
                log::warn!("Client League : recherche du lockfile interrompue ({e}).");
                None
            }
        }
    }

    /// Riot ID d'un puuid, demandé au client. Seules les réponses avec un nom sont gardées en cache :
    /// un échec (client occupé, délai dépassé) sera redemandé à la lecture suivante.
    async fn name_of(&mut self, port: u16, pw: Option<&str>, puuid: &str) -> (String, String) {
        if let Some(n) = self.names.get(puuid) {
            return n.clone();
        }
        let path = format!("/lol-summoner/v2/summoners/puuid/{}", puuid.replace(|c: char| !c.is_ascii_alphanumeric() && c != '-', ""));
        let Some(v) = local_get(&self.http, port, &path, pw).await else { return Default::default() };
        let n = (first(&v, &["gameName", "displayName"]).to_string(), s(&v, "tagLine").to_string());
        if !n.0.is_empty() {
            if self.names.len() > 500 {
                self.names.clear();
            }
            self.names.insert(puuid.to_string(), n.clone());
        }
        n
    }

    /// Table des champions (nom interne -> id), demandée une seule fois au client.
    async fn load_ids(&mut self, lock: &Lock) {
        if !self.ids.is_empty() {
            return;
        }
        let Some(Value::Array(a)) = local_get(&self.http, lock.port, "/lol-game-data/assets/v1/champion-summary.json", Some(&lock.password)).await else { return };
        self.ids = a.iter().filter_map(|c| Some((s(c, "alias").to_lowercase(), c.get("id")?.as_i64().filter(|x| *x > 0)?))).collect();
    }

    async fn read(&mut self, app: &App) -> Read {
        let mut players = vec![];
        let mut me = None;
        // 1. En partie : l'API du jeu donne les 10 joueurs avec leur rôle et leur champion.
        if let Some(live) = local_get(&self.http, 2999, "/liveclientdata/playerlist", None).await {
            if live.as_array().is_some_and(|a| !a.is_empty()) {
                collect_players(&live, &mut players, 0);
                let lock = self.lockfile().await;
                if let Some(l) = &lock {
                    self.load_ids(l).await;
                }
                let me_name = local_get(&self.http, 2999, "/liveclientdata/activeplayername", None).await;
                let picks = game_picks(&live, me_name.as_ref().and_then(Value::as_str).unwrap_or(""), &self.ids);
                return Read { status: "game", me: None, players: dedupe(players), picks, lcu: lock.map(|l| (l.port, l.password)) };
            }
        }
        // 2. Dans le client : salon de la partie, puis sélection des champions.
        let Some(lock) = self.lockfile().await else { return Read { status: "off", me: None, players: vec![], picks: vec![], lcu: None } };
        let pw = Some(lock.password.as_str());
        let (lobby, session) = tokio::join!(
            local_get(&self.http, lock.port, "/lol-lobby/v2/lobby", pw),
            local_get(&self.http, lock.port, "/lol-champ-select/v1/session", pw),
        );
        // Hors salon, /lol-lobby répond 404 : on demande donc aussi ton compte, qui répond dès que le client est ouvert.
        // Ton propre Riot ID te relie aussi directement à ton compte Discord.
        let summoner = local_get(&self.http, lock.port, "/lol-summoner/v1/current-summoner", pw).await;
        let status = if lobby.is_some() || session.is_some() || summoner.is_some() { "on" } else { "off" };
        if status == "off" {
            self.finder.note(format!("Client League : le client ne répond pas sur le port {}.", lock.port));
        }
        if let Some(v) = summoner.filter(|_| app.read(|i| i.league.me.is_none())) {
            let name = s(&v, "gameName");
            if !name.is_empty() {
                me = Some(RiotLink { name: name.into(), tag: s(&v, "tagLine").into() });
            }
        }
        for v in [&lobby, &session].into_iter().flatten() {
            collect_players(v, &mut players, 0);
        }
        // Noms manquants : on les demande au client à partir du puuid.
        for p in players.iter_mut().filter(|p| p.name.is_empty() && !p.puuid.is_empty()) {
            (p.name, p.tag) = self.name_of(lock.port, pw, &p.puuid).await;
        }
        let mut picks = session.as_ref().map(select_picks).unwrap_or_default();
        // Sans poste donné par le jeu (partie perso), il faut le Riot ID pour retrouver le poste dans le lobby DPM.
        for p in picks.iter_mut().filter(|p| p.name.is_empty() && !p.puuid.is_empty()) {
            (p.name, p.tag) = self.name_of(lock.port, pw, &p.puuid).await;
        }
        if std::env::var_os("VO_DEBUG").is_some() {
            log::debug!("League : {players:?} {picks:?}");
        }
        Read { status, me, players: dedupe(players), picks, lcu: Some((lock.port, lock.password)) }
    }
}

/// Un même joueur peut apparaître deux fois (salon + sélection) : on garde la dernière info.
fn dedupe(players: Vec<Player>) -> Vec<Player> {
    let mut out: Vec<Player> = vec![];
    for p in players.into_iter().filter(|p| !p.name.is_empty()) {
        let key = if p.puuid.is_empty() { p.name.to_lowercase() } else { p.puuid.clone() };
        let same = |x: &Player| (if x.puuid.is_empty() { x.name.to_lowercase() } else { x.puuid.clone() }) == key;
        match out.iter_mut().find(|x| same(x)) {
            Some(x) => *x = p,
            None => out.push(p),
        }
    }
    out
}

/// Une lecture à la fois : la suivante part 3 s après la fin de la précédente (jamais de chevauchement).
pub async fn run(app: Arc<App>) {
    let http = match reqwest::Client::builder().danger_accept_invalid_certs(true).timeout(Duration::from_millis(2500)).no_proxy().build() {
        Ok(h) => h,
        Err(e) => {
            // Sans client HTTP, pas de lecture du client League : le reste de l'appli continue.
            log::error!("Client League : impossible de créer le client HTTP ({e}), rôles League désactivés.");
            return;
        }
    };
    let mut reader = Reader {
        http,
        finder: Finder::default(),
        names: HashMap::new(),
        ids: HashMap::new(),
    };
    let mut last_unclaimed = String::new();
    loop {
        let Read { status, me, players, picks, lcu } = reader.read(&app).await;
        let note = reader.finder.last_note.clone();
        let unclaimed = app.update(|i| {
            i.league.note = note;
            let status_changed = i.league.status != status;
            i.league.status = status;
            if me.is_some() {
                i.league.me = me;
            }
            if status == "on" {
                i.link_self_from_league();
            }
            let roles = match_roles(i, &players);
            let changed = roles != i.league.roles;
            // Hors partie et hors salon, on garde les derniers rôles connus (le temps de rejoindre la game).
            if !players.is_empty() {
                i.league.roles = roles;
            }
            i.league.lcu = lcu;
            // Champions de ton équipe, par rôle (poste donné par le jeu, sinon par le lobby DPM en partie perso)
            // et par Riot ID (pour suivre les échanges de rôles).
            let mut champs = HashMap::new();
            let mut riot_champs = HashMap::new();
            let now = crate::util::now_ms();
            for p in &picks {
                let key = (!p.name.is_empty()).then(|| crate::dpm::riot_key(&p.name, &p.tag));
                let role = if p.role.is_empty() { i.dpm_lane_of(&p.name, &p.tag) } else { p.role.clone() };
                // Heure de réapparition, arrondie à la seconde et stable d'une lecture à l'autre.
                let back = if p.respawn > 0.0 { (now + (p.respawn * 1000.0) as i64) / 1000 * 1000 } else { 0 };
                let old = key.as_ref().and_then(|k| i.league.riot_champs.get(k)).or_else(|| i.league.champs.get(&role)).copied();
                let back = match old {
                    Some(o) if o.0 == p.champ && o.1 > 0 && back > 0 && (o.1 - back).abs() <= 2000 => o.1,
                    _ => back,
                };
                if !role.is_empty() {
                    champs.insert(role, (p.champ, back));
                }
                if let Some(k) = key {
                    riot_champs.insert(k, (p.champ, back));
                }
            }
            let riot_roles: HashMap<String, String> = if !players.is_empty() {
                players.iter().filter(|p| !p.name.is_empty() && !p.role.is_empty()).map(|p| (crate::dpm::riot_key(&p.name, &p.tag), p.role.clone())).collect()
            } else if status == "off" {
                HashMap::new()
            } else {
                i.league.riot_roles.clone()
            };
            let champs_changed = champs != i.league.champs || riot_champs != i.league.riot_champs || riot_roles != i.league.riot_roles;
            i.league.champs = champs;
            i.league.riot_champs = riot_champs;
            i.league.riot_roles = riot_roles;
            if (!players.is_empty() && changed) || status_changed || champs_changed {
                i.broadcast();
            }
            i.unclaimed_picks()
        });
        // Journal : un joueur de ton équipe que personne du vocal n'a pu reconnaître (Riot ID différent ?).
        let unclaimed = unclaimed.join(", ");
        if unclaimed != last_unclaimed {
            if !unclaimed.is_empty() {
                log::info!("Partie : joueur(s) de ton équipe reliés à personne du vocal : {unclaimed}");
            }
            last_unclaimed = unclaimed;
        }
        tokio::time::sleep(Duration::from_secs(3)).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::tests::{inner, member};
    use serde_json::json;

    #[test]
    fn picks_from_game_and_select() {
        let ids: HashMap<String, i64> = [("monkeyking".to_string(), 62), ("ahri".to_string(), 103), ("zed".to_string(), 238)].into();
        let live = json!([
            { "riotId": "Caillou#EUW", "team": "ORDER", "position": "", "rawChampionName": "game_character_displayname_MonkeyKing", "isDead": false, "respawnTimer": 0.0 },
            { "riotId": "Bally#777", "team": "ORDER", "position": "MIDDLE", "rawChampionName": "game_character_displayname_Ahri", "isDead": true, "respawnTimer": 12.5 },
            { "riotId": "Ennemi#EUW", "team": "CHAOS", "position": "MIDDLE", "rawChampionName": "game_character_displayname_Zed" },
            { "riotId": "Nouveau#EUW", "team": "ORDER", "position": "", "rawChampionName": "game_character_displayname_Inconnu", "isDead": true, "respawnTimer": 8.0 }
        ]);
        let p = game_picks(&live, "Caillou#EUW", &ids);
        assert_eq!(p.len(), 3, "seulement ton équipe");
        assert_eq!((p[2].champ, p[2].respawn), (0, 8.0), "champion inconnu : gardé pour sa mort");
        assert_eq!(p[0].respawn, 0.0);
        assert_eq!((p[0].champ, p[0].role.as_str(), p[0].name.as_str()), (62, "", "Caillou"));
        assert_eq!((p[1].champ, p[1].role.as_str(), p[1].tag.as_str()), (103, "mid", "777"));
        assert_eq!(p[1].respawn, 12.5, "mort : réapparition dans 12,5 s");
        assert!(game_picks(&live, "", &ids).is_empty());
        let sel = json!({ "myTeam": [
            { "puuid": "a", "assignedPosition": "jungle", "championId": 0, "championPickIntent": 64 },
            { "puuid": "b", "assignedPosition": "utility", "championId": 412, "championPickIntent": 0 },
            { "puuid": "c", "assignedPosition": "top", "championId": 0, "championPickIntent": 0 }
        ] });
        let p = select_picks(&sel);
        assert_eq!(p.iter().map(|x| (x.role.as_str(), x.champ)).collect::<Vec<_>>(), vec![("jungle", 64), ("support", 412)]);
    }

    #[test]
    fn collects_from_nested_formats() {
        let v = json!({
            "localMember": { "gameName": "Caillou", "tagLine": "EUW", "firstPositionPreference": "MIDDLE", "puuid": "p1" },
            "members": [ { "riotId": "Bally#777", "assignedPosition": "utility" }, { "summonerName": "NoRole" } ]
        });
        let mut out = vec![];
        collect_players(&v, &mut out, 0);
        assert!(out.contains(&Player { puuid: "p1".into(), name: "Caillou".into(), tag: "EUW".into(), role: "mid".into() }));
        assert!(out.contains(&Player { puuid: "".into(), name: "Bally".into(), tag: "777".into(), role: "support".into() }));
        assert_eq!(out.len(), 2);
    }

    #[test]
    fn matches_each_player_once() {
        let mut i = inner();
        i.upsert_member(member("30001", "Cailloux"));
        i.upsert_member(member("30002", "Caillou"));
        let players = vec![Player { puuid: "".into(), name: "Caillou".into(), tag: "".into(), role: "top".into() }];
        let roles = match_roles(&i, &players);
        assert_eq!(roles.len(), 1);
        assert_eq!(roles["30002"], "top", "le plus ressemblant gagne");
    }

    #[test]
    fn reads_port_and_token_from_command_line() {
        let a: Vec<String> = ["C:\\Riot\\LeagueClientUx.exe", "\"--remoting-auth-token=abc123\"", "--app-port=51234"].iter().map(|s| s.to_string()).collect();
        assert_eq!(parse_client_args(&a), Some((51234, "abc123".into())));
        assert_eq!(parse_client_args(&a[..2]), None);
    }

    #[test]
    fn dedupe_keeps_last() {
        let p = |r: &str| Player { puuid: "x".into(), name: "A".into(), tag: "".into(), role: r.into() };
        assert_eq!(dedupe(vec![p("top"), p("mid")]), vec![p("mid")]);
    }
}
