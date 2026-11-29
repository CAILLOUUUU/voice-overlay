//! État partagé de l'appli et envoi des mises à jour aux pages (SSE).

use crate::config::{Config, Paths};
use crate::settings::{self, Custom, Profile, RiotLink, ROLES};
use crate::util::{now_ms, write_json_atomic, M};
use serde::Serialize;
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use tokio::sync::{broadcast, Notify};

pub const VERSION: &str = env!("CARGO_PKG_VERSION");
pub const APP_NAME: &str = "VOICE OVERLAY - CAILLOU FEAT CLAUDE";
pub const REPO: &str = "CAILLOUUUU/voice-overlay";

#[derive(Clone, Debug, Serialize)]
pub struct Member {
    pub id: String,
    pub name: String,
    pub avatar: String,
    pub deco: Option<String>,
    pub mute: bool,
    pub deaf: bool,
}

#[derive(Clone, Debug, Serialize)]
pub struct Channel {
    pub id: String,
    pub name: String,
    #[serde(rename = "guildId")]
    pub guild_id: Option<String>,
}

#[derive(Clone, Debug, Serialize)]
pub struct Update {
    pub version: String,
    pub url: String,
    /// La page peut proposer « Installer » (sinon seulement le lien de téléchargement).
    #[serde(rename = "canInstall")]
    pub can_install: bool,
}

#[derive(Default)]
pub struct League {
    /// off (client fermé) | on (client ouvert) | game (en partie)
    pub status: &'static str,
    /// id Discord -> rôle trouvé automatiquement
    pub roles: HashMap<String, String>,
    /// Ton propre Riot ID, lu dans le client League.
    pub me: Option<RiotLink>,
    /// Dernier diagnostic de détection (pour « Copier le diagnostic »).
    pub note: String,
    /// Ton équipe, pendant la sélection des champions ou la partie : rôle -> (id du champion,
    /// heure de réapparition en ms si le joueur est mort, sinon 0).
    pub champs: HashMap<String, (i64, i64)>,
    /// Rôles lus dans le client League (salon, sélection, partie) : Riot ID -> rôle. Reflète les échanges de rôles.
    pub riot_roles: HashMap<String, String>,
    /// Champions de ton équipe : Riot ID -> (id du champion, heure de réapparition).
    pub riot_champs: HashMap<String, (i64, i64)>,
    /// Port et mot de passe du client League (pour lui demander les icônes des champions).
    pub lcu: Option<(u16, String)>,
    /// Icônes des champions déjà récupérées : id -> image PNG.
    pub icons: HashMap<i64, Vec<u8>>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct DpmPlayer {
    pub key: String,
    pub name: String,
    pub tag: String,
    pub side: String,
    pub lane: String,
    pub in_voice: bool,
}

#[derive(Clone, Debug)]
pub struct Lobby {
    pub match_id: String,
    pub state: String,
    pub players: Vec<DpmPlayer>,
    pub you_side: String,
    pub at: i64,
}

#[derive(Default)]
pub struct Dpm {
    /// id Discord -> Riot ID
    pub links: HashMap<String, RiotLink>,
    pub lobby: Option<Lobby>,
    /// pastilles passées au vert pendant ce lobby : (clé Riot, instant)
    pub greens: Vec<(String, i64)>,
    /// arrivées dans le vocal pendant ce lobby : (id Discord, instant)
    pub joins: Vec<(String, i64)>,
    pub last_extension: i64,
    /// dernier signal « je suis là » de l'extension (toutes les minutes, même sans page DPM ouverte)
    pub last_ping: i64,
    /// état « extension connectée » déjà envoyé aux pages
    pub ext_shown: bool,
    /// Jeton de widget de l'extension DPM de Marso (lecture du lobby sur son serveur)
    pub server_token: String,
    /// "" (pas encore de réponse), "ok", "noLobby", "badToken", "offline"
    pub server_status: String,
    /// liens oubliés à la main : « idDiscord|riotKey », pas recréés de toute la session
    pub blocked: HashSet<String>,
}

pub struct Inner {
    pub status: &'static str,
    pub status_msg: Option<M>,
    pub user: Option<String>,
    pub channel: Option<Channel>,
    pub self_id: Option<String>,
    /// dans l'ordre d'arrivée
    pub members: Vec<Member>,
    pub speaking: HashSet<String>,
    pub custom: HashMap<String, Custom>,
    pub order: Vec<String>,
    pub last_seen: HashMap<String, i64>,
    pub lang: String,
    pub profiles: Vec<Profile>,
    pub forget_after: i64,
    pub update: Option<Update>,
    pub update_asset: Option<crate::updater::Asset>,
    /// downloading | restarting | error (+ message)
    pub update_status: Option<(&'static str, Option<M>)>,
    pub assets_version: i64,
    pub league: League,
    pub dpm: Dpm,
    pub ingame: settings::Ingame,
    /// L'overlay en jeu est affiché pour être déplacé (raccourci ou bouton des réglages).
    pub placing: bool,
    /// Le raccourci a pu être réservé auprès de Windows (sinon un autre programme l'utilise).
    pub hotkey_ok: bool,
    /// Lancé avec --dev : panneau de test /dev actif.
    pub dev: bool,
    // Drapeaux remis à zéro par App::update
    dirty: bool,
    speaking_dirty: bool,
    people_dirty: bool,
    /// Dernière fois que de simples rafraîchissements de `last_seen` ont été envoyés au disque.
    last_seen_saved: i64,
}

/// Les personnes encore là voient leur `last_seen` remis à jour toutes les 20 s ; on ne l'écrit
/// sur le disque qu'au plus toutes les 5 minutes (il est aussi écrit à la fermeture de l'appli).
const LAST_SEEN_SAVE_MS: i64 = 5 * 60_000;

impl Inner {
    pub fn new(loaded: settings::Loaded, demo: bool) -> Self {
        Inner {
            status: if demo { "demo" } else { "starting" },
            status_msg: None,
            user: None,
            channel: None,
            self_id: None,
            members: vec![],
            speaking: HashSet::new(),
            custom: loaded.custom,
            order: loaded.order,
            last_seen: loaded.last_seen,
            lang: loaded.lang,
            profiles: loaded.profiles,
            forget_after: loaded.forget_after,
            update: None,
            update_asset: None,
            update_status: None,
            assets_version: now_ms(),
            league: League { status: "off", ..Default::default() },
            dpm: Dpm { links: loaded.links, ..Default::default() },
            ingame: loaded.ingame,
            placing: false,
            hotkey_ok: true,
            dev: false,
            dirty: false,
            speaking_dirty: false,
            people_dirty: false,
            last_seen_saved: now_ms(),
        }
    }

