// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

use std::io::{BufRead as _, BufReader, Read as _, Write as _};
use std::net::{SocketAddr, TcpStream};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use postgres::NoTls;
use ring::hmac;
use serde_json::json;

use super::{database_config, hex, invoke, ok};

const SECRET: &[u8] = b"disposable-signing-fixture-774";
const PAYLOAD_MARKER: &str = "fixture-slack-private-message-774";
const PROJECT: &str = "fixture-local-project";

struct Hub(Child);

impl Drop for Hub {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn command(team: &str, target: &str) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_tauminus-hub"));
    cmd.args(["serve-slack", "127.0.0.1:0", target, PROJECT])
        .env(
            "TAUMINUS_HUB_SLACK_SIGNING_SECRET",
            std::str::from_utf8(SECRET).unwrap(),
        )
        .env("TAUMINUS_HUB_SLACK_TEAM", team)
        .env("TAUMINUS_HUB_SLACK_APP", "A1")
        .env("TAUMINUS_HUB_SLACK_ACTOR", "U1")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    cmd
}

fn drain(mut stream: impl std::io::Read) -> std::io::Result<Vec<u8>> {
    let mut output = Vec::new();
    stream.read_to_end(&mut output)?;
    Ok(output)
}

struct CapturedHub {
    process: Hub,
    stdout: std::thread::JoinHandle<std::io::Result<Vec<u8>>>,
    stderr: std::thread::JoinHandle<std::io::Result<Vec<u8>>>,
}

impl CapturedHub {
    fn stop(self) {
        drop(self.process);
        for reader in [self.stdout, self.stderr] {
            let bytes = reader.join().unwrap().unwrap();
            check_private_output(&bytes);
        }
    }
}

fn check_private_output(bytes: &[u8]) {
    for marker in [SECRET, PAYLOAD_MARKER.as_bytes(), b"v0=".as_slice()] {
        assert!(
            !bytes.windows(marker.len()).any(|window| window == marker),
            "private synthetic marker found in receiver output"
        );
    }
}

fn start(team: &str) -> (CapturedHub, SocketAddr) {
    let mut process = Hub(command(team, "local").spawn().unwrap());
    let mut stdout = BufReader::new(process.0.stdout.take().unwrap());
    let stderr = process.0.stderr.take().unwrap();
    let (ready, wait) = std::sync::mpsc::channel();
    let hub = CapturedHub {
        process,
        stdout: std::thread::spawn(move || {
            let mut line = String::new();
            stdout.read_line(&mut line)?;
            let _ = ready.send(line);
            drain(stdout)
        }),
        stderr: std::thread::spawn(move || drain(stderr)),
    };
    let line = wait.recv_timeout(Duration::from_secs(10)).unwrap();
    check_private_output(line.as_bytes());
    let addr = line.trim().parse().unwrap();
    (hub, addr)
}

fn event(team: &str, event_id: &str, actor: &str) -> String {
    json!({"type":"event_callback","team_id":team,"api_app_id":"A1","event_id":event_id,
           "event":{"type":"app_mention","user":actor,"text":PAYLOAD_MARKER}})
    .to_string()
}

fn post(addr: SocketAddr, payload: &str, timestamp: u64, secret: &[u8]) -> u16 {
    let key = hmac::Key::new(hmac::HMAC_SHA256, secret);
    let sig = hmac::sign(&key, format!("v0:{timestamp}:{payload}").as_bytes());
    let mut stream = TcpStream::connect_timeout(&addr, Duration::from_secs(5)).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    stream
        .set_write_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    write!(stream, "POST /hooks/slack HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\nContent-Type: application/json\r\nX-Slack-Request-Timestamp: {timestamp}\r\nX-Slack-Signature: v0={}\r\nContent-Length: {}\r\n\r\n{payload}", hex(sig.as_ref()), payload.len()).unwrap();
    let mut response = String::new();
    stream.read_to_string(&mut response).unwrap();
    check_private_output(response.as_bytes());
    let (headers, body) = response
        .split_once("\r\n\r\n")
        .expect("complete HTTP response");
    assert!(
        body.is_empty(),
        "delivery receipt contained a response body"
    );
    headers
        .split_ascii_whitespace()
        .nth(1)
        .unwrap()
        .parse()
        .unwrap()
}

fn post_twice_concurrently(addr: SocketAddr, payload: &str, timestamp: u64) {
    let ready = std::sync::Barrier::new(2);
    let send = || {
        ready.wait();
        post(addr, payload, timestamp, SECRET)
    };
    std::thread::scope(|scope| {
        let other = scope.spawn(send);
        let first_status = send();
        let second_status = other.join().unwrap();
        assert_eq!((first_status, second_status), (200, 200));
    });
}

fn rows(db: &mut postgres::Client, team: &str) -> Vec<(String, String)> {
    db.query(
        "SELECT event_id,project_id FROM tauminus_hub.slack_supervised_requests
         WHERE team_id=$1 ORDER BY event_id",
        &[&team],
    )
    .unwrap()
    .into_iter()
    .map(|row| (row.get(0), row.get(1)))
    .collect()
}

#[test]
#[ignore = "requires an isolated local PostgreSQL database named tauminus_hub_test"]
fn signed_slack_delivery_queues_one_supervised_request_across_restart() {
    let config = database_config();
    let mut db = config.connect(NoTls).unwrap();
    let instant = SystemTime::now().duration_since(UNIX_EPOCH).unwrap();
    let now = instant.as_secs();
    let team = format!("T{}", instant.as_nanos());
    let foreign_team = format!("F{}", instant.as_nanos());
    ok(&invoke(&["init-db"], &[]));
    let refused = command(&team, "saved-guarded-host").output().unwrap();
    assert!(!refused.status.success());
    assert!(refused.stdout.is_empty());
    check_private_output(&refused.stderr);
    let (hub, addr) = start(&team);
    let first = event(&team, "Ev1", "U1");
    assert_eq!(post(addr, &first, now, b"wrong-disposable-secret"), 401);
    assert_eq!(post(addr, &first, now - 600, SECRET), 401);
    assert_eq!(post(addr, &event(&team, "Ev1", "U2"), now, SECRET), 403);
    assert_eq!(
        post(addr, &event(&foreign_team, "Ev1", "U1"), now, SECRET),
        403
    );
    assert!(rows(&mut db, &team).is_empty());
    assert!(rows(&mut db, &foreign_team).is_empty());
    post_twice_concurrently(addr, &first, now);
    let one = vec![("Ev1".to_owned(), PROJECT.to_owned())];
    assert_eq!(rows(&mut db, &team), one);
    hub.stop();
    let (reopened, addr) = start(&team);
    post_twice_concurrently(addr, &first, now);
    assert_eq!(rows(&mut db, &team), one);
    assert_eq!(post(addr, &event(&team, "Ev2", "U1"), now, SECRET), 200);
    assert_eq!(
        rows(&mut db, &team),
        [
            ("Ev1".to_owned(), PROJECT.to_owned()),
            ("Ev2".to_owned(), PROJECT.to_owned())
        ]
    );
    reopened.stop();
}
