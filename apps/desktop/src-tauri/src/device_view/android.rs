// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! ADB supplies online candidates. Each capture comes from the selected
//! emulator process's own loopback control socket and launch registration.

use super::*;
use std::collections::{HashMap, HashSet};

mod control;

const ANDROID: LocalDeviceViewPlatform = LocalDeviceViewPlatform::Android;
const AD_LIMIT: u64 = 64 * 1024;

pub(super) fn discovery_dir() -> PathBuf {
    discovery_dir_with(|key| std::env::var_os(key).map(PathBuf::from))
}

pub(super) fn discovery_dir_with(lookup: impl Fn(&str) -> Option<PathBuf>) -> PathBuf {
    let var = |key: &str| lookup(key).filter(|p| p.is_absolute());
    #[cfg(windows)]
    let root = var("LOCALAPPDATA").map(|p| p.join("Temp"));
    #[cfg(target_os = "macos")]
    let root = var("HOME").map(|p| p.join("Library/Caches/TemporaryItems"));
    #[cfg(target_os = "linux")]
    let root = var("ANDROID_EMULATOR_DISCOVERY_DIR")
        .or_else(|| var("XDG_RUNTIME_DIR"))
        .or_else(|| {
            use std::os::unix::fs::MetadataExt as _;
            let uid = std::fs::metadata("/proc/self").ok()?.uid();
            let dir = PathBuf::from(format!("/run/user/{uid}"));
            dir.is_dir().then_some(dir)
        });
    #[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
    let root: Option<PathBuf> = None;
    root.or_else(|| var("ANDROID_EMULATOR_HOME"))
        .or_else(|| {
            var("ANDROID_PREFS_ROOT")
                .or_else(|| var("ANDROID_SDK_HOME"))
                .map(|p| {
                    let subdir = p.join(".android");
                    if subdir.is_dir() { subdir } else { p }
                })
        })
        .or_else(|| var("HOME").map(|p| p.join(".android")))
        .unwrap_or_default()
        .join("avd/running")
}

struct Advertisement {
    port: u16,
    pid: u32,
    launch: String,
    grpc_port: u16,
    token: Option<String>,
}

struct Instance {
    transport: u64,
    ad: Advertisement,
}

impl Instance {
    fn id(&self) -> String {
        format!(
            "{}.{}.{}.{}",
            self.ad.port, self.transport, self.ad.pid, self.ad.launch
        )
    }
}

fn candidates(bytes: &[u8]) -> Result<Vec<(u16, u64)>, CommandError> {
    let mut rows = std::str::from_utf8(bytes)
        .map_err(|_| unavailable())?
        .lines();
    if rows.next() != Some("List of devices attached") {
        return Err(unavailable());
    }
    let mut seen_ports = HashSet::new();
    let mut seen_ids = HashSet::new();
    let mut duplicate_ports = HashSet::new();
    let mut duplicate_ids = HashSet::new();
    let mut online = Vec::new();
    for row in rows {
        let mut fields = row.split_ascii_whitespace();
        let serial = fields.next().unwrap_or("");
        let state = fields.next();
        let port = serial
            .strip_prefix("emulator-")
            .and_then(|p| p.parse::<u16>().ok());
        if let Some(port) = port
            && !seen_ports.insert(port)
        {
            duplicate_ports.insert(port);
        }
        let mut usb = false;
        let mut ids = Vec::new();
        for field in fields {
            usb |= field.starts_with("usb:");
            if let Some(id) = field.strip_prefix("transport_id:") {
                let id = id.parse::<u64>().unwrap_or(0);
                if !seen_ids.insert(id) {
                    duplicate_ids.insert(id);
                }
                ids.push(id);
            }
        }
        if let (Some(port), [id]) = (port, ids.as_slice())
            && port != 0
            && *id != 0
            && !usb
            && state == Some("device")
            && serial == format!("emulator-{port}")
        {
            online.push((port, *id));
        }
    }
    online.retain(|(port, id)| !duplicate_ports.contains(port) && !duplicate_ids.contains(id));
    Ok(online)
}

