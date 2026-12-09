//! Windows identity and native toasts, per user (nothing here needs admin).
//!
//! A toast shows under our name and icon only if its AppUserModelID belongs to
//! a Start Menu shortcut, so `setup` (run at every launch, cheap and
//! idempotent):
//!   1. sets this process's explicit AppUserModelID;
//!   2. registers `dibber://` under `HKCU\Software\Classes`, pointing at this
//!      exe (rewritten if the exe moved);
//!   3. keeps `Dibber.lnk` in the user's Start Menu, with the id on it;
//!   4. puts the logo where a toast can load it.
//!
//! Clicking a toast opens its `launch` URL by protocol activation, which
//! starts `dibber.exe <url>`; that launch hands the URL to the running app
//! (see `instance.rs`) and exits. Every step ignores failure: no toasts is
//! better than no app.

use crate::APP_ID;
use std::path::{Path, PathBuf};
use windows::Data::Xml::Dom::XmlDocument;
use windows::UI::Notifications::{ToastNotification, ToastNotificationManager};
use windows::Win32::Storage::EnhancedStorage::PKEY_AppUserModel_ID;
use windows::Win32::System::Com::StructuredStorage::PROPVARIANT;
use windows::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx,
    IPersistFile,
};
use windows::Win32::UI::Shell::PropertiesSystem::IPropertyStore;
use windows::Win32::UI::Shell::{IShellLinkW, SetCurrentProcessExplicitAppUserModelID, ShellLink};
use windows::core::{HSTRING, Interface, PCWSTR};

const LOGO: &[u8] = include_bytes!("../assets/icon/png/128.png");

/// Register this exe as Dibber for toasts and `dibber://`. Call first thing.
pub fn setup() {
    let _ = unsafe { SetCurrentProcessExplicitAppUserModelID(&HSTRING::from(APP_ID)) };
    // A set DIBBER_HOME means a sandbox/dev launch: never register this exe
    // (shortcut, URL scheme) as the user's installed Dibber.
    if std::env::var_os("DIBBER_HOME").is_some() {
        return;
    }
    let Ok(exe) = std::env::current_exe() else {
        return;
    };
    let _ = register_scheme(&exe);
    let _ = write_logo();
    let _ = ensure_shortcut(&exe);
}

fn register_scheme(exe: &Path) -> std::io::Result<()> {
    use winreg::RegKey;
    use winreg::enums::HKEY_CURRENT_USER;
    let exe = exe.display().to_string();
    let command = format!("\"{exe}\" \"%1\"");
    let hkcu = RegKey::predef(HKEY_CURRENT_USER);
    let (root, _) = hkcu.create_subkey("Software\\Classes\\dibber")?;
    let (open, _) = root.create_subkey("shell\\open\\command")?;
    if open.get_value::<String, _>("").is_ok_and(|c| c == command) {
        return Ok(());
    }
    root.set_value("", &"URL:Dibber")?;
    root.set_value("URL Protocol", &"")?;
    let (icon, _) = root.create_subkey("DefaultIcon")?;
    icon.set_value("", &format!("\"{exe}\",0"))?;
    open.set_value("", &command)
}

fn data_dir() -> Option<PathBuf> {
    Some(PathBuf::from(std::env::var_os("LOCALAPPDATA")?).join("Dibber"))
}

fn logo_path() -> Option<PathBuf> {
    Some(data_dir()?.join("toast-logo.png"))
}

fn write_logo() -> std::io::Result<()> {
    let Some(path) = logo_path() else {
        return Ok(());
    };
    if std::fs::read(&path).is_ok_and(|b| b == LOGO) {
        return Ok(());
    }
    std::fs::create_dir_all(path.parent().unwrap_or(Path::new(".")))?;
    std::fs::write(path, LOGO)
}

fn shortcut_path() -> Option<PathBuf> {
    Some(PathBuf::from(std::env::var_os("APPDATA")?).join("Microsoft\\Windows\\Start Menu\\Programs\\Dibber.lnk"))
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(Some(0)).collect()
}

fn ensure_shortcut(exe: &Path) -> windows::core::Result<()> {
    let Some(lnk) = shortcut_path() else {
        return Ok(());
    };
    let exe_str = exe.display().to_string();
    unsafe {
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        let link: IShellLinkW = CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER)?;
        let file: IPersistFile = link.cast()?;
        let lnk_w = wide(&lnk.display().to_string());
        if lnk.exists() && file.Load(PCWSTR(lnk_w.as_ptr()), windows::Win32::System::Com::STGM(0)).is_ok() {
            let mut buf = [0u16; 520];
            let mut same = false;
            if link.GetPath(&mut buf, std::ptr::null_mut(), 0).is_ok() {
                let len = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
                same = String::from_utf16_lossy(&buf[..len]).eq_ignore_ascii_case(&exe_str);
            }
            let id_ok = link.cast::<IPropertyStore>().is_ok_and(|s| {
                s.GetValue(&PKEY_AppUserModel_ID).is_ok_and(|v| v.to_string().eq_ignore_ascii_case(APP_ID))
            });
            if same && id_ok {
                return Ok(());
            }
        }
        link.SetPath(&HSTRING::from(exe_str.as_str()))?;
        link.SetIconLocation(&HSTRING::from(exe_str.as_str()), 0)?;
        link.SetDescription(&HSTRING::from("Dibber"))?;
        let store: IPropertyStore = link.cast()?;
        store.SetValue(&PKEY_AppUserModel_ID, &PROPVARIANT::from(APP_ID))?;
        store.Commit()?;
        if let Some(dir) = lnk.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        file.Save(PCWSTR(lnk_w.as_ptr()), true)?;
    }
    Ok(())
}

fn xml_escape(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;").replace('\'', "&apos;")
}

/// The toast's XML: a click opens `url` (protocol activation).
fn toast_xml(title: &str, body: &str, url: &str, logo: Option<&Path>) -> String {
    let image = logo
        .map(|p| {
            let src = format!("file:///{}", p.display().to_string().replace('\\', "/"));
            format!("<image placement=\"appLogoOverride\" hint-crop=\"circle\" src=\"{}\"/>", xml_escape(&src))
        })
        .unwrap_or_default();
    format!(
        "<toast launch=\"{}\" activationType=\"protocol\"><visual><binding template=\"ToastGeneric\">{image}\
         <text>{}</text><text>{}</text></binding></visual></toast>",
        xml_escape(url),
        xml_escape(title),
        xml_escape(body)
    )
}

/// Show a toast; the caller runs this on a background thread.
pub fn show(title: &str, body: &str, url: &str) -> windows::core::Result<()> {
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
    }
    let logo = logo_path().filter(|p| p.exists());
    let doc = XmlDocument::new()?;
    doc.LoadXml(&HSTRING::from(toast_xml(title, body, url, logo.as_deref())))?;
    let toast = ToastNotification::CreateToastNotification(&doc)?;
    ToastNotificationManager::CreateToastNotifierWithId(&HSTRING::from(APP_ID))?.Show(&toast)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn toast_xml_escapes_everything_it_is_given() {
        let x = toast_xml("a <b>", "x & \"y\"", "dibber://ticket/p%20q/T-1", None);
        assert!(x.contains("<text>a &lt;b&gt;</text>") && x.contains("x &amp; &quot;y&quot;"));
        assert!(x.contains("launch=\"dibber://ticket/p%20q/T-1\" activationType=\"protocol\""));
    }
}
