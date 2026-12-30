//! A lazy, per-session worker owns the job table while the Pi executable runs.
//! Hooks exchange bounded frames on a private Unix socket, one call per socket.
use crate::{
    AwaitArgs, TaskArgs,
    child::Host,
    jobs::Jobs,
    session::{self, Session},
};
use pi_rs_core::{CancellationToken, Outcome, ToolContext};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use std::{
    fs, io,
    os::unix::process::CommandExt,
    path::Path,
    process::{Command, Stdio},
    sync::Arc,
    time::Duration,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{UnixListener, UnixStream},
};
use uuid::Uuid;

const LIMIT: usize = 4 * 1024 * 1024;

#[derive(Serialize, Deserialize)]
pub enum Call {
    Task(Uuid, TaskArgs),
    Await(Uuid, AwaitArgs),
    Finish,
    Abort,
    Shutdown,
}

async fn write_frame(s: &mut UnixStream, v: &impl Serialize) -> io::Result<()> {
    let bytes = serde_json::to_vec(v)?;
    if bytes.len() > LIMIT {
        return Err(io::Error::other("pstack message too large"));
    }
    s.write_u32(bytes.len() as u32).await?;
    s.write_all(&bytes).await
}

async fn read_frame<T: DeserializeOwned>(s: &mut UnixStream) -> io::Result<T> {
    let len = s.read_u32().await? as usize;
    if len > LIMIT {
        return Err(io::Error::other("pstack message too large"));
    }
    let mut bytes = vec![0; len];
    s.read_exact(&mut bytes).await?;
    Ok(serde_json::from_slice(&bytes)?)
}

fn spawn_worker(s: &Session) -> io::Result<std::process::Child> {
    Command::new(std::env::current_exe()?)
        .arg("--pstack-worker")
        .arg(session::owner().to_string())
        .arg(s.generation.to_string())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .process_group(0)
        .spawn()
}

async fn connect(s: &Session, socket: &Path) -> io::Result<UnixStream> {
    if let Ok(stream) = UnixStream::connect(socket).await {
        return Ok(stream);
    }
    let mut worker = spawn_worker(s)?;
    for _ in 0..150 {
        if let Ok(stream) = UnixStream::connect(socket).await {
            return Ok(stream);
        }
        if let Some(status) = worker.try_wait()? {
            return Err(io::Error::other(format!(
                "pstack worker exited during startup ({status})"
            )));
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let _ = worker.kill();
    let _ = worker.wait();
    Err(io::Error::other("pstack worker did not start"))
}

pub async fn request(call: Call) -> io::Result<Option<Outcome>> {
    let state = match Session::current() {
        Ok(s) => s,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
    };
    let socket = state.socket()?;
    let mut stream = if matches!(&call,Call::Task(_,args) if args.resume.is_none()) {
        connect(&state, &socket).await?
    } else {
        match UnixStream::connect(&socket).await {
            Ok(stream) => stream,
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused
                ) =>
            {
                return Ok(None);
            }
            Err(e) => return Err(e),
        }
    };
    write_frame(&mut stream, &call).await?;
    read_frame(&mut stream).await
}

async fn handle(
    mut stream: UnixStream,
    jobs: Arc<Jobs>,
    pid: i32,
    generation: Uuid,
    shutdown: CancellationToken,
) -> io::Result<()> {
    let call: Call = read_frame(&mut stream).await?;
    let state = Session::load(pid)?;
    if state.generation != generation {
        return Err(io::Error::other("pstack session has ended"));
    }
    let cancel = CancellationToken::new();
    let _guard = cancel.clone().drop_guard();
    let context = |operation_id| ToolContext {
        operation_id,
        cancellation: cancel.clone(),
    };
    let stop = matches!(call, Call::Shutdown);
    let action = async {
        match call {
            Call::Task(id, args) => Some(match Host::from_session(&state, pid) {
                Ok((host, model)) => jobs.start(&host, model, args, context(id)).await,
                Err(e) => Outcome::Failed(e.to_string()),
            }),
            Call::Await(id, args) => Some(jobs.collect(args, context(id)).await),
            Call::Finish => jobs.finish().await.map(Outcome::Succeeded),
            Call::Abort => {
                jobs.abort();
                None
            }
            Call::Shutdown => {
                jobs.clear().await;
                None
            }
        }
    };
    // If Pi interrupts a native hook its pipe closes. Dropping the in-flight
    // foreground call also drops the cancellation guard in Jobs::start.
    let response = tokio::select! {
        result=action=>result,
        _=stream.read_u8()=>return Ok(()),
    };
    let written = write_frame(&mut stream, &response).await;
    if stop {
        shutdown.cancel();
    }
    written
}

pub async fn serve(pid: i32, generation: Uuid) -> io::Result<()> {
    let state = Session::load(pid)?;
    if !session::alive(pid) || state.generation != generation {
        return Ok(());
    }
    let socket = state.socket()?;
    let listener = UnixListener::bind(&socket)?;
    let jobs = Arc::new(Jobs::default());
    let shutdown = CancellationToken::new();
    let mut watch = tokio::time::interval(Duration::from_secs(1));
    loop {
        tokio::select! {
            _=shutdown.cancelled()=>break,
            _=watch.tick()=>{
                if !session::alive(pid) || !Session::load(pid).is_ok_and(|s|s.generation==generation){
                    break
                }
            }
            incoming=listener.accept()=>{
                let Ok((stream,_))=incoming else {break};
                let jobs=jobs.clone();
                let shutdown=shutdown.clone();
                tokio::spawn(async move {let _=handle(stream,jobs,pid,generation,shutdown).await;});
            }
        }
    }
    drop(listener);
    let _ = fs::remove_file(socket);
    jobs.clear().await;
    if !session::alive(pid) {
        Session::remove(pid, generation);
    }
    Ok(())
}
