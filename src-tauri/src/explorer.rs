//! The "Ultimate Convertor" submenu in Explorer's right-click menu.
//!
//! Everything lives under HKEY_CURRENT_USER, so no admin rights are needed:
//! - `SystemFileAssociations\\.ext\\shell\\UltimateConvertor` puts the submenu on each known extension,
//! - `UltimateConvertor.Menu.<kind>` holds the entries, shared by all extensions with the same targets.

#[cfg(windows)]
pub use imp::*;

#[cfg(windows)]
mod imp {
    use crate::formats::{self, Kind};
    use std::{io, path::Path};
    use winreg::{enums::HKEY_CURRENT_USER, RegKey};

    const CLASSES: &str = r"Software\Classes";
    const VERB: &str = "UltimateConvertor";
    const MENU: &str = "UltimateConvertor.Menu";
    /// Where a user's "off" is remembered, so an update doesn't bring the menu back.
    const PREFS: &str = r"Software\SkipIt\UltimateConvertor";

    fn hkcu() -> RegKey {
        RegKey::predef(HKEY_CURRENT_USER)
    }

    fn ext_verb(ext: &str) -> String {
        format!(r"SystemFileAssociations\.{ext}\shell\{VERB}")
    }

    /// GIFs also convert to video, so they need their own list.
    fn menu_name(kind: Kind, ext: &str) -> String {
        let name = match kind {
            Kind::Image if ext == "gif" => "gif",
            Kind::Image => "image",
            Kind::Video => "video",
            Kind::Audio => "audio",
            Kind::Data => "data",
            Kind::Document => "document",
        };
        format!("{MENU}.{name}")
    }

    fn write_verb(classes: &RegKey, path: &str, exe: &Path, menu: &str) -> io::Result<()> {
        let (key, _) = classes.create_subkey(path)?;
        key.set_value("MUIVerb", &"Ultimate Convertor")?;
        key.set_value("Icon", &format!("\"{}\"", exe.display()))?;
        key.set_value("ExtendedSubCommandsKey", &menu)?;
        // Without this Explorer hides the entry when more than 15 files are selected.
        key.set_value("MultiSelectModel", &"Player")
    }

    fn write_entry(menu: &RegKey, id: &str, label: &str, command: &str, separator: bool) -> io::Result<()> {
        let (key, _) = menu.create_subkey(format!(r"shell\{id}"))?;
        key.set_value("MUIVerb", &label)?;
        key.set_value("MultiSelectModel", &"Player")?;
        if separator {
            key.set_value("CommandFlags", &0x20u32)?; // ECF_SEPARATORBEFORE
        }
        key.create_subkey("command")?.0.set_value("", &command)
    }

    fn register_in(classes: &RegKey, exe: &Path) -> io::Result<()> {
        unregister_in(classes)?;
        let exe_arg = format!("\"{}\"", exe.display());
        let open = |menu: &RegKey, separator| {
            write_entry(menu, "99open", "Ultimate Convertor...", &format!("{exe_arg} \"%1\""), separator)
        };
        for (kind, ext) in formats::sources() {
            let menu = menu_name(kind, ext);
            write_verb(classes, &ext_verb(ext), exe, &menu)?;
            if classes.open_subkey(&menu).is_ok() {
                continue;
            }
            let (key, _) = classes.create_subkey(&menu)?;
            for (i, target) in formats::targets(kind, ext).iter().enumerate() {
                let command = format!("{exe_arg} --convert {target} \"%1\"");
                write_entry(&key, &format!("{i:02}{target}"), &target.to_uppercase(), &command, false)?;
            }
            open(&key, true)?;
        }
        // Folders open in the app, where the format is picked.
        let (key, _) = classes.create_subkey(format!(r"Directory\shell\{VERB}"))?;
        key.set_value("MUIVerb", &"Ultimate Convertor...")?;
        key.set_value("Icon", &exe_arg)?;
        key.set_value("MultiSelectModel", &"Player")?;
        key.create_subkey("command")?.0.set_value("", &format!("{exe_arg} \"%1\""))
    }

