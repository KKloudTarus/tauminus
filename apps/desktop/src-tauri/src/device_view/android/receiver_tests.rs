// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

use super::*;
use prost::Message as _;
use prost::bytes::Bytes;
use std::fs;
use std::io::Write as _;
use std::net::{Ipv4Addr, Ipv6Addr};
use tokio::io::AsyncWriteExt as _;
use tokio::net::{TcpListener, TcpStream};

const LAUNCH: &str = "ee15cea7-7ac0-4b12-9aa6-a14c18dfa52d";
const SECOND_LAUNCH: &str = "ae15cea7-7ac0-4b12-9aa6-a14c18dfa52d";
const LISTING: &[u8] = b"List of devices attached\nemulator-5554 device transport_id:3\nemulator-5556 device transport_id:4\nemulator-5558 device transport_id:5\n192.0.2.9:5555 device transport_id:6\n";
const FIRST: &str =
    "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII=";
const SECOND: &str =
    "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAIAAACQd1PeAAAADElEQVR4nGP4z8AAAAMBAQDJ/pLvAAAAAElFTkSuQmCC";

fn registration(dir: &Path, pid: u32, serial: u16, grpc: u16, launch: &str) -> String {
    let auth = if serial == 5556 {
        let jwks = dir.join(pid.to_string()).join("jwks").join(launch);
        format!(
            "grpc.jwks={}\ngrpc.jwk_active={}\n",
            jwks.display(),
            jwks.join("active.jwk").display()
        )
    } else {
        format!("grpc.token=fixture-{serial}-{launch}\n")
    };
    format!("port.serial={serial}\ngrpc.port={grpc}\n{auth}")
}

fn record(dir: &Path, serial: u16, event: &str) {
    let mut log = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(dir.join(format!("events-{serial}")))
        .unwrap();
    writeln!(log, "{event}").unwrap();
}

fn jwt_is_valid(header: &tauri::http::HeaderMap, active: &Path, method: &str) -> bool {
    use base64::engine::general_purpose::URL_SAFE_NO_PAD as B64;
    use serde_json::{Value, json};
    let verify = || -> Option<bool> {
        let token = header
            .get("authorization")?
            .to_str()
            .ok()?
            .strip_prefix("Bearer ")?;
        let (signed, signature) = token.rsplit_once('.')?;
        let (head, claims) = signed.split_once('.')?;
        let head: Value = serde_json::from_slice(&B64.decode(head).ok()?).ok()?;
        let claims: Value = serde_json::from_slice(&B64.decode(claims).ok()?).ok()?;
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .ok()?
            .as_secs();
        let expiry = claims["exp"].as_u64()?;
        if head["alg"] != "ES256"
            || claims["iss"] != "tauminus"
            || claims["aud"] != json!([method])
            || claims["iat"].as_u64()? > now
            || expiry <= now
            || expiry > now + 60
        {
            return Some(false);
        }
        let set: Value = serde_json::from_slice(&fs::read(active).ok()?).ok()?;
        let key = set["keys"]
            .as_array()?
            .iter()
            .find(|k| k["kid"] == head["kid"])?;
        let mut public = vec![4];
        public.extend(B64.decode(key["x"].as_str()?).ok()?);
        public.extend(B64.decode(key["y"].as_str()?).ok()?);
        Some(
            ring::signature::UnparsedPublicKey::new(
                &ring::signature::ECDSA_P256_SHA256_FIXED,
                public,
            )
            .verify(signed.as_bytes(), &B64.decode(signature).ok()?)
            .is_ok(),
        )
    };
    verify() == Some(true)
}

