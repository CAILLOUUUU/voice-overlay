//! Fichiers embarqués dans le .exe : pages, icônes, polices.
//! VO_ASSETS_DIR=chemin : lit les fichiers sur le disque (pratique pour modifier les pages sans recompiler).

use include_dir::{include_dir, Dir};
use std::borrow::Cow;

static WEBFONTS: Dir<'static> = include_dir!("$CARGO_MANIFEST_DIR/../webfonts");

const FILES: [(&str, &[u8]); 6] = [
    ("overlay.html", include_bytes!("../../overlay.html")),
    ("settings.html", include_bytes!("../../settings.html")),
    ("dev.html", include_bytes!("../../dev.html")),
    ("icon.png", include_bytes!("../../icon.png")),
    ("icon.ico", include_bytes!("../../icon.ico")),
    ("LICENCES-TIERS.txt", include_bytes!("../../LICENCES-TIERS.txt")),
];

pub fn get(name: &str) -> Option<Cow<'static, [u8]>> {
    if let Some(dir) = std::env::var_os("VO_ASSETS_DIR") {
        if !safe_name(name) {
            return None;
        }
        return std::fs::read(std::path::Path::new(&dir).join(name)).ok().map(Cow::Owned);
    }
    if let Some(font) = name.strip_prefix("webfonts/") {
        return WEBFONTS.get_file(font).map(|f| Cow::Borrowed(f.contents()));
    }
    FILES.iter().find(|(n, _)| *n == name).map(|(_, b)| Cow::Borrowed(*b))
}

/// Nom relatif simple (« dossier/fichier ») : rien qui puisse sortir du dossier VO_ASSETS_DIR
/// (`..`, chemin absolu, lecteur `C:`, séparateur `\` de Windows).
fn safe_name(name: &str) -> bool {
    use std::path::Component;
    !name.is_empty()
        && !name.contains(['\\', ':', '\0'])
        && name.split('/').all(|p| !p.is_empty() && p != "." && p != "..")
        && std::path::Path::new(name).components().all(|c| matches!(c, Component::Normal(_)))
}

#[cfg(test)]
mod tests {
    #[test]
    fn rejects_unsafe_names() {
        use super::safe_name;
        assert!(safe_name("overlay.html"));
        assert!(safe_name("webfonts/inter-500.woff2"));
        for bad in ["", "../x", "a/../b", "/etc/passwd", "C:/x", "C:x", "a\\..\\b", "\\\\srv\\share", "a//b", "./a"] {
            assert!(!safe_name(bad), "{bad}");
        }
    }

    #[test]
    fn embedded_files_exist() {
        assert!(super::get("overlay.html").is_some());
        assert!(super::get("webfonts/inter-500.woff2").is_some());
        assert!(super::get("nope").is_none());
    }
}
