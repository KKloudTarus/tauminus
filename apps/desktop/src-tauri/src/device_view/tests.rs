// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

use super::*;

pub(super) const ANDROID: &str = "List of devices attached\n\
    emulator-5554 device product:sdk model:SDK transport_id:3\n\
    emulator-5556 offline transport_id:4\n\
    192.0.2.1:5555 device model:SDK transport_id:5\n\
    R58N0ABC device usb:1-2 transport_id:6\n\
    emulator-5558 device usb:1-3 transport_id:7\n\
    emulator-5560 unauthorized transport_id:8\n\
    emulator-5562 device model:SDK\n";
const IOS_ID: &str = "12345678-1234-4321-ABCD-ABCDEF123456";
const PIXEL: &str =
    "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII=";

#[test]
fn adb_uses_its_default_local_socket_and_ignores_inherited_server_settings() {
    let cmd = command(LocalDeviceViewPlatform::Android, Path::new("adb"));
    let cmd = cmd.as_std();
    // ADB treats an explicit numeric -H as a remote server and refuses to
    // start a daemon when an emulator has outlived the previous local daemon.
    assert_eq!(cmd.get_args().count(), 0);
    for variable in [
        "ADB_SERVER_SOCKET",
        "ANDROID_ADB_SERVER_ADDRESS",
        "ANDROID_ADB_SERVER_PORT",
        "ANDROID_SERIAL",
    ] {
        assert!(
            cmd.get_envs()
                .any(|(key, value)| key == variable && value.is_none()),
            "inherited {variable} must be removed"
        );
    }
}

fn simulators() -> String {
    let device =
        serde_json::json!({"name":"iPhone", "udid":IOS_ID, "state":"Booted", "isAvailable":true});
    let mut off = device.clone();
    off["state"] = "Shutdown".into();
    let mut unavailable = device.clone();
    unavailable["isAvailable"] = false.into();
    let mut invalid = device.clone();
    invalid["udid"] = "-other".into();
    serde_json::json!({"devices":{
        "com.apple.CoreSimulator.SimRuntime.iOS-18-5": [device.clone(), off, unavailable, invalid],
        "com.apple.CoreSimulator.SimRuntime.tvOS-18-5": [device]
    }})
    .to_string()
}

#[test]
fn simctl_offers_only_booted_available_ios_devices_with_udids() {
    assert_eq!(
        ios_devices(simulators().as_bytes()).unwrap(),
        [LocalDeviceViewTarget {
            platform: LocalDeviceViewPlatform::Ios,
            name: "iPhone".into(),
            id: IOS_ID.into(),
        }]
    );
}

#[test]
fn image_requires_a_complete_png_and_bounded_dimensions() {
    let mut bytes = STANDARD.decode(PIXEL).unwrap();
    assert!(png(&bytes));
    let bad_crc = STANDARD.decode("iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mP8/x8AAwMCAO+j4wAAAABJRU5ErkJggg==").unwrap();
    assert!(!png(&bad_crc));
    assert!(!png(&bytes[..bytes.len() - 1]));
    bytes[16..24].fill(0xff);
    assert!(!png(&bytes));
}

#[cfg(unix)]
mod process {
    use super::*;
    use std::fs;
    use std::os::unix::fs::PermissionsExt;

    struct Fixture(PathBuf);
    impl Fixture {
        fn new() -> Self {
            let path = std::env::temp_dir()
                .join(format!("tauminus-device-view-{:x}", rand::random::<u128>()));
            fs::create_dir(&path).unwrap();
            Self(path)
        }

