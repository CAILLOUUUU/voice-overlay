//! Pont DPM (inhouse.dpm.lol).
//!
//! L'extension Chrome « Voice Overlay – pont DPM » envoie le lobby tel que ta page DPM le reçoit :
//! pour chaque joueur, son Riot ID, son équipe, son rôle et « dans le vocal : oui/non ».
//! DPM ne donne pas les comptes Discord : on les retrouve en associant chaque arrivée dans le vocal
//! Discord à la pastille qui passe au vert au même moment. Chaque lien trouvé est gardé pour toujours.

use crate::settings::RiotLink;
use crate::similarity::similarity;
use crate::state::{DpmPlayer, Inner, Lobby};
use crate::util::{now_ms, truncate};
use serde_json::{json, Value};
use std::collections::HashSet;

pub const LOBBY_MAX_AGE: i64 = 3 * 3600 * 1000;
const WINDOW: i64 = 20_000;
const CLOSE: i64 = 1_500;
/// Nombre maximal de pastilles vertes / d'arrivées gardées pour un lobby (le reste est trop ancien).
const MAX_EVENTS: usize = 40;

/// Ajoute un événement en remplaçant l'ancien du même joueur, et garde la liste bornée :
/// les envois répétés d'un même lobby ne font pas grossir la mémoire.
fn push_event(list: &mut Vec<(String, i64)>, key: &str, at: i64) {
    list.retain(|(k, _)| k != key);
    list.push((key.to_string(), at));
    if list.len() > MAX_EVENTS {
        let extra = list.len() - MAX_EVENTS;
        list.drain(..extra);
    }
}

pub fn block_key(id: &str, key: &str) -> String {
    format!("{id}|{key}")
}
pub fn riot_key(name: &str, tag: &str) -> String {
    format!("{}#{}", name.to_lowercase(), tag.to_lowercase())
}
fn link_key(l: &RiotLink) -> String {
    riot_key(&l.name, &l.tag)
}

fn lane(v: &str) -> &'static str {
    match v.to_lowercase().as_str() {
        "top" => "top",
        "jungle" => "jungle",
        "mid" | "middle" => "mid",
        "adc" | "bottom" | "bot" => "adc",
        "support" | "utility" => "support",
        _ => "",
    }
}

fn str_of<'a>(v: &'a Value, k: &str) -> &'a str {
    v.get(k).and_then(Value::as_str).unwrap_or("")
}

impl Inner {
    fn live_lobby(&self) -> Option<&Lobby> {
        self.dpm.lobby.as_ref().filter(|l| now_ms() - l.at < LOBBY_MAX_AGE)
    }

    fn dpm_player_of(&self, id: &str) -> Option<&DpmPlayer> {
        let l = self.dpm.links.get(id)?;
        let key = link_key(l);
        self.live_lobby()?.players.iter().find(|p| p.key == key)
    }
    pub fn dpm_role(&self, id: &str) -> String {
        self.dpm_player_of(id).map(|p| p.lane.clone()).unwrap_or_default()
    }
    /// Poste d'un Riot ID dans le lobby DPM (pour les parties personnalisées, où le jeu ne le donne pas).
    pub fn dpm_lane_of(&self, name: &str, tag: &str) -> String {
        let key = riot_key(name, tag);
        self.live_lobby().and_then(|l| l.players.iter().find(|p| p.key == key)).map(|p| p.lane.clone()).unwrap_or_default()
    }
    pub fn dpm_side(&self, id: &str) -> String {
        self.dpm_player_of(id).map(|p| p.side.clone()).unwrap_or_default()
    }

    /// L'extension (pont DPM) a donné des nouvelles récemment. Elle envoie un signal chaque minute.
    pub fn dpm_extension_connected(&self) -> bool {
        now_ms() - self.dpm.last_extension.max(self.dpm.last_ping) < 150_000
    }

    /// Envoi direct : l'extension a déjà envoyé un vrai lobby à l'appli et donne toujours signe de vie.
    /// (Le ping seul ne suffit pas : il ne prouve pas que les lobbies arrivent.)
    pub fn dpm_direct(&self) -> bool {
        self.dpm.last_extension > 0 && self.dpm_extension_connected()
    }