    /// Les pages recevront l'état complet.
    pub fn broadcast(&mut self) {
        self.dirty = true;
    }
    /// Seulement « qui parle » a changé.
    pub fn broadcast_speaking(&mut self) {
        self.speaking_dirty = true;
    }
    /// Renommages, ordre ou liens à réécrire sur le disque (regroupé, au plus une fois par seconde).
    pub fn save_people_soon(&mut self) {
        self.people_dirty = true;
    }

    pub fn member(&self, id: &str) -> Option<&Member> {
        self.members.iter().find(|m| m.id == id)
    }
    pub fn has_member(&self, id: &str) -> bool {
        self.member(id).is_some()
    }
    pub fn upsert_member(&mut self, m: Member) {
        match self.members.iter_mut().find(|x| x.id == m.id) {
            Some(x) => *x = m,
            None => self.members.push(m),
        }
    }
    pub fn remove_member(&mut self, id: &str) {
        self.members.retain(|m| m.id != id);
        self.speaking.remove(id);
    }

    pub fn profile(&self, id: &str) -> Option<&Profile> {
        self.profiles.iter().find(|p| p.id == id)
    }
    pub fn new_profile_id(&self, name: &str) -> String {
        let base = settings::profile_id_base(name);
        let mut id = base.clone();
        let mut i = 2;
        while self.profile(&id).is_some() || id == settings::INGAME {
            id = format!("{base}-{i}");
            i += 1;
        }
        id
    }

    pub fn set_status(&mut self, status: &'static str, msg: Option<M>) {
        if self.status == status && self.status_msg == msg {
            return;
        }
        if let Some(m) = &msg {
            log::info!("{}", m.fr);
        }
        self.status = status;
        self.status_msg = msg;
        self.broadcast();
    }

    pub fn reset_channel(&mut self) {
        self.channel = None;
        self.members.clear();
        self.speaking.clear();
    }