async fn acknowledge_public_keys(dir: PathBuf, root: PathBuf) {
    loop {
        let mut keys = Vec::new();
        for entry in fs::read_dir(&dir).unwrap().flatten() {
            if entry.file_name().to_string_lossy().starts_with("tauminus-")
                && let Ok(bytes) = fs::read(entry.path())
                && let Ok(set) = serde_json::from_slice::<serde_json::Value>(&bytes)
                && let Some(public) = set["keys"].as_array()
            {
                assert!(public.iter().all(|jwk| jwk.get("d").is_none()));
                keys.extend(public.iter().cloned());
            }
        }
        if root.join("no-ack").exists() {
            keys.clear();
        }
        let _ = fs::write(
            dir.join("active.jwk"),
            serde_json::json!({"keys":keys}).to_string(),
        );
        tokio::time::sleep(Duration::from_millis(15)).await;
    }
}

async fn serve(socket: TcpStream, dir: PathBuf, serial: u16) {
    let mut first = [0];
    if socket.peek(&mut first).await.unwrap_or(0) == 0 {
        record(&dir, serial, "closed before sending bytes");
        return;
    }
    let mut connection = h2::server::handshake(socket).await.unwrap();
    while let Some(Ok((request, mut response))) = connection.accept().await {
        let dir = dir.clone();
        tokio::spawn(async move {
            let (headers, mut body) = request.into_parts();
            let method = headers.uri.path();
            let valid = if serial == 5556 {
                let active = dir
                    .join(std::process::id().to_string())
                    .join("jwks")
                    .join(SECOND_LAUNCH)
                    .join("active.jwk");
                jwt_is_valid(&headers.headers, &active, method)
            } else {
                headers
                    .headers
                    .get("authorization")
                    .and_then(|v| v.to_str().ok())
                    == Some(format!("Bearer fixture-{serial}-{LAUNCH}").as_str())
            };
            if !valid || dir.join(format!("deny-{serial}")).exists() {
                record(
                    &dir,
                    serial,
                    if valid {
                        "policy refused verified client"
                    } else {
                        "invalid credential"
                    },
                );
                let status = if valid { "7" } else { "16" };
                let hdr = tauri::http::Response::builder()
                    .header("content-type", "application/grpc")
                    .header("grpc-status", status)
                    .body(())
                    .unwrap();
                response.send_response(hdr, true).unwrap();
                return;
            }
            assert_eq!(headers.headers["te"], "trailers");
            assert_eq!(headers.headers["content-type"], "application/grpc");
            assert_eq!(body.data().await.unwrap().unwrap().as_ref(), &[0; 5]);
            record(&dir, serial, method);
            let mut message = Vec::new();
            match method {
                control::STATUS => {}
                control::SCREEN => {
                    let png = STANDARD
                        .decode(if serial == 5554 { FIRST } else { SECOND })
                        .unwrap();
                    control::Image {
                        image: Bytes::from(png),
                    }
                    .encode(&mut message)
                    .unwrap();
                    if let Ok(bytes) = fs::read(dir.join(format!("replace-{serial}"))) {
                        fs::write(dir.join(format!("pid_{}.ini", std::process::id())), bytes)
                            .unwrap();
                    }
                }
                _ => panic!("unexpected RPC"),
            }
            let mut data = vec![0];
            data.extend_from_slice(&(message.len() as u32).to_be_bytes());
            data.extend_from_slice(&message);
            let headers = tauri::http::Response::builder()
                .header("content-type", "application/grpc")
                .body(())
                .unwrap();
            let mut send = response.send_response(headers, false).unwrap();
            send.send_data(Bytes::from(data), false).unwrap();
            let mut trailers = tauri::http::HeaderMap::new();
            let code = if dir.join("failed-status").exists() {
                "13"
            } else {
                "0"
            };
            trailers.insert("grpc-status", tauri::http::HeaderValue::from_static(code));
            send.send_trailers(trailers).unwrap();
        });
    }
}

