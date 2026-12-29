//! Where Steam keeps screenshots, and the names of the games they come from.
//!
//! Steam saves a screenshot as
//!   userdata/<account>/760/remote/<appid>/screenshots/<YYYYMMDDhhmmss>_<n>.jpg
//! with a smaller copy in screenshots/thumbnails/, which is not sent.

use std::fs;
use std::path::{Path, PathBuf};

pub struct Steam {
    pub dir: PathBuf,
    pub userdata: PathBuf,
}

impl Steam {
    /// Uses `dir` if given, else the first of the usual places that has a
    /// userdata/ folder.
    pub fn find(dir: Option<PathBuf>) -> Steam {
        let home = PathBuf::from(std::env::var_os("HOME").unwrap_or_default());
        let dir = dir.map(|d| expand_home(&d, &home)).unwrap_or_else(|| {
            [
                ".local/share/Steam", // SteamOS and most Linux installs
                ".steam/steam",
                ".var/app/com.valvesoftware.Steam/.local/share/Steam", // Flatpak
            ]
            .iter()
            .filter_map(|c| fs::canonicalize(home.join(c)).ok())
            .find(|p| p.join("userdata").is_dir())
            .unwrap_or_else(|| home.join(".local/share/Steam"))
        });
        let userdata = dir.join("userdata");
        Steam { dir, userdata }
    }

    /// The parts of `path` below userdata/, or None if it is not below it.
    fn parts(&self, path: &Path) -> Option<Vec<String>> {
        let rel = path.strip_prefix(&self.userdata).ok()?;
        Some(rel.components().map(|c| c.as_os_str().to_string_lossy().into_owned()).collect())
    }

    /// True for the folders from userdata/ down to a game's screenshots/.
    pub fn is_watch_dir(&self, path: &Path) -> bool {
        let Some(p) = self.parts(path) else { return false };
        const PATTERN: [Option<&str>; 5] = [None, Some("760"), Some("remote"), None, Some("screenshots")];
        p.len() <= PATTERN.len() && p.iter().zip(PATTERN).all(|(got, want)| want.is_none_or(|w| got == w))
    }

    pub fn is_screenshot(&self, path: &Path) -> bool {
        let Some(p) = self.parts(path) else { return false };
        let name = p.last().map(|n| n.to_ascii_lowercase()).unwrap_or_default();
        p.len() == 6
            && p[1] == "760"
            && p[2] == "remote"
            && p[4] == "screenshots"
            && [".jpg", ".jpeg", ".png"].iter().any(|e| name.ends_with(e))
    }

    pub fn game_name(&self, path: &Path) -> String {
        let Some(p) = self.parts(path).filter(|p| p.len() == 6) else {
            return "Screenshot".to_string();
        };
        let (account, appid) = (&p[0], &p[3]);
        if appid == "7" {
            return "Steam".to_string(); // the Steam client itself, outside a game
        }
        self.steam_name(appid)
            .or_else(|| self.shortcut_name(account, appid))
            .unwrap_or_else(|| format!("App {appid}"))
    }

    /// What tells the game of a screenshot from others, whatever its name in
    /// Steam becomes; None if the image is not in a screenshot folder. Games
    /// from one launcher share a folder, so those not from Steam go by the
    /// `title` of their window, else by the name of their shortcut.
    pub fn game_key(&self, path: &Path, title: Option<&str>) -> Option<String> {
        let p = self.parts(path).filter(|p| p.len() == 6)?;
        let (account, appid) = (&p[0], &p[3]);
        let name = if appid == "7" || self.steam_name(appid).is_some() {
            None
        } else {
            title.map(str::to_string).or_else(|| self.shortcut_name(account, appid))
        };
        Some(name.map_or_else(|| format!("app:{appid}"), |n| format!("game:{n}")))
    }

    /// The folder's number if the screenshot is not from one of Steam's own
    /// games that are installed.
    pub fn shortcut_folder(&self, path: &Path) -> Option<u32> {
        let appid = &self.parts(path).filter(|p| p.len() == 6)?[3];
        if appid == "7" || self.steam_name(appid).is_some() {
            return None;
        }
        appid.parse().ok()
    }

    /// The name of an installed game of Steam's own.
    fn steam_name(&self, appid: &str) -> Option<String> {
        self.library_dirs().iter().find_map(|lib| {
            let manifest = lib.join("steamapps").join(format!("appmanifest_{appid}.acf"));
            vdf_value(&read_text(&manifest)?, "name")
        })
    }

    fn library_dirs(&self) -> Vec<PathBuf> {
        let mut dirs = vec![self.dir.clone()];
        if let Some(text) = read_text(&self.dir.join("steamapps").join("libraryfolders.vdf")) {
            for tokens in text.lines().map(vdf_tokens) {
                if tokens.len() == 2 && tokens[0] == "path" {
                    let d = PathBuf::from(&tokens[1]);
                    if !dirs.contains(&d) {
                        dirs.push(d);
                    }
                }
            }
        }
        dirs
    }