    /// Rôle : celui choisi à la main, sinon DPM, sinon celui trouvé dans le client League.
    /// Riot ID connu pour cette personne (lien DPM ou client League), en clé « nom#tag ».
    fn riot_of(&self, id: &str) -> Option<String> {
        self.dpm.links.get(id).map(|l| crate::dpm::riot_key(&l.name, &l.tag))
    }

    pub fn auto_role(&self, id: &str) -> String {
        // 1. Le client League, pour quelqu'un dont on connaît le Riot ID : c'est l'état réel du salon
        //    et de la partie, échanges de rôles compris.
        if let Some(r) = self.riot_of(id).and_then(|k| self.league.riot_roles.get(&k)).filter(|r| !r.is_empty()) {
            return r.clone();
        }
        // 2. Le lobby DPM, puis 3. la ressemblance des pseudos avec le client League.
        let d = self.dpm_role(id);
        if !d.is_empty() {
            return d;
        }
        self.league.roles.get(id).cloned().unwrap_or_default()
    }
    /// Champion joué au rôle de cette personne dans ton équipe (sélection des champions ou partie).
    pub fn champ_of(&self, id: &str) -> Option<(i64, i64)> {
        self.direct_champ(id).or_else(|| self.leftover_champ(id))
    }

    /// Champion trouvé par le Riot ID de la personne, sinon par son rôle.
    fn direct_champ(&self, id: &str) -> Option<(i64, i64)> {
        // Riot ID connu : son propre champion, quel que soit le rôle affiché.
        if let Some(c) = self.riot_of(id).and_then(|k| self.league.riot_champs.get(&k)) {
            return Some(*c);
        }
        let role = self.role_of(id);
        if role.is_empty() || !self.maybe_my_team(id) {
            return None;
        }
        self.league.champs.get(&role).copied()
    }

    /// Pas d'info contraire : la personne peut être dans ton équipe (d'après le côté DPM).
    fn maybe_my_team(&self, id: &str) -> bool {
        let side = self.dpm_side(id);
        let mine = self.dpm.lobby.as_ref().map(|l| l.you_side.as_str()).unwrap_or("");
        side.is_empty() || mine.is_empty() || side == mine
    }

    /// Par élimination : un seul joueur de ton équipe en partie n'est relié à personne du vocal
    /// (Riot ID différent entre DPM et le jeu, par exemple après un changement de pseudo),
    /// et une seule personne du vocal n'a pas encore de champion : c'est forcément elle.
    fn leftover_champ(&self, id: &str) -> Option<(i64, i64)> {
        let claimed: Vec<String> = self.members.iter().filter_map(|m| self.riot_of(&m.id)).collect();
        let mut free = self.league.riot_champs.iter().filter(|(k, _)| !claimed.contains(k));
        let (Some((_, c)), None) = (free.next(), free.next()) else { return None };
        let mut left = self.members.iter().filter(|m| self.maybe_my_team(&m.id) && self.direct_champ(&m.id).is_none());
        match (left.next(), left.next()) {
            (Some(m), None) if m.id == id => Some(*c),
            _ => None,
        }
    }

    /// Joueurs de ton équipe en partie qu'aucune personne du vocal ne réclame (pour le journal).
    pub fn unclaimed_picks(&self) -> Vec<String> {
        let claimed: Vec<String> = self.members.iter().filter_map(|m| self.riot_of(&m.id)).collect();
        let mut v: Vec<String> = self.league.riot_champs.keys().filter(|k| !claimed.contains(k)).cloned().collect();
        v.sort();
        v
    }

    pub fn role_of(&self, id: &str) -> String {
        match self.custom.get(id) {
            Some(c) if !c.role.is_empty() => c.role.clone(),
            _ => self.auto_role(id),
        }
    }

    /// D'abord les rôles (Top → Support), puis les autres selon l'ordre personnalisé.
    pub fn ordered_members(&self) -> Vec<&Member> {
        let pos: HashMap<&str, usize> = self.order.iter().enumerate().map(|(i, id)| (id.as_str(), i)).collect();
        let mut v: Vec<(i64, &Member)> = self
            .members
            .iter()
            .enumerate()
            .map(|(i, m)| {
                let r = ROLES.iter().position(|x| *x == self.role_of(&m.id));
                let k = match (r, pos.get(m.id.as_str())) {
                    (Some(r), _) => r as i64 - 100,
                    (None, Some(p)) => *p as i64,
                    (None, None) => 1_000_000 + i as i64,
                };
                (k, m)
            })
            .collect();
        v.sort_by_key(|x| x.0); // tri stable, comme en JS
        v.into_iter().map(|x| x.1).collect()
    }

