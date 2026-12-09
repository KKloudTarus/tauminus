// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! An ADB transport is only a candidate. QEMU's per-launch advertisement
//! names its PID and fresh JWKS directory. During discovery and capture the
//! guest must read a fresh challenge from host loopback (its 10.0.2.2 alias).
//! Release the challenge only on a connection owned by that exact host PID.

use super::*;
use std::collections::{HashMap, HashSet};
use std::net::{Ipv4Addr, SocketAddrV4};
use tokio::io::AsyncWriteExt as _;
use tokio::net::TcpListener;

const ANDROID: LocalDeviceViewPlatform = LocalDeviceViewPlatform::Android;
const AD_LIMIT: u64 = 64 * 1024;
const PROBE_TIMEOUT: Duration = Duration::from_secs(4);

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

#[derive(Debug)]
struct Instance {
    port: u16,
    transport: u64,
    pid: u32,
    launch: String,
}

impl Instance {
    fn id(&self) -> String {
        format!(
            "{}.{}.{}.{}",
            self.port, self.transport, self.pid, self.launch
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
// launch. Keep only that public identifier. Never expose advertisement tokens.
async fn advertisement(path: &Path) -> Option<(u16, u32, String)> {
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
    Some((port, pid, uuid.to_owned()))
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
            && let Some((port, pid, launch)) = advertisement(&entry.path()).await
        {
            ads.entry(port)
                .and_modify(|v| *v = None)
                .or_insert(Some((pid, launch)));
        }
    }
    Ok(rows
        .into_iter()
        .filter_map(|(port, transport)| {
            let (pid, launch) = ads.remove(&port)??;
            Some(Instance {
                port,
                transport,
                pid,
                launch,
            })
        })
        .collect())
}

pub(super) async fn list(
    path: &Path,
    bytes: &[u8],
    dir: &Path,
) -> Result<Vec<LocalDeviceViewTarget>, CommandError> {
    let instances = inventory(dir, bytes).await?;
    let mut devices = Vec::new();
    // A stale registration cannot delay every other guest. Bound concurrent
    // helpers and the total time spent waiting for unreachable guests.
    let mut pending = instances.into_iter().enumerate();
    let mut probes = tokio::task::JoinSet::new();
    let deadline = tokio::time::Instant::now() + TOOL_TIMEOUT;
    loop {
        while probes.len() < 4
            && let Some((index, instance)) = pending.next()
        {
            let path = path.to_owned();
            probes.spawn(async move {
                probe(&path, &instance, false).await.ok()?;
                Some((
                    index,
                    LocalDeviceViewTarget {
                        platform: ANDROID,
                        id: instance.id(),
                        name: format!("emulator-{}", instance.port),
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
    let instance = inventory(dir, &rows)
        .await?
        .into_iter()
        .find(|i| i.id() == id)
        .ok_or_else(missing)?;
    let bytes = probe(path, &instance, true).await?;
    let current = advertisement(&dir.join(format!("pid_{}.ini", instance.pid))).await;
    if current != Some((instance.port, instance.pid, instance.launch)) {
        return Err(missing());
    }
    Ok(bytes)
}

async fn probe(path: &Path, instance: &Instance, capture: bool) -> Result<Vec<u8>, CommandError> {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
        .await
        .map_err(|_| unavailable())?;
    let port = listener.local_addr().map_err(|_| unavailable())?.port();
    let request = format!("{:032x}", rand::random::<u128>());
    let nonce = format!("{:032x}", rand::random::<u128>());
    // exec-out binds one guest shell for the entire command, even across an
    // ADB daemon restart. Only that shell can echo the nonce before its PNG.
    let after = if capture { " && exec screencap -p" } else { "" };
    let script = format!(
        "v=$(toybox nc -w 3 -q 3 10.0.2.2 {port} </dev/null | head -c 64) && case \"$v\" in {request}*) ;; *) exit 1;; esac && printf '%s\\n' \"$v\"{after}"
    );
    let mut cmd = command(ANDROID, path);
    cmd.args([
        "-t",
        &instance.transport.to_string(),
        "exec-out",
        "sh",
        "-c",
        &script,
    ]);
    let authenticate = async {
        let (mut socket, peer) = listener.accept().await.map_err(|_| missing())?;
        let std::net::SocketAddr::V4(peer) = peer else {
            return Err(missing());
        };
        if !peer.ip().is_loopback() || !owner(instance.pid, peer, port).await {
            return Err(missing());
        }
        socket
            .write_all(format!("{request}{nonce}").as_bytes())
            .await
            .map_err(|_| missing())?;
        socket.shutdown().await.map_err(|_| missing())
    };
    let limit = if capture { PNG_LIMIT } else { 0 };
    let proof = tokio::time::timeout(PROBE_TIMEOUT, authenticate);
    let (_, mut bytes) = tokio::try_join!(
        async { proof.await.map_err(|_| missing())? },
        output(cmd, limit + request.len() + nonce.len() + 1, TOOL_TIMEOUT)
    )?;
    let prefix = format!("{request}{nonce}\n");
    if !bytes.starts_with(prefix.as_bytes()) || (!capture && bytes.len() != prefix.len()) {
        return Err(missing());
    }
    bytes.drain(..prefix.len());
    Ok(bytes)
}

#[cfg(target_os = "linux")]
async fn owner(pid: u32, peer: SocketAddrV4, port: u16) -> bool {
    // Match the client side of this established four-tuple, then the inode
    // held by the advertised PID. The peer may have already shut down writes.
    let local = format!("0100007F:{:04X}", peer.port());
    let remote = format!("0100007F:{port:04X}");
    let Ok(rows) = tokio::fs::read_to_string("/proc/net/tcp").await else {
        return false;
    };
    let Some(inode) = rows.lines().find_map(|line| {
        let mut fields = line.split_ascii_whitespace().skip(1);
        (fields.next()? == local && fields.next()? == remote)
            .then(|| fields.nth(6))
            .flatten()
    }) else {
        return false;
    };
    if inode == "0" {
        return false;
    }
    let wanted = PathBuf::from(format!("socket:[{inode}]"));
    let Ok(mut fds) = tokio::fs::read_dir(format!("/proc/{pid}/fd")).await else {
        return false;
    };
    while let Ok(Some(fd)) = fds.next_entry().await {
        if tokio::fs::read_link(fd.path())
            .await
            .is_ok_and(|p| p == wanted)
        {
            return true;
        }
    }
    false
}

#[cfg(any(windows, target_os = "macos"))]
async fn owner(pid: u32, peer: SocketAddrV4, port: u16) -> bool {
    let local = peer.to_string();
    let remote = format!("127.0.0.1:{port}");
    #[cfg(windows)]
    {
        let Some(root) = std::env::var_os("SystemRoot")
            .map(PathBuf::from)
            .filter(|p| p.is_absolute())
        else {
            return false;
        };
        let mut cmd = command(ANDROID, &root.join("System32/netstat.exe"));
        cmd.args(["-ano", "-p", "tcp"]);
        output(cmd, LIST_LIMIT, PROBE_TIMEOUT).await.is_ok_and(|b| {
            String::from_utf8_lossy(&b).lines().any(|line| {
                let mut f = line.split_ascii_whitespace();
                f.next() == Some("TCP")
                    && f.next() == Some(local.as_str())
                    && f.next() == Some(remote.as_str())
                    && f.nth(1).and_then(|n| n.parse().ok()) == Some(pid)
            })
        })
    }
    #[cfg(target_os = "macos")]
    {
        let mut cmd = command(ANDROID, Path::new("/usr/sbin/lsof"));
        cmd.args(["-nP", "-a", "-p", &pid.to_string(), "-i4TCP", "-Fn"]);
        let pair = format!("n{local}->{remote}");
        output(cmd, LIST_LIMIT, PROBE_TIMEOUT)
            .await
            .is_ok_and(|b| String::from_utf8_lossy(&b).lines().any(|s| s == pair))
    }
}

#[cfg(not(any(windows, target_os = "macos", target_os = "linux")))]
async fn owner(_: u32, _: SocketAddrV4, _: u16) -> bool {
    false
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