    /// Le pont marche : envoi direct de l'extension, ou serveur joignable avec un jeton valide.
    pub fn dpm_connected(&self) -> bool {
        self.dpm_direct() || (!self.dpm.server_token.is_empty() && matches!(self.dpm.server_status.as_str(), "ok" | "noLobby"))
    }

    /// Signal de l'extension : prévient les pages tout de suite si elle vient d'apparaître.
    pub fn dpm_ping(&mut self) {
        self.dpm.last_ping = now_ms();
        if !self.dpm.ext_shown {
            self.dpm.ext_shown = true;
            self.broadcast();
        }
    }

    pub fn dpm_status(&self) -> Value {
        let lobby = self.live_lobby().map(|l| {
            let linked: HashSet<String> = self.dpm.links.values().map(link_key).collect();
            json!({
                "state": l.state,
                "players": l.players.len(),
                "inVoice": l.players.iter().filter(|p| p.in_voice).count(),
                "linked": l.players.iter().filter(|p| linked.contains(&p.key)).count(),
            })
        });
        json!({
            "extension": self.dpm_extension_connected(),
            "connected": self.dpm_connected(),
            "direct": self.dpm_direct(),
            "server": if self.dpm.server_token.is_empty() { "" } else { self.dpm.server_status.as_str() },
            "serverSet": !self.dpm.server_token.is_empty(),
            "lobby": lobby,
            "links": self.dpm.links.len(),
        })
    }

    /// Équipe du vocal suivi : ton équipe d'après DPM, sinon le nom du salon, sinon les personnes déjà reliées.
    /// Équipe du vocal où tu es : nom du salon (« Blue », « Rouge »…), sinon l'équipe des personnes
    /// déjà reliées, sinon ton équipe d'après DPM.
    fn dpm_voice_side(&self) -> String {
        let name = self.channel.as_ref().map(|c| c.name.to_lowercase()).unwrap_or_default();
        let has_word = |w: &str| name.split(|c: char| !c.is_alphanumeric()).any(|x| x == w);
        if has_word("red") || has_word("rouge") {
            return "red".into();
        }
        if has_word("blue") || has_word("bleu") {
            return "blue".into();
        }
        let sides: Vec<String> = self.members.iter().map(|m| self.dpm_side(&m.id)).filter(|s| !s.is_empty()).collect();
        if !sides.is_empty() && sides.iter().all(|s| *s == sides[0]) {
            return sides[0].clone();
        }
        self.dpm.lobby.as_ref().map(|l| l.you_side.clone()).unwrap_or_default()
    }

    /// Lobby reçu de notre extension (directement sur le PC).
    pub fn dpm_update(&mut self, b: &Value) {
        self.dpm.last_extension = now_ms();
        self.dpm_apply(b, now_ms());
    }

    /// Nouveau lobby. `seen` : moment où la page DPM l'a reçu (sert à dater les pastilles vertes).
    pub fn dpm_apply(&mut self, b: &Value, seen: i64) {
        let Some(list) = b.get("players").and_then(Value::as_array) else { return };
        let now = now_ms();
        let players: Vec<DpmPlayer> = list
            .iter()
            .take(20)
            .map(|p| {
                let side = match str_of(p, "side") {
                    s @ ("red" | "blue") => s.to_string(),
                    _ => String::new(),
                };
                let l = Some(str_of(p, "lane")).filter(|s| !s.is_empty()).unwrap_or(str_of(p, "chosenRole"));
                let name = truncate(str_of(p, "gameName"), 40);
                let tag = truncate(str_of(p, "tagLine"), 10);
                DpmPlayer { key: riot_key(&name, &tag), name, tag, side, lane: lane(l).into(), in_voice: p.get("inVoice").and_then(Value::as_bool).unwrap_or(false) }
            })
            .filter(|p| !p.name.is_empty())
            .collect();
        let match_id = truncate(&match b.get("matchId") {
            Some(Value::String(s)) => s.clone(),
            Some(Value::Number(n)) => n.to_string(),
            _ => String::new(),
        }, 64);
        let is_new = self.dpm.lobby.as_ref().is_none_or(|l| l.match_id != match_id);
        if is_new {
            // Les liens oubliés à la main (`blocked`) restent refusés d'un lobby à l'autre.
            self.dpm.greens.clear();
            self.dpm.joins.clear();
        } else if let Some(old) = &self.dpm.lobby {
            // Pastille qui passe au vert (seulement les changements vus en direct, pas l'état de départ)
            for p in &players {
                if p.in_voice && old.players.iter().any(|o| o.key == p.key && !o.in_voice) {
                    push_event(&mut self.dpm.greens, &p.key, seen.min(now));
                }
            }
        }
        let you_side = match b.get("you").map(|y| str_of(y, "side")) {
            Some(s @ ("blue" | "red")) => s.to_string(),
            _ => String::new(),
        };
        if is_new {
            log::info!("Lobby DPM : {} joueurs ({} dans le vocal).", players.len(), players.iter().filter(|p| p.in_voice).count());
        }
        self.dpm.lobby = Some(Lobby { match_id, state: truncate(str_of(b, "state"), 30), players, you_side, at: now });
        self.dpm_correlate();
        self.broadcast();
    }