    pub fn snapshot(&self) -> Value {
        let members: Vec<Value> = self
            .ordered_members()
            .into_iter()
            .map(|m| {
                let c = self.custom.get(&m.id).cloned().unwrap_or_default();
                json!({
                    "id": m.id, "name": if c.name.is_empty() { &m.name } else { &c.name },
                    "avatar": m.avatar, "deco": m.deco, "mute": m.mute, "deaf": m.deaf,
                    "realName": m.name, "hidden": c.hidden, "speaking": self.speaking.contains(&m.id),
                    "role": self.role_of(&m.id), "manualRole": c.role, "autoRole": self.auto_role(&m.id),
                    "champ": self.champ_of(&m.id).map(|c| c.0),
                    "deadUntil": self.champ_of(&m.id).map(|c| c.1).filter(|t| *t > 0),
                    "riot": self.dpm.links.get(&m.id), "side": self.dpm_side(&m.id),
                })
            })
            .collect();
        json!({
            "status": self.status,
            "statusMsg": self.status_msg,
            "user": self.user,
            "version": VERSION,
            "update": self.update,
            "updateStatus": self.update_status.as_ref().map(|(s, e)| json!({ "state": s, "error": e })),
            "lang": self.lang,
            "profiles": self.profiles.iter().map(|p| (p.id.clone(), Value::Object(p.settings.clone())))
                .chain(std::iter::once((settings::INGAME.to_string(), Value::Object(self.ingame.settings.clone()))))
                .collect::<serde_json::Map<_, _>>(),
            "ingame": { "enabled": self.ingame.enabled, "placing": self.placing, "hotkey": self.ingame.hotkey, "hotkeyOk": self.hotkey_ok },
            "defaultProfile": self.profiles[0].id,
            "assetsVersion": self.assets_version,
            "channel": self.channel,
            "selfId": self.self_id,
            "members": members,
            "league": { "status": self.league.status },
            "dpm": self.dpm_status(),
        })
    }

    pub fn speaking_json(&self) -> String {
        let ids: Vec<&String> = self.members.iter().map(|m| &m.id).filter(|id| self.speaking.contains(*id)).collect();
        json!({ "speaking": ids }).to_string()
    }

    /// Oublie les réglages des personnes parties depuis plus de « forgetAfter » minutes.
    /// Une coupure de Discord (chez toi ou chez quelqu'un du vocal) ne fait donc pas tout perdre.
    pub fn prune_people(&mut self) {
        let now = now_ms();
        let tracked: HashSet<String> = self.custom.keys().cloned().chain(self.order.iter().cloned()).collect();
        // `changed` : entrées ajoutées ou retirées (à écrire) ; `refreshed` : heures remises à jour seulement.
        let mut changed = false;
        let mut refreshed = false;
        for id in &tracked {
            if !self.last_seen.contains_key(id) {
                self.last_seen.insert(id.clone(), now);
                changed = true;
            } else if self.has_member(id) {
                self.last_seen.insert(id.clone(), now);
                refreshed = true;
            }
        }
        let n = self.last_seen.len();
        self.last_seen.retain(|id, _| tracked.contains(id));
        changed |= self.last_seen.len() != n;
        // Pendant une coupure avec Discord, on ne sait pas qui est là : on n'efface rien.
        let live = self.status == "connected" || self.status == "demo";
        if live && self.forget_after >= 0 {
            changed |= self.forget_gone(&tracked, now);
        }
        if changed || (refreshed && now - self.last_seen_saved >= LAST_SEEN_SAVE_MS) {
            self.last_seen_saved = now;
            self.save_people_soon();
        }
    }

    /// Efface les personnes parties depuis trop longtemps. `true` si quelque chose a été effacé.
    fn forget_gone(&mut self, tracked: &HashSet<String>, now: i64) -> bool {
        let before = (self.custom.len(), self.last_seen.len(), self.order.len());
        let limit = self.forget_after * 60_000;
        for id in tracked {
            if self.has_member(id) || now - self.last_seen.get(id).copied().unwrap_or(now) < limit {
                continue;
            }
            self.custom.remove(id);
            self.last_seen.remove(id);
        }
        let keep: Vec<String> = self
            .order
            .iter()
            .filter(|id| self.custom.contains_key(*id) || self.has_member(id) || self.last_seen.contains_key(*id))
            .cloned()
            .collect();
        self.order = keep;
        before != (self.custom.len(), self.last_seen.len(), self.order.len())
    }

