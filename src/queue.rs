//! Screenshots waiting to be sent, kept in a file so that they are still
//! sent after a restart:
//!   ~/.local/state/steam-screenshot-muse/queue  (one path per line, then a tab
//! and the title of the game's window, if known)

use std::collections::VecDeque;
use std::ffi::OsStr;
use std::fs;
use std::io::Write;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::sync::{Condvar, Mutex};

#[derive(Clone, Debug, PartialEq)]
pub struct Item {
    pub path: PathBuf,
    /// The title of the game's window when the screenshot was found.
    pub title: Option<String>,
}

impl Item {
    fn from_line(line: &[u8]) -> Item {
        let mut parts = line.splitn(2, |&b| b == b'\t');
        let path = PathBuf::from(OsStr::from_bytes(parts.next().unwrap_or_default()));
        Item { path, title: parts.next().map(|t| String::from_utf8_lossy(t).into_owned()) }
    }

    fn line(&self) -> Vec<u8> {
        let mut line = self.path.as_os_str().as_bytes().to_vec();
        if let Some(title) = &self.title {
            line.push(b'\t');
            line.extend_from_slice(title.as_bytes());
        }
        line.push(b'\n');
        line
    }
}

pub struct Queue {
    file: Option<PathBuf>,
    items: Mutex<VecDeque<Item>>,
    added: Condvar,
}

impl Queue {
    /// Opens the queue file, keeping the screenshots in it that still exist.
    pub fn open() -> Queue {
        let file = state_dir().map(|d| d.join("queue"));
        let items: VecDeque<Item> = file
            .as_ref()
            .and_then(|f| fs::read(f).ok())
            .map(|data| {
                data.split(|&b| b == b'\n')
                    .filter(|l| !l.is_empty())
                    .map(Item::from_line)
                    .filter(|i| i.path.is_file())
                    .collect()
            })
            .unwrap_or_default();
        Queue { file, items: Mutex::new(items), added: Condvar::new() }
    }

    pub fn len(&self) -> usize {
        self.items.lock().unwrap().len()
    }

    pub fn push(&self, item: Item) {
        let mut items = self.items.lock().unwrap();
        if !items.iter().any(|i| i.path == item.path) {
            items.push_back(item);
            self.save(&items);
            self.added.notify_all();
        }
    }

    /// The oldest screenshot, waiting for one if there is none.
    pub fn front(&self) -> Item {
        let items = self.items.lock().unwrap();
        let items = self.added.wait_while(items, |i| i.is_empty()).unwrap();
        items[0].clone()
    }

    pub fn remove(&self, path: &Path) {
        let mut items = self.items.lock().unwrap();
        items.retain(|i| i.path != path);
        self.save(&items);
    }

    fn save(&self, items: &VecDeque<Item>) {
        let Some(file) = &self.file else { return };
        let result = (|| {
            if let Some(dir) = file.parent() {
                fs::create_dir_all(dir)?;
            }
            let tmp = file.with_extension("tmp");
            let mut f = fs::File::create(&tmp)?;
            for item in items {
                f.write_all(&item.line())?;
            }
            f.sync_all()?;
            fs::rename(&tmp, file)
        })();
        if let Err(e) = result {
            println!("WARNING cannot save the queue to {}: {e}", file.display());
        }
    }
}

pub fn state_dir() -> Option<PathBuf> {
    let base = std::env::var_os("XDG_STATE_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".local/state")))?;
    Some(base.join("steam-screenshot-muse"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lines() {
        for title in [None, Some("ディアブロ IV".to_string())] {
            let item = Item { path: PathBuf::from("/a b/c.jpg"), title };
            let line = item.line();
            assert_eq!(Item::from_line(line.strip_suffix(b"\n").unwrap()), item);
        }
    }
}