    /// Quelqu'un vient d'arriver dans le vocal.
    pub fn dpm_join(&mut self, id: &str) {
        if self.dpm.lobby.as_ref().is_none_or(|l| now_ms() - l.at > 15 * 60 * 1000) {
            return;
        }
        push_event(&mut self.dpm.joins, id, now_ms());
    }

    /// `replace` : seule une vraie arrivée (personne qui rejoint le vocal au moment où la pastille passe au vert)
    /// peut remplacer un lien déjà enregistré. Pseudo et élimination ne remplacent jamais rien.
    fn dpm_link(&mut self, id: &str, p: &DpmPlayer, how: &str, replace: bool) -> bool {
        if self.dpm.blocked.contains(&block_key(id, &p.key)) {
            return false;
        }
        let taken = |me: &Inner| me.dpm.links.contains_key(id) || me.dpm.links.iter().any(|(other, l)| other != id && link_key(l) == p.key);
        if taken(self) {
            if !replace {
                return false;
            }
            // Un joueur League ne va qu'avec une seule personne Discord.
            self.dpm.links.retain(|other, l| other == id || link_key(l) != p.key);
        }
        self.dpm.links.insert(id.to_string(), RiotLink { name: p.name.clone(), tag: p.tag.clone() });
        let who = self.member(id).map(|m| m.name.clone()).unwrap_or_else(|| id.to_string());
        log::info!("Lien DPM ({how}) : {who} ↔ {}#{}", p.name, p.tag);
        self.save_people_soon();
        true
    }

    /// Oublie un lien (ou tous) ; il n'est plus recréé automatiquement tant que l'appli tourne
    /// (même au lobby suivant). Il peut toujours être refait à la main.
    pub fn dpm_forget(&mut self, id: Option<&str>) {
        let ids: Vec<String> = match id {
            Some(id) => vec![id.to_string()],
            None => self.dpm.links.keys().cloned().collect(),
        };
        for id in ids {
            if let Some(l) = self.dpm.links.remove(&id) {
                self.dpm.blocked.insert(block_key(&id, &link_key(&l)));
            }
        }
        self.save_people_soon();
        self.broadcast();
    }

    /// Le client League donne ton propre Riot ID : il te relie directement à ton compte Discord.
    pub fn link_self_from_league(&mut self) {
        let (Some(me), Some(self_id)) = (self.league.me.clone(), self.self_id.clone()) else { return };
        if self.dpm.links.contains_key(&self_id) || self.dpm.blocked.contains(&block_key(&self_id, &link_key(&me))) {
            return;
        }
        log::info!("Lien (client League) : toi ↔ {}#{}", me.name, me.tag);
        self.dpm.links.insert(self_id, me);
        self.save_people_soon();
    }

    fn links_fingerprint(&self) -> String {
        let mut v: Vec<String> = self.dpm.links.iter().map(|(k, l)| format!("{k}={}", link_key(l))).collect();
        v.sort();
        v.join(",")
    }

    /// On recommence tant qu'on trouve de nouveaux liens : un lien trouvé par pseudo peut en débloquer un autre par élimination.
    pub fn dpm_correlate(&mut self) {
        for _ in 0..6 {
            let before = self.links_fingerprint();
            self.dpm_correlate_once();
            if self.links_fingerprint() == before {
                break;
            }
        }
    }