    /// Contenu de settings.json.
    pub fn store_json(&self) -> Value {
        json!({
            "lang": self.lang,
            "profiles": self.profiles,
            "people": {
                "forgetAfter": self.forget_after,
                "custom": self.custom,
                "order": self.order,
                "lastSeen": self.last_seen,
                "links": self.dpm.links,
            },
            "ingame": self.ingame,
        })
    }
}

/// Message envoyé aux pages ouvertes.
#[derive(Clone, Debug)]
pub enum Push {
    Full(Arc<String>),
    Speaking(Arc<String>),
}

pub struct App {
    inner: Mutex<Inner>,
    pub config: Mutex<Config>,
    pub paths: Paths,
    pub tx: broadcast::Sender<Push>,
    full_wanted: Notify,
    full_pending: AtomicBool,
    /// « Réessayer » ou nouveaux identifiants : la connexion Discord repart tout de suite.
    pub restart: Notify,
    pub restart_requested: AtomicBool,
    /// Une seule écriture de settings.json à la fois (pages de réglages et enregistrement groupé).
    save_lock: Mutex<()>,
}

impl App {
    pub fn new(inner: Inner, config: Config, paths: Paths) -> Arc<Self> {
        let (tx, _) = broadcast::channel(64);
        Arc::new(App {
            inner: Mutex::new(inner),
            config: Mutex::new(config),
            paths,
            tx,
            full_wanted: Notify::new(),
            full_pending: AtomicBool::new(false),
            restart: Notify::new(),
            restart_requested: AtomicBool::new(false),
            save_lock: Mutex::new(()),
        })
    }

    fn lock(&self) -> MutexGuard<'_, Inner> {
        // Une panique ailleurs ne doit pas bloquer toute l'appli.
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Lecture seule.
    pub fn read<R>(&self, f: impl FnOnce(&Inner) -> R) -> R {
        f(&self.lock())
    }

    /// Modification, puis envoi aux pages si besoin.
    pub fn update<R>(&self, f: impl FnOnce(&mut Inner) -> R) -> R {
        let (r, full, speaking) = {
            let mut g = self.lock();
            let r = f(&mut g);
            let full = std::mem::take(&mut g.dirty);
            let sp = std::mem::take(&mut g.speaking_dirty);
            let speaking = (sp && !full).then(|| g.speaking_json());
            (r, full, speaking)
        };
        if full {
            self.full_pending.store(true, Ordering::SeqCst);
            self.full_wanted.notify_one();
        } else if let Some(s) = speaking {
            if !self.full_pending.load(Ordering::SeqCst) {
                let _ = self.tx.send(Push::Speaking(Arc::new(s)));
            }
        }
        r
    }

    pub fn snapshot_string(&self) -> String {
        self.read(|i| i.snapshot().to_string())
    }

    /// Plusieurs changements rapprochés ne donnent qu'un seul envoi de l'état complet.
    pub async fn broadcaster(self: Arc<Self>) {
        loop {
            self.full_wanted.notified().await;
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            self.full_pending.store(false, Ordering::SeqCst);
            let s = self.snapshot_string();
            let _ = self.tx.send(Push::Full(Arc::new(s)));
        }
    }

    pub fn save_store(&self) {
        // Le contenu est lu sous le verrou d'écriture : la dernière écriture contient toujours l'état le plus récent.
        let _w = self.save_lock.lock().unwrap_or_else(|e| e.into_inner());
        let v = {
            let mut g = self.lock();
            g.people_dirty = false;
            g.store_json()
        };
        if let Err(e) = write_json_atomic(&self.paths.settings, &v) {
            log::error!("Impossible d'enregistrer settings.json : {e}");
        }
    }

    /// Écrit settings.json quand les données par personne ont changé (au plus une fois par seconde).
    pub async fn people_saver(self: Arc<Self>) {
        loop {
            tokio::time::sleep(std::time::Duration::from_secs(1)).await;
            if !self.lock().people_dirty {
                continue;
            }
            let a = self.clone();
            let _ = tokio::task::spawn_blocking(move || a.save_store()).await;
        }
    }

