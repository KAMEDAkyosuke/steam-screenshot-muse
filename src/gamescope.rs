//! The title of the running game's window, from gamescope, which shows the
//! games in SteamOS's Game Mode. A game started from a launcher, such as
//! Battle.net, has only the launcher's name in Steam; its window has its own.
//!
//! gamescope lists the windows on the root window of its first X display, as
//! (window, appid, process ID). The windows can be on its other displays.

use std::sync::mpsc;
use std::thread;
use std::time::Duration;

use x11rb::connection::Connection;
use x11rb::protocol::xproto::{Atom, AtomEnum, ConnectionExt, Window};
use x11rb::rust_connection::RustConnection;

const LIMIT: Duration = Duration::from_secs(2);
const LONGEST: usize = 100;

/// The title of the window of the non-Steam game with this screenshot folder
/// (see steam.rs), or None outside Game Mode or if the game has ended.
pub fn window_title(folder: u32) -> Option<String> {
    // In a thread, so that an X server that hangs does not stop everything.
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || tx.send(find_title(folder)));
    rx.recv_timeout(LIMIT).ok().flatten()
}

struct Display {
    x: RustConnection,
    root: Window,
}

impl Display {
    fn open(number: u32) -> Option<Display> {
        let (x, screen) = x11rb::connect(Some(&format!(":{number}"))).ok()?;
        let root = x.setup().roots.get(screen)?.root;
        Some(Display { x, root })
    }

    fn atom(&self, name: &str) -> Option<Atom> {
        let atom = self.x.intern_atom(true, name.as_bytes()).ok()?.reply().ok()?.atom;
        (atom != 0).then_some(atom)
    }

    fn numbers(&self, window: Window, name: &str) -> Option<Vec<u32>> {
        let reply = self.x.get_property(false, window, self.atom(name)?, AtomEnum::ANY, 0, 1024).ok()?.reply().ok()?;
        reply.value32().map(Iterator::collect)
    }

    fn bytes(&self, window: Window, property: Atom) -> Option<Vec<u8>> {
        Some(self.x.get_property(false, window, property, AtomEnum::ANY, 0, 1024).ok()?.reply().ok()?.value)
    }

    /// The window's title, if it is the listed one: another display can have
    /// a window with the same number.
    fn title(&self, w: &Listed) -> Option<String> {
        let class = self.bytes(w.window, AtomEnum::WM_CLASS.into()).unwrap_or_default();
        let pid = self.numbers(w.window, "_NET_WM_PID").and_then(|p| p.first().copied());
        let named = class.split(|&b| b == 0).any(|c| c == format!("steam_app_{}", w.appid).as_bytes());
        if !named && pid != Some(w.pid) {
            return None;
        }
        self.atom("_NET_WM_NAME").and_then(|a| clean(&self.bytes(w.window, a)?))
    }
}

#[derive(Debug, PartialEq)]
struct Listed {
    window: Window,
    appid: u32,
    pid: u32,
}

fn find_title(folder: u32) -> Option<String> {
    let mut numbers: Vec<u32> = std::fs::read_dir("/tmp/.X11-unix")
        .ok()?
        .flatten()
        .filter_map(|e| e.file_name().to_str()?.strip_prefix('X')?.parse().ok())
        .collect();
    numbers.sort_unstable();
    let displays: Vec<Display> = numbers.into_iter().filter_map(Display::open).collect();
    let (list, focused) = displays.iter().find_map(|d| {
        let list = d.numbers(d.root, "GAMESCOPE_FOCUSABLE_WINDOWS").filter(|l| !l.is_empty())?;
        Some((list, d.numbers(d.root, "GAMESCOPE_FOCUSED_WINDOW").and_then(|w| w.first().copied())))
    })?;
    windows_of(folder, &list, focused).iter().find_map(|w| displays.iter().find_map(|d| d.title(w)))
}

/// The game's windows in gamescope's list, the one in front first.
fn windows_of(folder: u32, list: &[u32], focused: Option<Window>) -> Vec<Listed> {
    let mut windows: Vec<Listed> = list
        .as_chunks()
        .0
        .iter()
        .map(|&[window, appid, pid]| Listed { window, appid, pid })
        .filter(|w| w.appid & 0xFF_FFFF == folder & 0xFF_FFFF)
        .collect();
    windows.sort_by_key(|w| Some(w.window) != focused);
    windows
}

/// A title as one line of a sensible length, or None if nothing is left.
fn clean(title: &[u8]) -> Option<String> {
    let title = String::from_utf8_lossy(title);
    let title: String = title.chars().map(|c| if c.is_control() { ' ' } else { c }).collect();
    let title: String = title.split_whitespace().collect::<Vec<_>>().join(" ").chars().take(LONGEST).collect();
    (!title.is_empty()).then_some(title)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn picks_the_games_window() {
        // As seen on a Steam Machine: Diablo IV from Battle.net, and Steam itself.
        let list = [52428803, 3850385147, 5777, 31457333, 769, 2450];
        let game = Listed { window: 52428803, appid: 3850385147, pid: 5777 };
        for folder in [2491430651, 8402683] {
            assert_eq!(windows_of(folder, &list, Some(52428803)), [Listed { ..game }]);
        }
        assert_eq!(windows_of(99, &list, None), []);
        // The launcher is still open behind the game.
        let list = [1, 3850385147, 10, 2, 3850385147, 20];
        assert_eq!(windows_of(8402683, &list, Some(2))[0].window, 2);
    }

    #[test]
    fn titles() {
        assert_eq!(clean("ディアブロ IV".as_bytes()).as_deref(), Some("ディアブロ IV"));
        assert_eq!(clean(b" a\tb\n c ").as_deref(), Some("a b c"));
        assert_eq!(clean(b" \n"), None);
        assert_eq!(clean("あ".repeat(200).as_bytes()).unwrap().chars().count(), LONGEST);
    }
}