        fn tool(&self, script: &str) -> PathBuf {
            let path = self.0.join("tool");
            fs::write(
                &path,
                format!("#!/bin/sh\nset -eu\ncd \"$(dirname \"$0\")\"\n{script}\n"),
            )
            .unwrap();
            fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).unwrap();
            path
        }
    }
    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn android_finds_a_registration_only_in_the_discovery_override() {
        let fixture = Fixture::new();
        let explicit = fixture.0.join("emulator");
        let legacy = fixture.0.join("runtime");
        for root in [&explicit, &legacy] {
            fs::create_dir_all(root.join("avd/running")).unwrap();
        }
        let file = "pid_123.ini";
        fs::write(
            explicit.join("avd/running").join(file),
            "port.serial=5554\n",
        )
        .unwrap();
        let lookup = |configured: Option<PathBuf>| {
            android::discovery_dir_with(|key| match key {
                "ANDROID_EMULATOR_DISCOVERY_DIR" => configured.clone(),
                "XDG_RUNTIME_DIR" => Some(legacy.clone()),
                _ => None,
            })
        };
        assert_eq!(
            fs::read_to_string(lookup(Some(explicit)).join(file)).unwrap(),
            "port.serial=5554\n"
        );
        assert_eq!(lookup(None), legacy.join("avd/running"));
        assert_eq!(
            lookup(Some(PathBuf::from("relative"))),
            legacy.join("avd/running")
        );
    }

    #[tokio::test]
    async fn android_verifies_the_host_process_and_the_guest_that_returns_the_frame() {
        use std::net::Ipv4Addr;
        use tokio::net::{TcpListener, TcpStream};
        let fixture = Fixture::new();
        let dir = fixture.0.as_path();
        let pid = std::process::id();
        let launch = "ee15cea7-7ac0-4b12-9aa6-a14c18dfa52d";
        let ad = |pid, launch| {
            format!(
                "port.serial=5554\ngrpc.jwks={}/{pid}/jwks/{launch}\n",
                dir.display()
            )
        };
        let filename = |pid| dir.join(format!("pid_{pid}.ini"));
        fs::write(filename(pid), ad(pid, launch)).unwrap();
        fs::write(dir.join("devices"), ANDROID).unwrap();
        fs::write(dir.join("png"), STANDARD.decode(PIXEL).unwrap()).unwrap();
        // This local process stands in for QEMU's user-mode network. The
        // guest helper asks it to connect to the advertised host-loopback
        // challenge port. The OS owner lookup must see our real PID.
        let nat = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        fs::write(
            dir.join("nat-port"),
            nat.local_addr().unwrap().port().to_string(),
        )
        .unwrap();
        let relay = tokio::spawn(async move {
            use tokio::io::{AsyncBufReadExt as _, BufReader};
            while let Ok((guest, _)) = nat.accept().await {
                let mut guest = BufReader::new(guest);
                let mut port = String::new();
                guest.read_line(&mut port).await.unwrap();
                let guest = guest.get_mut();
                let mut host =
                    TcpStream::connect((Ipv4Addr::LOCALHOST, port.trim().parse::<u16>().unwrap()))
                        .await
                        .unwrap();
                tokio::io::copy(&mut host, guest).await.unwrap();
            }
        });
        let toybox = dir.join("toybox");
        fs::write(
            &toybox,
            r#"#!/usr/bin/env python3
import pathlib,socket,sys
assert sys.argv[1:7] == ["nc","-w","3","-q","3","10.0.2.2"]
port = int(sys.argv[7])
if pathlib.Path("other-process").exists():
    sock = socket.create_connection(("127.0.0.1",port))
else:
    sock = socket.create_connection(("127.0.0.1",int(pathlib.Path("nat-port").read_text())))
    sock.sendall((str(port)+"\n").encode())
with sock:
    sys.stdout.buffer.write(sock.makefile("rb").read())
"#,
        )
        .unwrap();
        fs::set_permissions(&toybox, fs::Permissions::from_mode(0o700)).unwrap();
        let snap = dir.join("screencap");
        fs::write(
            &snap,
            r#"#!/bin/sh
[ "$1" = -p ] || exit 1
echo capture >> calls
if [ -e replace-during-frame ]; then cp replacement pid-file; fi
cat png
"#,
        )
        .unwrap();
        fs::set_permissions(&snap, fs::Permissions::from_mode(0o700)).unwrap();
        // Change the authoritative registration after the challenge and
        // before the guest finishes writing its frame.
        std::os::unix::fs::symlink(filename(pid), dir.join("pid-file")).unwrap();
        fs::write(
            dir.join("replacement"),
            ad(pid, "ae15cea7-7ac0-4b12-9aa6-a14c18dfa52d"),
        )
        .unwrap();
        let path = fixture.tool(
            r#"
case "$*" in
    "devices -l") cat devices ;;
    *) [ "$1 $2 $3 $4 $5" = "-t 3 exec-out sh -c" ] || exit 1
       export PATH="$PWD:$PATH"
       if [ -e wrong-frame ]; then
           sh -c "$6" >/dev/null
           cat png
       else
           exec sh -c "$6"
       fi ;;
