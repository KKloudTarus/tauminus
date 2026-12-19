// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

use std::{
    env,
    ffi::OsStr,
    io::{self, Write as _},
    net::SocketAddr,
    process::ExitCode,
    sync::Arc,
    time::Duration,
};

use tokio::{
    io::copy_bidirectional,
    net::{TcpListener, TcpStream},
    runtime::Builder,
    sync::Semaphore,
    time::timeout,
};

const MAX_CONNECTIONS: usize = 32;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const CONNECTION_LIFETIME: Duration = Duration::from_hours(1);
const USAGE: &str = "usage: tauminus-relay <LISTEN> <UPSTREAM>";

fn say(message: &str) {
    let _ = writeln!(io::stderr().lock(), "{message}");
}

fn parse_addr(arg: &OsStr) -> Option<SocketAddr> {
    arg.to_str()?.parse().ok()
}

fn parse_args() -> Option<(SocketAddr, SocketAddr)> {
    let mut args = env::args_os().skip(1);
    let listen = parse_addr(args.next()?.as_os_str())?;
    let upstream = parse_addr(args.next()?.as_os_str())?;
    args.next().is_none().then_some((listen, upstream))
}

async fn relay(mut client: TcpStream, upstream: SocketAddr) -> bool {
    let Ok(Ok(mut host)) = timeout(CONNECT_TIMEOUT, TcpStream::connect(upstream)).await else {
        return false;
    };
    // Raw TCP forwarding keeps endpoint TLS and application data opaque.
    matches!(
        timeout(
            CONNECTION_LIFETIME,
            copy_bidirectional(&mut client, &mut host)
        )
        .await,
        Ok(Ok(_))
    )
}

async fn serve(listen: SocketAddr, upstream: SocketAddr) -> io::Result<()> {
    let listener = TcpListener::bind(listen).await?;
    let actual = listener.local_addr()?;
    {
        let mut out = io::stdout().lock();
        writeln!(out, "LISTENING {actual}")?;
        out.flush()?;
    }
    let capacity = Arc::new(Semaphore::new(MAX_CONNECTIONS));
    loop {
        let (client, _) = listener.accept().await?;
        let Ok(permit) = Arc::clone(&capacity).try_acquire_owned() else {
            drop(client);
            say("BUSY");
            continue;
        };
        tokio::spawn(async move {
            let _permit = permit;
            if relay(client, upstream).await {
                say("RELAYED");
            } else {
                say("RELAY_FAILED");
            }
        });
    }
}

fn main() -> ExitCode {
    let Some((listen, upstream)) = parse_args() else {
        say(USAGE);
        return ExitCode::from(2);
    };
    let Ok(runtime) = Builder::new_current_thread().enable_all().build() else {
        say("RUNTIME_UNAVAILABLE");
        return ExitCode::from(1);
    };
    runtime.block_on(async move {
        if serve(listen, upstream).await.is_err() {
            say("RELAY_STOPPED");
            ExitCode::FAILURE
        } else {
            ExitCode::SUCCESS
        }
    })
}
