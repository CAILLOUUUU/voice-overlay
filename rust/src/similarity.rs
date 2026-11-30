//! Ressemblance entre un pseudo Discord et un pseudo League.

use unicode_normalization::{char::is_combining_mark, UnicodeNormalization};

/// Forme compatible (NFKC : pleine chasse, ligatures…), puis sans accents. On recompose ensuite (NFC)
/// pour que les syllabes coréennes restent un seul caractère au lieu de trois jamos.
fn strip_accents(s: &str) -> String {
    let no_marks: String = s.nfkc().nfd().filter(|c| !is_combining_mark(*c)).collect();
    no_marks.nfc().collect()
}

/// Minuscules, sans accents, seulement lettres et chiffres (de toutes les écritures, pas seulement a-z).
pub fn norm(s: &str) -> String {
    let lower = strip_accents(s).to_lowercase();
    strip_accents(&lower).chars().filter(|c| c.is_alphanumeric()).collect()
}

/// Nombre de lettres (caractères qui ne sont pas des chiffres) d'un pseudo déjà normalisé.
fn letters(n: &str) -> usize {
    n.chars().filter(|c| !c.is_numeric()).count()
}

/// En dessous de 3 lettres, un pseudo ne dit presque rien (« 김01 », « Jo ») : seul un pseudo identique compte.
const MIN_LETTERS: usize = 3;

/// Pour la règle « l'un contient l'autre » : le plus court doit faire au moins 4 caractères et 60 % du plus long.
const CONTAINS_MIN_LEN: usize = 4;
const CONTAINS_MIN_SHARE: f64 = 0.6;

/// Mots trop courants dans les pseudos pour servir à reconnaître quelqu'un.
const COMMON_WORDS: [&str; 18] = [
    "the", "les", "des", "and", "lol", "euw", "ttv", "twitch", "top", "mid", "adc", "sup", "jgl", "bot", "pro", "xxx", "officiel", "official",
];

/// Insère une espace entre deux caractères consécutifs qui vérifient `split`, en avançant
/// comme une expression régulière globale (une paire trouvée n'est pas réutilisée).
fn split_pairs(src: &[char], split: impl Fn(char, char) -> bool) -> Vec<char> {
    let mut out = Vec::with_capacity(src.len() * 2);
    let mut i = 0;
    while i < src.len() {
        if i + 1 < src.len() && split(src[i], src[i + 1]) {
            out.extend([src[i], ' ', src[i + 1]]);
            i += 2;
        } else {
            out.push(src[i]);
            i += 1;
        }
    }
    out
}

/// Découpe un pseudo en mots : espaces, ponctuation, chiffres et majuscules séparent les mots.
/// Même résultat que la version JavaScript (mêmes règles de découpe).
pub fn tokens(s: &str) -> Vec<String> {
    let src: Vec<char> = strip_accents(s).chars().collect();
    let camel = split_pairs(&src, |a, b| a.is_lowercase() && b.is_uppercase());
    let digits = split_pairs(&camel, |a, b| (a.is_alphabetic() && b.is_numeric()) || (a.is_numeric() && b.is_alphabetic()));
    let spaced: String = digits.into_iter().collect();
    spaced
        .to_lowercase()
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| w.chars().count() >= 3 && !w.chars().all(char::is_numeric) && !COMMON_WORDS.contains(w))
        .map(String::from)
        .collect()
}

/// Un mot du pseudo Discord identique à un mot du pseudo League (« Bally77 » ↔ « Bally Bagayoko »).
fn token_score(a: &str, b: &str) -> f64 {
    let (ta, tb) = (tokens(a), tokens(b));
    let mut best: f64 = 0.0;
    let len = |s: &str| s.chars().count();
    for x in &ta {
        for y in &tb {
            if x == y {
                best = best.max(if len(x) >= 4 { 0.85 } else { 0.8 });
            } else if len(x).min(len(y)) >= 4 && (x.starts_with(y.as_str()) || y.starts_with(x.as_str())) {
                best = best.max(0.78);
            }
        }
    }
    best
}

/// Distance d'édition, caractère par caractère (pas octet par octet : « д » compte pour un).
fn levenshtein(a: &[char], b: &[char]) -> usize {
    let mut prev: Vec<usize> = (0..=b.len()).collect();
    let mut cur = vec![0; b.len() + 1];
    for i in 1..=a.len() {
        cur[0] = i;
        for j in 1..=b.len() {
            let cost = usize::from(a[i - 1] != b[j - 1]);
            cur[j] = (prev[j] + 1).min(cur[j - 1] + 1).min(prev[j - 1] + cost);
        }
        std::mem::swap(&mut prev, &mut cur);
    }
    prev[b.len()]
}