// The parent starts this exact test in two processes. Ownership must come
// from the OS for each accepted control connection, including on Windows.
#[tokio::test]
#[ignore = "child process for the local emulator control-channel fixture"]
async fn emulator_process() {
    let Some(dir) = std::env::var_os("TAUMINUS_TEST_EMULATOR_INSTANCE") else {
        return;
    };
    let dir = PathBuf::from(dir);
    let serial: u16 = std::env::var("TAUMINUS_TEST_EMULATOR_PORT")
        .unwrap()
        .parse()
        .unwrap();
    let socket = if serial == 5556 {
        TcpListener::bind((Ipv6Addr::LOCALHOST, 0)).await.ok()
    } else {
        None
    };
    let socket = match socket {
        Some(s) => s,
        None => TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap(),
    };
    let grpc = socket.local_addr().unwrap().port();
    let pid = std::process::id();
    let launch = if serial == 5554 {
        LAUNCH
    } else {
        SECOND_LAUNCH
    };
    if serial == 5556 {
        let key_dir = dir.join(pid.to_string()).join("jwks").join(launch);
        fs::create_dir_all(&key_dir).unwrap();
        tokio::spawn(acknowledge_public_keys(key_dir, dir.clone()));
    }
    fs::write(
        dir.join(format!("pid_{pid}.ini")),
        registration(&dir, pid, serial, grpc, launch),
    )
    .unwrap();
    fs::write(dir.join(format!("control-{serial}")), grpc.to_string()).unwrap();
    // Both guests use the same external Wi-Fi process. It owns the guest
    // network sockets and has no part in either receiver's screenshot RPC.
    let wifi: u16 = std::env::var("TAUMINUS_TEST_SHARED_WIFI")
        .unwrap()
        .parse()
        .unwrap();
    let mut network = TcpStream::connect((Ipv4Addr::LOCALHOST, wifi))
        .await
        .unwrap();
    network.write_all(&serial.to_be_bytes()).await.unwrap();
    assert_eq!(network.read_u16().await.unwrap(), serial);
    while let Ok((client, _)) = socket.accept().await {
        tokio::spawn(serve(client, dir.clone(), serial));
    }
}