    fn dpm_correlate_once(&mut self) {
        let Some(lobby) = self.dpm.lobby.clone() else { return };
        let player = |key: &str| lobby.players.iter().find(|p| p.key == key).cloned();
        let linked_keys = |me: &Inner| -> HashSet<String> { me.dpm.links.values().map(link_key).collect() };
        // Une personne déjà reliée (même à un compte absent de ce lobby) n'est jamais reliée à nouveau par pseudo ou élimination.
        let is_linked_id = |me: &Inner, id: &str| me.dpm.links.contains_key(id);

        // Seuls les joueurs de l'équipe de ce vocal peuvent y arriver : une pastille verte de l'équipe d'en face
        // (quelqu'un qui rejoint son propre vocal au même moment) ne compte pas.
        let side = self.dpm_voice_side();
        let same_team = |key: &str| side.is_empty() || player(key).is_some_and(|p| p.side.is_empty() || p.side == side);
        // Lien « confirmé » pour ce vocal : vers un joueur de ce lobby, dans l'équipe de ce vocal.
        // Les autres (compte absent, équipe d'en face) peuvent être corrigés par une vraie arrivée.
        let settled_key = |me: &Inner, id: &str| me.dpm.links.get(id).map(link_key).filter(|k| player(k).is_some() && same_team(k));

        // 1. Par ordre d'arrivée : 1re arrivée Discord libre = 1re pastille verte libre, si c'est sans ambiguïté.
        for _ in 0..20 {
            // Pastilles déjà prises par quelqu'un de ce vocal au lien confirmé : hors jeu.
            let keys: HashSet<String> = self.members.iter().filter_map(|m| settled_key(self, &m.id)).collect();
            let joins: Vec<(String, i64)> = self.dpm.joins.iter().filter(|(id, _)| settled_key(self, id).is_none() && self.has_member(id)).cloned().collect();
            let greens: Vec<(String, i64)> = self.dpm.greens.iter().filter(|(k, _)| !keys.contains(k) && same_team(k)).cloned().collect();
            let (Some(j), Some(g)) = (joins.first().cloned(), greens.first().cloned()) else { break };
            if (g.1 - j.1).abs() > WINDOW {
                // Trop éloignés : on écarte le plus ancien des deux, qui n'a pas de partenaire.
                if j.1 < g.1 { self.dpm.joins.retain(|x| *x != j) } else { self.dpm.greens.retain(|x| *x != g) }
                continue;
            }
            let near_j: Vec<&(String, i64)> = joins.iter().filter(|x| (x.1 - j.1).abs() <= CLOSE).collect();
            let near_g: Vec<&(String, i64)> = greens.iter().filter(|x| (x.1 - g.1).abs() <= CLOSE).collect();
            if near_j.len() == 1 && near_g.len() == 1 {
                let ok = player(&g.0).is_some_and(|p| self.dpm_link(&j.0, &p, "arrivée", true));
                // Lien oublié à la main : cette arrivée ne compte plus.
                if !ok {
                    self.dpm.joins.retain(|x| *x != j);
                }
                continue;
            }
            // Arrivées presque simultanées : on départage par la ressemblance des pseudos, sinon on attend.
            let mut solved = false;
            for x in &near_j {
                let mname = self.member(&x.0).map(|m| m.name.clone()).unwrap_or_default();
                let mut scored: Vec<(DpmPlayer, f64)> = near_g.iter().filter_map(|y| player(&y.0)).map(|p| { let s = similarity(&mname, &p.name); (p, s) }).collect();
                scored.sort_by(|a, b| b.1.total_cmp(&a.1));
                if !scored.is_empty() && scored[0].1 >= 0.6 && (scored.len() == 1 || scored[0].1 - scored[1].1 >= 0.2) && self.dpm_link(&x.0, &scored[0].0.clone(), "arrivée + pseudo", true) {
                    solved = true;
                    break;
                }
            }
            if !solved {
                break;
            }
        }

        // 2. Par élimination : chaque équipe a son vocal. On ne compte que les joueurs de l'équipe de ce vocal.
        let keys = linked_keys(self);
        let pool: Vec<&DpmPlayer> = lobby.players.iter().filter(|p| p.in_voice && (side.is_empty() || p.side == side)).collect();
        let green_unlinked: Vec<&DpmPlayer> = pool.iter().copied().filter(|p| !keys.contains(&p.key)).collect();
        let voice_unlinked: Vec<String> = self.members.iter().map(|m| m.id.clone()).filter(|id| !is_linked_id(self, id)).collect();
        // Tous les autres doivent être reliés à un joueur de ce groupe : quelqu'un relié à un compte absent du lobby
        // pourrait être la pastille restante, on ne devine pas.
        let pool_keys: HashSet<&str> = pool.iter().map(|p| p.key.as_str()).collect();
        let others_in_pool = self.members.iter().filter(|m| self.dpm.links.get(&m.id).is_some_and(|l| pool_keys.contains(link_key(l).as_str()))).count();
        if green_unlinked.len() == 1 && voice_unlinked.len() == 1 && pool.len() == self.members.len() && others_in_pool + 1 == self.members.len() {
            let p = green_unlinked[0].clone();
            self.dpm_link(&voice_unlinked[0], &p, "élimination", false);
        }

        // 3. Pseudos qui se ressemblent nettement.
        let ids: Vec<String> = self.members.iter().map(|m| m.id.clone()).collect();
        for id in ids {
            if is_linked_id(self, &id) {
                continue;
            }
            let name = self.member(&id).map(|m| m.name.clone()).unwrap_or_default();
            let ks = linked_keys(self);
            let mut scored: Vec<(DpmPlayer, f64)> = lobby
                .players
                .iter()
                .filter(|p| !ks.contains(&p.key) && same_team(&p.key) && !self.dpm.blocked.contains(&block_key(&id, &p.key)))
                .map(|p| (p.clone(), similarity(&name, &p.name)))
                .collect();
            scored.sort_by(|a, b| b.1.total_cmp(&a.1));
            if !scored.is_empty() && scored[0].1 >= 0.85 && (scored.len() == 1 || scored[0].1 - scored[1].1 >= 0.15) {
                let p = scored[0].0.clone();
                self.dpm_link(&id, &p, "pseudo", false);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::state::tests::{inner, member};
    use serde_json::json;

    fn lobby(match_id: &str, players: &[(&str, &str, bool)]) -> serde_json::Value {
        json!({
            "matchId": match_id, "state": "lobby",
            "players": players.iter().map(|(n, side, v)| json!({ "gameName": n, "tagLine": "EUW", "side": side, "lane": "MIDDLE", "inVoice": v })).collect::<Vec<_>>()
        })
    }

    #[test]
    fn links_by_arrival_order() {
        let mut i = inner();
        i.dpm_update(&lobby("m1", &[("Xyzzy", "blue", false), ("Quux", "blue", false)]));
        // Arrivée Discord de « Bob » au moment où la pastille de « Xyzzy » passe au vert.
        i.upsert_member(member("20001", "Bob"));
        i.dpm_join("20001");
        i.dpm_update(&lobby("m1", &[("Xyzzy", "blue", true), ("Quux", "blue", false)]));
        assert_eq!(i.dpm.links["20001"].name, "Xyzzy");
        assert_eq!(i.dpm_role("20001"), "mid");
        assert_eq!(i.dpm_side("20001"), "blue");
    }

    #[test]
    fn league_role_wins_after_swap() {
        let mut i = inner();
        i.channel = Some(crate::state::Channel { id: "1".into(), name: "Blue".into(), guild_id: None });
        i.dpm_update(&lobby("m1", &[("Jungler", "blue", false)]));
        i.upsert_member(member("20001", "Kingbichoco"));
        i.dpm_join("20001");
        i.dpm_update(&lobby("m1", &[("Jungler", "blue", true)]));
        let before = i.role_of("20001");
        assert!(!before.is_empty(), "rôle DPM au départ");
        // Échange de rôles dans le salon League : il passe support.
        i.league.riot_roles.insert(super::riot_key("Jungler", "EUW"), "support".into());
        i.league.riot_champs.insert(super::riot_key("Jungler", "EUW"), (412, 0));
        i.league.champs.insert(before.clone(), (64, 0)); // champion de l'ancien rôle
        assert_eq!(i.role_of("20001"), "support", "le client League passe avant DPM");
        assert_eq!(i.champ_of("20001"), Some((412, 0)), "son propre champion, pas celui de l'ancien rôle");
        // Un rôle choisi à la main passe toujours avant.
        i.custom.entry("20001".into()).or_default().role = "mid".into();
        assert_eq!(i.role_of("20001"), "mid");
    }

    #[test]
    fn leftover_pick_goes_to_last_member() {
        let mut i = inner();
        i.channel = Some(crate::state::Channel { id: "1".into(), name: "Blue".into(), guild_id: None });
        i.dpm_update(&lobby("m1", &[("Jungler", "blue", false), ("Support", "blue", false)]));
        i.upsert_member(member("20001", "Kingbichoco"));
        i.dpm_join("20001");
        i.dpm_update(&lobby("m1", &[("Jungler", "blue", true), ("Support", "blue", false)]));
        i.upsert_member(member("20002", "Max"));
        i.dpm_join("20002");
        i.dpm_update(&lobby("m1", &[("Jungler", "blue", true), ("Support", "blue", true)]));
        assert_eq!(i.dpm.links["20002"].name, "Support");
        // En partie, le support apparaît sous un autre Riot ID que celui de DPM (pseudo changé).
        i.league.riot_champs.insert(super::riot_key("Jungler", "EUW"), (64, 0));
        i.league.riot_champs.insert(super::riot_key("Nouveau Pseudo", "EUW"), (147, 9000));
        assert_eq!(i.champ_of("20001"), Some((64, 0)));
        assert_eq!(i.champ_of("20002"), Some((147, 9000)), "seul joueur restant, par élimination");
        assert_eq!(i.unclaimed_picks(), vec![super::riot_key("Nouveau Pseudo", "EUW")]);
        // Une deuxième personne sans champion dans le vocal : on ne devine plus.
        i.upsert_member(member("20003", "Spectateur"));
        assert_eq!(i.champ_of("20002"), None);
    }

    #[test]
    fn arrival_ignores_other_team() {
        let mut i = inner();
        i.channel = Some(crate::state::Channel { id: "1".into(), name: "Blue".into(), guild_id: None });
        i.dpm_update(&lobby("m1", &[("Jungler", "blue", false), ("SupEnFace", "red", false)]));
        // Kingbichoco rejoint le vocal bleu pendant que le support rouge rejoint le sien.
        i.upsert_member(member("20001", "Kingbichoco"));
        i.dpm_join("20001");
        i.dpm_update(&lobby("m1", &[("Jungler", "blue", false), ("SupEnFace", "red", true)]));
        assert!(!i.dpm.links.contains_key("20001"), "jamais relié à l'équipe d'en face");
        // Sa propre pastille passe au vert juste après : c'est lui.
        i.dpm_update(&lobby("m1", &[("Jungler", "blue", true), ("SupEnFace", "red", true)]));
        assert_eq!(i.dpm.links["20001"].name, "Jungler");
    }

    #[test]
    fn links_by_similar_name() {
        let mut i = inner();
        i.upsert_member(member("20001", "Caillou"));
        i.dpm_update(&lobby("m1", &[("Caillou", "red", false), ("Other", "red", false)]));
        assert_eq!(i.dpm.links["20001"].name, "Caillou");
    }

    #[test]
    fn links_by_elimination_within_team() {
        let mut i = inner();
        i.channel = Some(crate::state::Channel { id: "1".into(), name: "Équipe Rouge".into(), guild_id: None });
        i.upsert_member(member("20001", "Caillou"));
        i.upsert_member(member("20002", "zzz"));
        i.dpm_update(&lobby("m1", &[("Caillou", "red", true), ("Qwerty", "red", true), ("Blue1", "blue", true)]));
        assert_eq!(i.dpm.links["20001"].name, "Caillou");
        assert_eq!(i.dpm.links["20002"].name, "Qwerty", "dernier joueur rouge non relié");
    }

    #[test]
    fn forgotten_link_is_not_recreated_in_later_lobbies() {
        let mut i = inner();
        i.upsert_member(member("20001", "Caillou"));
        i.dpm_update(&lobby("m1", &[("Caillou", "red", false)]));
        assert!(i.dpm.links.contains_key("20001"));
        i.dpm_forget(Some("20001"));
        i.dpm_update(&lobby("m1", &[("Caillou", "red", false)]));
        assert!(!i.dpm.links.contains_key("20001"));
        i.dpm_update(&lobby("m2", &[("Caillou", "red", false)]));
        assert!(!i.dpm.links.contains_key("20001"), "nouveau lobby : le refus est gardé");
    }

    #[test]
    fn saved_link_is_never_overwritten_automatically() {
        let mut i = inner();
        // Lien enregistré vers un compte absent de ce lobby (autre compte, smurf…).
        i.dpm.links.insert("20001".into(), crate::settings::RiotLink { name: "MainAccount".into(), tag: "EUW".into() });
        i.upsert_member(member("20001", "Caillou"));
        i.dpm_update(&lobby("m1", &[("Caillou", "red", true)]));
        assert_eq!(i.dpm.links["20001"].name, "MainAccount", "ni par pseudo ni par élimination");
        // Un joueur League déjà relié à quelqu'un d'autre ne lui est pas pris.
        i.dpm.links.insert("20002".into(), crate::settings::RiotLink { name: "Zorro".into(), tag: "EUW".into() });
        i.upsert_member(member("20003", "Zorro"));
        i.dpm_update(&lobby("m1", &[("Caillou", "red", true), ("Zorro", "red", true)]));
        assert!(!i.dpm.links.contains_key("20003"));
        assert_eq!(i.dpm.links["20002"].name, "Zorro");
    }

    #[test]
    fn arrival_can_fix_a_saved_link() {
        let mut i = inner();
        i.channel = Some(crate::state::Channel { id: "1".into(), name: "Blue".into(), guild_id: None });
        // Lien enregistré vers un autre compte (absent de ce lobby) ; ce soir il joue sur « Smurf ».
        i.dpm.links.insert("20001".into(), crate::settings::RiotLink { name: "MainAccount".into(), tag: "EUW".into() });
        // Et un ancien lien d'une personne absente du vocal vers « Smurf ».
        i.dpm.links.insert("29999".into(), crate::settings::RiotLink { name: "Smurf".into(), tag: "EUW".into() });
        i.dpm_update(&lobby("m1", &[("Smurf", "blue", false)]));
        i.upsert_member(member("20001", "Caillou"));
        i.dpm_join("20001");
        i.dpm_update(&lobby("m1", &[("Smurf", "blue", true)]));
        assert_eq!(i.dpm.links["20001"].name, "Smurf", "une vraie arrivée corrige le lien");
        assert!(!i.dpm.links.contains_key("29999"), "le joueur League ne va qu'avec une personne");
    }

    #[test]
    fn arrival_does_not_steal_a_settled_link() {
        let mut i = inner();
        i.channel = Some(crate::state::Channel { id: "1".into(), name: "Blue".into(), guild_id: None });
        i.dpm.links.insert("20001".into(), crate::settings::RiotLink { name: "Jungler".into(), tag: "EUW".into() });
        i.upsert_member(member("20001", "Kingbichoco"));
        i.dpm_update(&lobby("m1", &[("Jungler", "blue", false)]));
        i.upsert_member(member("20002", "Autre"));
        i.dpm_join("20002");
        i.dpm_update(&lobby("m1", &[("Jungler", "blue", true)]));
        assert_eq!(i.dpm.links["20001"].name, "Jungler", "lien confirmé dans ce vocal : gardé");
        assert!(!i.dpm.links.contains_key("20002"));
    }

    #[test]
    fn repeated_posts_do_not_grow_events() {
        let mut i = inner();
        i.dpm_update(&lobby("m1", &[("Xyzzy", "blue", false)]));
        for n in 0..200 {
            i.dpm_update(&lobby("m1", &[("Xyzzy", "blue", n % 2 == 0)]));
            i.dpm_join("20001");
        }
        assert!(i.dpm.greens.len() <= 1);
        assert!(i.dpm.joins.len() <= 1);
    }
}

// ---------- Serveur de l'extension DPM (API /api/voice/<jeton>) ----------

/// Jeton de widget : 43 caractères. Accepte aussi l'URL complète d'un widget (…/w/<jeton>/…).
pub fn clean_dpm_token(s: &str) -> Option<String> {
    let s = s.trim();
    let ok = |t: &str| t.len() == 43 && t.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_');
    if ok(s) {
        return Some(s.to_string());
    }
    let after = s.split("/w/").nth(1)?;
    let t = after.split(['/', '?', '#']).next()?;
    ok(t).then(|| t.to_string())
}

fn iso_ms(v: &Value, k: &str) -> Option<i64> {
    chrono::DateTime::parse_from_rfc3339(v.get(k)?.as_str()?).ok().map(|d| d.timestamp_millis())
}

/// Réponse de /api/voice -> lobby au format de l'extension.
fn server_lobby(v: &Value) -> Value {
    let players: Vec<Value> = v
        .get("players")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .map(|p| json!({ "gameName": p.get("gameName"), "tagLine": p.get("tagLine"), "side": p.get("side"), "lane": p.get("lane"), "inVoice": p.get("inVoice") }))
                .collect()
        })
        .unwrap_or_default();
    json!({ "matchId": v.get("matchId"), "state": v.get("state"), "you": { "side": v.get("side") }, "players": players })
}

/// Corps d'une réponse HTTP, lu morceau par morceau et abandonné dès qu'il dépasse `max` octets
/// (sans tout télécharger avant de vérifier).
pub async fn read_capped(mut r: reqwest::Response, max: usize) -> Option<Vec<u8>> {
    if r.content_length().is_some_and(|n| n > max as u64) {
        return None;
    }
    let mut body = Vec::new();
    while let Some(chunk) = r.chunk().await.ok()? {
        if body.len() + chunk.len() > max {
            return None;
        }
        body.extend_from_slice(&chunk);
    }
    Some(body)
}

/// Lit le lobby sur le serveur de l'extension DPM toutes les 3 secondes, tant qu'un jeton est réglé.
pub async fn server_loop(app: std::sync::Arc<crate::state::App>) {
    use std::time::Duration;
    let base = crate::config::dpm_api(&app.paths);
    let http = reqwest::Client::builder().timeout(Duration::from_secs(8)).build().unwrap_or_default();
    let mut last_updated = String::new();
    let mut bad_token = String::new();
    let mut wait = 3u64;
    loop {
        tokio::time::sleep(Duration::from_secs(wait)).await;
        wait = 3;
        let token = app.read(|i| i.dpm.server_token.clone());
        if token.is_empty() || token == bad_token {
            continue;
        }
        let set = |st: &str| {
            app.update(|i| {
                if i.dpm.server_token == token && i.dpm.server_status != st {
                    i.dpm.server_status = st.to_string();
                    i.broadcast();
                }
            })
        };
        let res = http.get(format!("{base}/api/voice/{token}")).send().await;
        let Ok(r) = res else {
            set("offline");
            wait = 10;
            continue;
        };
        let code = r.status().as_u16();
        // Réponse distante : taille limitée (comme les requêtes locales), le reste est ignoré.
        let body: Value = read_capped(r, 2_000_000).await.and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or(Value::Null);
        match code {
            200 => {
                let updated = body.get("updatedAt").and_then(Value::as_str).unwrap_or("").to_string();
                if updated != last_updated {
                    last_updated = updated;
                    let seen = iso_ms(&body, "seenAt").unwrap_or_else(now_ms);
                    let lobby = server_lobby(&body);
                    app.update(|i| i.dpm_apply(&lobby, seen));
                }
                set("ok");
            }
            404 if body.pointer("/error/code").and_then(Value::as_str) == Some("unknown_token") => {
                log::info!("Jeton DPM refusé par le serveur.");
                bad_token = token.clone();
                set("badToken");
            }
            404 => set("noLobby"),
            429 => wait = 20,
            _ => {
                set("offline");
                wait = 10;
            }
        }
    }
}

#[cfg(test)]
mod server_tests {
    use super::*;

    #[test]
    fn tokens() {
        let t = "a".repeat(40) + "_-Z";
        assert_eq!(clean_dpm_token(&t).as_deref(), Some(t.as_str()));
        assert_eq!(clean_dpm_token(&format!("https://pprod.dpmihw.marsub.dev/w/{t}/profile")).as_deref(), Some(t.as_str()));
        assert_eq!(clean_dpm_token("trop-court"), None);
        assert_eq!(clean_dpm_token(&format!("https://x/w/{t}x/profile")), None);
    }

    #[test]
    fn server_format() {
        let v = json!({ "matchId": "m-77", "state": "gathering", "side": "blue", "players": [
            { "pseudo": "A#EUW", "gameName": "A", "tagLine": "EUW", "side": "blue", "lane": null, "inVoice": true, "mate": true } ],
            "seenAt": "2026-11-28T18:24:29.457Z" });
        let l = server_lobby(&v);
        assert_eq!(l["you"]["side"], "blue");
        assert_eq!(l["players"][0]["gameName"], "A");
        assert_eq!(iso_ms(&v, "seenAt"), Some(1_795_890_269_457));
    }
}
