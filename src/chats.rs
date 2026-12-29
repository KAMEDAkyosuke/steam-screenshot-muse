//! Which of Muse's chats to send to, and the side chat of each game:
//!   ~/.local/state/steam-screenshot-muse/side-chats.json  (game -> session ID)

use std::fs;

use serde_json::{Map, Value};

use crate::pairing::Store;
use crate::session::random;

/// The meaning of MUSE_SESSION_ID.
#[derive(Clone, Debug, PartialEq)]
pub enum Chat {
    Main,
    /// One side chat, by its session ID.
    Side(String),
    /// A side chat for each game.
    PerGame,
}

impl Chat {
    pub fn parse(value: Option<&str>) -> Result<Chat, String> {
        match value {
            None => Ok(Chat::Main),
            Some(v) if v.eq_ignore_ascii_case("main") => Ok(Chat::Main),
            Some(v) if v.eq_ignore_ascii_case("per-game") => Ok(Chat::PerGame),
            Some(v) if valid_id(v) => Ok(Chat::Side(v.to_string())),
            Some(_) => {
                Err("MUSE_SESSION_ID must be main, per-game, or an ID of 1 to 64 letters, digits and dashes".to_string())
            }
        }
    }
}

fn valid_id(id: &str) -> bool {
    (1..=64).contains(&id.len()) && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
}

/// The session ID of a game's side chat. A new one is made, and is on the disk
/// before it is used, if the game has none or if it is `refused`: Muse refuses
/// a chat that was deleted.
pub fn of_game(store: &Store, game: &str, refused: Option<&str>) -> Result<String, String> {
    let _lock = store.lock()?;
    let path = store.dir().join("side-chats.json");
    let error = |e: String| format!("{}: {e}", path.display());
    // A file that cannot be read is not replaced: the other games' chats are in it.
    let mut chats: Map<String, Value> = match fs::read(&path) {
        Ok(data) => serde_json::from_slice(&data).map_err(|e| error(e.to_string()))?,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Map::new(),
        Err(e) => return Err(error(e.to_string())),
    };
    if let Some(id) = chats.get(game).and_then(Value::as_str).filter(|id| valid_id(id) && Some(*id) != refused) {
        return Ok(id.to_string());
    }
    let id = uuid();
    chats.insert(game.to_string(), id.as_str().into());
    store.write(&path, &Value::Object(chats))?;
    println!("INFO new side chat for {game}: {id}");
    Ok(id)
}

/// A random (version 4) UUID.
fn uuid() -> String {
    let mut b: [u8; 16] = random();
    b[6] = (b[6] & 0x0F) | 0x40;
    b[8] = (b[8] & 0x3F) | 0x80;
    let hex = |part: &[u8]| part.iter().map(|b| format!("{b:02x}")).collect::<String>();
    [&b[..4], &b[4..6], &b[6..8], &b[8..10], &b[10..]].map(hex).join("-")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pairing::tests::temp_dir;

    #[test]
    fn settings() {
        assert_eq!(Chat::parse(None), Ok(Chat::Main));
        assert_eq!(Chat::parse(Some("main")), Ok(Chat::Main));
        assert_eq!(Chat::parse(Some("per-game")), Ok(Chat::PerGame));
        let id = uuid();
        assert_eq!((id.len(), id.as_bytes()[14]), (36, b'4'));
        assert_eq!(Chat::parse(Some(&id)), Ok(Chat::Side(id.clone())));
        assert!(Chat::parse(Some("per_game")).is_err());
        assert!(Chat::parse(Some(&"a".repeat(65))).is_err());
    }

    #[test]
    fn games_keep_their_chats() {
        let dir = temp_dir("chats");
        let store = Store::open(dir.join("state"));
        let a = of_game(&store, "app:42", None).unwrap();
        let b = of_game(&store, "game:ディアブロ IV", None).unwrap();
        assert_ne!(a, b);
        assert_eq!(of_game(&store, "app:42", None).unwrap(), a);

        // Only the refused one is replaced, and only once.
        let new = of_game(&store, "app:42", Some(&a)).unwrap();
        assert_ne!(new, a);
        assert_eq!(of_game(&store, "app:42", Some(&a)).unwrap(), new);
        assert_eq!(of_game(&store, "game:ディアブロ IV", None).unwrap(), b);

        let file = store.dir().join("side-chats.json");
        fs::write(&file, "{broken").unwrap();
        assert!(of_game(&store, "app:42", None).is_err());
        assert_eq!(fs::read(&file).unwrap(), b"{broken");
        fs::remove_dir_all(&dir).unwrap();
    }
}