// The directory path contains an emulator-generated UUID unique to each
// launch. Only that public identifier, the port, PID and transport reach the picker.
async fn advertisement(path: &Path) -> Option<Advertisement> {
    let filename = path.file_name()?.to_str()?;
    let pid = filename
        .strip_prefix("pid_")?
        .strip_suffix(".ini")?
        .parse::<u32>()
        .ok()?;
    if pid == 0 || filename != format!("pid_{pid}.ini") {
        return None;
    }
    let mut contents = String::new();
    tokio::fs::File::open(path)
        .await
        .ok()?
        .take(AD_LIMIT + 1)
        .read_to_string(&mut contents)
        .await
        .ok()?;
    if contents.len() as u64 > AD_LIMIT {
        return None;
    }
    let value = |key: &str| {
        let mut it = contents
            .lines()
            .filter_map(|line| line.split_once('='))
            .filter(|(k, _)| *k == key);
        let (_, value) = it.next()?;
        it.next().is_none().then_some(value)
    };
    let port = value("port.serial")?.parse::<u16>().ok()?;
    let jwks = Path::new(value("grpc.jwks")?);
    let uuid = jwks.file_name()?.to_str()?;
    if !udid(uuid) || jwks.parent()? != path.parent()?.join(pid.to_string()).join("jwks") {
        return None;
    }
    let grpc_port = value("grpc.port")?.parse::<u16>().ok()?;
    if grpc_port == 0 {
        return None;
    }
    let token = value("grpc.token").map(str::to_owned);
    Some(Advertisement {
        port,
        pid,
        launch: uuid.to_owned(),
        grpc_port,
        token,
    })
}

async fn inventory(dir: &Path, bytes: &[u8]) -> Result<Vec<Instance>, CommandError> {
    let rows = candidates(bytes)?;
    if rows.is_empty() || !dir.is_absolute() {
        return Ok(vec![]);
    }
    let mut entries = match tokio::fs::read_dir(dir).await {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(vec![]),
        Err(_) => return Err(unavailable()),
    };
    let mut ads = HashMap::new();
    while let Some(entry) = entries.next_entry().await.map_err(|_| unavailable())? {
        if entry.file_type().await.is_ok_and(|t| t.is_file())
            && let Some(ad) = advertisement(&entry.path()).await
        {
            ads.entry(ad.port)
                .and_modify(|v| *v = None)
                .or_insert(Some(ad));
        }
    }
    Ok(rows
        .into_iter()
        .filter_map(|(port, transport)| {
            Some(Instance {
                transport,
                ad: ads.remove(&port)??,
            })
        })
        .collect())
}

pub(super) async fn list(
    bytes: &[u8],
    dir: &Path,
) -> Result<Vec<LocalDeviceViewTarget>, CommandError> {
    let instances = inventory(dir, bytes).await?;
    let mut devices = Vec::new();
    // Bound concurrent control queries and time spent on old registrations.
    let mut pending = instances.into_iter().enumerate();
    let mut probes = tokio::task::JoinSet::new();
    let deadline = tokio::time::Instant::now() + TOOL_TIMEOUT;
    loop {
        while probes.len() < 4
            && let Some((index, instance)) = pending.next()
        {
            probes.spawn(async move {
                control::query(&instance, false).await.ok()?;
                Some((
                    index,
                    LocalDeviceViewTarget {
                        platform: ANDROID,
                        id: instance.id(),
                        name: format!("emulator-{}", instance.ad.port),
                    },
                ))
            });
        }
        match tokio::time::timeout_at(deadline, probes.join_next()).await {
            Ok(Some(Ok(Some(target)))) => devices.push(target),
            Ok(Some(_)) => {}
            _ => break,
        }
    }
    devices.sort_by_key(|(index, _)| *index);
    Ok(devices.into_iter().map(|(_, target)| target).collect())
}

pub(super) async fn capture(path: &Path, id: &str, dir: &Path) -> Result<Vec<u8>, CommandError> {
    let mut cmd = command(ANDROID, path);
    cmd.args(["devices", "-l"]);
    let rows = output(cmd, LIST_LIMIT, TOOL_TIMEOUT).await?;
    capture_listed(&rows, id, dir).await
}

async fn capture_listed(rows: &[u8], id: &str, dir: &Path) -> Result<Vec<u8>, CommandError> {
    let instance = inventory(dir, rows)
        .await?
        .into_iter()
        .find(|i| i.id() == id)
        .ok_or_else(missing)?;
    let bytes = control::query(&instance, true).await?;
    let current = advertisement(&dir.join(format!("pid_{}.ini", instance.ad.pid))).await;
    if !current.is_some_and(|ad| {
        ad.port == instance.ad.port
            && ad.launch == instance.ad.launch
            && ad.grpc_port == instance.ad.grpc_port
    }) {
        return Err(missing());
    }
    Ok(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn adb_candidates_require_a_unique_online_emulator_port_and_transport() {
        let listing = super::super::tests::ANDROID;
        assert_eq!(candidates(listing.as_bytes()).unwrap(), [(5554, 3)]);
        for extra in [
            "emulator-5554 offline transport_id:9",
            "192.0.2.1:5555 device transport_id:3",
            "emulator-5554 device usb:1 transport_id:12",
        ] {
            assert!(
                candidates(format!("{listing}{extra}\n").as_bytes())
                    .unwrap()
                    .is_empty()
            );
        }
        assert!(candidates(b"invalid header").is_err());
    }
}

#[cfg(test)]
mod receiver_tests;