esac"#,
        );
        let inventory = || android::list(&path, ANDROID.as_bytes(), dir);
        let found = inventory().await.unwrap();
        assert_eq!(found.len(), 1);
        let id = &found[0].id;
        assert_eq!(
            android::capture(&path, id, dir).await.unwrap(),
            STANDARD.decode(PIXEL).unwrap()
        );
        fs::write(dir.join("wrong-frame"), "").unwrap();
        assert!(android::capture(&path, id, dir).await.is_err());
        fs::remove_file(dir.join("wrong-frame")).unwrap();
        fs::write(dir.join("other-process"), "").unwrap();
        assert!(inventory().await.unwrap().is_empty());
        assert!(android::capture(&path, id, dir).await.is_err());
        fs::remove_file(dir.join("other-process")).unwrap();
        fs::write(
            dir.join("devices"),
            format!("{ANDROID}emulator-5554 offline transport_id:9\n"),
        )
        .unwrap();
        assert!(android::capture(&path, id, dir).await.is_err());
        fs::write(
            dir.join("devices"),
            format!("{ANDROID}192.0.2.99:5555 device transport_id:3\n"),
        )
        .unwrap();
        assert!(android::capture(&path, id, dir).await.is_err());
        fs::write(
            dir.join("devices"),
            ANDROID.replace("transport_id:3", "transport_id:11"),
        )
        .unwrap();
        assert!(android::capture(&path, id, dir).await.is_err());
        fs::write(dir.join("devices"), ANDROID).unwrap();
        fs::write(filename(1), ad(1, launch)).unwrap();
        assert!(inventory().await.unwrap().is_empty());
        fs::remove_file(filename(1)).unwrap();
        fs::write(dir.join("replace-during-frame"), "").unwrap();
        assert!(android::capture(&path, id, dir).await.is_err());
        assert!(android::capture(&path, id, dir).await.is_err());
        assert_eq!(
            fs::read_to_string(dir.join("calls")).unwrap(),
            "capture\ncapture\ncapture\n"
        );
        relay.abort();
    }

    #[tokio::test]
    async fn command_line_tools_without_simctl_leave_the_ios_provider_unavailable() {
        let fixture = Fixture::new();
        let xcrun = fixture.tool(r#"[ "$*" = "--find simctl" ] && exit 72; exit 2"#);
        assert!(!simctl_installed(&xcrun).await);
        let xcrun = fixture.tool(r#"[ "$*" = "--find simctl" ] && echo /fixture/simctl"#);
        assert!(simctl_installed(&xcrun).await);
    }

    #[tokio::test]
    async fn simctl_capture_reads_only_the_selected_booted_device_stdout() {
        let fixture = Fixture::new();
        fs::write(fixture.0.join("devices"), simulators()).unwrap();
        fs::write(fixture.0.join("png"), STANDARD.decode(PIXEL).unwrap()).unwrap();
        let path = fixture.tool(&format!(
            r#"
case "$*" in
    "simctl list devices booted --json") cat devices ;;
    "simctl io {IOS_ID} screenshot --type=png -") cat png ;;
    *) exit 2 ;;
esac"#
        ));
        let platform = LocalDeviceViewPlatform::Ios;
        assert_eq!(capture(platform, &path, IOS_ID).await.unwrap(), PIXEL);
        fs::write(fixture.0.join("png"), "not an image").unwrap();
        assert_eq!(
            capture(platform, &path, IOS_ID).await.unwrap_err().code,
            ErrorCode::ProtocolError
        );
        fs::write(fixture.0.join("devices"), r#"{"devices":{}}"#).unwrap();
        assert_eq!(
            capture(platform, &path, IOS_ID).await.unwrap_err().code,
            ErrorCode::NotFound
        );
    }

    #[tokio::test]
    async fn timed_out_and_oversized_helpers_are_reaped() {
        for (script, deadline, expected) in [
            (
                "echo $$ > pid; exec sleep 20",
                Duration::from_millis(300),
                ErrorCode::TimedOut,
            ),
            (
                "echo $$ > pid; printf 123456789; exec sleep 20",
                Duration::from_secs(3),
                ErrorCode::LimitReached,
            ),
        ] {
            let fixture = Fixture::new();
            let path = fixture.tool(script);
            let cmd = command(LocalDeviceViewPlatform::Android, &path);
            assert_eq!(output(cmd, 8, deadline).await.unwrap_err().code, expected);
            let pid = fs::read_to_string(fixture.0.join("pid")).unwrap();
            let status = std::process::Command::new("kill")
                .args(["-0", pid.trim()])
                .stderr(Stdio::null())
                .status()
                .unwrap();
            assert!(!status.success(), "the helper remained alive after failure");
        }
    }
}