fn raw_similarity(a: &str, b: &str) -> f64 {
    let (a, b) = (norm(a), norm(b));
    if a.is_empty() || b.is_empty() {
        return 0.0;
    }
    if a == b {
        return 1.0;
    }
    let (ca, cb): (Vec<char>, Vec<char>) = (a.chars().collect(), b.chars().collect());
    let (short, long) = if ca.len() <= cb.len() { (&a, &b) } else { (&b, &a) };
    let (ns, nl) = (ca.len().min(cb.len()), ca.len().max(cb.len()));
    // « Kiko » dans « Kikoo » oui ; « Max » dans « Maxime » ou « Lol » dans « LolKing » non : trop court ou trop courant.
    if ns >= CONTAINS_MIN_LEN && ns as f64 >= CONTAINS_MIN_SHARE * nl as f64 && !COMMON_WORDS.contains(&short.as_str()) && long.contains(short.as_str()) {
        return 0.9;
    }
    1.0 - levenshtein(&ca, &cb) as f64 / nl as f64
}

fn no_digits(s: &str) -> String {
    norm(s).chars().filter(|c| !c.is_numeric()).collect()
}

/// Score entre 0 (rien à voir) et 1 (identiques).
///
/// Un pseudo de moins de 3 lettres (chiffres non comptés) ne vaut que s'il est identique à l'autre,
/// chiffres compris : « Jo » = « jo », mais « 김01 » ≠ « 박01 » et « Jo1 » ≠ « Jo2 ».
pub fn similarity(a: &str, b: &str) -> f64 {
    let (na, nb) = (norm(a), norm(b));
    if letters(&na) < MIN_LETTERS || letters(&nb) < MIN_LETTERS {
        return if letters(&na) > 0 && na == nb { 1.0 } else { 0.0 };
    }
    raw_similarity(a, b).max(raw_similarity(&no_digits(a), &no_digits(b))).max(token_score(a, b))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn identical_and_accents() {
        assert_eq!(similarity("Caillou", "caillou"), 1.0);
        assert_eq!(similarity("Élodie", "elodie"), 1.0);
    }

    #[test]
    fn substring_and_digits() {
        assert_eq!(similarity("Caillou77", "Caillou"), 1.0, "chiffres ignorés");
        assert_eq!(similarity("Zed2000", "Zed1999"), 1.0, "chiffres ignorés");
    }

    #[test]
    fn shared_word() {
        assert!(similarity("Bally77", "Bally Bagayoko") >= 0.85);
        assert_eq!(tokens("ImTheBestADC99"), vec!["best"]);
    }

    #[test]
    fn unrelated() {
        assert!(similarity("Zed main", "Support Gap") < 0.5);
        assert_eq!(similarity("", "abc"), 0.0);
    }

    /// Scores de référence. Repris au départ de l'ancienne fonction JavaScript (server.js, plus utilisée par
    /// les pages) ; ils s'en écartent volontairement depuis la règle « contient » plus stricte
    /// (« Bally » et « best » ne font plus 60 % de l'autre pseudo : 0,85 par le mot commun au lieu de 0,9).
    #[test]
    fn reference_scores() {
        let cases = [
            ("Caillou77", "Caillou", 1.0), ("Zed2000", "Zed1999", 1.0), ("Bally77", "Bally Bagayoko", 0.85),
            ("Zed main", "Support Gap", 0.0), ("TTV mid", "TTV top", 0.5), ("ImTheBestADC99", "best", 0.85),
            ("xXDarkKnightXx", "DarkKnight", 0.9), ("Élodie", "elodie", 1.0), ("Jungle Diff", "JungleDiff", 1.0),
            ("mid or feed", "MidOrFeed", 1.0), ("Kiko", "Kikoo", 0.9), ("Rémi le Boss", "RemiBoss", 0.85),
            ("a1b2c3", "abc", 1.0), ("Toplaner", "Top Laner 2", 1.0),
        ];
        for (a, b, want) in cases {
            assert!((similarity(a, b) - want).abs() < 1e-6, "{a} / {b} : {} au lieu de {want}", similarity(a, b));
        }
        assert_eq!(tokens("a1b2c3dd4"), vec!["3dd"]);
    }

    #[test]
    fn common_words_do_not_match() {
        assert!(similarity("TTV mid", "TTV top") < 0.75);
        assert!(similarity("Lol", "LolKing") < 0.6);
    }

    #[test]
    fn non_latin_names() {
        assert_eq!(similarity("Дмитрий", "дмитрий"), 1.0);
        assert!(similarity("Дмитрий", "Анастасия") < 0.5);
        assert!(similarity("김01", "박01") < 0.5, "plus réduits à « 01 »");
        assert_eq!(similarity("김철수", "김철수"), 1.0);
        assert_eq!(norm("Ｋｉｋｏ"), "kiko", "pleine chasse");
    }

    #[test]
    fn short_names() {
        assert_eq!(similarity("Jo", "jo"), 1.0, "identique : compte");
        assert_eq!(similarity("Jo1", "Jo2"), 0.0, "trop court pour ignorer les chiffres");
        assert!(similarity("Max", "Maxime") < 0.85);
        assert_eq!(similarity("12", "12"), 0.0, "que des chiffres");
    }
}