    fn delete(classes: &RegKey, path: &str) -> io::Result<()> {
        match classes.delete_subkey_all(path) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
            _ => Ok(()),
        }
    }

    fn unregister_in(classes: &RegKey) -> io::Result<()> {
        for (kind, ext) in formats::sources() {
            delete(classes, &ext_verb(ext))?;
            delete(classes, &menu_name(kind, ext))?;
            // Leave no empty keys behind; these fail (and stay) when someone else uses them.
            let _ = classes.delete_subkey(format!(r"SystemFileAssociations\.{ext}\shell"));
            let _ = classes.delete_subkey(format!(r"SystemFileAssociations\.{ext}"));
        }
        delete(classes, &format!(r"Directory\shell\{VERB}"))
    }

    /// Explorer caches associations; tell it they changed.
    fn notify() {
        #[link(name = "shell32")]
        extern "system" {
            fn SHChangeNotify(event: i32, flags: u32, a: *const std::ffi::c_void, b: *const std::ffi::c_void);
        }
        const SHCNE_ASSOCCHANGED: i32 = 0x0800_0000;
        unsafe { SHChangeNotify(SHCNE_ASSOCCHANGED, 0, std::ptr::null(), std::ptr::null()) };
    }

    pub fn register() -> io::Result<()> {
        let exe = std::env::current_exe()?;
        let (classes, _) = hkcu().create_subkey(CLASSES)?;
        register_in(&classes, &exe)?;
        notify();
        Ok(())
    }

    pub fn unregister() -> io::Result<()> {
        let (classes, _) = hkcu().create_subkey(CLASSES)?;
        unregister_in(&classes)?;
        notify();
        Ok(())
    }

    /// On unless the user turned it off in the app.
    pub fn wanted() -> bool {
        hkcu().open_subkey(PREFS).and_then(|k| k.get_value::<u32, _>("ExplorerMenu")).map_or(true, |v| v != 0)
    }

    pub fn is_enabled() -> bool {
        hkcu().open_subkey(format!(r"{CLASSES}\Directory\shell\{VERB}")).is_ok()
    }

    pub fn set_enabled(on: bool) -> Result<(), String> {
        let save = || -> io::Result<()> {
            hkcu().create_subkey(PREFS)?.0.set_value("ExplorerMenu", &u32::from(on))?;
            if on { register() } else { unregister() }
        };
        save().map_err(|e| e.to_string())
    }

    #[cfg(test)]
    pub mod tests {
        use super::*;

        /// Writes the whole menu under a scratch key, checks it, and removes it again.
        #[test]
        fn menu_registers_and_cleans_up() {
            let root = format!(r"Software\UltimateConvertorTest{}", std::process::id());
            let (classes, _) = hkcu().create_subkey(&root).unwrap();
            // Someone else's verb on the same extension must survive.
            classes.create_subkey(r"SystemFileAssociations\.png\shell\Other").unwrap();

            register_in(&classes, Path::new(r"C:\Apps\My App\uc.exe")).unwrap();
            let verb = classes.open_subkey(ext_verb("heic")).unwrap();
            let menu: String = verb.get_value("ExtendedSubCommandsKey").unwrap();
            let command: String =
                classes.open_subkey(format!(r"{menu}\shell\00jpg\command")).unwrap().get_value("").unwrap();
            assert_eq!(command, r#""C:\Apps\My App\uc.exe" --convert jpg "%1""#);
            for (kind, ext) in formats::sources() {
                let shell = classes.open_subkey(format!(r"{}\shell", menu_name(kind, ext))).unwrap();
                let entries = shell.enum_keys().count();
                assert_eq!(entries, formats::targets(kind, ext).len() + 1, "{ext}");
                assert!(entries <= 16, "Explorer shows at most 16 entries ({ext})");
            }

            unregister_in(&classes).unwrap();
            let left: Vec<String> = classes.enum_keys().map(Result::unwrap).collect();
            assert_eq!(left, ["Directory", "SystemFileAssociations"]);
            let exts: Vec<String> =
                classes.open_subkey("SystemFileAssociations").unwrap().enum_keys().map(Result::unwrap).collect();
            assert_eq!(exts, [".png"]);
            hkcu().delete_subkey_all(&root).unwrap();
        }
    }
}

#[cfg(not(windows))]
mod stub {
    pub fn register() -> std::io::Result<()> {
        Ok(())
    }
    pub fn unregister() -> std::io::Result<()> {
        Ok(())
    }
    pub fn wanted() -> bool {
        false
    }
    pub fn is_enabled() -> bool {
        false
    }
    pub fn set_enabled(_: bool) -> Result<(), String> {
        Err("Only available on Windows".into())
    }
}
#[cfg(not(windows))]
pub use stub::*;