    /// Toutes les 20 s, oublie les personnes parties depuis longtemps.
    pub async fn pruner(self: Arc<Self>) {
        loop {
            tokio::time::sleep(std::time::Duration::from_secs(20)).await;
            self.update(|i| {
                let n = i.custom.len() + i.order.len();
                i.prune_people();
                // L'extension s'est tue depuis un moment : le voyant passe au gris.
                let ext = i.dpm_extension_connected();
                if i.custom.len() + i.order.len() != n || ext != i.dpm.ext_shown {
                    i.dpm.ext_shown = ext;
                    i.broadcast();
                }
            });
        }
    }

    pub fn request_restart(&self) {
        self.restart_requested.store(true, Ordering::SeqCst);
        // Pas de « permis » gardé en réserve : sinon la connexion suivante s'arrêterait aussitôt.
        self.restart.notify_waiters();
    }

    /// Attend `ms`, mais repart tout de suite si on demande une nouvelle connexion.
    pub async fn pause(&self, ms: u64) {
        if self.restart_requested.load(Ordering::SeqCst) {
            return;
        }
        tokio::select! {
            _ = tokio::time::sleep(std::time::Duration::from_millis(ms)) => {}
            _ = self.restart.notified() => {}
        }
    }
}

#[cfg(test)]
pub mod tests {
    use super::*;

    pub fn member(id: &str, name: &str) -> Member {
        Member { id: id.into(), name: name.into(), avatar: String::new(), deco: None, mute: false, deaf: false }
    }

    pub fn inner() -> Inner {
        let mut i = Inner::new(settings::load(None), true);
        i.status = "connected";
        i
    }

    #[test]
    fn order_roles_first_then_custom_order() {
        let mut i = inner();
        for (id, n) in [("10001", "a"), ("10002", "b"), ("10003", "c"), ("10004", "d")] {
            i.upsert_member(member(id, n));
        }
        i.order = vec!["10003".into(), "10001".into()];
        i.custom.insert("10004".into(), Custom { role: "mid".into(), ..Default::default() });
        let ids: Vec<&str> = i.ordered_members().iter().map(|m| m.id.as_str()).collect();
        assert_eq!(ids, ["10004", "10003", "10001", "10002"]);
    }

    #[test]
    fn prune_forgets_after_delay_only_when_live() {
        let mut i = inner();
        i.forget_after = 2;
        i.custom.insert("10001".into(), Custom { name: "Bob".into(), ..Default::default() });
        i.last_seen.insert("10001".into(), now_ms() - 3 * 60_000);
        i.status = "no-discord";
        i.prune_people();
        assert!(i.custom.contains_key("10001"), "pas d'oubli pendant une coupure");
        i.status = "connected";
        i.prune_people();
        assert!(!i.custom.contains_key("10001"));
    }

    #[test]
    fn prune_saves_only_real_changes() {
        let mut i = inner();
        i.upsert_member(member("10001", "Bob"));
        i.custom.insert("10001".into(), Custom { name: "B".into(), ..Default::default() });
        i.prune_people();
        assert!(std::mem::take(&mut i.people_dirty), "nouvelle entrée lastSeen : à écrire");
        i.prune_people();
        assert!(!i.people_dirty, "simple rafraîchissement : pas d'écriture toutes les 20 s");
        i.last_seen_saved -= LAST_SEEN_SAVE_MS;
        i.prune_people();
        assert!(std::mem::take(&mut i.people_dirty), "rafraîchissement écrit de temps en temps");
        i.remove_member("10001");
        i.prune_people();
        assert!(!i.people_dirty, "personne partie, rien d'effacé : rien à écrire");
    }

    #[test]
    fn snapshot_shape() {
        let mut i = inner();
        i.upsert_member(member("10001", "Real"));
        i.custom.insert("10001".into(), Custom { name: "Shown".into(), ..Default::default() });
        let s = i.snapshot();
        assert_eq!(s["members"][0]["name"], "Shown");
        assert_eq!(s["members"][0]["realName"], "Real");
        assert_eq!(s["defaultProfile"], "principal");
        assert!(s["profiles"]["principal"]["size"].is_number());
        assert_eq!(s["dpm"]["links"], 0);
    }
}