    /// Name of the non-Steam game (a shortcut added to Steam) of a screenshot
    /// folder. The low 24 bits of the folder's number are those of the
    /// shortcut's 32-bit appid. The rest is 0, or a high byte that differs
    /// from the appid's (seen on SteamOS 3.9: folder 0x948036fb, appid
    /// 0xe58036fb).
    fn shortcut_name(&self, account: &str, folder: &str) -> Option<String> {
        let folder: u32 = folder.parse().ok()?;
        // Between the two are only the numbers of Steam's own games.
        if folder > 0xFF_FFFF && folder < 0x8000_0000 {
            return None;
        }
        let account_dir = self.userdata.join(account);
        // First the shortcuts there are now, with their current names, then
        // those Steam noted with the screenshots, some of them since removed.
        let mut names = fs::read(account_dir.join("config").join("shortcuts.vdf")).map(|d| shortcuts(&d)).unwrap_or_default();
        if let Some(text) = read_text(&account_dir.join("760").join("screenshots.vdf")) {
            names.extend(noted_shortcuts(&text));
        }
        let by = |mask: u32| names.iter().find(|(appid, _)| appid & mask == folder & mask);
        by(u32::MAX).or_else(|| by(0xFF_FFFF)).map(|(_, name)| name.clone())
    }
}

/// The appid and name of each shortcut in shortcuts.vdf, which is binary.
fn shortcuts(data: &[u8]) -> Vec<(u32, String)> {
    const APPID: &[u8] = b"\x02appid\x00";
    const NAME: &[u8] = b"\x01AppName\x00";
    let mut found = Vec::new();
    let mut rest = data;
    while let Some(at) = find(rest, APPID) {
        rest = &rest[at + APPID.len()..];
        let Some((id, after)) = rest.split_first_chunk::<4>() else { break };
        if let Some(name) = after.strip_prefix(NAME) {
            let name = name.split(|&b| b == 0).next().unwrap_or_default();
            if !name.is_empty() {
                found.push((u32::from_le_bytes(*id), String::from_utf8_lossy(name).into_owned()));
            }
        }
    }
    found
}

/// The same from the "shortcutnames" of screenshots.vdf, which lists them
/// under their 64-bit game id, (appid << 32) | 0x02000000.
fn noted_shortcuts(text: &str) -> Vec<(u32, String)> {
    let mut found = Vec::new();
    let mut in_names = false;
    for line in text.lines() {
        match vdf_tokens(line).as_slice() {
            [key] if key == "shortcutnames" => in_names = true,
            [gid, name] if in_names => {
                if let Ok(gid) = gid.parse::<u64>() {
                    found.push(((gid >> 32) as u32, name.clone()));
                }
            }
            [] if in_names && line.trim() == "}" => in_names = false,
            _ => {}
        }
    }
    found
}

/// "YYYY-MM-DD hh:mm:ss" from a name such as 20261215184200_1.jpg, else now.
pub fn shot_time(path: &Path) -> String {
    let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let d = name.as_bytes();
    if d.len() >= 14 && d[..14].iter().all(u8::is_ascii_digit) {
        let s = &name[..14];
        return format!("{}-{}-{} {}:{}:{}", &s[0..4], &s[4..6], &s[6..8], &s[8..10], &s[10..12], &s[12..14]);
    }
    now_local()
}

fn now_local() -> String {
    // SAFETY: time and localtime_r only write to the values given to them.
    unsafe {
        let t = libc::time(std::ptr::null_mut());
        let mut tm: libc::tm = std::mem::zeroed();
        libc::localtime_r(&t, &mut tm);
        format!(
            "{:04}-{:02}-{:02} {:02}:{:02}:{:02}",
            tm.tm_year + 1900,
            tm.tm_mon + 1,
            tm.tm_mday,
            tm.tm_hour,
            tm.tm_min,
            tm.tm_sec
        )
    }
}

fn expand_home(path: &Path, home: &Path) -> PathBuf {
    match path.strip_prefix("~") {
        Ok(rest) => home.join(rest),
        Err(_) => path.to_path_buf(),
    }
}

fn read_text(path: &Path) -> Option<String> {
    fs::read(path).ok().map(|b| String::from_utf8_lossy(&b).into_owned())
}

/// The quoted strings of one line of a text VDF file ("key" "value").
fn vdf_tokens(line: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut chars = line.chars();
    while let Some(c) = chars.next() {
        match c {
            '"' => {
                let mut s = String::new();
                while let Some(c) = chars.next() {
                    match c {
                        '"' => break,
                        '\\' => {
                            if let Some(e) = chars.next() {
                                s.push(match e {
                                    'n' => '\n',
                                    't' => '\t',
                                    other => other,
                                });
                            }
                        }
                        other => s.push(other),
                    }
                }
                tokens.push(s);
            }
            '/' if chars.clone().next() == Some('/') => break, // comment
            _ => {}
        }
    }
    tokens
}

/// The value of the first "key" "value" line with this key.
fn vdf_value(text: &str, key: &str) -> Option<String> {
    text.lines().map(vdf_tokens).find(|t| t.len() == 2 && t[0] == key).map(|mut t| t.remove(1))
}

fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack.windows(needle.len()).position(|w| w == needle)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn steam() -> Steam {
        Steam { dir: PathBuf::from("/s"), userdata: PathBuf::from("/s/userdata") }
    }

    #[test]
    fn paths() {
        let s = steam();
        assert!(s.is_watch_dir(Path::new("/s/userdata")));
        assert!(s.is_watch_dir(Path::new("/s/userdata/1/760/remote/42/screenshots")));
        assert!(!s.is_watch_dir(Path::new("/s/userdata/1/config")));
        assert!(!s.is_watch_dir(Path::new("/s/userdata/1/760/remote/42/screenshots/thumbnails")));
        assert!(s.is_screenshot(Path::new("/s/userdata/1/760/remote/42/screenshots/20261215184200_1.jpg")));
        assert!(!s.is_screenshot(Path::new("/s/userdata/1/760/remote/42/screenshots/thumbnails/a.jpg")));
        assert!(!s.is_screenshot(Path::new("/s/other/1/760/remote/42/screenshots/a.jpg")));
    }

    #[test]
    fn time_from_name() {
        assert_eq!(shot_time(Path::new("/x/20261215184200_1.jpg")), "2026-12-15 18:42:00");
    }

    #[test]
    fn vdf() {
        assert_eq!(vdf_tokens("\t\t\"name\"\t\t\"HELLDIVERS™ 2\""), vec!["name", "HELLDIVERS™ 2"]);
        assert_eq!(vdf_tokens("\"path\" \"C:\\\\Games\""), vec!["path", "C:\\Games"]);
        assert_eq!(vdf_value("\"a\"\n{\n\t\"name\"\t\"X\"\n}", "name").as_deref(), Some("X"));
    }

    #[test]
    fn shortcut_names() {
        let dir = std::env::temp_dir().join(format!("ssd-test-{}", std::process::id()));
        let shots = dir.join("userdata/1/760");
        fs::create_dir_all(&shots).unwrap();
        fs::write(
            shots.join("screenshots.vdf"),
            "\"screenshots\"\n{\n\t\"8402683\"\n\t{\n\t}\n\t\"shortcutnames\"\n\t{\n\
             \t\t\"16857130004083900416\"\t\t\"ProtonUp-Qt\"\n\
             \t\t\"16537278283402706944\"\t\t\"Battle.net\"\n\t}\n}\n",
        )
        .unwrap();
        let s = Steam { dir: dir.clone(), userdata: dir.join("userdata") };
        let shot = dir.join("userdata/1/760/remote/8402683/screenshots/20261215184200_1.jpg");
        assert_eq!(s.game_name(&shot), "Battle.net");
        let name = |folder: &str| s.game_name(&dir.join(format!("userdata/1/760/remote/{folder}/screenshots/a.jpg")));
        assert_eq!(name("99"), "App 99");
        assert_eq!(name("2491430651"), "Battle.net"); // 0x948036fb, another high byte
        assert_eq!(name("25179899"), "App 25179899"); // 0x18036fb, a Steam game's number

        let folder = |folder: &str| s.shortcut_folder(&dir.join(format!("userdata/1/760/remote/{folder}/screenshots/a.jpg")));
        fs::create_dir_all(dir.join("steamapps")).unwrap();
        fs::write(dir.join("steamapps/appmanifest_42.acf"), "\"AppState\"\n{\n\t\"name\"\t\"X\"\n}").unwrap();
        assert_eq!((folder("2491430651"), folder("42"), folder("7")), (Some(2491430651), None, None));

        let key = |folder: &str, title| s.game_key(&dir.join(format!("userdata/1/760/remote/{folder}/screenshots/a.jpg")), title);
        assert_eq!(key("42", None).as_deref(), Some("app:42"));
        assert_eq!(key("7", None).as_deref(), Some("app:7"));
        assert_eq!(key("99", None).as_deref(), Some("app:99")); // not installed any more
        assert_eq!(key("8402683", Some("Diablo IV")).as_deref(), Some("game:Diablo IV"));
        assert_eq!(key("8402683", None).as_deref(), Some("game:Battle.net"));
        assert_eq!(s.game_key(Path::new("/elsewhere/a.jpg"), None), None);

        // The current name wins over the one noted with the screenshots.
        fs::create_dir_all(dir.join("userdata/1/config")).unwrap();
        fs::write(
            dir.join("userdata/1/config/shortcuts.vdf"),
            b"\x00shortcuts\x00\x000\x00\x02appid\x00\xfb\x36\x80\xe5\x01AppName\x00Diablo IV\x00\x01Exe\x00x\x00\x08\x08\x08",
        )
        .unwrap();
        assert_eq!(name("2491430651"), "Diablo IV");
        assert_eq!(name("8402683"), "Diablo IV");
        assert_eq!(s.game_name(&dir.join("userdata/1/760/remote/15765101/screenshots/a.jpg")), "ProtonUp-Qt");
        fs::remove_dir_all(&dir).unwrap();
    }
}