struct Fixture(PathBuf);
impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[tokio::test]
async fn shared_wifi_keeps_each_emulator_on_its_own_control_socket() {
    let fixture =
        Fixture(std::env::temp_dir().join(format!("tauminus-avd-{:x}", rand::random::<u128>())));
    fs::create_dir(&fixture.0).unwrap();
    let dir = fixture.0.as_path();
    let dirs = [dir.to_path_buf()];
    let wifi = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let mut children = Vec::new();
    let outside = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    for serial in [5554, 5556] {
        let child = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "device_view::android::receiver_tests::emulator_process",
                "--ignored",
            ])
            .env("TAUMINUS_TEST_EMULATOR_INSTANCE", dir)
            .env("TAUMINUS_TEST_EMULATOR_PORT", serial.to_string())
            .env(
                "TAUMINUS_TEST_SHARED_WIFI",
                wifi.local_addr().unwrap().port().to_string(),
            )
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        children.push(child);
        let (mut guest, _) = tokio::time::timeout(Duration::from_secs(15), wifi.accept())
            .await
            .unwrap()
            .unwrap();
        let packet = guest.read_u16().await.unwrap();
        let mut translated = TcpStream::connect(outside.local_addr().unwrap())
            .await
            .unwrap();
        let (mut destination, _) = outside.accept().await.unwrap();
        translated.write_u16(packet).await.unwrap();
        let received = destination.read_u16().await.unwrap();
        assert_eq!(received, serial);
        let (from, to) = (
            translated.local_addr().unwrap(),
            translated.peer_addr().unwrap(),
        );
        assert!(control::owns_socket(std::process::id(), from, to).await);
        assert!(!control::owns_socket(children.last().unwrap().id().unwrap(), from, to).await);
        guest.write_u16(received).await.unwrap();
    }
    let targets = list(LISTING, &dirs).await.unwrap();
    assert_eq!(
        targets.iter().map(|t| t.name.as_str()).collect::<Vec<_>>(),
        ["emulator-5554", "emulator-5556"]
    );
    for (target, pixel) in targets.iter().zip([FIRST, SECOND]) {
        let frame = capture_listed(LISTING, &target.id, &dirs).await.unwrap();
        assert!(png(&frame));
        assert_eq!(STANDARD.encode(frame), pixel);
    }
    let logs = |serial| fs::read_to_string(dir.join(format!("events-{serial}"))).unwrap();
    assert_eq!(
        logs(5554),
        format!("{}\n{}\n", control::STATUS, control::SCREEN)
    );
    assert_eq!(logs(5556), logs(5554));
    let keys = dir
        .join(children[1].id().unwrap().to_string())
        .join("jwks")
        .join(SECOND_LAUNCH);
    let published = || {
        fs::read_dir(&keys)
            .unwrap()
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().starts_with("tauminus-"))
            .count()
    };
    assert_eq!(published(), 0);
    for (n, target) in targets.iter().enumerate() {
        let serial = [5554, 5556][n];
        let deny = dir.join(format!("deny-{serial}"));
        fs::write(&deny, "").unwrap();
        assert!(capture_listed(LISTING, &target.id, &dirs).await.is_err());
        let listed = list(LISTING, &dirs).await.unwrap();
        assert!(!listed.iter().any(|dev| dev.id == target.id));
        assert_eq!(
            logs(serial)
                .matches("policy refused verified client")
                .count(),
            2
        );
        assert_eq!(published(), 0);
        fs::remove_file(deny).unwrap();
    }
    // A key which the emulator did not load must never authorize a request.
    let previous = logs(5556);
    fs::write(dir.join("no-ack"), "").unwrap();
    assert!(
        capture_listed(LISTING, &targets[1].id, &dirs)
            .await
            .is_err()
    );
    assert_eq!(logs(5556), previous);
    assert_eq!(published(), 0);
    fs::remove_file(dir.join("no-ack")).unwrap();
    let first_pid = children[0].id().unwrap();
    let extra = dir.join("pid_1.ini");
    fs::write(&extra, registration(dir, 1, 5554, 1, LAUNCH)).unwrap();
    assert!(
        capture_listed(LISTING, &targets[0].id, &dirs)
            .await
            .is_err()
    );
    fs::remove_file(extra).unwrap();
    let reassigned = String::from_utf8_lossy(LISTING).replace("transport_id:3", "transport_id:12");
    assert!(
        capture_listed(reassigned.as_bytes(), &targets[0].id, &dirs)
            .await
            .is_err()
    );
    assert_eq!(logs(5554).matches(control::SCREEN).count(), 1);
    let token_file = dir.join(format!("pid_{first_pid}.ini"));
    let authentic = fs::read_to_string(&token_file).unwrap();
    fs::write(
        &token_file,
        authentic.replace(
            &format!("fixture-5554-{LAUNCH}"),
            "invalid-fixture-credential",
        ),
    )
    .unwrap();
    assert!(
        !list(LISTING, &dirs)
            .await
            .unwrap()
            .iter()
            .any(|target| target.name == "emulator-5554")
    );
    assert!(logs(5554).contains("invalid credential"));
    fs::write(token_file, authentic).unwrap();
    fs::write(dir.join("failed-status"), "").unwrap();
    assert!(
        capture_listed(LISTING, &targets[0].id, &dirs)
            .await
            .is_err()
    );
    fs::remove_file(dir.join("failed-status")).unwrap();
    let reg = dir.join(format!("pid_{first_pid}.ini"));
    let original = fs::read_to_string(&reg).unwrap();
    let grpc = |serial| {
        fs::read_to_string(dir.join(format!("control-{serial}")))
            .unwrap()
            .parse::<u16>()
            .unwrap()
    };
    fs::write(&reg, registration(dir, first_pid, 5554, grpc(5556), LAUNCH)).unwrap();
    assert!(
        capture_listed(LISTING, &targets[0].id, &dirs)
            .await
            .is_err()
    );
    // A changed registration already invalidates the old picker ID. A fresh
    // inventory must also reject the live socket owned by the other process.
    assert!(
        !list(LISTING, &dirs)
            .await
            .unwrap()
            .iter()
            .any(|target| target.name == "emulator-5554")
    );
    // The live replacement receiver observed EOF before the HTTP preface or credentials.
    for _ in 0..20 {
        if logs(5556).contains("closed before sending bytes") {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(logs(5556).contains("closed before sending bytes"));
    assert_eq!(logs(5556).matches(control::SCREEN).count(), 1);
    fs::write(&reg, original).unwrap();
    let changed = registration(dir, first_pid, 5554, grpc(5554), SECOND_LAUNCH);
    fs::write(dir.join("replace-5554"), changed).unwrap();
    assert!(
        capture_listed(LISTING, &targets[0].id, &dirs)
            .await
            .is_err()
    );
    assert!(
        capture_listed(LISTING, &targets[0].id, &dirs)
            .await
            .is_err()
    );
    assert_eq!(logs(5554).matches(control::SCREEN).count(), 3);
    for mut child in children {
        child.kill().await.unwrap();
    }
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn finds_and_captures_a_live_registration_in_either_linux_directory() {
    let fixture =
        Fixture(std::env::temp_dir().join(format!("tauminus-roots-{:x}", rand::random::<u128>())));
    let explicit = fixture.0.join("override");
    let xdg = fixture.0.join("runtime");
    let paths = discovery_dirs_with(|key| match key {
        "ANDROID_EMULATOR_DISCOVERY_DIR" => Some(explicit.clone()),
        "XDG_RUNTIME_DIR" => Some(xdg.clone()),
        _ => None,
    });
    assert_eq!(
        paths,
        [explicit.join("avd/running"), xdg.join("avd/running")]
    );
    for path in &paths {
        fs::create_dir_all(path).unwrap();
    }
    let socket = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let grpc = socket.local_addr().unwrap().port();
    let events = fixture.0.clone();
    let server = tokio::spawn(async move {
        while let Ok((client, _)) = socket.accept().await {
            tokio::spawn(serve(client, events.clone(), 5554));
        }
    });
    let pid = std::process::id();
    for path in &paths {
        let file = path.join(format!("pid_{pid}.ini"));
        fs::write(&file, registration(path, pid, 5554, grpc, LAUNCH)).unwrap();
        let targets = list(LISTING, &paths).await.unwrap();
        assert_eq!(targets.len(), 1);
        assert_eq!(targets[0].name, "emulator-5554");
        let screenshot = capture_listed(LISTING, &targets[0].id, &paths)
            .await
            .unwrap();
        assert_eq!(STANDARD.encode(screenshot), FIRST);
        fs::remove_file(file).unwrap();
        assert!(
            capture_listed(LISTING, &targets[0].id, &paths)
                .await
                .is_err()
        );
    }
    // The launcher and desktop can use different spellings for the same
    // directory. The valid record must be counted once even if the alias
    // is searched first and the registration names the original directory.
    let alias = fixture.0.join("alias");
    std::os::unix::fs::symlink(&paths[1], &alias).unwrap();
    let file = paths[1].join(format!("pid_{pid}.ini"));
    fs::write(file, registration(&paths[1], pid, 5554, grpc, LAUNCH)).unwrap();
    let aliases = [alias, paths[1].clone()];
    let targets = list(LISTING, &aliases).await.unwrap();
    assert_eq!(targets.len(), 1);
    assert_eq!(
        STANDARD.encode(
            capture_listed(LISTING, &targets[0].id, &aliases)
                .await
                .unwrap()
        ),
        FIRST
    );
    server.abort();
}
