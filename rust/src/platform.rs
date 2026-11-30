//! Ce qui dépend du système : navigateur, dossier, lancement avec Windows, icône près de l'horloge.

use std::path::Path;

pub fn open_url(url: &str) {
    if let Err(e) = open::that_detached(url) {
        log::error!("Impossible d'ouvrir {url} : {e}");
    }
}

pub fn open_folder(p: &Path) {
    let _ = open::that_detached(p);
}

pub const CAN_AUTOSTART: bool = cfg!(windows);

/// Ferme l'appli. Avec l'interface (fenêtre + icône), c'est elle qui ferme : elle retire d'abord
/// l'icône près de l'horloge, sinon Windows laisse une icône « fantôme » jusqu'au passage de la souris.
pub fn exit_app() {
    #[cfg(any(windows, target_os = "macos"))]
    if crate::gui::quit() {
        // L'interface ferme l'appli dans un instant ; au cas où, on ferme quand même.
        std::thread::sleep(std::time::Duration::from_secs(3));
    }
    std::process::exit(0);
}

/// Ouvre les réglages : dans la fenêtre de l'appli si possible, sinon dans le navigateur.
pub fn show_settings(url: &str) {
    #[cfg(any(windows, target_os = "macos"))]
    if crate::gui::show_settings() {
        return;
    }
    open_url(url);
}

#[cfg(windows)]
mod win {
    use winreg::enums::{HKEY_CURRENT_USER, KEY_READ, KEY_WRITE};
    use winreg::RegKey;

    const RUN_KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
    const RUN_NAME: &str = "VoiceOverlayCaillou";

    pub fn autostart() -> bool {
        RegKey::predef(HKEY_CURRENT_USER)
            .open_subkey_with_flags(RUN_KEY, KEY_READ)
            .and_then(|k| k.get_value::<String, _>(RUN_NAME))
            .is_ok()
    }

    /// Lancement au démarrage activé mais .exe renommé ou déplacé : on remet le bon chemin.
    pub fn refresh_autostart() {
        let Ok(exe) = std::env::current_exe() else { return };
        let want = format!("\"{}\" --silent", exe.display());
        let Ok(key) = RegKey::predef(HKEY_CURRENT_USER).open_subkey_with_flags(RUN_KEY, KEY_READ | KEY_WRITE) else { return };
        if let Ok(cur) = key.get_value::<String, _>(RUN_NAME) {
            if cur != want {
                let _ = key.set_value(RUN_NAME, &want);
            }
        }
    }

    pub fn set_autostart(on: bool) -> bool {
        let Ok(key) = RegKey::predef(HKEY_CURRENT_USER).open_subkey_with_flags(RUN_KEY, KEY_READ | KEY_WRITE) else { return false };
        if on {
            let Ok(exe) = std::env::current_exe() else { return false };
            key.set_value(RUN_NAME, &format!("\"{}\" --silent", exe.display())).is_ok()
        } else {
            key.delete_value(RUN_NAME).is_ok() || !autostart()
        }
    }
}

/// Windows : mutex nommé, tenu (jamais refermé) pendant toute la vie du processus.
/// `Some(true)` : une autre instance de l'appli tourne déjà ; `None` : on ne sait pas (autres systèmes),
/// on se fie alors au port seul.
pub fn other_instance_running(port: u16) -> Option<bool> {
    #[cfg(windows)]
    return win_sys::other_instance_running(port);
    #[cfg(not(windows))]
    {
        let _ = port;
        None
    }
}

/// Message d'erreur visible même sans fenêtre (boîte de dialogue Windows) ; ailleurs, journal seul.
pub fn error_box(fr: bool, text_fr: &str, text_en: &str) {
    #[cfg(windows)]
    win_sys::message_box(if fr { text_fr } else { text_en });
    #[cfg(not(windows))]
    let _ = (fr, text_fr, text_en);
}

/// Signature Authenticode valide du fichier : renvoie le sujet du certificat du signataire.
/// `None` : pas de signature, signature invalide, ou système sans Authenticode.
pub fn authenticode_signer(path: &Path) -> Option<String> {
    #[cfg(windows)]
    return win_sys::authenticode_signer(path);
    #[cfg(not(windows))]
    {
        let _ = path;
        None
    }
}

#[cfg(windows)]
mod win_sys {
    use std::os::windows::ffi::OsStrExt;
    use std::path::Path;
    use windows_sys::Win32::Foundation::{GetLastError, ERROR_ALREADY_EXISTS};
    use windows_sys::Win32::Security::Cryptography::{CertGetNameStringW, CERT_NAME_RDN_TYPE, CERT_X500_NAME_STR};
    use windows_sys::Win32::Security::WinTrust::{
        WTHelperGetProvCertFromChain, WTHelperGetProvSignerFromChain, WTHelperProvDataFromStateData, WinVerifyTrust, WINTRUST_ACTION_GENERIC_VERIFY_V2,
        WINTRUST_DATA, WINTRUST_FILE_INFO, WTD_CHOICE_FILE, WTD_REVOKE_NONE, WTD_STATEACTION_CLOSE, WTD_STATEACTION_VERIFY, WTD_UI_NONE,
    };
    use windows_sys::Win32::System::Threading::CreateMutexW;
    use windows_sys::Win32::UI::WindowsAndMessaging::{MessageBoxW, MB_ICONWARNING, MB_OK, MB_SETFOREGROUND, MB_TOPMOST};

