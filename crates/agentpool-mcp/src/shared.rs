//! One server for many clients: `agentpool-mcp serve`, and how a client's own process passes
//! everything on to it.

use std::fs::{File, TryLockError};
use std::io::{ErrorKind, Read, Write};
use std::net::{Ipv4Addr, Shutdown, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use agentpool_core::services::agent::{Channel, TransportFrame};
use agentpool_core::shared_server::{Hello, MAX_HELLO, SharedServer, Wants};
use agentpool_service::Agents;
use anyhow::{Context as _, Result, bail};
use futures_util::StreamExt as _;
use rmcp::ServiceExt as _;
use tokio::io::{AsyncBufReadExt as _, AsyncReadExt as _, AsyncWriteExt as _, BufReader};
use tokio::net::TcpListener;
use tokio::sync::{Notify, watch};
use tokio::task::JoinSet;

use crate::server::Server;

/// For a client's part of the greeting.
const HELLO_LIMIT: Duration = Duration::from_secs(5);
/// How long a server may take to let go of a client that has ended, or to end itself.
const LEAVE_LIMIT: Duration = Duration::from_secs(10);
/// A client that takes nothing for so long is not there any more.
const WRITE_LIMIT: Duration = Duration::from_secs(60);

/// Serve the agents of `profiles` to all clients that come, until Ctrl-C, SIGTERM or a client that
/// says stop.
pub async fn serve(profiles: PathBuf, idle: Duration) -> Result<()> {
    let _lock = lock(&profiles)?;
    let signal = end_signal()?;
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?;
    let me = Arc::new(SharedServer::new(listener.local_addr()?.port(), &profiles)?);
    let agents = Agents::start(profiles, idle);
    let stop = Arc::new(Notify::new());
    let ending = watch::Sender::new(false);
    let mut clients = JoinSet::new();
    me.write().context("could not say where the server is")?;
    eprintln!("Serving the agents of {}", me.agents.display());

    tokio::pin!(signal);
    loop {
        tokio::select! {
            () = &mut signal => break,
            () = stop.notified() => break,
            connection = listener.accept() => match connection {
                Ok((connection, _)) => {
                    let (me, stop) = (Arc::clone(&me), Arc::clone(&stop));
                    let (agents, ending) = (Arc::clone(&agents), ending.subscribe());
                    clients.spawn(async move {
                        // What goes wrong here is over with this client.
                        let _ = serve_client(connection, &me, agents, &stop, ending).await;
                    });
                }
                // Out of files, for example.
                Err(_) => tokio::time::sleep(Duration::from_millis(100)).await,
            },
            Some(_) = clients.join_next() => {}
        }
    }
    let _ = std::fs::remove_file(SharedServer::file(&me.agents)?);
    drop(listener);
    ending.send_replace(true);
    while clients.join_next().await.is_some() {}
    agents.shut_down().await;
    Ok(())
}

/// Held as long as the server runs, and free again however it ends.
fn lock(profiles: &Path) -> Result<File> {
    let path = SharedServer::file(profiles)?.with_extension("lock");
    if let Some(folder) = path.parent() {
        std::fs::create_dir_all(folder)?;
    }
    let mut options = File::options();
    options.create(true).truncate(false).write(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let file = options
        .open(&path)
        .with_context(|| format!("could not open {}", path.display()))?;
    let start = Instant::now();
    let mut locked = file.try_lock();
    // One that has taken its file away is ending: its agents may take a moment.
    while matches!(locked, Err(TryLockError::WouldBlock))
        && SharedServer::find(profiles).is_none()
        && start.elapsed() < LEAVE_LIMIT
    {
        std::thread::sleep(Duration::from_millis(50));
        locked = file.try_lock();
    }
    match locked {
        Ok(()) => Ok(file),
        Err(TryLockError::WouldBlock) => {
            let about = SharedServer::find(profiles).map_or(String::new(), |server| {
                format!(" (version {}, process {})", server.version, server.pid)
            });
            bail!(
                "A server for the agents of {} runs already{about}.",
                profiles.display()
            )
        }
        Err(TryLockError::Error(error)) => {
            Err(error).with_context(|| format!("could not lock {}", path.display()))
        }
    }
}

async fn serve_client(
    connection: tokio::net::TcpStream,
    me: &SharedServer,
    agents: Arc<Agents>,
    stop: &Notify,
    mut ending: watch::Receiver<bool>,
) -> Result<()> {
    let _ = connection.set_nodelay(true);
    let (read, mut write) = connection.into_split();
    let mut read = BufReader::new(read);
    let hello = tokio::select! {
        hello = tokio::time::timeout(HELLO_LIMIT, hello(&mut read, me)) => hello??,
        _ = ending.wait_for(|ending| *ending) => None,
    };
    let Some(hello) = hello else {
        return Ok(());
    };
    write.write_all(me.welcome()?.as_bytes()).await?;
    if hello.stop {
        stop.notify_one();
        return Ok(());
    }
    if hello.version != me.version {
        return Ok(());
    }
    let acp = match hello.wants {
        Wants::Tools => None,
        Wants::Sessions => Some(None),
        Wants::Agent(agent) => match agents.lobby().find(&agent) {
            Some(hub) => Some(Some(hub)),
            None => return Ok(()),
        },
    };
    if let Some(hub) = acp {
        let (ours, theirs) = Channel::duplex();
        let served = async {
            match hub {
                Some(hub) => hub.serve(theirs).await,
                None => agents.lobby().serve(theirs).await,
            }
        };
        return tokio::select! {
            () = served => Ok(()),
            carried = carry_lines(read, write, ours) => carried,
            _ = ending.wait_for(|ending| *ending) => Ok(()),
        };
    }
    let pid = hello.pid;
    let nested =
        tokio::task::spawn_blocking(move || agentpool_service::machine::nested_client(pid))
            .await
            .unwrap_or(true);
    let server = Server::new(agents, hello.cwd, hello.inbox, nested);
    let served = async {
        server.clone().serve((read, write)).await?.waiting().await?;
        anyhow::Ok(())
    };
    let served = tokio::select! {
        served = served => served,
        _ = ending.wait_for(|ending| *ending) => Ok(()),
    };
    server.leave();
    served
}

/// Carry ACP between a connection and `channel` until one of them is closed.
async fn carry_lines(
    read: impl tokio::io::AsyncBufRead + Unpin,
    mut write: impl tokio::io::AsyncWrite + Unpin,
    mut channel: Channel,
) -> Result<()> {
    let reading = async {
        let mut lines = read.lines();
        while let Some(line) = lines.next_line().await? {
            if let Ok(message) = serde_json::from_str(&line) {
                channel.tx.unbounded_send(TransportFrame::Single(message))?;
            }
        }
        anyhow::Ok(())
    };
    let writing = async {
        while let Some(frame) = channel.rx.next().await {
            if let TransportFrame::Single(message) = frame {
                let line = serde_json::to_string(&message)? + "\n";
                tokio::time::timeout(WRITE_LIMIT, write.write_all(line.as_bytes())).await??;
            }
        }
        anyhow::Ok(())
    };
    tokio::select! {
        read = reading => read,
        written = writing => written,
    }
}

/// The client's first line, if it may come in.
async fn hello(
    read: &mut (impl tokio::io::AsyncBufRead + Unpin),
    me: &SharedServer,
) -> Result<Option<Hello>> {
    let mut line = Vec::new();
    read.take(MAX_HELLO).read_until(b'\n', &mut line).await?;
    Ok(me.admit(&line))
}

/// Ready when the process is told to end.
fn end_signal() -> Result<impl Future<Output = ()>> {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        let mut interrupt = signal(SignalKind::interrupt())?;
        let mut terminate = signal(SignalKind::terminate())?;
        Ok(async move {
            tokio::select! {
                _ = interrupt.recv() => {}
                _ = terminate.recv() => {}
            }
        })
    }
    #[cfg(not(unix))]
    Ok(async {
        let _ = tokio::signal::ctrl_c().await;
    })
}

/// A connection to the shared server for `profiles`, if there is one that fits.
pub fn find(profiles: &Path) -> Option<TcpStream> {
    SharedServer::find(profiles)?.connect().ok()
}

/// Copy everything between stdio and a server until one of them ends, and with it this
/// process: reading stdin can't be interrupted.
pub fn pass_on(server: &TcpStream) -> Result<()> {
    let mut to_server = server.try_clone()?;
    let left = Arc::new(AtomicBool::new(false));
    let has_left = Arc::clone(&left);
    std::thread::spawn(move || {
        // An error is the server's: the other direction ends too, and says so.
        if copy(std::io::stdin().lock(), &mut to_server).is_ok() {
            has_left.store(true, Ordering::Relaxed);
        }
        // The server cancels what still runs for this client and closes the connection.
        let _ = to_server.shutdown(Shutdown::Write);
        std::thread::sleep(LEAVE_LIMIT);
        std::process::exit(0);
    });
    let copied = copy(server, std::io::stdout().lock());
    if left.load(Ordering::Relaxed) {
        std::process::exit(0);
    }
    match copied {
        Err(error) if error.kind() == ErrorKind::BrokenPipe => {}
        _ => eprintln!("The server has ended."),
    }
    std::process::exit(1);
}

/// Pass on what is there at once. `std::io::copy` may let the kernel do it, which holds messages back
/// between pipes and sockets.
fn copy(mut from: impl Read, mut to: impl Write) -> std::io::Result<()> {
    let mut buffer = vec![0; 64 * 1024];
    loop {
        let read = match from.read(&mut buffer) {
            Ok(0) => return Ok(()),
            Ok(read) => read,
            Err(error) if error.kind() == ErrorKind::Interrupted => continue,
            Err(error) => return Err(error),
        };
        to.write_all(&buffer[..read])?;
        to.flush()?;
    }
}
