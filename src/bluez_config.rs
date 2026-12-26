//! BlueZ settings that pairing may need, in place only while pairing:
//!
//! - ExchangeMTU = 256. The Muse app on Android writes as much at once as the
//!   MTU allows, and Android refuses more than 512 bytes; BlueZ offers 517.
//! - No battery plugin. It reads a phone's battery level, which an iPhone
//!   allows only once bonded. Without these settings, `bluetooth` lets the
//!   phone bond for the time being instead.
//!
//! The SDK's installer changes these in /etc for good. Here, a root shell puts
//! them in /run, restarts Bluetooth, and undoes it when its input ends, so also
//! when this program is killed. A reboot removes them in any case.

use std::io::{BufRead, BufReader, Read};
use std::process::{Child, Command, Stdio};

const CONF: &str = "/run/steam-screenshot-muse-bluetooth.conf";

const SCRIPT: &str = r#"
trap '' INT TERM HUP
umask 022
dir=/run/systemd/system/bluetooth.service.d
unit=$dir/zz-steam-screenshot-muse.conf
conf=$1
undo() {
    rm -f "$unit" "$conf"
    rmdir "$dir" 2>/dev/null
    systemctl daemon-reload
    systemctl restart bluetooth.service
}
mkdir -p "$dir" && printf %s "$2" >"$conf" && printf %s "$3" >"$unit" &&
    systemctl daemon-reload && systemctl restart bluetooth.service || { undo; exit 1; }
echo ready
cat >/dev/null
undo
"#;

pub struct Temporary(Child);

impl Temporary {
    pub fn apply() -> Result<Temporary, String> {
        let unit = Command::new("systemctl")
            .args(["cat", "bluetooth.service"])
            .output()
            .map_err(|e| format!("systemctl: {e}"))?;
        let (command, conf_path) = command(&String::from_utf8_lossy(&unit.stdout))
            .ok_or("bluetooth.service is not as expected, so BlueZ's settings cannot be changed")?;
        let conf = match std::fs::read_to_string(&conf_path) {
            Ok(text) => text,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
            Err(e) => return Err(format!("{conf_path}: {e}")),
        };
        println!("Changing BlueZ's settings while pairing. Bluetooth restarts now and afterwards: controllers reconnect.");
        let mut child = Command::new("sudo")
            .args(["sh", "-c", SCRIPT, "sh", CONF, &with_mtu(&conf)])
            .arg(format!("[Service]\nExecStart=\nExecStart={command}\n"))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .map_err(|e| format!("sudo: {e}"))?;
        let mut line = String::new();
        let _ = BufReader::new(child.stdout.as_mut().expect("piped").by_ref()).read_line(&mut line);
        let temporary = Temporary(child);
        if line.trim() != "ready" {
            return Err("BlueZ's settings could not be changed. sudo needs a password: \
                        SteamOS has none until you set one with `passwd`"
                .to_string());
        }
        Ok(temporary)
    }
}

impl Drop for Temporary {
    fn drop(&mut self) {
        drop(self.0.stdin.take()); // the shell undoes it now
        let _ = self.0.wait();
    }
}

/// bluetoothd's command line with our settings, from the unit's text, and the
/// settings file it reads now. None if it is not plain enough to change safely.
fn command(unit: &str) -> Option<(String, String)> {
    let line = unit.lines().filter_map(|l| l.strip_prefix("ExecStart=")).rfind(|l| !l.trim().is_empty())?;
    if line.contains(['"', '\'', '\\', '$', '%', ';']) {
        return None;
    }
    let mut conf = "/etc/bluetooth/main.conf".to_string();
    let mut plugins = Vec::new();
    let mut command = Vec::new();
    let mut words = line.split_whitespace();
    while let Some(word) = words.next() {
        match word.split_once('=').unwrap_or((word, "")) {
            ("-f" | "--configfile", "") => conf = words.next()?.to_string(),
            ("--configfile", path) => conf = path.to_string(),
            ("-P" | "--noplugin", "") => plugins.push(words.next()?),
            ("--noplugin", names) => plugins.push(names),
            _ => command.push(word),
        }
    }
    if !plugins.iter().any(|p| p.split(',').any(|name| name == "battery")) {
        plugins.push("battery");
    }
    Some((format!("{} --configfile={CONF} --noplugin={}", command.join(" "), plugins.join(",")), conf))
}

/// main.conf with ExchangeMTU at most 256. A key set twice counts as last set,
/// also across groups of the same name, so ours goes into a group at the end.
fn with_mtu(conf: &str) -> String {
    format!("{}\n\n[GATT]\nExchangeMTU = 256\n", conf.trim_end())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn commands() {
        let steamos = "[Service]\nExecStart=/usr/lib/bluetooth/bluetoothd\nNotifyAccess=main\n";
        let (new, conf) = command(steamos).unwrap();
        assert_eq!(new, format!("/usr/lib/bluetooth/bluetoothd --configfile={CONF} --noplugin=battery"));
        assert_eq!(conf, "/etc/bluetooth/main.conf");
        let changed = format!("{steamos}ExecStart=\nExecStart=/bin/btd -E -f /etc/x.conf --noplugin=sap,battery\n");
        let (new, conf) = command(&changed).unwrap();
        assert_eq!(new, format!("/bin/btd -E --configfile={CONF} --noplugin=sap,battery"));
        assert_eq!(conf, "/etc/x.conf");
        assert!(command("ExecStart=/bin/sh -c 'x'").is_none());
        assert!(command("").is_none());
    }
}