    fn wide(s: &std::ffi::OsStr) -> Vec<u16> {
        s.encode_wide().chain(std::iter::once(0)).collect()
    }

    pub fn other_instance_running(port: u16) -> Option<bool> {
        // Un mutex par port : le panneau de test (--dev) ou une 2e instance sur un autre port peuvent tourner à côté.
        let name = wide(format!("Local\\VoiceOverlayCaillou-{port}").as_ref());
        // SAFETY : nom terminé par un zéro, pas d'attributs de sécurité ; la poignée n'est jamais refermée
        // (le mutex vit autant que le processus, Windows le libère à sa fin, même en cas de plantage).
        unsafe {
            let h = CreateMutexW(std::ptr::null(), 0, name.as_ptr());
            if h.is_null() {
                return None;
            }
            Some(GetLastError() == ERROR_ALREADY_EXISTS)
        }
    }

    pub fn message_box(text: &str) {
        let text = wide(text.as_ref());
        let title = wide("Voice Overlay - Caillou feat Claude".as_ref());
        // SAFETY : chaînes terminées par un zéro, vivantes pendant l'appel (bloquant).
        unsafe {
            MessageBoxW(std::ptr::null_mut(), text.as_ptr(), title.as_ptr(), MB_OK | MB_ICONWARNING | MB_SETFOREGROUND | MB_TOPMOST);
        }
    }

    pub fn authenticode_signer(path: &Path) -> Option<String> {
        let file_path = wide(path.as_os_str());
        let mut file = WINTRUST_FILE_INFO {
            cbStruct: std::mem::size_of::<WINTRUST_FILE_INFO>() as u32,
            pcwszFilePath: file_path.as_ptr(),
            hFile: std::ptr::null_mut(),
            pgKnownSubject: std::ptr::null_mut(),
        };
        let mut data = WINTRUST_DATA {
            cbStruct: std::mem::size_of::<WINTRUST_DATA>() as u32,
            dwUIChoice: WTD_UI_NONE,
            // Pas de vérification de révocation : elle demande le réseau et échoue parfois sans raison.
            fdwRevocationChecks: WTD_REVOKE_NONE,
            dwUnionChoice: WTD_CHOICE_FILE,
            dwStateAction: WTD_STATEACTION_VERIFY,
            ..Default::default()
        };
        data.Anonymous.pFile = &mut file;
        let mut action = WINTRUST_ACTION_GENERIC_VERIFY_V2;
        // SAFETY : `file`, `file_path` et `data` vivent jusqu'à la fermeture (WTD_STATEACTION_CLOSE) ;
        // les pointeurs renvoyés par WTHelper* appartiennent à l'état de vérification, lu avant sa fermeture.
        unsafe {
            let status = WinVerifyTrust(std::ptr::null_mut(), &mut action, &mut data as *mut WINTRUST_DATA as *mut core::ffi::c_void);
            let mut subject = None;
            if status == 0 {
                let prov = WTHelperProvDataFromStateData(data.hWVTStateData);
                let sgnr = if prov.is_null() { std::ptr::null_mut() } else { WTHelperGetProvSignerFromChain(prov, 0, 0, 0) };
                let cert = if sgnr.is_null() { std::ptr::null_mut() } else { WTHelperGetProvCertFromChain(sgnr, 0) };
                if !cert.is_null() && !(*cert).pCert.is_null() {
                    let ty: u32 = CERT_X500_NAME_STR;
                    let para = &ty as *const u32 as *const core::ffi::c_void;
                    let n = CertGetNameStringW((*cert).pCert, CERT_NAME_RDN_TYPE, 0, para, std::ptr::null_mut(), 0);
                    if n > 1 {
                        let mut buf = vec![0u16; n as usize];
                        let n = CertGetNameStringW((*cert).pCert, CERT_NAME_RDN_TYPE, 0, para, buf.as_mut_ptr(), n);
                        let s = String::from_utf16_lossy(&buf[..(n as usize).saturating_sub(1)]);
                        if !s.is_empty() {
                            subject = Some(s);
                        }
                    }
                }
            }
            data.dwStateAction = WTD_STATEACTION_CLOSE;
            WinVerifyTrust(std::ptr::null_mut(), &mut action, &mut data as *mut WINTRUST_DATA as *mut core::ffi::c_void);
            subject
        }
    }
}

pub fn autostart() -> bool {
    #[cfg(windows)]
    return win::autostart();
    #[cfg(not(windows))]
    false
}

/// Corrige le chemin du lancement au démarrage si le .exe a été renommé ou déplacé.
pub fn refresh_autostart() {
    #[cfg(windows)]
    win::refresh_autostart();
}

pub fn set_autostart(on: bool) -> bool {
    #[cfg(windows)]
    return win::set_autostart(on);
    #[cfg(not(windows))]
    {
        let _ = on;
        false
    }
}
